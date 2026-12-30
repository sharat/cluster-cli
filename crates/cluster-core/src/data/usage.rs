//! Where right-sizing gets usage from: Prometheus over a window when it is
//! configured and reachable, otherwise `kubectl top`.

use std::collections::{HashMap, HashSet};

use anyhow::{Result, bail};
use serde::Serialize;

use crate::data::collector;
use crate::data::models::{PodInfo, PodOwner};
use crate::data::prometheus::{
    self, Client, Overrides, PodKey, PodUsage, PrometheusConfig, Secret, Settings, UsageData,
};
use crate::data::rightsizing::{
    self, ResourceTotals, SizingAnalysis, SizingVerdict, WorkloadSizing,
};

/// Which figures right-sizing compared requests with.
#[derive(Debug, Clone, PartialEq)]
pub enum UsageSource {
    /// `kubectl top`: the peak seen in a TUI session, or the current sample in
    /// headless and MCP runs, which have no session.
    KubectlTopPeak,
    /// A percentile of usage over a window, from Prometheus.
    Prometheus { window: String, percentile: f64 },
}

/// Usage keyed by pod, with the source it came from.
#[derive(Debug, Clone)]
pub struct UsageSnapshot {
    pub source: UsageSource,
    /// Why Prometheus was not used.
    pub fallback_reason: Option<String>,
    pub pods: HashMap<PodKey, PodUsage>,
    pub notes: Vec<String>,
}

/// An analysis together with where its numbers came from.
#[derive(Debug, Clone)]
pub struct Rightsizing {
    pub namespace: String,
    pub analysis: SizingAnalysis,
    pub fallback_reason: Option<String>,
    /// Highest usage per workload (totals over measured pods); Prometheus only.
    max_usage: HashMap<(String, PodOwner), (u64, u64)>,
    pub notes: Vec<String>,
}

fn key(pod: &PodInfo) -> PodKey {
    (pod.namespace.clone(), pod.name.clone())
}

fn owner_of(pod: &PodInfo) -> PodOwner {
    pod.owner
        .clone()
        .unwrap_or_else(|| PodOwner { kind: "Pod".to_string(), name: pod.name.clone() })
}

/// The current `kubectl top` sample of every measured pod.
fn kubectl_top(pods: &[PodInfo], fallback_reason: String) -> UsageSnapshot {
    let usage = pods
        .iter()
        .filter(|pod| pod.metrics_available)
        .map(|pod| {
            let usage = PodUsage {
                cpu_millicores: pod.cpu_millicores,
                memory_mb: pod.memory_mb,
                max_cpu_millicores: pod.cpu_millicores,
                max_memory_mb: pod.memory_mb,
            };
            (key(pod), usage)
        })
        .collect();
    UsageSnapshot {
        source: UsageSource::KubectlTopPeak,
        fallback_reason: Some(fallback_reason),
        pods: usage,
        notes: Vec::new(),
    }
}

/// Query Prometheus and map the result onto the running pods.
async fn from_prometheus(
    settings: &Settings,
    namespace: &str,
    pods: &[PodInfo],
    env: &impl Fn(&str) -> Option<String>,
) -> Result<UsageSnapshot> {
    let token =
        settings.token_env.as_deref().map(|name| Secret::from_env(name, env)).transpose()?;
    let client = Client::new(settings, token)?;
    client.detect().await?;

    let queries = prometheus::build_queries(
        &settings.labels,
        namespace,
        &settings.window,
        settings.percentile,
    );
    let (cpu, memory, cpu_max, memory_max) = tokio::join!(
        client.query(&queries.cpu_percentile),
        client.query(&queries.memory_percentile),
        client.query(&queries.cpu_max),
        client.query(&queries.memory_max),
    );
    let (cpu, memory) = (cpu?, memory?);
    for (metric, data) in [
        ("container_cpu_usage_seconds_total", &cpu),
        ("container_memory_working_set_bytes", &memory),
    ] {
        if data.series.is_empty() {
            bail!("no {metric} samples (cAdvisor metrics) for this namespace and window");
        }
    }

    let mut notes: Vec<String> = cpu.warnings.iter().chain(&memory.warnings).cloned().collect();
    let mut optional = |result: Result<prometheus::QueryData>| match result {
        Ok(data) => {
            notes.extend(data.warnings);
            data.series
        }
        Err(err) => {
            notes.push(format!("maximum usage unavailable: {err}"));
            Vec::new()
        }
    };
    let data = UsageData {
        cpu_max: optional(cpu_max),
        memory_max: optional(memory_max),
        cpu_percentile: cpu.series,
        memory_percentile: memory.series,
    };
    notes.sort();
    notes.dedup();

    let history = prometheus::pod_usage(&data, &settings.labels);
    let current: HashSet<PodKey> = pods.iter().map(key).collect();
    let usage: HashMap<PodKey, PodUsage> = pods
        .iter()
        .filter(|pod| pod.phase == "Running")
        .filter_map(|pod| {
            let own = history.get(&key(pod)).copied();
            let before =
                prometheus::predecessor_usage(&history, &pod.namespace, &owner_of(pod), &current);
            let usage = match (own, before) {
                (Some(own), Some(before)) => Some(prometheus::merge_max(own, before)),
                (own, before) => own.or(before),
            };
            Some((key(pod), usage?))
        })
        .collect();
    if usage.is_empty() {
        bail!("no samples match the running pods (check the URL and [prometheus.job_labels])");
    }

    Ok(UsageSnapshot {
        source: UsageSource::Prometheus {
            window: settings.window.as_str().to_string(),
            percentile: settings.percentile,
        },
        fallback_reason: None,
        pods: usage,
        notes,
    })
}

/// Pick the usage source: Prometheus when `settings` is set and answers,
/// otherwise the `kubectl top` sample with the reason.
pub async fn choose_usage(
    settings: Option<&Settings>,
    namespace: &str,
    pods: &[PodInfo],
    env: impl Fn(&str) -> Option<String>,
) -> UsageSnapshot {
    let Some(settings) = settings else {
        return kubectl_top(pods, "no Prometheus URL configured".to_string());
    };
    match from_prometheus(settings, namespace, pods, &env).await {
        Ok(snapshot) => snapshot,
        Err(err) => kubectl_top(pods, format!("Prometheus unavailable: {err:#}")),
    }
}

/// Analyze `pods` against an already chosen usage snapshot.
pub fn assess(namespace: &str, pods: &[PodInfo], usage: UsageSnapshot) -> Rightsizing {
    let analysis = rightsizing::analyze_with(
        pods,
        |pod| usage.pods.get(&key(pod)).map(|u| (u.cpu_millicores, u.memory_mb)),
        usage.source.clone(),
    );
    let max_usage = if usage.source == UsageSource::KubectlTopPeak {
        HashMap::new()
    } else {
        // Same grouping and "measured pods only" rule, fed with the maxima.
        rightsizing::analyze(pods, |pod| {
            usage.pods.get(&key(pod)).map(|u| (u.max_cpu_millicores, u.max_memory_mb))
        })
        .into_iter()
        .map(|w| ((w.namespace, w.owner), (w.cpu.usage, w.memory.usage)))
        .collect()
    };
    Rightsizing {
        namespace: namespace.to_string(),
        analysis,
        fallback_reason: usage.fallback_reason,
        max_usage,
        notes: usage.notes,
    }
}

/// Fetch the pods of `namespace` and right-size them. Invalid settings are an
/// error; an unreachable Prometheus is a fallback.
pub async fn rightsizing(
    namespace: &str,
    config: &PrometheusConfig,
    overrides: Overrides<'_>,
) -> Result<Rightsizing> {
    let env = |name: &str| std::env::var(name).ok();
    let settings = prometheus::resolve(config, overrides, env(prometheus::URL_ENV).as_deref())?;
    let (pods, top_warning) = collector::fetch_pod_info(namespace).await?;
    let usage = choose_usage(settings.as_ref(), namespace, &pods, env).await;
    let fell_back = usage.source == UsageSource::KubectlTopPeak;
    let mut result = assess(namespace, &pods, usage);
    if let Some(warning) = top_warning.filter(|_| fell_back) {
        result.notes.push(warning);
    }
    Ok(result)
}

/// The serializable form, shared by `cluster rightsizing --json` and MCP.
#[derive(Debug, Clone, Serialize)]
pub struct RightsizingReport {
    pub namespace: String,
    pub usage_source: UsageSourceReport,
    pub summary: SummaryReport,
    pub workloads: Vec<WorkloadReport>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UsageSourceReport {
    /// `prometheus` or `kubectl_top`.
    pub kind: &'static str,
    pub window: Option<String>,
    pub percentile: Option<f64>,
    pub fallback_reason: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct Resources {
    pub cpu_millicores: u64,
    pub memory_mb: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SummaryReport {
    pub requests: Resources,
    pub usage: Resources,
    pub reclaimable: Resources,
    pub workloads_flagged: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkloadReport {
    pub kind: String,
    pub name: String,
    pub namespace: String,
    pub pods: u64,
    pub measured_pods: u64,
    pub verdict: &'static str,
    /// Totals over the measured pods.
    pub requests: Resources,
    /// Percentile (Prometheus) or `kubectl top` sample, totals over the
    /// measured pods; null when nothing was measured.
    pub usage: Option<Resources>,
    /// Highest usage in the window; null without Prometheus.
    pub max_usage: Option<Resources>,
    /// Suggested requests per pod; a null field means "leave it".
    pub suggestion: Suggestion,
    pub at_limit: AtLimit,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Suggestion {
    pub cpu_millicores: Option<u64>,
    pub memory_mb: Option<u64>,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct AtLimit {
    pub cpu: bool,
    pub memory: bool,
}

fn resources(cpu: ResourceTotals, memory: ResourceTotals) -> (Resources, Resources) {
    (
        Resources { cpu_millicores: cpu.request, memory_mb: memory.request },
        Resources { cpu_millicores: cpu.usage, memory_mb: memory.usage },
    )
}

impl Rightsizing {
    pub fn workloads(&self) -> &[WorkloadSizing] {
        &self.analysis.workloads
    }

    pub fn max_usage(&self, workload: &WorkloadSizing) -> Option<(u64, u64)> {
        let key = (workload.namespace.clone(), workload.owner.clone());
        self.max_usage.get(&key).copied().filter(|_| workload.measured_pods > 0)
    }

    pub fn report(&self) -> RightsizingReport {
        let (kind, window, percentile) = match &self.analysis.source {
            UsageSource::KubectlTopPeak => ("kubectl_top", None, None),
            UsageSource::Prometheus { window, percentile } => {
                ("prometheus", Some(window.clone()), Some(*percentile))
            }
        };
        let summary = rightsizing::summarize(self.workloads());
        let (requests, usage) = resources(summary.cpu, summary.memory);
        let workloads = self
            .workloads()
            .iter()
            .map(|w| {
                let (requests, usage) = resources(w.cpu, w.memory);
                WorkloadReport {
                    kind: w.owner.kind.clone(),
                    name: w.owner.name.clone(),
                    namespace: w.namespace.clone(),
                    pods: w.pods,
                    measured_pods: w.measured_pods,
                    verdict: match w.verdict {
                        SizingVerdict::UnderProvisioned => "under_provisioned",
                        SizingVerdict::OverProvisioned => "over_provisioned",
                        SizingVerdict::NoRequests => "no_requests",
                        SizingVerdict::NoMetrics => "no_metrics",
                        SizingVerdict::Ok => "ok",
                    },
                    requests,
                    usage: (w.measured_pods > 0).then_some(usage),
                    max_usage: self
                        .max_usage(w)
                        .map(|(cpu_millicores, memory_mb)| Resources { cpu_millicores, memory_mb }),
                    suggestion: Suggestion {
                        cpu_millicores: w.suggested_cpu,
                        memory_mb: w.suggested_memory,
                    },
                    at_limit: AtLimit { cpu: w.cpu_at_limit, memory: w.memory_at_limit },
                }
            })
            .collect();
        RightsizingReport {
            namespace: self.namespace.clone(),
            usage_source: UsageSourceReport {
                kind,
                window,
                percentile,
                fallback_reason: self.fallback_reason.clone(),
            },
            summary: SummaryReport {
                requests,
                usage,
                reclaimable: Resources {
                    cpu_millicores: summary.reclaimable_cpu,
                    memory_mb: summary.reclaimable_memory,
                },
                workloads_flagged: summary.workloads_flagged,
            },
            workloads,
            notes: self.notes.clone(),
        }
    }
}

#[cfg(test)]
#[path = "tests/usage_tests.rs"]
mod tests;
