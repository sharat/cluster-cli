//! FinOps: price requests and usage, find idle resources, and charge costs back
//! to namespaces or label values.
//!
//! Costs are estimates. Unless prices are configured they are example on-demand
//! defaults, not anyone's bill, so every report names its pricing source.
//! Cluster access is `kubectl get` and `kubectl top` only; Secrets are never
//! read. OpenCost data, when supplied, is fetched by the caller; this module
//! only parses it.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::data::collector::{self, NODE_POOL_LABEL_KEYS};
use crate::data::models::{ALL_NAMESPACES, IncidentSeverity, PodInfo, PodOwner};
use crate::data::rightsizing::{self, SizingVerdict, WorkloadSizing};

/// Example on-demand price of one vCPU for one hour. Not your bill.
pub const DEFAULT_CPU_CORE_HOUR: f64 = 0.031611;
/// Example on-demand price of one GiB of memory for one hour. Not your bill.
pub const DEFAULT_MEMORY_GIB_HOUR: f64 = 0.004237;
pub const DEFAULT_CURRENCY: &str = "USD";
pub const HOURS_PER_MONTH: f64 = 730.0;
/// Chargeback bucket for pods that do not carry the grouping label.
pub const UNALLOCATED: &str = "unallocated";

/// A namespace counts as idle when every pod uses at most this much CPU...
const IDLE_CPU_MILLICORES_PER_POD: u64 = 5;
/// ...and little memory: under 10% of its requests or this much per pod.
const IDLE_MEMORY_MB_PER_POD: u64 = 32;
/// Idle namespaces are only reported when they reserve at least this much.
const IDLE_REQUEST_CPU_MILLICORES: u64 = 100;
const IDLE_REQUEST_MEMORY_MB: u64 = 256;
/// Finished Jobs and pods older than this are reported.
const LINGER_DAYS: i64 = 7;

/// The `[cost]` table of the config file.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct CostConfig {
    pub currency: Option<String>,
    pub cpu_core_hour: Option<f64>,
    pub memory_gib_hour: Option<f64>,
    /// Price per GiB-month of storage, applied to idle PVCs and PVs.
    pub storage_gib_month: Option<f64>,
    /// Price per month of a LoadBalancer Service, applied to idle ones.
    pub load_balancer_month: Option<f64>,
    pub opencost_url: Option<String>,
    /// Permit plain http to a host other than localhost.
    pub opencost_allow_insecure: bool,
    /// Price overrides keyed by node-pool name (`[cost.node_pools.<name>]`).
    pub node_pools: BTreeMap<String, PoolPrice>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct PoolPrice {
    pub cpu_core_hour: Option<f64>,
    pub memory_gib_hour: Option<f64>,
}

/// Where a figure came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum PriceSource {
    #[serde(rename = "price model (example defaults)")]
    ExampleDefaults,
    #[serde(rename = "price model (configured)")]
    Configured,
    #[serde(rename = "OpenCost")]
    OpenCost,
}

impl PriceSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::ExampleDefaults => "price model (example defaults)",
            Self::Configured => "price model (configured)",
            Self::OpenCost => "OpenCost",
        }
    }
}

/// Price of one core-hour and one GiB-hour.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rate {
    pub cpu_core_hour: f64,
    pub memory_gib_hour: f64,
}

impl Rate {
    /// Monthly cost of `millicores` of CPU.
    pub fn cpu_month(self, millicores: u64) -> f64 {
        millicores as f64 / 1000.0 * self.cpu_core_hour * HOURS_PER_MONTH
    }

    /// Monthly cost of `mib` MiB of memory.
    pub fn memory_month(self, mib: u64) -> f64 {
        mib as f64 / 1024.0 * self.memory_gib_hour * HOURS_PER_MONTH
    }

    pub fn month(self, millicores: u64, mib: u64) -> f64 {
        self.cpu_month(millicores) + self.memory_month(mib)
    }
}

/// The resolved price model: config file values, then command-line overrides.
#[derive(Debug, Clone)]
pub struct Pricing {
    pub currency: String,
    base: Rate,
    cpu_configured: bool,
    memory_configured: bool,
    /// Lower-cased pool name to override.
    pools: BTreeMap<String, PoolPrice>,
    pub storage_gib_month: Option<f64>,
    pub load_balancer_month: Option<f64>,
}

impl Pricing {
    /// A command-line price replaces both the configured base price and any
    /// per-node-pool price for that resource.
    pub fn resolve(
        config: &CostConfig,
        cpu_override: Option<f64>,
        memory_override: Option<f64>,
    ) -> Result<Self> {
        let pool_prices =
            config.node_pools.values().flat_map(|pool| [pool.cpu_core_hour, pool.memory_gib_hour]);
        for price in [
            config.cpu_core_hour,
            config.memory_gib_hour,
            config.storage_gib_month,
            config.load_balancer_month,
            cpu_override,
            memory_override,
        ]
        .into_iter()
        .chain(pool_prices)
        .flatten()
        {
            if !price.is_finite() || price < 0.0 {
                bail!("invalid price {price} in [cost]: prices must be zero or more");
            }
        }
        let cpu = cpu_override.or(config.cpu_core_hour);
        let memory = memory_override.or(config.memory_gib_hour);
        let pools = config
            .node_pools
            .iter()
            .map(|(name, price)| {
                let price = PoolPrice {
                    cpu_core_hour: price.cpu_core_hour.filter(|_| cpu_override.is_none()),
                    memory_gib_hour: price.memory_gib_hour.filter(|_| memory_override.is_none()),
                };
                (name.to_ascii_lowercase(), price)
            })
            .collect();
        Ok(Self {
            currency: config
                .currency
                .as_deref()
                .map(str::trim)
                .filter(|currency| !currency.is_empty())
                .unwrap_or(DEFAULT_CURRENCY)
                .to_string(),
            base: Rate {
                cpu_core_hour: cpu.unwrap_or(DEFAULT_CPU_CORE_HOUR),
                memory_gib_hour: memory.unwrap_or(DEFAULT_MEMORY_GIB_HOUR),
            },
            cpu_configured: cpu.is_some(),
            memory_configured: memory.is_some(),
            pools,
            storage_gib_month: config.storage_gib_month,
            load_balancer_month: config.load_balancer_month,
        })
    }

    pub fn has_pool_prices(&self) -> bool {
        !self.pools.is_empty()
    }

    /// The rate for a node in `pool`, and whether a pool override applied.
    fn rate(&self, pool: Option<&str>) -> (Rate, bool) {
        let Some(price) = pool.and_then(|pool| self.pools.get(&pool.to_ascii_lowercase())) else {
            return (self.base, false);
        };
        let rate = Rate {
            cpu_core_hour: price.cpu_core_hour.unwrap_or(self.base.cpu_core_hour),
            memory_gib_hour: price.memory_gib_hour.unwrap_or(self.base.memory_gib_hour),
        };
        (rate, price.cpu_core_hour.is_some() || price.memory_gib_hour.is_some())
    }
}

/// The node's pool name, from the usual provider labels.
pub fn node_pool_of(node: &Value) -> Option<&str> {
    let labels = node.pointer("/metadata/labels")?.as_object()?;
    NODE_POOL_LABEL_KEYS.iter().find_map(|key| labels.get(*key).and_then(Value::as_str))
}

/// `1234.5` as `USD 1,234.50`. Currencies without minor units get no decimals.
pub fn format_money(currency: &str, amount: f64) -> String {
    let decimals = if matches!(currency, "JPY" | "KRW" | "VND" | "CLP" | "ISK") { 0 } else { 2 };
    let text = format!("{:.decimals$}", amount.abs());
    let (whole, fraction) = text.split_once('.').map_or((text.as_str(), ""), |(w, f)| (w, f));
    let mut grouped = String::new();
    for (index, digit) in whole.chars().enumerate() {
        if index > 0 && (whole.len() - index) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    if !fraction.is_empty() {
        grouped.push('.');
        grouped.push_str(fraction);
    }
    let sign =
        if amount < 0.0 && text.bytes().any(|b| matches!(b, b'1'..=b'9')) { "-" } else { "" };
    format!("{currency} {sign}{grouped}")
}

/// What chargeback rows are grouped by.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum GroupBy {
    #[default]
    Namespace,
    Label(String),
}

impl GroupBy {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.split_once('=') {
            None if value == "namespace" => Ok(Self::Namespace),
            Some(("label", key)) if !key.is_empty() => Ok(Self::Label(key.to_string())),
            _ => Err(format!("`{value}`: expected `namespace` or `label=<key>`")),
        }
    }

    pub fn name(&self) -> String {
        match self {
            Self::Namespace => "namespace".to_string(),
            Self::Label(key) => format!("label={key}"),
        }
    }
}

/// Monthly allocated costs reported by OpenCost.
#[derive(Debug, Clone, Default)]
pub struct OpenCostData {
    pub namespaces: BTreeMap<String, f64>,
    /// Keyed by (namespace, lower-cased controller kind, name).
    pub controllers: BTreeMap<(String, String, String), f64>,
}

/// Parse the two `/allocation/compute` responses (aggregated by namespace and
/// by controller). Window totals are scaled to a month by the hours the data
/// actually covers, which may be less than the requested window.
pub fn parse_opencost(namespaces: &str, controllers: &str) -> Result<OpenCostData> {
    let mut data = OpenCostData::default();
    for (name, allocation, to_month) in allocations(namespaces)? {
        if let Some(cost) = allocation_cost(&allocation) {
            *data.namespaces.entry(name).or_default() += cost * to_month;
        }
    }
    if data.namespaces.is_empty() {
        bail!("OpenCost returned no namespace allocations");
    }
    for (name, allocation, to_month) in allocations(controllers)? {
        let property =
            |key: &str| allocation.pointer(&format!("/properties/{key}")).and_then(Value::as_str);
        // Without a namespace, same-named controllers may have been merged.
        let Some(namespace) = property("namespace") else { continue };
        let (prefix, suffix) = name.split_once(':').unwrap_or(("", name.as_str()));
        let kind = property("controllerKind").unwrap_or(prefix).to_ascii_lowercase();
        let controller = property("controller").unwrap_or(suffix).to_string();
        if let Some(cost) = allocation_cost(&allocation) {
            *data.controllers.entry((namespace.to_string(), kind, controller)).or_default() +=
                cost * to_month;
        }
    }
    Ok(data)
}

fn allocation_cost(allocation: &Value) -> Option<f64> {
    allocation.get("totalCost").and_then(Value::as_f64).filter(|cost| cost.is_finite())
}

/// Every (name, allocation, window-to-month factor) in a response, without the
/// synthetic `__idle__`-style entries.
fn allocations(body: &str) -> Result<Vec<(String, Value, f64)>> {
    let json: Value = serde_json::from_str(body)
        .map_err(|err| anyhow::anyhow!("OpenCost response is not JSON: {err}"))?;
    if let Some(code) = json.get("code").and_then(Value::as_u64).filter(|code| *code != 200) {
        bail!("OpenCost returned code {code}");
    }
    let Some(sets) = json.get("data").and_then(Value::as_array) else {
        bail!("OpenCost response has no `data` array");
    };
    let sets: Vec<_> = sets.iter().filter_map(Value::as_object).collect();
    let minutes: f64 = sets
        .iter()
        .map(|set| {
            set.values()
                .filter_map(|a| a.get("minutes").and_then(Value::as_f64))
                .fold(0.0, f64::max)
        })
        .sum();
    let hours = if minutes > 0.0 { minutes / 60.0 } else { 7.0 * 24.0 };
    let to_month = HOURS_PER_MONTH / hours;
    Ok(sets
        .into_iter()
        .flatten()
        .filter(|(name, _)| !name.starts_with("__"))
        .map(|(name, allocation)| (name.clone(), allocation.clone(), to_month))
        .collect())
}

/// Raw cluster data a report is built from. `None` means the resource could not
/// be listed (or was not needed), so the rules depending on it are skipped.
#[derive(Debug, Clone, Default)]
pub struct CostInputs {
    pub pods: Vec<Value>,
    pub top_output: String,
    pub nodes: Option<Vec<Value>>,
    pub pvcs: Option<Vec<Value>>,
    pub pvs: Option<Vec<Value>>,
    pub services: Option<Vec<Value>>,
    pub endpoint_slices: Option<Vec<Value>>,
    pub deployments: Option<Vec<Value>>,
    pub statefulsets: Option<Vec<Value>>,
    pub jobs: Option<Vec<Value>>,
    pub notes: Vec<String>,
}

async fn optional_list(args: &[&str], notes: &mut Vec<String>) -> Option<Vec<Value>> {
    match collector::list_items(args).await {
        Ok(list) => Some(list.items),
        Err(err) => {
            notes.push(format!("could not list {}: {err}", args[1]));
            None
        }
    }
}

/// Read what a cost report needs. Only listing pods is required to succeed.
pub async fn fetch_inputs(
    namespace: &str,
    include_waste: bool,
    include_nodes: bool,
) -> Result<CostInputs> {
    let (pods, top_output) =
        tokio::join!(collector::list_pods(namespace), collector::top_pods(namespace));
    let mut notes = Vec::new();
    // Usage is best-effort: without metrics-server, requests are still priced.
    let top_output = top_output.unwrap_or_else(|err| {
        notes.push(format!("metrics unavailable: {err}"));
        String::new()
    });
    let mut inputs = CostInputs { pods: pods?.items, top_output, ..CostInputs::default() };
    if include_nodes {
        inputs.nodes = optional_list(&["get", "nodes", "-o", "json"], &mut notes).await;
    }
    if include_waste {
        let scoped = |resource| ["get", resource, "-n", namespace, "-o", "json"];
        inputs.pvcs = optional_list(&scoped("persistentvolumeclaims"), &mut notes).await;
        inputs.pvs = optional_list(&["get", "persistentvolumes", "-o", "json"], &mut notes).await;
        inputs.services = optional_list(&scoped("services"), &mut notes).await;
        inputs.endpoint_slices = optional_list(&scoped("endpointslices"), &mut notes).await;
        inputs.deployments = optional_list(&scoped("deployments"), &mut notes).await;
        inputs.statefulsets = optional_list(&scoped("statefulsets"), &mut notes).await;
        inputs.jobs = optional_list(&scoped("jobs"), &mut notes).await;
    }
    inputs.notes = notes;
    Ok(inputs)
}

#[derive(Debug, Clone, Serialize)]
pub struct CostReport {
    pub context: Option<String>,
    /// A namespace, or `*` for all namespaces.
    pub scope: String,
    pub currency: String,
    pub hours_per_month: f64,
    pub pricing: PricingSummary,
    pub totals: Totals,
    /// Most reclaimable first.
    pub workloads: Vec<WorkloadCost>,
    pub chargeback: Chargeback,
    /// Absent unless waste was requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waste: Option<Vec<WasteFinding>>,
    /// Caveats about how complete or comparable the figures are.
    pub notes: Vec<String>,
}

/// The price model behind the used and reclaimable figures.
#[derive(Debug, Clone, Serialize)]
pub struct PricingSummary {
    pub source: PriceSource,
    pub cpu_core_hour: f64,
    pub memory_gib_hour: f64,
    pub node_pool_overrides: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Totals {
    pub allocated_monthly: f64,
    pub allocated_source: PriceSource,
    pub used_monthly: f64,
    pub used_source: PriceSource,
    pub reclaimable_monthly: f64,
    pub reclaimable_source: PriceSource,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkloadCost {
    pub namespace: String,
    pub kind: String,
    pub name: String,
    /// Pods holding a reservation; `measured_pods` of them have usage.
    pub pods: u64,
    pub measured_pods: u64,
    pub verdict: &'static str,
    pub allocated_monthly: f64,
    pub allocated_source: PriceSource,
    pub used_monthly: f64,
    pub reclaimable_monthly: f64,
    pub reclaimable_cpu_millicores: u64,
    pub reclaimable_memory_mb: u64,
    pub suggested_cpu_millicores: Option<u64>,
    pub suggested_memory_mb: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Chargeback {
    pub by: String,
    pub rows: Vec<ChargebackRow>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChargebackRow {
    pub key: String,
    pub pods: u64,
    pub allocated_monthly: f64,
    pub allocated_source: PriceSource,
    pub used_monthly: f64,
    pub reclaimable_monthly: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct WasteFinding {
    pub rule: &'static str,
    /// `elevated` or `warning`.
    pub severity: &'static str,
    pub kind: &'static str,
    /// Absent for cluster-scoped objects.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    pub name: String,
    pub detail: String,
    /// Only when a price for this kind of resource is configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monthly_cost: Option<f64>,
    /// A read-only command to inspect it.
    pub command: String,
}

/// Price what right-sizing says a workload could give back, at `rate`.
/// Returns (CPU, memory) cost per month.
pub fn price_reclaimable(sizing: &WorkloadSizing, rate: Rate) -> (f64, f64) {
    let (cpu, memory) = sizing.reclaimable();
    (rate.cpu_month(cpu), rate.memory_month(memory))
}

struct PricedPod<'a> {
    info: &'a PodInfo,
    rate: Rate,
    allocated: f64,
    used: f64,
    reclaimable: f64,
}

type WorkloadKey = (String, PodOwner);

fn workload_key(pod: &PodInfo) -> WorkloadKey {
    let owner = pod
        .owner
        .clone()
        .unwrap_or_else(|| PodOwner { kind: "Pod".to_string(), name: pod.name.clone() });
    (pod.namespace.clone(), owner)
}

/// Whether a pod currently reserves capacity.
fn holds_reservation(pod: &PodInfo) -> bool {
    pod.phase == "Running" || (pod.phase == "Pending" && pod.node_name.is_some())
}

fn measured_usage(pod: &PodInfo) -> Option<(u64, u64)> {
    pod.metrics_available.then_some((pod.cpu_millicores, pod.memory_mb))
}

fn round(amount: f64) -> f64 {
    (amount * 100.0).round() / 100.0
}

/// What to report and how.
pub struct ReportOptions<'a> {
    pub scope: &'a str,
    pub context: Option<String>,
    pub by: GroupBy,
    pub include_waste: bool,
    pub now: DateTime<Utc>,
}

/// Build the report. `opencost` is `None` when OpenCost is not configured, and
/// an error message when it could not be read.
pub fn build_report(
    inputs: &CostInputs,
    pricing: &Pricing,
    opencost: Option<Result<OpenCostData, String>>,
    options: ReportOptions<'_>,
) -> CostReport {
    let ReportOptions { scope, context, by, include_waste, now } = options;
    let mut notes = inputs.notes.clone();
    let pods = collector::build_pods(&inputs.pods, &inputs.top_output, scope);

    let node_pools: HashMap<&str, &str> = inputs
        .nodes
        .iter()
        .flatten()
        .filter_map(|node| Some((node.pointer("/metadata/name")?.as_str()?, node_pool_of(node)?)))
        .collect();

    let mut pool_price_used = false;
    let mut priced: Vec<PricedPod> = pods
        .iter()
        .filter(|pod| holds_reservation(pod))
        .map(|info| {
            let pool = info.node_name.as_deref().and_then(|node| node_pools.get(node).copied());
            let (rate, overridden) = pricing.rate(pool);
            pool_price_used |= overridden;
            PricedPod {
                info,
                rate,
                allocated: rate.month(info.cpu_request_millicores, info.memory_request_mb),
                used: measured_usage(info).map_or(0.0, |(cpu, memory)| rate.month(cpu, memory)),
                reclaimable: 0.0,
            }
        })
        .collect();

    let source = if pricing.cpu_configured || pricing.memory_configured || pool_price_used {
        PriceSource::Configured
    } else {
        PriceSource::ExampleDefaults
    };
    let defaults_in_use = !(pricing.cpu_configured && pricing.memory_configured);
    if source == PriceSource::Configured && defaults_in_use {
        notes.push("some prices are not configured and use the example defaults".to_string());
    }
    if defaults_in_use && pricing.currency != DEFAULT_CURRENCY {
        notes.push(format!(
            "the example default prices are USD figures; configure prices in {}",
            pricing.currency
        ));
    }

    let unmeasured = priced.iter().filter(|p| !p.info.metrics_available).count();
    if unmeasured > 0 {
        notes.push(format!(
            "{unmeasured} pod(s) have no `kubectl top` usage; they are excluded from used and \
             reclaimable cost"
        ));
    }
    notes.push(
        "usage is a single `kubectl top` sample, not a peak over time; check before lowering requests"
            .to_string(),
    );

    // Right-sizing decides what is reclaimable; price it at the request-weighted
    // rate of the pods it measured, and share it among them the same way.
    let sizings = rightsizing::analyze(&pods, measured_usage);
    let mut members: BTreeMap<WorkloadKey, Vec<usize>> = BTreeMap::new();
    for (index, pod) in priced.iter().enumerate() {
        members.entry(workload_key(pod.info)).or_default().push(index);
    }
    let mut reclaim: BTreeMap<WorkloadKey, f64> = BTreeMap::new();
    for sizing in &sizings {
        let key = (sizing.namespace.clone(), sizing.owner.clone());
        let measured: Vec<usize> = members
            .get(&key)
            .into_iter()
            .flatten()
            .copied()
            .filter(|&i| priced[i].info.phase == "Running" && priced[i].info.metrics_available)
            .collect();
        // Each measured pod's monthly (CPU, memory) request cost.
        let weights: Vec<(f64, f64)> = measured
            .iter()
            .map(|&i| {
                let pod = &priced[i];
                (
                    pod.rate.cpu_month(pod.info.cpu_request_millicores),
                    pod.rate.memory_month(pod.info.memory_request_mb),
                )
            })
            .collect();
        let (cpu_total, memory_total) =
            weights.iter().fold((0.0, 0.0), |sum, w| (sum.0 + w.0, sum.1 + w.1));
        // What one core and one GiB cost per month at a price of 1 per hour.
        let unit = Rate { cpu_core_hour: 1.0, memory_gib_hour: 1.0 };
        let ratio = |cost: f64, units: f64| if units > 0.0 { cost / units } else { 0.0 };
        let rate = Rate {
            cpu_core_hour: ratio(cpu_total, unit.cpu_month(sizing.cpu.request)),
            memory_gib_hour: ratio(memory_total, unit.memory_month(sizing.memory.request)),
        };
        let (cpu_cost, memory_cost) = price_reclaimable(sizing, rate);
        for (&i, &(cpu_weight, memory_weight)) in measured.iter().zip(&weights) {
            let share = |cost: f64, weight: f64, total: f64| {
                if total > 0.0 { cost * weight / total } else { 0.0 }
            };
            priced[i].reclaimable = share(cpu_cost, cpu_weight, cpu_total)
                + share(memory_cost, memory_weight, memory_total);
        }
        reclaim.insert(key, cpu_cost + memory_cost);
    }

    // OpenCost replaces allocated cost only, and only if it knows the scope.
    let in_scope = |namespace: &str| scope == ALL_NAMESPACES || scope == namespace;
    let opencost = match opencost {
        Some(Ok(data)) if data.namespaces.keys().any(|namespace| in_scope(namespace)) => Some(data),
        Some(Ok(_)) => {
            notes.push("OpenCost has no data for this scope; using the price model".to_string());
            None
        }
        Some(Err(err)) => {
            notes.push(format!("OpenCost unavailable ({err}); using the price model"));
            None
        }
        None => None,
    };
    if opencost.is_some() {
        notes.push(
            "allocated cost is OpenCost's 7-day total scaled to a month (it can include GPU, \
             storage and network cost); used and reclaimable cost come from the price model. \
             OpenCost does not report a currency and is not tied to the kubectl context"
                .to_string(),
        );
    }

    let sizing_by_key: BTreeMap<WorkloadKey, &WorkloadSizing> =
        sizings.iter().map(|s| ((s.namespace.clone(), s.owner.clone()), s)).collect();
    let mut workloads: Vec<WorkloadCost> = members
        .iter()
        .map(|(key, indexes)| {
            let (namespace, owner) = key;
            let sizing = sizing_by_key.get(key);
            let model: f64 = indexes.iter().map(|&i| priced[i].allocated).sum();
            let measured_by_opencost = opencost.as_ref().and_then(|data| {
                data.controllers
                    .get(&(namespace.clone(), owner.kind.to_ascii_lowercase(), owner.name.clone()))
                    .copied()
            });
            let (cpu, memory) = sizing.map_or((0, 0), |s| s.reclaimable());
            WorkloadCost {
                namespace: namespace.clone(),
                kind: owner.kind.clone(),
                name: owner.name.clone(),
                pods: indexes.len() as u64,
                measured_pods: indexes.iter().filter(|&&i| priced[i].info.metrics_available).count()
                    as u64,
                verdict: sizing.map_or(SizingVerdict::NoMetrics, |s| s.verdict).label(),
                allocated_monthly: round(measured_by_opencost.unwrap_or(model)),
                allocated_source: measured_by_opencost.map_or(source, |_| PriceSource::OpenCost),
                used_monthly: round(indexes.iter().map(|&i| priced[i].used).sum()),
                reclaimable_monthly: round(reclaim.get(key).copied().unwrap_or(0.0)),
                reclaimable_cpu_millicores: cpu,
                reclaimable_memory_mb: memory,
                suggested_cpu_millicores: sizing.and_then(|s| s.suggested_cpu),
                suggested_memory_mb: sizing.and_then(|s| s.suggested_memory),
            }
        })
        .collect();
    workloads.sort_by(|a, b| {
        b.reclaimable_monthly
            .total_cmp(&a.reclaimable_monthly)
            .then_with(|| b.allocated_monthly.total_cmp(&a.allocated_monthly))
    });

    let chargeback = chargeback(&priced, &inputs.pods, &by, opencost.as_ref(), source, &in_scope);
    if opencost.is_some() && by != GroupBy::Namespace {
        notes.push(
            "label chargeback rows use the price model, so they do not add up to the OpenCost total"
                .to_string(),
        );
    }

    let allocated = match &opencost {
        Some(data) => data.namespaces.iter().filter(|(ns, _)| in_scope(ns)).map(|(_, c)| c).sum(),
        None => priced.iter().map(|p| p.allocated).sum(),
    };
    let totals = Totals {
        allocated_monthly: round(allocated),
        allocated_source: if opencost.is_some() { PriceSource::OpenCost } else { source },
        used_monthly: round(priced.iter().map(|p| p.used).sum()),
        used_source: source,
        reclaimable_monthly: round(reclaim.values().sum()),
        reclaimable_source: source,
    };

    let waste = include_waste.then(|| find_waste(inputs, &pods, &sizings, pricing, scope, now));

    CostReport {
        context,
        scope: scope.to_string(),
        currency: pricing.currency.clone(),
        hours_per_month: HOURS_PER_MONTH,
        pricing: PricingSummary {
            source,
            cpu_core_hour: pricing.base.cpu_core_hour,
            memory_gib_hour: pricing.base.memory_gib_hour,
            node_pool_overrides: pricing.pools.keys().cloned().collect(),
        },
        totals,
        workloads,
        chargeback,
        waste,
        notes,
    }
}

fn chargeback(
    priced: &[PricedPod<'_>],
    items: &[Value],
    by: &GroupBy,
    opencost: Option<&OpenCostData>,
    source: PriceSource,
    in_scope: &dyn Fn(&str) -> bool,
) -> Chargeback {
    let labels: HashMap<(&str, &str), &Value> = items
        .iter()
        .filter_map(|item| {
            let name = item.pointer("/metadata/name")?.as_str()?;
            let namespace = item.pointer("/metadata/namespace").and_then(Value::as_str);
            Some(((namespace.unwrap_or_default(), name), item.pointer("/metadata/labels")?))
        })
        .collect();
    let mut groups: BTreeMap<String, (u64, f64, f64, f64)> = BTreeMap::new();
    for pod in priced {
        let key = match by {
            GroupBy::Namespace => pod.info.namespace.clone(),
            GroupBy::Label(label) => labels
                .get(&(pod.info.namespace.as_str(), pod.info.name.as_str()))
                .and_then(|labels| labels.get(label))
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .unwrap_or(UNALLOCATED)
                .to_string(),
        };
        let group = groups.entry(key).or_default();
        group.0 += 1;
        group.1 += pod.allocated;
        group.2 += pod.used;
        group.3 += pod.reclaimable;
    }
    let by_namespace = opencost.filter(|_| *by == GroupBy::Namespace);
    // Namespaces OpenCost billed that have no pods now still belong in the rows.
    if let Some(data) = by_namespace {
        for namespace in data.namespaces.keys().filter(|ns| in_scope(ns)) {
            groups.entry(namespace.clone()).or_default();
        }
    }
    let mut rows: Vec<ChargebackRow> = groups
        .into_iter()
        .map(|(key, (pods, allocated, used, reclaimable))| {
            let billed = by_namespace.and_then(|data| data.namespaces.get(&key).copied());
            ChargebackRow {
                pods,
                allocated_monthly: round(billed.unwrap_or(allocated)),
                allocated_source: billed.map_or(source, |_| PriceSource::OpenCost),
                used_monthly: round(used),
                reclaimable_monthly: round(reclaimable),
                key,
            }
        })
        .collect();
    rows.sort_by(|a, b| b.allocated_monthly.total_cmp(&a.allocated_monthly));
    Chargeback { by: by.name(), rows }
}

fn text<'a>(value: &'a Value, pointer: &str) -> &'a str {
    value.pointer(pointer).and_then(Value::as_str).unwrap_or_default()
}

fn days_since(timestamp: &str, now: DateTime<Utc>) -> Option<i64> {
    let then = DateTime::parse_from_rfc3339(timestamp).ok()?;
    Some(now.signed_duration_since(then).num_days())
}

fn finding(
    rule: &'static str,
    severity: IncidentSeverity,
    (kind, resource): (&'static str, &str),
    namespace: Option<&str>,
    name: &str,
    detail: String,
) -> WasteFinding {
    let command = match namespace {
        Some(namespace) => format!("kubectl get {resource} {name} -n {namespace} -o yaml"),
        None => format!("kubectl get {resource} {name} -o yaml"),
    };
    WasteFinding {
        rule,
        severity: severity.label(),
        kind,
        namespace: namespace.map(str::to_string),
        name: name.to_string(),
        detail,
        monthly_cost: None,
        command,
    }
}

fn find_waste(
    inputs: &CostInputs,
    pods: &[PodInfo],
    sizings: &[WorkloadSizing],
    pricing: &Pricing,
    scope: &str,
    now: DateTime<Utc>,
) -> Vec<WasteFinding> {
    use IncidentSeverity::{Elevated, Warning};
    let mut findings = Vec::new();
    let storage_cost = |size: &str| {
        pricing
            .storage_gib_month
            .map(|price| round(collector::parse_memory_mb(size) as f64 / 1024.0 * price))
    };

    let mut claimed: BTreeSet<(&str, String)> = BTreeSet::new();
    for pod in &inputs.pods {
        let namespace = text(pod, "/metadata/namespace");
        let volumes = pod.pointer("/spec/volumes").and_then(Value::as_array);
        for volume in volumes.into_iter().flatten() {
            if let Some(claim) =
                volume.pointer("/persistentVolumeClaim/claimName").and_then(Value::as_str)
            {
                claimed.insert((namespace, claim.to_string()));
            } else if volume.get("ephemeral").is_some() {
                let claim = format!("{}-{}", text(pod, "/metadata/name"), text(volume, "/name"));
                claimed.insert((namespace, claim));
            }
        }
    }
    for pvc in inputs.pvcs.iter().flatten() {
        let (namespace, name) = (text(pvc, "/metadata/namespace"), text(pvc, "/metadata/name"));
        if text(pvc, "/status/phase") != "Bound" || claimed.contains(&(namespace, name.to_string()))
        {
            continue;
        }
        let size = Some(text(pvc, "/status/capacity/storage"))
            .filter(|size| !size.is_empty())
            .unwrap_or_else(|| text(pvc, "/spec/resources/requests/storage"));
        let mut found = finding(
            "unmounted-pvc",
            Warning,
            ("PersistentVolumeClaim", "pvc"),
            Some(namespace),
            name,
            format!("Bound ({size}) but no pod uses it"),
        );
        found.monthly_cost = storage_cost(size);
        findings.push(found);
    }

    for pv in inputs.pvs.iter().flatten() {
        let phase = text(pv, "/status/phase");
        let severity = match phase {
            "Released" => Warning,
            "Available" => Elevated,
            _ => continue,
        };
        // A released volume belongs to the namespace that claimed it.
        let claim_namespace = text(pv, "/spec/claimRef/namespace");
        if scope != ALL_NAMESPACES && !claim_namespace.is_empty() && claim_namespace != scope {
            continue;
        }
        let size = text(pv, "/spec/capacity/storage");
        let mut found = finding(
            "idle-pv",
            severity,
            ("PersistentVolume", "pv"),
            None,
            text(pv, "/metadata/name"),
            format!("{phase} volume ({size}) with no bound claim"),
        );
        found.monthly_cost = storage_cost(size);
        findings.push(found);
    }

    // Without EndpointSlices every LoadBalancer would look empty, so skip.
    if let (Some(services), Some(slices)) = (&inputs.services, &inputs.endpoint_slices) {
        let ready: BTreeSet<(&str, &str)> = slices
            .iter()
            .filter(|slice| {
                slice.get("endpoints").and_then(Value::as_array).is_some_and(|endpoints| {
                    // An unset `ready` condition means ready.
                    endpoints.iter().any(|endpoint| {
                        endpoint.pointer("/conditions/ready").and_then(Value::as_bool)
                            != Some(false)
                    })
                })
            })
            .filter_map(|slice| {
                let service = slice
                    .pointer("/metadata/labels/kubernetes.io~1service-name")
                    .and_then(Value::as_str)?;
                Some((text(slice, "/metadata/namespace"), service))
            })
            .collect();
        for service in services {
            let namespace = text(service, "/metadata/namespace");
            let name = text(service, "/metadata/name");
            if text(service, "/spec/type") != "LoadBalancer" || ready.contains(&(namespace, name)) {
                continue;
            }
            let mut found = finding(
                "idle-load-balancer",
                Warning,
                ("Service", "service"),
                Some(namespace),
                name,
                "LoadBalancer with no ready endpoints".to_string(),
            );
            found.monthly_cost = pricing.load_balancer_month.map(round);
            findings.push(found);
        }
    }

    for (kind, resource, items) in [
        ("Deployment", "deployment", &inputs.deployments),
        ("StatefulSet", "statefulset", &inputs.statefulsets),
    ] {
        for workload in items.iter().flatten() {
            if workload.pointer("/spec/replicas").and_then(Value::as_u64) != Some(0) {
                continue;
            }
            let updated = workload
                .pointer("/status/conditions")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|c| days_since(text(c, "/lastUpdateTime"), now))
                .min();
            let detail = match updated {
                Some(days) => format!("scaled to 0; last status update {days}d ago"),
                None => "scaled to 0".to_string(),
            };
            findings.push(finding(
                "scaled-to-zero",
                Elevated,
                (kind, resource),
                Some(text(workload, "/metadata/namespace")),
                text(workload, "/metadata/name"),
                detail,
            ));
        }
    }

    let mut namespaces: BTreeMap<&str, (rightsizing::SizingSummary, u64, u64)> = BTreeMap::new();
    for sizing in sizings {
        let entry = namespaces.entry(&sizing.namespace).or_default();
        entry.0.cpu.request += sizing.cpu.request;
        entry.0.memory.request += sizing.memory.request;
        entry.0.memory.usage += sizing.memory.usage;
        entry.1 += sizing.pods;
        entry.2 += sizing.measured_pods;
    }
    for (namespace, (totals, running, measured)) in namespaces {
        let cpu_idle = pods
            .iter()
            .filter(|pod| pod.namespace == namespace && pod.phase == "Running")
            .all(|pod| pod.cpu_millicores <= IDLE_CPU_MILLICORES_PER_POD);
        let memory_idle = totals.memory.usage <= IDLE_MEMORY_MB_PER_POD * measured
            || totals.memory.usage * 10 <= totals.memory.request;
        let reserves = totals.cpu.request >= IDLE_REQUEST_CPU_MILLICORES
            || totals.memory.request >= IDLE_REQUEST_MEMORY_MB;
        // An unmeasured pod might be busy.
        if measured == 0 || measured != running || !cpu_idle || !memory_idle || !reserves {
            continue;
        }
        let mut found = finding(
            "idle-namespace",
            Warning,
            ("Namespace", "namespace"),
            None,
            namespace,
            format!(
                "{running} pod(s) look idle while requesting {}m CPU and {}Mi memory",
                totals.cpu.request, totals.memory.request
            ),
        );
        found.command = format!("kubectl top pods -n {namespace}");
        findings.push(found);
    }

    let mut old_jobs: BTreeSet<(&str, &str)> = BTreeSet::new();
    for job in inputs.jobs.iter().flatten() {
        let conditions = job.pointer("/status/conditions").and_then(Value::as_array);
        let failed_at = conditions.into_iter().flatten().find_map(|c| {
            (text(c, "/type") == "Failed" && text(c, "/status") == "True")
                .then(|| text(c, "/lastTransitionTime"))
        });
        let completed = job.pointer("/status/completionTime").and_then(Value::as_str);
        let Some(days) = completed.or(failed_at).and_then(|at| days_since(at, now)) else {
            continue;
        };
        if days <= LINGER_DAYS {
            continue;
        }
        let (namespace, name) = (text(job, "/metadata/namespace"), text(job, "/metadata/name"));
        old_jobs.insert((namespace, name));
        findings.push(finding(
            "lingering-job",
            Elevated,
            ("Job", "job"),
            Some(namespace),
            name,
            format!("finished {days}d ago and still present"),
        ));
    }
    for pod in &inputs.pods {
        if !matches!(text(pod, "/status/phase"), "Succeeded" | "Failed") {
            continue;
        }
        let namespace = text(pod, "/metadata/namespace");
        let owners = pod.pointer("/metadata/ownerReferences").and_then(Value::as_array);
        // Its Job is already reported.
        if owners.into_iter().flatten().any(|owner| {
            text(owner, "/kind") == "Job" && old_jobs.contains(&(namespace, text(owner, "/name")))
        }) {
            continue;
        }
        let finished = pod
            .pointer("/status/containerStatuses")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|c| days_since(text(c, "/state/terminated/finishedAt"), now))
            .min()
            .or_else(|| days_since(text(pod, "/metadata/creationTimestamp"), now));
        let Some(days) = finished.filter(|days| *days > LINGER_DAYS) else { continue };
        findings.push(finding(
            "lingering-pod",
            Elevated,
            ("Pod", "pod"),
            Some(namespace),
            text(pod, "/metadata/name"),
            format!("{} {days}d ago and still present", text(pod, "/status/phase")),
        ));
    }

    // Warnings first; rule order is otherwise preserved.
    findings.sort_by_key(|f| f.severity != Warning.label());
    findings
}

/// Write chargeback rows to a new file in the working directory. The path must
/// be a plain filename and must not already exist.
pub fn write_chargeback_csv(report: &CostReport, path: &str) -> Result<usize, String> {
    use std::io::Write;

    let candidate = crate::data::fetcher::export_path(path)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(candidate)
        .map_err(|e| format!("Failed to create export `{path}`: {e}"))?;
    file.write_all(chargeback_csv(report).as_bytes()).map_err(|e| e.to_string())?;
    Ok(report.chargeback.rows.len())
}

pub fn chargeback_csv(report: &CostReport) -> String {
    // Quote what needs it, and defuse cells a spreadsheet would run.
    let cell = |value: &str| {
        let value = if value.starts_with(['=', '+', '-', '@']) {
            format!("'{value}")
        } else {
            value.to_string()
        };
        if value.contains([',', '"', '\n', '\r']) {
            format!("\"{}\"", value.replace('"', "\"\""))
        } else {
            value
        }
    };
    let mut csv = format!(
        "{},pods,allocated_monthly,used_monthly,reclaimable_monthly,currency,allocated_source,\
         used_reclaimable_source\n",
        cell(&report.chargeback.by)
    );
    for row in &report.chargeback.rows {
        csv.push_str(&format!(
            "{},{},{:.2},{:.2},{:.2},{},{},{}\n",
            cell(&row.key),
            row.pods,
            row.allocated_monthly,
            row.used_monthly,
            row.reclaimable_monthly,
            cell(&report.currency),
            row.allocated_source.label(),
            report.pricing.source.label(),
        ));
    }
    csv
}

#[cfg(test)]
#[path = "tests/cost.rs"]
mod tests;
