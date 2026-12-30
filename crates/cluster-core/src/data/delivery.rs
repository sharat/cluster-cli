//! Delivery state: Argo CD Applications, Flux resources and Helm releases.
//!
//! Pure parsers over `kubectl get` output; the kubectl calls live in
//! [`crate::data::delivery_fetch`].
//!
//! Helm releases are read from the *table* listing of their storage objects,
//! so the release payload (which lives in the Secret's `data`) is never
//! requested, decoded or held in memory.

use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;
use serde::Serialize;
use serde_json::Value;

use crate::data::models::IncidentSeverity;

/// How long a Helm release may stay `pending-*` before it counts as stuck.
pub const STUCK_PENDING_SECS: i64 = 600;

/// Why a source did or did not return data. A missing CRD or an RBAC denial is
/// a normal state of a cluster, not an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Availability {
    Available,
    NotInstalled,
    Forbidden,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceStatus {
    pub status: Availability,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Resource types of this source that could not be listed, and why.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub unavailable: BTreeMap<String, Availability>,
}

impl Default for SourceStatus {
    fn default() -> Self {
        Self { status: Availability::Available, detail: None, unavailable: BTreeMap::new() }
    }
}

/// Classify a failed `kubectl get` from its error message.
pub fn classify_unavailable(message: &str) -> Availability {
    let lower = message.to_ascii_lowercase();
    if lower.contains("(forbidden)") || lower.contains("is forbidden") {
        Availability::Forbidden
    } else if lower.contains("doesn't have a resource type")
        || lower.contains("could not find the requested resource")
        || lower.contains("(notfound)")
    {
        Availability::NotInstalled
    } else {
        Availability::Error
    }
}

/// A workload an item manages, used to find its pods.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct WorkloadRef {
    pub kind: String,
    pub namespace: String,
    pub name: String,
}

/// An Argo CD managed resource that is out of sync or not healthy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArgoResource {
    pub kind: String,
    pub namespace: String,
    pub name: String,
    pub sync: Option<String>,
    pub health: Option<String>,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ArgoApp {
    pub namespace: String,
    pub name: String,
    pub project: String,
    pub destination_server: Option<String>,
    pub destination_namespace: Option<String>,
    pub sync: String,
    pub health: String,
    pub revision: Option<String>,
    pub repo: Option<String>,
    pub path: Option<String>,
    pub target_revision: Option<String>,
    pub operation_phase: Option<String>,
    pub operation_message: Option<String>,
    pub last_synced_at: Option<String>,
    pub reconciled_at: Option<String>,
    pub resources: Vec<ArgoResource>,
    #[serde(serialize_with = "serialize_severity")]
    pub severity: Option<IncidentSeverity>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FluxItem {
    pub kind: String,
    pub namespace: String,
    pub name: String,
    /// `True`, `False` or `Unknown`.
    pub ready: String,
    pub reason: Option<String>,
    pub message: Option<String>,
    pub applied_revision: Option<String>,
    pub attempted_revision: Option<String>,
    pub suspended: bool,
    /// The source object or repository URL this item is built from.
    pub source: Option<String>,
    /// From a Kustomization's inventory.
    #[serde(skip)]
    pub workloads: Vec<WorkloadRef>,
    /// The `namespace/name` of the Helm release a HelmRelease manages.
    #[serde(skip)]
    pub helm_release: Option<(String, String)>,
    #[serde(serialize_with = "serialize_severity")]
    pub severity: Option<IncidentSeverity>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HelmRelease {
    pub namespace: String,
    pub name: String,
    /// Latest revision number.
    pub revision: u64,
    /// Status of the latest revision.
    pub status: String,
    /// Revisions still stored (Helm trims old ones).
    pub history: usize,
    pub last_modified: Option<String>,
    /// From the release's workload labels; `unknown` when they do not say.
    pub chart: String,
    pub chart_version: String,
    pub app_version: String,
    pub failed: bool,
    pub stuck_pending: bool,
    /// The workloads annotated as belonging to the release.
    #[serde(skip)]
    pub workloads: Vec<WorkloadRef>,
    #[serde(serialize_with = "serialize_severity")]
    pub severity: Option<IncidentSeverity>,
}

#[derive(Debug, Clone, Default)]
pub struct DeliverySnapshot {
    pub argo: Vec<ArgoApp>,
    pub flux: Vec<FluxItem>,
    pub helm: Vec<HelmRelease>,
    /// `None` when the source was not requested.
    pub argo_status: Option<SourceStatus>,
    pub flux_status: Option<SourceStatus>,
    pub helm_status: Option<SourceStatus>,
}

/// `critical`, `warning`, `elevated`, or `healthy` for no severity.
pub fn severity_name(severity: Option<IncidentSeverity>) -> &'static str {
    match severity {
        Some(IncidentSeverity::Critical) => "critical",
        Some(IncidentSeverity::Warning) => "warning",
        Some(IncidentSeverity::Elevated) => "elevated",
        None => "healthy",
    }
}

fn serialize_severity<S: serde::Serializer>(
    severity: &Option<IncidentSeverity>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(severity_name(*severity))
}

/// The most severe of two optional severities.
fn worst(a: Option<IncidentSeverity>, b: Option<IncidentSeverity>) -> Option<IncidentSeverity> {
    match (a, b) {
        (Some(a), Some(b)) => Some(if b.rank() > a.rank() { b } else { a }),
        (a, b) => a.or(b),
    }
}

fn text(item: &Value, pointer: &str) -> Option<String> {
    item.pointer(pointer).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
}

fn name_of(item: &Value) -> (String, String) {
    (
        text(item, "/metadata/namespace").unwrap_or_default(),
        text(item, "/metadata/name").unwrap_or_default(),
    )
}

/// Git and OCI URLs may embed `user:token@`; never echo that back.
pub fn strip_url_credentials(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(authority_end);
    match authority.rsplit_once('@') {
        Some((_, host)) => format!("{scheme}://{host}{tail}"),
        None => url.to_string(),
    }
}

/// Shorten a 40-character commit SHA; other revisions are left alone.
pub fn short_revision(revision: &str) -> String {
    if revision.len() == 40 && revision.bytes().all(|b| b.is_ascii_hexdigit()) {
        revision[..7].to_string()
    } else {
        revision.to_string()
    }
}

fn argo_severity(sync: &str, health: &str, phase: Option<&str>) -> Option<IncidentSeverity> {
    use IncidentSeverity::{Critical, Elevated, Warning};
    let by_health = match health {
        "Healthy" => None,
        "Degraded" => Some(Critical),
        "Progressing" | "Missing" => Some(Warning),
        _ => Some(Elevated),
    };
    let by_sync = match sync {
        "Synced" => None,
        "OutOfSync" => Some(Warning),
        _ => Some(Elevated),
    };
    let by_phase = match phase {
        Some("Failed" | "Error") => Some(Critical),
        _ => None,
    };
    worst(worst(by_health, by_sync), by_phase)
}

pub fn parse_argo_app(item: &Value) -> ArgoApp {
    let (namespace, name) = name_of(item);
    let sync = text(item, "/status/sync/status").unwrap_or_else(|| "Unknown".to_string());
    let health = text(item, "/status/health/status").unwrap_or_else(|| "Unknown".to_string());
    let phase = text(item, "/status/operationState/phase");
    // Multi-source applications use `sources` and `revisions`; show the first.
    let source = item.pointer("/spec/source").or_else(|| item.pointer("/spec/sources/0"));
    let source_text = |key: &str| source.and_then(|s| text(s, key));
    let revision = text(item, "/status/sync/revision")
        .or_else(|| text(item, "/status/sync/revisions/0"))
        .map(|r| short_revision(&r));

    let resources = item
        .pointer("/status/resources")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|resource| {
            let sync = text(resource, "/status");
            let health = text(resource, "/health/status");
            let out_of_sync = sync.as_deref() == Some("OutOfSync");
            let unhealthy = health.as_deref().is_some_and(|h| h != "Healthy");
            (out_of_sync || unhealthy).then(|| ArgoResource {
                kind: text(resource, "/kind").unwrap_or_default(),
                namespace: text(resource, "/namespace").unwrap_or_default(),
                name: text(resource, "/name").unwrap_or_default(),
                sync,
                health,
                message: text(resource, "/health/message"),
            })
        })
        .collect();

    ArgoApp {
        severity: argo_severity(&sync, &health, phase.as_deref()),
        project: text(item, "/spec/project").unwrap_or_else(|| "default".to_string()),
        destination_server: text(item, "/spec/destination/server")
            .or_else(|| text(item, "/spec/destination/name")),
        destination_namespace: text(item, "/spec/destination/namespace"),
        revision,
        repo: source_text("/repoURL").map(|url| strip_url_credentials(&url)),
        path: source_text("/path").or_else(|| source_text("/chart")),
        target_revision: source_text("/targetRevision"),
        operation_message: text(item, "/status/operationState/message"),
        operation_phase: phase,
        last_synced_at: text(item, "/status/operationState/finishedAt"),
        reconciled_at: text(item, "/status/reconciledAt"),
        namespace,
        name,
        sync,
        health,
        resources,
    }
}

fn condition<'a>(item: &'a Value, kind: &str) -> Option<&'a Value> {
    item.pointer("/status/conditions")?
        .as_array()?
        .iter()
        .find(|c| c.get("type").and_then(Value::as_str) == Some(kind))
}

fn flux_applied_revision(item: &Value) -> Option<String> {
    // Kustomizations and HelmRelease v2beta*.
    if let Some(revision) = text(item, "/status/lastAppliedRevision") {
        return Some(revision);
    }
    // HelmRelease v2 keeps a release history instead.
    let deployed = item
        .pointer("/status/history")
        .and_then(Value::as_array)
        .and_then(|history| {
            history.iter().find(|h| h.get("status").and_then(Value::as_str) == Some("deployed"))
        })
        .and_then(|h| text(h, "/chartVersion"));
    // Sources report what they last fetched.
    deployed.or_else(|| text(item, "/status/artifact/revision"))
}

fn flux_source(item: &Value) -> Option<String> {
    if let Some(url) = text(item, "/spec/url") {
        return Some(strip_url_credentials(&url));
    }
    let reference = item
        .pointer("/spec/sourceRef")
        .or_else(|| item.pointer("/spec/chart/spec/sourceRef"))
        .or_else(|| item.pointer("/spec/chartRef"))?;
    Some(format!("{}/{}", text(reference, "/kind")?, text(reference, "/name")?))
}

/// Workloads in a Kustomization's inventory; ids are
/// `<namespace>_<name>_<group>_<kind>`.
fn inventory_workloads(item: &Value) -> Vec<WorkloadRef> {
    item.pointer("/status/inventory/entries")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let mut parts = entry.get("id")?.as_str()?.split('_');
            let (namespace, name, _, kind) =
                (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
            matches!(kind, "Deployment" | "StatefulSet" | "DaemonSet").then(|| WorkloadRef {
                kind: kind.to_string(),
                namespace: namespace.to_string(),
                name: name.to_string(),
            })
        })
        .collect()
}

pub fn parse_flux_item(item: &Value) -> FluxItem {
    use IncidentSeverity::{Critical, Elevated, Warning};
    let (namespace, name) = name_of(item);
    let kind = text(item, "/kind").unwrap_or_default();
    let suspended = item.pointer("/spec/suspend").and_then(Value::as_bool).unwrap_or(false);
    let ready_condition = condition(item, "Ready");
    let ready =
        ready_condition.and_then(|c| text(c, "/status")).unwrap_or_else(|| "Unknown".to_string());
    let reason = ready_condition.and_then(|c| text(c, "/reason"));
    let progressing = reason.as_deref().is_some_and(|r| r.starts_with("Progressing"))
        || condition(item, "Reconciling").and_then(|c| text(c, "/status")).as_deref()
            == Some("True");
    // OCI Helm repositories are static and never report conditions.
    let static_source =
        kind == "HelmRepository" && text(item, "/spec/type").as_deref() == Some("oci");

    let severity = if suspended {
        Some(Elevated)
    } else {
        match ready.as_str() {
            "True" => None,
            "False" if progressing => Some(Warning),
            "False" => Some(Critical),
            _ if progressing => Some(Warning),
            _ if static_source => None,
            _ => Some(Elevated),
        }
    };

    FluxItem {
        message: ready_condition.and_then(|c| text(c, "/message")),
        applied_revision: flux_applied_revision(item),
        attempted_revision: text(item, "/status/lastAttemptedRevision"),
        source: flux_source(item),
        workloads: inventory_workloads(item),
        helm_release: text(item, "/status/history/0/name")
            .and_then(|name| Some((text(item, "/status/history/0/namespace")?, name))),
        kind,
        namespace,
        name,
        ready,
        reason,
        suspended,
        severity,
    }
}

/// One stored Helm revision, as listed in kubectl's table output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelmRevision {
    pub namespace: String,
    pub release: String,
    pub revision: u64,
    pub status: String,
    pub modified: Option<i64>,
}

/// Split Helm's storage object name, `sh.helm.release.v1.<release>.v<n>`.
fn parse_storage_name(name: &str) -> Option<(&str, u64)> {
    let (release, revision) = name.strip_prefix("sh.helm.release.v1.")?.rsplit_once(".v")?;
    Some((release, revision.parse().ok()?))
}

/// The cells of a kubectl table, keyed by column header. Columns are sliced at
/// the header offsets because label columns may be empty.
fn table_rows(output: &str) -> Vec<BTreeMap<&str, &str>> {
    let mut lines = output.lines().filter(|line| !line.trim().is_empty());
    let Some(header) = lines.next() else {
        return Vec::new();
    };
    let mut columns: Vec<(usize, &str)> = Vec::new();
    let mut offset = 0;
    for word in header.split_whitespace() {
        let start = offset + header[offset..].find(word).unwrap_or(0);
        columns.push((start, word));
        offset = start + word.len();
    }

    lines
        .map(|line| {
            columns
                .iter()
                .enumerate()
                .map(|(index, &(start, title))| {
                    let end = columns.get(index + 1).map_or(line.len(), |&(next, _)| next);
                    let cell = line.get(start..end.min(line.len())).unwrap_or("").trim();
                    (title, cell)
                })
                .collect()
        })
        .collect()
}

/// Parse `kubectl get secrets|configmaps -l owner=helm -L status,modifiedAt,createdAt`.
/// `namespace` is used when the listing is namespaced and has no such column.
pub fn parse_helm_table(output: &str, namespace: &str) -> Vec<HelmRevision> {
    table_rows(output)
        .iter()
        .filter_map(|row| {
            // With `-A` the first column is NAMESPACE; NAME is the object name.
            let (release, revision) = parse_storage_name(row.get("NAME")?)?;
            let unix = |key: &str| row.get(key).and_then(|v| v.parse::<i64>().ok());
            Some(HelmRevision {
                namespace: row.get("NAMESPACE").copied().unwrap_or(namespace).to_string(),
                release: release.to_string(),
                revision,
                status: row
                    .get("STATUS")
                    .filter(|s| !s.is_empty())
                    .map_or_else(|| "unknown".to_string(), |s| (*s).to_string()),
                // Helm sets `createdAt` on install and `modifiedAt` on updates.
                modified: unix("MODIFIEDAT").or_else(|| unix("CREATEDAT")),
            })
        })
        .collect()
}

fn helm_severity(status: &str) -> Option<IncidentSeverity> {
    match status {
        "deployed" => None,
        "failed" => Some(IncidentSeverity::Critical),
        "pending-install" | "pending-upgrade" | "pending-rollback" | "uninstalling" => {
            Some(IncidentSeverity::Warning)
        }
        _ => Some(IncidentSeverity::Elevated),
    }
}

/// Group revisions into releases, taking the state of the latest revision.
pub fn build_helm_releases(revisions: Vec<HelmRevision>, now: Timestamp) -> Vec<HelmRelease> {
    let mut grouped: BTreeMap<(String, String), Vec<HelmRevision>> = BTreeMap::new();
    for revision in revisions {
        let key = (revision.namespace.clone(), revision.release.clone());
        grouped.entry(key).or_default().push(revision);
    }

    grouped
        .into_iter()
        .filter_map(|((namespace, name), revisions)| {
            let history = revisions.len();
            let latest = revisions.into_iter().max_by_key(|r| r.revision)?;
            let stuck_pending = latest.status.starts_with("pending-")
                && latest.modified.is_some_and(|at| now.as_second() - at > STUCK_PENDING_SECS);
            Some(HelmRelease {
                severity: helm_severity(&latest.status),
                failed: latest.status == "failed",
                stuck_pending,
                workloads: Vec::new(),
                last_modified: latest
                    .modified
                    .and_then(|at| Timestamp::from_second(at).ok())
                    .map(|at| at.to_string()),
                revision: latest.revision,
                status: latest.status,
                history,
                chart: "unknown".to_string(),
                chart_version: "unknown".to_string(),
                app_version: "unknown".to_string(),
                namespace,
                name,
            })
        })
        .collect()
}

/// Split a `helm.sh/chart` label, `<name>-<semver>`.
pub fn split_chart_label(label: &str) -> Option<(&str, String)> {
    label.match_indices('-').find_map(|(index, _)| {
        let version = &label[index + 1..];
        let core = version.split(['-', '_']).next().unwrap_or("");
        let parts: Vec<&str> = core.trim_start_matches('v').split('.').collect();
        let semver = parts.len() == 3
            && parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
        // Helm writes `+` (build metadata) as `_` in labels.
        semver.then(|| (&label[..index], version.replace('_', "+")))
    })
}

/// The single value in `values`, or `unknown` when there is none or they differ
/// (an umbrella chart's subcharts, for example).
fn agreed(values: &BTreeSet<String>) -> String {
    match values.iter().next() {
        Some(value) if values.len() == 1 => value.clone(),
        _ => "unknown".to_string(),
    }
}

/// Fill in chart and app versions from the workloads each release manages.
pub fn apply_chart_metadata(releases: &mut [HelmRelease], workloads: &[Value]) {
    #[derive(Default)]
    struct Seen {
        charts: BTreeSet<String>,
        apps: BTreeSet<String>,
        workloads: BTreeSet<WorkloadRef>,
    }
    let mut seen: BTreeMap<(String, String), Seen> = BTreeMap::new();
    for workload in workloads {
        let Some(release) = text(workload, "/metadata/annotations/meta.helm.sh~1release-name")
        else {
            continue;
        };
        let namespace = text(workload, "/metadata/annotations/meta.helm.sh~1release-namespace")
            .or_else(|| text(workload, "/metadata/namespace"))
            .unwrap_or_default();
        let entry = seen.entry((namespace, release)).or_default();
        if let (Some(kind), Some(name)) =
            (text(workload, "/kind"), text(workload, "/metadata/name"))
        {
            let namespace = text(workload, "/metadata/namespace").unwrap_or_default();
            entry.workloads.insert(WorkloadRef { kind, namespace, name });
        }
        if let Some(chart) = text(workload, "/metadata/labels/helm.sh~1chart") {
            entry.charts.insert(chart);
        }
        if let Some(app) = text(workload, "/metadata/labels/app.kubernetes.io~1version") {
            entry.apps.insert(app);
        }
    }

    for release in releases {
        let Some(found) = seen.get(&(release.namespace.clone(), release.name.clone())) else {
            continue;
        };
        if let Some((chart, version)) = split_chart_label(&agreed(&found.charts)) {
            release.chart = chart.to_string();
            release.chart_version = version;
        }
        release.app_version = agreed(&found.apps);
        release.workloads = found.workloads.iter().cloned().collect();
    }
}

/// Order items most severe first, then by namespace and name.
pub fn sort_by_severity<T>(
    items: &mut [T],
    key: impl Fn(&T) -> (Option<IncidentSeverity>, &str, &str),
) {
    items.sort_by(|a, b| {
        let (sa, nsa, na) = key(a);
        let (sb, nsb, nb) = key(b);
        let rank = |s: Option<IncidentSeverity>| s.map_or(0, IncidentSeverity::rank);
        rank(sb).cmp(&rank(sa)).then_with(|| (nsa, na).cmp(&(nsb, nb)))
    });
}
