use std::collections::HashMap;
use std::fmt;
use std::io::ErrorKind;
use std::time::Duration;

use anyhow::Result;
use serde_json::Value;
use tokio::process::Command;
use tokio::time::timeout;

use crate::data::models::*;

mod pod_logs;
pub use pod_logs::{
    DEFAULT_LOG_TAIL, MAX_LOG_TAIL, MIN_LOG_TAIL, PodLogRequest, fetch_pod_logs,
    validate_namespace, validate_pod_name,
};

const KUBECTL_TIMEOUT: Duration = Duration::from_secs(30);

/// Upper bound on concurrent kubectl processes across the whole process. One
/// refresh of one cluster runs ~18; the cap only bites when many clusters are
/// watched at once (the desktop fleet view), turning a burst of hundreds of
/// processes into a queue.
const MAX_CONCURRENT_KUBECTL: usize = 48;
static KUBECTL_PERMITS: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(MAX_CONCURRENT_KUBECTL);

tokio::task_local! {
    /// kubectl context that every command in the current task targets via
    /// `--context`. Unset (the TUI) means kubectl's current context.
    static CONTEXT_OVERRIDE: String;
}

/// Runs `fut` with every kubectl call it makes pinned to `context`, so one
/// process can watch several clusters at once. The override is task-local:
/// work that `fut` hands to `tokio::spawn` falls back to the current context.
pub async fn with_context<F: std::future::Future>(context: String, fut: F) -> F::Output {
    CONTEXT_OVERRIDE.scope(context, fut).await
}

/// The kubectl context pinned by an enclosing [`with_context`], if any.
pub fn context_override() -> Option<String> {
    CONTEXT_OVERRIDE.try_with(Clone::clone).ok()
}

/// Wraps `fut` so it keeps the caller's context override when handed to
/// `tokio::spawn` (task-locals do not cross task boundaries on their own).
pub fn inherit_context<F: std::future::Future>(
    fut: F,
) -> impl std::future::Future<Output = F::Output> {
    let context = context_override();
    async move {
        match context {
            Some(context) => with_context(context, fut).await,
            None => fut.await,
        }
    }
}

fn percent_of(value: u64, total: u64) -> u8 {
    if total == 0 {
        return 0;
    }

    ((u128::from(value) * 100 / u128::from(total)).min(100)) as u8
}

#[derive(Debug, Clone)]
pub struct KubectlError {
    issue: Option<ConnectionIssue>,
    message: String,
}

impl KubectlError {
    fn new(message: impl Into<String>) -> Self {
        Self { issue: None, message: message.into() }
    }

    fn with_issue(issue: ConnectionIssue, message: impl Into<String>) -> Self {
        Self { issue: Some(issue), message: message.into() }
    }

    pub fn connection_issue(&self) -> Option<&ConnectionIssue> {
        self.issue.as_ref()
    }
}

impl fmt::Display for KubectlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for KubectlError {}

/// `-n ALL_NAMESPACES` becomes `--all-namespaces`, so every namespaced call
/// site supports the all-namespaces view without special-casing.
pub(crate) fn expand_all_namespaces<'a>(args: &[&'a str]) -> Vec<&'a str> {
    let mut expanded = Vec::with_capacity(args.len());
    let mut iter = args.iter().copied().peekable();
    while let Some(arg) = iter.next() {
        if (arg == "-n" || arg == "--namespace") && iter.peek() == Some(&ALL_NAMESPACES) {
            iter.next();
            expanded.push("--all-namespaces");
        } else {
            expanded.push(arg);
        }
    }
    expanded
}

/// A `kubectl` command with the user's kuberc preferences disabled.
///
/// kuberc can set default flags and aliases (e.g. a different output format)
/// that would change the output this app parses, so every kubectl spawned by
/// cluster-cli opts out. Older kubectl versions ignore the variable.
pub fn kubectl_command() -> Command {
    let mut command = Command::new("kubectl");
    command.env("KUBECTL_KUBERC", "false");
    command
}

/// Holds one slot in the process-wide kubectl cap until dropped. Long-lived
/// watches and log streams must take a permit so they count toward the same
/// limit as short `run_cmd` polls.
pub(crate) async fn acquire_kubectl_permit()
-> Result<tokio::sync::SemaphorePermit<'static>, KubectlError> {
    KUBECTL_PERMITS
        .acquire()
        .await
        .map_err(|err| KubectlError::new(format!("kubectl limiter closed: {err}")))
}

fn command_for(program: &str) -> Command {
    if program == "kubectl" { kubectl_command() } else { Command::new(program) }
}

pub(crate) async fn run_cmd(program: &str, args: &[&str]) -> Result<String, KubectlError> {
    let args = &expand_all_namespaces(args)[..];
    ensure_readonly_kubectl_args(program, args)
        .map_err(|err| KubectlError::new(err.to_string()))?;

    let _permit = acquire_kubectl_permit().await?;
    let mut command = command_for(program);
    if let Some(context) = context_override() {
        command.args(["--context", &context]);
    }
    // `kill_on_drop` ensures a timed-out kubectl is terminated instead of
    // being orphaned when the `output()` future is dropped.
    let output = timeout(KUBECTL_TIMEOUT, command.args(args).kill_on_drop(true).output())
        .await
        .map_err(|_| {
            let message = format!(
                "kubectl {} timed out after {}s",
                args.join(" "),
                KUBECTL_TIMEOUT.as_secs()
            );
            KubectlError::with_issue(
                ConnectionIssue {
                    kind: ConnectionIssueKind::Generic,
                    namespace: None,
                    detail: message.clone(),
                },
                message,
            )
        })?
        .map_err(|err| {
            if err.kind() == ErrorKind::NotFound {
                KubectlError::with_issue(
                    ConnectionIssue {
                        kind: ConnectionIssueKind::KubectlMissing,
                        namespace: None,
                        detail: "kubectl was not found in PATH".to_string(),
                    },
                    format!("Failed to run {program} {args:?}: {err}"),
                )
            } else {
                KubectlError::new(format!("Failed to run {program} {args:?}: {err}"))
            }
        })?;

    if !output.status.success() {
        let stderr = strip_klog_lines(&String::from_utf8_lossy(&output.stderr));
        let stderr_trimmed = stderr.trim();
        let issue = classify_connection_issue(args, stderr_trimmed);
        return Err(match issue {
            Some(issue) => {
                KubectlError::with_issue(issue, format!("{program} failed: {stderr_trimmed}"))
            }
            None => KubectlError::new(format!("{program} failed: {stderr_trimmed}")),
        });
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub fn ensure_readonly_kubectl_args(program: &str, args: &[&str]) -> Result<()> {
    if program != "kubectl" {
        anyhow::bail!("Only kubectl is allowed, got {program}");
    }

    // Flags that could exfiltrate credentials or redirect requests elsewhere.
    const BLOCKED_FLAGS: &[&str] =
        &["--raw", "--kubeconfig", "--server", "-s", "--token", "--as", "--as-group", "--as-uid"];
    if let Some(flag) = args.iter().find(|arg| {
        BLOCKED_FLAGS
            .iter()
            .any(|blocked| **arg == *blocked || arg.starts_with(&format!("{blocked}=")))
    }) {
        anyhow::bail!("Rejected kubectl flag: {flag}");
    }

    ensure_no_secret_data(args)?;

    match args {
        ["get", ..] | ["top", ..] | ["logs", ..] => Ok(()),
        ["config", "current-context" | "view" | "get-contexts", ..] => Ok(()),
        [] => anyhow::bail!("kubectl command is empty"),
        _ => anyhow::bail!("Rejected non-read-only kubectl command: kubectl {}", args.join(" ")),
    }
}

/// `kubectl get` flags whose value is the next argument.
const VALUE_FLAGS: &[&str] = &[
    "-n",
    "--namespace",
    "-l",
    "--selector",
    "-L",
    "--label-columns",
    "-o",
    "--output",
    "--context",
    "--cluster",
    "--user",
    "--field-selector",
    "--chunk-size",
    "--request-timeout",
    "--sort-by",
    "--subresource",
    "--template",
    "-c",
];

/// Refuse any `get` that could hand Secret data to this process. A plain table
/// listing only receives columns and object metadata from the API server,
/// so Secrets may be listed that way and no other.
fn ensure_no_secret_data(args: &[&str]) -> Result<()> {
    let ["get", rest @ ..] = args else {
        return Ok(());
    };

    let mut positionals = Vec::new();
    let mut flags: Vec<(&str, Option<&str>)> = Vec::new();
    let mut iter = rest.iter().copied();
    while let Some(arg) = iter.next() {
        if !arg.starts_with('-') || arg == "-" {
            positionals.push(arg);
        } else if let Some((flag, value)) = arg.split_once('=') {
            flags.push((flag, Some(value)));
        } else if VALUE_FLAGS.contains(&arg) {
            flags.push((arg, iter.next()));
        } else if !arg.starts_with("--") && arg.len() > 2 {
            // Attached short forms: `-ojson`, `-nprod`, `-Aojson`.
            let cluster = arg.trim_start_matches("-A");
            let cluster = cluster.strip_prefix('-').unwrap_or(cluster);
            if cluster.len() < arg.len() - 1 {
                flags.push(("-A", None));
            }
            if let Some(first) = cluster.chars().next() {
                let value = &cluster[first.len_utf8()..];
                let flag = match first {
                    'o' => "-o",
                    'n' => "-n",
                    'l' => "-l",
                    'L' => "-L",
                    _ => arg,
                };
                let value = if value.is_empty() { iter.next() } else { Some(value) };
                flags.push((flag, value));
            }
        } else {
            flags.push((arg, None));
        }
    }

    // A manifest file can name a Secret without it appearing in the arguments.
    if flags.iter().any(|(flag, _)| matches!(*flag, "-f" | "--filename" | "-k" | "--kustomize")) {
        anyhow::bail!("Rejected kubectl get from a file");
    }

    let names_secrets = positionals.iter().flat_map(|arg| arg.split(',')).any(|resource| {
        let kind = resource.split(['/', '.']).next().unwrap_or_default();
        kind.eq_ignore_ascii_case("secret") || kind.eq_ignore_ascii_case("secrets")
    });
    if !names_secrets {
        return Ok(());
    }

    // An allow-list: anything unknown is refused.
    for (flag, value) in flags {
        let allowed = match flag {
            "-A" | "--all-namespaces" | "-n" | "--namespace" | "-l" | "--selector" | "-L"
            | "--label-columns" | "--show-labels" | "--show-kind" | "--no-headers"
            | "--context" | "--field-selector" | "--chunk-size" | "--request-timeout"
            | "--ignore-not-found" => true,
            "-o" | "--output" => value.is_some_and(is_metadata_only_output),
            _ => false,
        };
        if !allowed {
            anyhow::bail!("Rejected kubectl flag for secrets (secret data is never read): {flag}");
        }
    }
    Ok(())
}

/// Whether an `-o` value cannot print Secret data. Annotations are excluded:
/// `last-applied-configuration` can carry a copy of it.
fn is_metadata_only_output(output: &str) -> bool {
    if matches!(output, "wide" | "name") {
        return true;
    }
    let Some(columns) = output.strip_prefix("custom-columns=") else {
        return false;
    };
    columns.split(',').all(|column| {
        let Some((_, path)) = column.split_once(':') else {
            return false;
        };
        let path = path.strip_prefix('{').and_then(|p| p.strip_suffix('}')).unwrap_or(path);
        let path = path.strip_prefix('.').unwrap_or(path);
        !path.contains(['{', '}', '*', '@', '$', '[', '('])
            && !path.contains("..")
            && (matches!(
                path,
                "metadata.name" | "metadata.namespace" | "metadata.creationTimestamp"
            ) || path.starts_with("metadata.labels."))
    })
}

/// Usage metrics are best-effort: when `kubectl top` fails (e.g. metrics-server
/// is missing) the data is still useful, so return the failure as a warning.
pub(crate) fn split_top_result(result: Result<String, KubectlError>) -> (String, Option<String>) {
    match result {
        Ok(output) => (output, None),
        Err(err) => (String::new(), Some(format!("metrics unavailable: {err}"))),
    }
}

pub async fn fetch_node_metrics(
    node_pool_filter: Option<&str>,
) -> Result<(Vec<NodeMetric>, Option<String>)> {
    let (top_result, info_result) = tokio::join!(
        run_cmd("kubectl", &["top", "nodes", "--no-headers"]),
        run_cmd("kubectl", &["get", "nodes", "-o", "json"]),
    );

    let info_json: Value = serde_json::from_str(&info_result?)?;
    let items = info_json
        .get("items")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter())
        .unwrap_or_else(|| [].iter());
    let (top_output, top_warning) = split_top_result(top_result);
    Ok((build_node_metrics(&top_output, items, node_pool_filter), top_warning))
}

/// A `kubectl get <resource> -o json` list.
#[derive(Debug, Clone, Default)]
pub struct ResourceList {
    pub items: Vec<Value>,
    /// The list's `metadata.resourceVersion`: the point in time it reflects.
    pub resource_version: Option<u64>,
}

pub(crate) async fn list_items(args: &[&str]) -> Result<ResourceList> {
    let output = run_cmd("kubectl", args).await?;
    let mut json: Value = serde_json::from_str(&output)?;
    let resource_version = resource_version(&json);
    let items = match json.get_mut("items").map(Value::take) {
        Some(Value::Array(items)) => items,
        _ => Vec::new(),
    };
    Ok(ResourceList { items, resource_version })
}

/// `metadata.resourceVersion` as a number. The API documents it as opaque,
/// but it is etcd's revision and orders changes within a resource type;
/// `None` (unparsable) disables version-based ordering for that object.
pub fn resource_version(object: &Value) -> Option<u64> {
    object
        .pointer("/metadata/resourceVersion")
        .and_then(Value::as_str)
        .and_then(|version| version.parse().ok())
}

pub async fn list_nodes() -> Result<ResourceList> {
    list_items(&["get", "nodes", "-o", "json"]).await
}

pub async fn list_pods(namespace: &str) -> Result<ResourceList> {
    list_items(&["get", "pods", "-n", namespace, "-o", "json"]).await
}

pub async fn list_events(namespace: &str) -> Result<ResourceList> {
    list_items(&["get", "events", "-n", namespace, "-o", "json"]).await
}

/// `kubectl top nodes` output. Callers decide how to surface a failure (e.g.
/// metrics-server is missing) via [`split_top_result`].
pub async fn top_nodes() -> Result<String, KubectlError> {
    run_cmd("kubectl", &["top", "nodes", "--no-headers"]).await
}

/// `kubectl top pods` output. Callers decide how to surface a failure (e.g.
/// metrics-server is missing) via [`split_top_result`].
pub async fn top_pods(namespace: &str) -> Result<String, KubectlError> {
    run_cmd("kubectl", &["top", "pods", "-n", namespace, "--no-headers"]).await
}

#[derive(Clone, Copy)]
struct TopNodeMetrics {
    cpu_millicores: u64,
    cpu_pct: Option<u8>,
    memory_mb: u64,
    memory_pct: Option<u8>,
}

pub fn build_node_metrics<'a>(
    top_output: &str,
    items: impl IntoIterator<Item = &'a Value>,
    node_pool_filter: Option<&str>,
) -> Vec<NodeMetric> {
    let top_map = parse_top_node_metrics(top_output);
    let mut nodes = Vec::new();

    for item in items {
        if node_pool_filter.is_some_and(|filter| !node_matches_pool(item, filter)) {
            continue;
        }
        if let Some(node) =
            build_node_metric(item, top_map.get(metadata_name(item).as_str()).copied())
        {
            nodes.push(node);
        }
    }

    if nodes.is_empty() && node_pool_filter.is_none() {
        for (name, metrics) in top_map {
            nodes.push(NodeMetric {
                name,
                cpu_millicores: metrics.cpu_millicores,
                memory_mb: metrics.memory_mb,
                memory_total_mb: 0,
                memory_pct: metrics.memory_pct.unwrap_or(0),
                cpu_pct: metrics.cpu_pct.unwrap_or(0),
                status: derive_node_status(metrics.memory_pct.unwrap_or(0), false, 0),
                cpu_capacity: 0,
                memory_capacity_mb: 0,
                unhealthy_conditions: 0,
                ready: false,
                conditions: NodeConditions {
                    ready: ConditionStatus::Unknown,
                    memory_pressure: ConditionStatus::Unknown,
                    disk_pressure: ConditionStatus::Unknown,
                    pid_pressure: ConditionStatus::Unknown,
                    network_unavailable: ConditionStatus::Unknown,
                },
                cordoned: false,
                draining: false,
                node_info: None,
            });
        }
    }

    nodes
}

pub(crate) const NODE_POOL_LABEL_KEYS: &[&str] = &[
    "kubernetes.azure.com/agentpool",
    "agentpool",
    "eks.amazonaws.com/nodegroup",
    "cloud.google.com/gke-nodepool",
    "karpenter.sh/nodepool",
    "karpenter.sh/provisioner-name",
    "cluster.x-k8s.io/deployment-name",
    "kops.k8s.io/instancegroup",
    "nodepool",
];

fn node_matches_pool(item: &Value, filter: &str) -> bool {
    let filter = filter.trim();
    if filter.is_empty() {
        return true;
    }

    let Some(labels) = item.pointer("/metadata/labels").and_then(Value::as_object) else {
        return false;
    };

    NODE_POOL_LABEL_KEYS.iter().any(|key| {
        labels
            .get(*key)
            .and_then(Value::as_str)
            .is_some_and(|value| value.eq_ignore_ascii_case(filter))
    })
}

fn parse_top_node_metrics(output: &str) -> HashMap<String, TopNodeMetrics> {
    let mut top_map = HashMap::new();

    for line in output.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 5 {
            continue;
        }

        top_map.insert(
            parts[0].to_string(),
            TopNodeMetrics {
                cpu_millicores: parse_cpu(parts[1]),
                cpu_pct: parts[2].trim_end_matches('%').parse::<u8>().ok(),
                memory_mb: parse_memory_mb(parts[3]),
                memory_pct: parts[4].trim_end_matches('%').parse::<u8>().ok(),
            },
        );
    }

    top_map
}

fn build_node_metric(item: &Value, top_metrics: Option<TopNodeMetrics>) -> Option<NodeMetric> {
    let name = metadata_name(item);
    if name.is_empty() {
        return None;
    }

    let memory_total_mb = item
        .pointer("/status/allocatable/memory")
        .and_then(|v| v.as_str())
        .map(parse_memory_mb)
        .unwrap_or(0);
    let cpu_capacity = item
        .pointer("/status/allocatable/cpu")
        .or_else(|| item.pointer("/status/capacity/cpu"))
        .and_then(|v| v.as_str())
        .map(parse_cpu)
        .unwrap_or(0);
    let memory_capacity_mb = item
        .pointer("/status/capacity/memory")
        .and_then(|v| v.as_str())
        .map(parse_memory_mb)
        .unwrap_or(0);
    let (conditions, unhealthy_conditions, cordoned, draining) =
        get_node_health_state_for_item(item);
    let node_info = get_node_info_for_item(item);
    let ready = conditions.ready == ConditionStatus::True;
    let cpu_millicores = top_metrics.map(|m| m.cpu_millicores).unwrap_or(0);
    let memory_mb = top_metrics.map(|m| m.memory_mb).unwrap_or(0);
    let memory_pct = if memory_total_mb > 0 {
        percent_of(memory_mb, memory_total_mb)
    } else {
        top_metrics.and_then(|m| m.memory_pct).unwrap_or(0)
    };
    let cpu_pct = if cpu_capacity > 0 {
        percent_of(cpu_millicores, cpu_capacity)
    } else {
        top_metrics.and_then(|m| m.cpu_pct).unwrap_or(0)
    };

    Some(NodeMetric {
        name,
        cpu_millicores,
        memory_mb,
        memory_total_mb,
        memory_pct,
        cpu_pct,
        status: derive_node_status(memory_pct, ready, unhealthy_conditions),
        cpu_capacity,
        memory_capacity_mb,
        unhealthy_conditions,
        ready,
        conditions,
        cordoned,
        draining,
        node_info,
    })
}

fn derive_node_status(memory_pct: u8, ready: bool, unhealthy_conditions: u8) -> HealthStatus {
    if !ready || unhealthy_conditions > 0 {
        HealthStatus::Critical
    } else {
        HealthStatus::from_pct(memory_pct)
    }
}

#[allow(dead_code)]
fn get_node_allocatable_memory(nodes_json: &Value, node_name: &str) -> u64 {
    let items = nodes_json
        .get("items")
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .unwrap_or_default();

    for item in items {
        let name = item.pointer("/metadata/name").and_then(|v| v.as_str()).unwrap_or("");

        if name == node_name {
            let mem_str = item
                .pointer("/status/allocatable/memory")
                .and_then(|v| v.as_str())
                .unwrap_or("0Ki");
            return parse_memory_mb(mem_str);
        }
    }
    0
}

#[allow(dead_code)]
fn get_node_cpu_capacity(nodes_json: &Value, node_name: &str) -> u64 {
    let items = nodes_json
        .get("items")
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .unwrap_or_default();

    for item in items {
        let name = item.pointer("/metadata/name").and_then(|v| v.as_str()).unwrap_or("");

        if name == node_name {
            return item
                .pointer("/status/capacity/cpu")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
        }
    }
    0
}

#[allow(dead_code)]
fn get_node_memory_capacity(nodes_json: &Value, node_name: &str) -> u64 {
    let items = nodes_json
        .get("items")
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .unwrap_or_default();

    for item in items {
        let name = item.pointer("/metadata/name").and_then(|v| v.as_str()).unwrap_or("");

        if name == node_name {
            let mem_str =
                item.pointer("/status/capacity/memory").and_then(|v| v.as_str()).unwrap_or("0Ki");
            return parse_memory_mb(mem_str);
        }
    }
    0
}

#[allow(dead_code)]
fn get_node_info(nodes_json: &Value, node_name: &str) -> Option<NodeInfo> {
    let items = nodes_json
        .get("items")
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .unwrap_or_default();

    items.iter().find(|item| metadata_name(item) == node_name).and_then(get_node_info_for_item)
}

fn get_node_info_for_item(item: &Value) -> Option<NodeInfo> {
    let node_info = item.pointer("/status/nodeInfo")?;

    Some(NodeInfo {
        kernel_version: node_info
            .get("kernelVersion")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        os_image: node_info.get("osImage").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        container_runtime: node_info
            .get("containerRuntimeVersion")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        kubelet_version: node_info
            .get("kubeletVersion")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        architecture: node_info
            .get("architecture")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        operating_system: node_info
            .get("operatingSystem")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        kernel: node_info.get("kernel").and_then(|v| v.as_str()).unwrap_or("").to_string(),
    })
}

#[allow(dead_code)]
fn get_node_health_state(nodes_json: &Value, node_name: &str) -> (NodeConditions, u8, bool, bool) {
    let items = nodes_json
        .get("items")
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .unwrap_or_default();

    for item in items {
        let name = item.pointer("/metadata/name").and_then(|v| v.as_str()).unwrap_or("");

        if name != node_name {
            continue;
        }

        let mut conditions = NodeConditions {
            ready: ConditionStatus::Unknown,
            memory_pressure: ConditionStatus::Unknown,
            disk_pressure: ConditionStatus::Unknown,
            pid_pressure: ConditionStatus::Unknown,
            network_unavailable: ConditionStatus::Unknown,
        };
        let mut unhealthy_conditions = 0u8;
        let cordoned =
            item.pointer("/spec/unschedulable").and_then(|v| v.as_bool()).unwrap_or(false);
        let draining = false;

        if let Some(condition_entries) =
            item.pointer("/status/conditions").and_then(|v| v.as_array())
        {
            for condition in condition_entries {
                let condition_type = condition.get("type").and_then(|v| v.as_str()).unwrap_or("");
                let status = parse_condition_status(
                    condition.get("status").and_then(|v| v.as_str()).unwrap_or("Unknown"),
                );

                match condition_type {
                    "Ready" => {
                        conditions.ready = status;
                        if status != ConditionStatus::True {
                            unhealthy_conditions = unhealthy_conditions.saturating_add(1);
                        }
                    }
                    "MemoryPressure" => {
                        conditions.memory_pressure = status;
                        if status == ConditionStatus::True {
                            unhealthy_conditions = unhealthy_conditions.saturating_add(1);
                        }
                    }
                    "DiskPressure" => {
                        conditions.disk_pressure = status;
                        if status == ConditionStatus::True {
                            unhealthy_conditions = unhealthy_conditions.saturating_add(1);
                        }
                    }
                    "PIDPressure" => {
                        conditions.pid_pressure = status;
                        if status == ConditionStatus::True {
                            unhealthy_conditions = unhealthy_conditions.saturating_add(1);
                        }
                    }
                    "NetworkUnavailable" => {
                        conditions.network_unavailable = status;
                        if status == ConditionStatus::True {
                            unhealthy_conditions = unhealthy_conditions.saturating_add(1);
                        }
                    }
                    _ => {}
                }
            }
        }

        return (conditions, unhealthy_conditions, cordoned, draining);
    }

    (
        NodeConditions {
            ready: ConditionStatus::Unknown,
            memory_pressure: ConditionStatus::Unknown,
            disk_pressure: ConditionStatus::Unknown,
            pid_pressure: ConditionStatus::Unknown,
            network_unavailable: ConditionStatus::Unknown,
        },
        0,
        false,
        false,
    )
}

fn get_node_health_state_for_item(item: &Value) -> (NodeConditions, u8, bool, bool) {
    let mut conditions = NodeConditions {
        ready: ConditionStatus::Unknown,
        memory_pressure: ConditionStatus::Unknown,
        disk_pressure: ConditionStatus::Unknown,
        pid_pressure: ConditionStatus::Unknown,
        network_unavailable: ConditionStatus::Unknown,
    };
    let mut unhealthy_conditions = 0u8;
    let cordoned = item.pointer("/spec/unschedulable").and_then(|v| v.as_bool()).unwrap_or(false);
    let draining = false;

    if let Some(condition_entries) = item.pointer("/status/conditions").and_then(|v| v.as_array()) {
        for condition in condition_entries {
            let condition_type = condition.get("type").and_then(|v| v.as_str()).unwrap_or("");
            let status = parse_condition_status(
                condition.get("status").and_then(|v| v.as_str()).unwrap_or("Unknown"),
            );

            match condition_type {
                "Ready" => {
                    conditions.ready = status;
                    if status != ConditionStatus::True {
                        unhealthy_conditions = unhealthy_conditions.saturating_add(1);
                    }
                }
                "MemoryPressure" => {
                    conditions.memory_pressure = status;
                    if status == ConditionStatus::True {
                        unhealthy_conditions = unhealthy_conditions.saturating_add(1);
                    }
                }
                "DiskPressure" => {
                    conditions.disk_pressure = status;
                    if status == ConditionStatus::True {
                        unhealthy_conditions = unhealthy_conditions.saturating_add(1);
                    }
                }
                "PIDPressure" => {
                    conditions.pid_pressure = status;
                    if status == ConditionStatus::True {
                        unhealthy_conditions = unhealthy_conditions.saturating_add(1);
                    }
                }
                "NetworkUnavailable" => {
                    conditions.network_unavailable = status;
                    if status == ConditionStatus::True {
                        unhealthy_conditions = unhealthy_conditions.saturating_add(1);
                    }
                }
                _ => {}
            }
        }
    }

    (conditions, unhealthy_conditions, cordoned, draining)
}

fn parse_condition_status(status: &str) -> ConditionStatus {
    match status {
        "True" => ConditionStatus::True,
        "False" => ConditionStatus::False,
        _ => ConditionStatus::Unknown,
    }
}

/// `kubectl top pods` rows keyed by pod name, or by `namespace/name` when the
/// output came from `--all-namespaces` (which adds a leading NAMESPACE column).
fn parse_top_pod_metrics(output: &str, all_namespaces: bool) -> HashMap<String, (u64, u64)> {
    let mut top_map = HashMap::new();
    for line in output.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        let (key, rest) = match (all_namespaces, parts.as_slice()) {
            (true, [ns, name, rest @ ..]) => (format!("{ns}/{name}"), rest),
            (false, [name, rest @ ..]) => (name.to_string(), rest),
            _ => continue,
        };
        if let [cpu, memory, ..] = rest {
            top_map.insert(key, (parse_cpu(cpu), parse_memory_mb(memory)));
        }
    }
    top_map
}

pub async fn fetch_pod_info(namespace: &str) -> Result<(Vec<PodInfo>, Option<String>)> {
    let top_args = ["top", "pods", "-n", namespace, "--no-headers"];
    let (top_result, list_result) =
        tokio::join!(run_cmd("kubectl", &top_args), list_pods(namespace));
    let (top_output, top_warning) = split_top_result(top_result);
    let list = list_result?;
    Ok((build_pods(&list.items, &top_output, namespace), top_warning))
}

/// Builds pods from `kubectl get pods -o json` items, joining usage from the
/// `kubectl top pods` output for the same `namespace`.
pub fn build_pods<'a>(
    items: impl IntoIterator<Item = &'a Value>,
    top_output: &str,
    namespace: &str,
) -> Vec<PodInfo> {
    let all_namespaces = namespace == ALL_NAMESPACES;
    let top_map = parse_top_pod_metrics(top_output, all_namespaces);

    let mut pods = Vec::new();

    for item in items {
        pods.push(parse_pod(item, namespace, &top_map));
    }

    pods
}

/// Build a `PodInfo` from one item of `kubectl get pods -o json`, using
/// `kubectl top` figures (pod name -> (cpu millicores, memory MB)) when present.
fn parse_pod(item: &Value, namespace: &str, top_map: &HashMap<String, (u64, u64)>) -> PodInfo {
    let name = item.pointer("/metadata/name").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let uid = item.pointer("/metadata/uid").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let pod_namespace = item
        .pointer("/metadata/namespace")
        .and_then(|v| v.as_str())
        .unwrap_or(namespace)
        .to_string();

    let phase =
        item.pointer("/status/phase").and_then(|v| v.as_str()).unwrap_or("Unknown").to_string();

    let node_name = item.pointer("/spec/nodeName").and_then(|v| v.as_str()).map(|s| s.to_string());
    let owner = pod_owner(item);

    let age = item
        .pointer("/metadata/creationTimestamp")
        .and_then(|v| v.as_str())
        .map(calculate_age)
        .unwrap_or_else(|| "?".to_string());

    let spec_containers = item.pointer("/spec/containers").and_then(|v| v.as_array());
    let init_containers = item.pointer("/spec/initContainers").and_then(|v| v.as_array());
    let sidecar_names: Vec<&str> = init_containers
        .into_iter()
        .flatten()
        .filter(|c| is_sidecar(c))
        .filter_map(|c| c.get("name").and_then(|v| v.as_str()))
        .collect();

    let (cpu_request_millicores, cpu_limit_millicores) =
        effective_pod_cpu_resources(spec_containers, init_containers);
    let (memory_request_mb, memory_limit_mb) =
        effective_pod_memory_resources(spec_containers, init_containers);

    let running_limits = RunningLimits {
        cpu_millicores: running_limit(spec_containers, init_containers, container_cpu),
        memory_mb: running_limit(spec_containers, init_containers, container_memory),
    };

    let top_key =
        if namespace == ALL_NAMESPACES { format!("{pod_namespace}/{name}") } else { name.clone() };
    let metrics_available = top_map.contains_key(&top_key);
    let (cpu_millicores, memory_mb) = top_map.get(&top_key).copied().unwrap_or((0, 0));

    let memory_pct = if memory_limit_mb > 0 { percent_of(memory_mb, memory_limit_mb) } else { 0 };
    let memory_request_pct =
        if memory_request_mb > 0 { percent_of(memory_mb, memory_request_mb) } else { 0 };

    let cpu_pct =
        if cpu_limit_millicores > 0 { percent_of(cpu_millicores, cpu_limit_millicores) } else { 0 };
    let cpu_request_pct = if cpu_request_millicores > 0 {
        percent_of(cpu_millicores, cpu_request_millicores)
    } else {
        0
    };

    let container_statuses = item.pointer("/status/containerStatuses").and_then(|v| v.as_array());
    let containers = extract_container_info(container_statuses, spec_containers);
    let (sidecar_containers, init_container_info): (Vec<_>, Vec<_>) = extract_container_info(
        item.pointer("/status/initContainerStatuses").and_then(|v| v.as_array()),
        init_containers,
    )
    .into_iter()
    .partition(|c| sidecar_names.contains(&c.name.as_str()));

    // Sidecars run alongside the app containers, so they count toward
    // readiness and health like them (kubectl's READY column does too).
    let running = || containers.iter().chain(&sidecar_containers);
    let total_containers = running().count() as u32;
    let ready_containers = running().filter(|c| c.ready).count() as u32;
    let is_ready = total_containers > 0 && ready_containers == total_containers;
    let crash_looping =
        running().chain(&init_container_info).any(|c| c.state == "Waiting (CrashLoopBackOff)");
    // last_termination_reason prefers lastState, so also check the current state
    // (e.g. a Job pod whose final run was OOMKilled after an earlier Error).
    let oom_killed = running().any(|c| {
        c.last_termination_reason.as_deref() == Some("OOMKilled")
            || c.state == "Terminated (OOMKilled)"
    });
    let restarts: u32 = running().map(|c| c.restart_count).sum();
    let status_reason = item.pointer("/status/reason").and_then(|v| v.as_str()).map(str::to_string);
    let status = derive_pod_status(
        memory_pct,
        &phase,
        status_reason.as_deref(),
        is_ready,
        crash_looping,
        oom_killed,
    );

    PodInfo {
        uid,
        name,
        namespace: pod_namespace,
        phase,
        restarts,
        age,
        cpu_millicores,
        cpu_request_millicores,
        cpu_limit_millicores,
        memory_mb,
        memory_request_mb,
        memory_limit_mb,
        memory_request_pct,
        memory_pct,
        cpu_request_pct,
        cpu_pct,
        status,
        ready_containers,
        total_containers,
        is_ready,
        crash_looping,
        oom_killed,
        node_name,
        containers,
        status_reason,
        init_containers: init_container_info,
        sidecar_containers,
        owner,
        metrics_available,
        running_limits,
    }
}

/// The pod's controlling owner, with a ReplicaSet named `<deployment>-<hash>`
/// (hash from the pod-template-hash label) resolved to its Deployment.
fn pod_owner(item: &Value) -> Option<PodOwner> {
    let owners = item.pointer("/metadata/ownerReferences")?.as_array()?;
    let owner = owners
        .iter()
        .find(|o| o.get("controller").and_then(|v| v.as_bool()) == Some(true))
        .or_else(|| owners.first())?;
    let kind = owner.get("kind")?.as_str()?;
    let name = owner.get("name")?.as_str()?;

    if kind == "ReplicaSet" {
        let hash = item
            .pointer("/metadata/labels/pod-template-hash")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let deployment = Some(hash)
            .filter(|h| !h.is_empty())
            .and_then(|h| name.strip_suffix(h))
            .and_then(|n| n.strip_suffix('-'));
        if let Some(deployment) = deployment {
            return Some(PodOwner { kind: "Deployment".to_string(), name: deployment.to_string() });
        }
    }
    Some(PodOwner { kind: kind.to_string(), name: name.to_string() })
}

#[derive(Debug, Clone, Default)]
pub struct WorkloadCollection {
    pub summaries: Vec<WorkloadSummary>,
    pub warnings: Vec<String>,
}

pub async fn fetch_workload_summaries(namespace: &str) -> WorkloadCollection {
    let deployment_args = ["get", "deployments", "-n", namespace, "-o", "json"];
    let statefulset_args = ["get", "statefulsets", "-n", namespace, "-o", "json"];
    let daemonset_args = ["get", "daemonsets", "-n", namespace, "-o", "json"];
    let replicaset_args = ["get", "replicasets", "-n", namespace, "-o", "json"];
    let job_args = ["get", "jobs", "-n", namespace, "-o", "json"];
    let cronjob_args = ["get", "cronjobs", "-n", namespace, "-o", "json"];
    let hpa_args = ["get", "horizontalpodautoscalers", "-n", namespace, "-o", "json"];
    let pdb_args = ["get", "poddisruptionbudgets", "-n", namespace, "-o", "json"];
    let service_args = ["get", "services", "-n", namespace, "-o", "json"];
    let ingress_args = ["get", "ingresses", "-n", namespace, "-o", "json"];
    let pvc_args = ["get", "persistentvolumeclaims", "-n", namespace, "-o", "json"];

    let (
        deployments_result,
        statefulsets_result,
        daemonsets_result,
        replicasets_result,
        jobs_result,
        cronjobs_result,
        hpas_result,
        pdbs_result,
        services_result,
        ingresses_result,
        pvcs_result,
    ) = tokio::join!(
        run_cmd("kubectl", &deployment_args),
        run_cmd("kubectl", &statefulset_args),
        run_cmd("kubectl", &daemonset_args),
        run_cmd("kubectl", &replicaset_args),
        run_cmd("kubectl", &job_args),
        run_cmd("kubectl", &cronjob_args),
        run_cmd("kubectl", &hpa_args),
        run_cmd("kubectl", &pdb_args),
        run_cmd("kubectl", &service_args),
        run_cmd("kubectl", &ingress_args),
        run_cmd("kubectl", &pvc_args),
    );

    let resources = [
        ("Deployments", deployments_result),
        ("StatefulSets", statefulsets_result),
        ("DaemonSets", daemonsets_result),
        ("ReplicaSets", replicasets_result),
        ("Jobs", jobs_result),
        ("CronJobs", cronjobs_result),
        ("HPAs", hpas_result),
        ("PDBs", pdbs_result),
        ("Services", services_result),
        ("Ingresses", ingresses_result),
        ("PVCs", pvcs_result),
    ];
    let mut parsed_resources = Vec::with_capacity(resources.len());
    let mut warnings = Vec::new();
    for (kind, result) in resources {
        match parse_workload_resource_result(kind, result) {
            Ok(value) => parsed_resources.push(value),
            Err(warning) => {
                warnings.push(warning);
                parsed_resources.push(Value::Null);
            }
        }
    }
    let [
        deployment_json,
        statefulset_json,
        daemonset_json,
        replicasets_json,
        jobs_json,
        cronjobs_json,
        hpas_json,
        pdbs_json,
        services_json,
        ingresses_json,
        pvcs_json,
    ] = parsed_resources.try_into().expect("resource result count matches workload query count");

    let deployment_rs_map = build_deployment_replicaset_map(&replicasets_json);
    let mut workloads = Vec::new();

    if let Some(items) = deployment_json.get("items").and_then(|v| v.as_array()) {
        for item in items {
            let name = metadata_name(item);
            if name.is_empty() {
                continue;
            }

            let desired = status_u32(item, "/spec/replicas");
            let ready = status_u32(item, "/status/readyReplicas");
            let available = status_u32(item, "/status/availableReplicas");
            let updated = status_u32(item, "/status/updatedReplicas");
            let unavailable =
                status_u32(item, "/status/unavailableReplicas").max(desired.saturating_sub(ready));
            let progressing = find_condition_reason(item, "Progressing");
            let available_condition = find_condition_status(item, "Available");
            let status = workload_health(unavailable, progressing.as_deref(), available_condition);
            let rollout_status = deployment_rollout_status(
                desired,
                ready,
                updated,
                unavailable,
                progressing.as_deref(),
                available_condition,
            );

            let mut related_event_targets =
                vec![(WorkloadKind::Deployment.as_str().to_string(), name.clone())];
            if let Some(replica_sets) = deployment_rs_map.get(&name) {
                for rs in replica_sets {
                    related_event_targets.push(("ReplicaSet".to_string(), rs.clone()));
                }
            }

            workloads.push(WorkloadSummary {
                kind: WorkloadKind::Deployment,
                name,
                namespace: namespace.to_string(),
                summary: format!("ready {ready}/{desired}  avail {available}"),
                details: vec![
                    (
                        "Replicas".to_string(),
                        format!(
                            "ready {ready}/{desired}   available {available}   unavailable {unavailable}"
                        ),
                    ),
                    ("Updated".to_string(), updated.to_string()),
                    ("Rollout".to_string(), rollout_status),
                ],
                status,
                recent_events: Vec::new(),
                related_event_targets,
            });
        }
    }

    if let Some(items) = statefulset_json.get("items").and_then(|v| v.as_array()) {
        for item in items {
            let name = metadata_name(item);
            if name.is_empty() {
                continue;
            }

            let desired = status_u32(item, "/spec/replicas");
            let ready = status_u32(item, "/status/readyReplicas");
            let available = ready;
            let updated = status_u32(item, "/status/updatedReplicas");
            let current = status_u32(item, "/status/currentReplicas");
            let unavailable = desired.saturating_sub(ready);
            let update_revision =
                item.pointer("/status/updateRevision").and_then(|v| v.as_str()).unwrap_or("");
            let current_revision =
                item.pointer("/status/currentRevision").and_then(|v| v.as_str()).unwrap_or("");
            let status = workload_health(unavailable, None, Some(ConditionStatus::True));
            let rollout_status = statefulset_rollout_status(
                desired,
                ready,
                updated,
                current,
                unavailable,
                update_revision,
                current_revision,
            );

            workloads.push(WorkloadSummary {
                kind: WorkloadKind::StatefulSet,
                name: name.clone(),
                namespace: namespace.to_string(),
                summary: format!("ready {ready}/{desired}  current {current}"),
                details: vec![
                    (
                        "Replicas".to_string(),
                        format!(
                            "ready {ready}/{desired}   available {available}   unavailable {unavailable}"
                        ),
                    ),
                    ("Updated".to_string(), updated.to_string()),
                    ("Current".to_string(), current.to_string()),
                    ("Rollout".to_string(), rollout_status),
                ],
                status,
                recent_events: Vec::new(),
                related_event_targets: vec![(WorkloadKind::StatefulSet.as_str().to_string(), name)],
            });
        }
    }

    if let Some(items) = daemonset_json.get("items").and_then(|v| v.as_array()) {
        for item in items {
            let name = metadata_name(item);
            if name.is_empty() {
                continue;
            }

            let desired = status_u32(item, "/status/desiredNumberScheduled");
            let ready = status_u32(item, "/status/numberReady");
            let available = status_u32(item, "/status/numberAvailable");
            let updated = status_u32(item, "/status/updatedNumberScheduled");
            let unavailable =
                status_u32(item, "/status/numberUnavailable").max(desired.saturating_sub(ready));
            let status = workload_health(unavailable, None, Some(ConditionStatus::True));
            let rollout_status =
                daemonset_rollout_status(desired, ready, available, updated, unavailable);

            workloads.push(WorkloadSummary {
                kind: WorkloadKind::DaemonSet,
                name: name.clone(),
                namespace: namespace.to_string(),
                summary: format!("ready {ready}/{desired}  avail {available}"),
                details: vec![
                    (
                        "Pods".to_string(),
                        format!(
                            "ready {ready}/{desired}   available {available}   unavailable {unavailable}"
                        ),
                    ),
                    ("Updated".to_string(), updated.to_string()),
                    ("Rollout".to_string(), rollout_status),
                ],
                status,
                recent_events: Vec::new(),
                related_event_targets: vec![(WorkloadKind::DaemonSet.as_str().to_string(), name)],
            });
        }
    }

    collect_jobs(&jobs_json, namespace, &mut workloads);
    collect_cronjobs(&cronjobs_json, namespace, &mut workloads);
    collect_hpas(&hpas_json, namespace, &mut workloads);
    collect_pdbs(&pdbs_json, namespace, &mut workloads);
    collect_services(&services_json, namespace, &mut workloads);
    collect_ingresses(&ingresses_json, namespace, &mut workloads);
    collect_pvcs(&pvcs_json, namespace, &mut workloads);

    sort_workloads(&mut workloads);

    WorkloadCollection { summaries: workloads, warnings }
}

/// Worst status first, then by kind and name.
pub fn sort_workloads(workloads: &mut [WorkloadSummary]) {
    workloads.sort_by(|a, b| {
        workload_status_rank(&b.status)
            .cmp(&workload_status_rank(&a.status))
            .then_with(|| a.kind.as_str().cmp(b.kind.as_str()))
            .then_with(|| a.name.cmp(&b.name))
    });
}

fn parse_workload_resource_result<E: std::fmt::Display>(
    kind: &str,
    result: std::result::Result<String, E>,
) -> std::result::Result<Value, String> {
    let output = result.map_err(|error| format!("{kind}: {error}"))?;
    serde_json::from_str(&output).map_err(|error| format!("{kind}: invalid JSON: {error}"))
}

fn workload_items(resource: &Value) -> &[Value] {
    resource.get("items").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default()
}

fn push_workload(
    workloads: &mut Vec<WorkloadSummary>,
    kind: WorkloadKind,
    item: &Value,
    namespace: &str,
    summary: String,
    details: Vec<(String, String)>,
    status: HealthStatus,
) {
    let name = metadata_name(item);
    if name.is_empty() {
        return;
    }
    workloads.push(WorkloadSummary {
        kind,
        name: name.clone(),
        namespace: namespace.to_string(),
        summary,
        details,
        status,
        recent_events: Vec::new(),
        related_event_targets: vec![(kind.as_str().to_string(), name)],
    });
}

fn collect_jobs(resource: &Value, namespace: &str, workloads: &mut Vec<WorkloadSummary>) {
    for item in workload_items(resource) {
        let desired = status_u32(item, "/spec/completions").max(1);
        let succeeded = status_u32(item, "/status/succeeded");
        let failed = status_u32(item, "/status/failed");
        let active = status_u32(item, "/status/active");
        let complete = condition_is(item, "Complete", ConditionStatus::True);
        let failed_condition = condition_is(item, "Failed", ConditionStatus::True);
        let (state, status) = if failed_condition {
            ("failed", HealthStatus::Critical)
        } else if complete || succeeded >= desired {
            ("complete", HealthStatus::Healthy)
        } else if failed > 0 {
            ("retrying", HealthStatus::Warning)
        } else if active > 0 {
            ("running", HealthStatus::Healthy)
        } else {
            ("waiting", HealthStatus::Elevated)
        };
        push_workload(
            workloads,
            WorkloadKind::Job,
            item,
            namespace,
            format!("{state}  complete {succeeded}/{desired}"),
            vec![
                ("State".to_string(), state.to_string()),
                ("Completions".to_string(), format!("{succeeded}/{desired}")),
                ("Active".to_string(), active.to_string()),
                ("Failed".to_string(), failed.to_string()),
            ],
            status,
        );
    }
}

fn collect_cronjobs(resource: &Value, namespace: &str, workloads: &mut Vec<WorkloadSummary>) {
    for item in workload_items(resource) {
        let schedule = string_at(item, "/spec/schedule", "-");
        let suspended = item.pointer("/spec/suspend").and_then(Value::as_bool).unwrap_or(false);
        let active =
            item.pointer("/status/active").and_then(Value::as_array).map(Vec::len).unwrap_or(0);
        let last_schedule = string_at(item, "/status/lastScheduleTime", "never");
        let state = if suspended { "suspended" } else { "scheduled" };
        push_workload(
            workloads,
            WorkloadKind::CronJob,
            item,
            namespace,
            format!("{state}  {schedule}  active {active}"),
            vec![
                ("State".to_string(), state.to_string()),
                ("Schedule".to_string(), schedule.to_string()),
                ("Active jobs".to_string(), active.to_string()),
                ("Last schedule".to_string(), last_schedule.to_string()),
            ],
            HealthStatus::Healthy,
        );
    }
}

fn collect_hpas(resource: &Value, namespace: &str, workloads: &mut Vec<WorkloadSummary>) {
    for item in workload_items(resource) {
        // minReplicas defaults to 1 when unset, but 0 (scale-to-zero) is valid.
        let minimum = if item.pointer("/spec/minReplicas").is_some() {
            status_u32(item, "/spec/minReplicas")
        } else {
            1
        };
        let maximum = status_u32(item, "/spec/maxReplicas");
        let current = status_u32(item, "/status/currentReplicas");
        let desired = status_u32(item, "/status/desiredReplicas");
        let target_kind = string_at(item, "/spec/scaleTargetRef/kind", "-");
        let target_name = string_at(item, "/spec/scaleTargetRef/name", "-");
        let cannot_scale = condition_is(item, "AbleToScale", ConditionStatus::False)
            || condition_is(item, "ScalingActive", ConditionStatus::False);
        let scaling_limited = condition_is(item, "ScalingLimited", ConditionStatus::True);
        let status = if cannot_scale {
            HealthStatus::Warning
        } else if scaling_limited {
            HealthStatus::Elevated
        } else {
            HealthStatus::Healthy
        };
        push_workload(
            workloads,
            WorkloadKind::HorizontalPodAutoscaler,
            item,
            namespace,
            format!("replicas {current}→{desired}  range {minimum}-{maximum}"),
            vec![
                ("Target".to_string(), format!("{target_kind}/{target_name}")),
                ("Replicas".to_string(), format!("current {current} desired {desired}")),
                ("Range".to_string(), format!("{minimum}-{maximum}")),
                (
                    "Scaling".to_string(),
                    if cannot_scale {
                        "unable to scale"
                    } else if scaling_limited {
                        "limited"
                    } else {
                        "active"
                    }
                    .to_string(),
                ),
            ],
            status,
        );
    }
}

fn collect_pdbs(resource: &Value, namespace: &str, workloads: &mut Vec<WorkloadSummary>) {
    for item in workload_items(resource) {
        let healthy = status_u32(item, "/status/currentHealthy");
        let desired = status_u32(item, "/status/desiredHealthy");
        let expected = status_u32(item, "/status/expectedPods");
        let disruptions = status_u32(item, "/status/disruptionsAllowed");
        let status = if healthy < desired { HealthStatus::Warning } else { HealthStatus::Healthy };
        push_workload(
            workloads,
            WorkloadKind::PodDisruptionBudget,
            item,
            namespace,
            format!("healthy {healthy}/{desired}  disruptions {disruptions}"),
            vec![
                ("Healthy".to_string(), format!("{healthy}/{desired}")),
                ("Expected pods".to_string(), expected.to_string()),
                ("Disruptions allowed".to_string(), disruptions.to_string()),
            ],
            status,
        );
    }
}

fn collect_services(resource: &Value, namespace: &str, workloads: &mut Vec<WorkloadSummary>) {
    for item in workload_items(resource) {
        let service_type = string_at(item, "/spec/type", "ClusterIP");
        let cluster_ip = string_at(item, "/spec/clusterIP", "-");
        let ports = item
            .pointer("/spec/ports")
            .and_then(Value::as_array)
            .map(|ports| {
                ports
                    .iter()
                    .map(|port| {
                        let exposed = value_at(port, "/port", "-");
                        let target = value_at(port, "/targetPort", "-");
                        format!("{exposed}→{target}")
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .filter(|ports| !ports.is_empty())
            .unwrap_or_else(|| "none".to_string());
        let addresses = load_balancer_addresses(item);
        let status = if service_type == "LoadBalancer" && addresses.is_empty() {
            HealthStatus::Elevated
        } else {
            HealthStatus::Healthy
        };
        push_workload(
            workloads,
            WorkloadKind::Service,
            item,
            namespace,
            format!("{service_type}  {cluster_ip}  ports {ports}"),
            vec![
                ("Type".to_string(), service_type.to_string()),
                ("Cluster IP".to_string(), cluster_ip.to_string()),
                ("Ports".to_string(), ports),
                (
                    "External".to_string(),
                    if addresses.is_empty() {
                        "pending/none".to_string()
                    } else {
                        addresses.join(", ")
                    },
                ),
            ],
            status,
        );
    }
}

fn collect_ingresses(resource: &Value, namespace: &str, workloads: &mut Vec<WorkloadSummary>) {
    for item in workload_items(resource) {
        let class = string_at(item, "/spec/ingressClassName", "default");
        let hosts = item
            .pointer("/spec/rules")
            .and_then(Value::as_array)
            .map(|rules| {
                rules
                    .iter()
                    .filter_map(|rule| rule.get("host").and_then(Value::as_str))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let addresses = load_balancer_addresses(item);
        let status =
            if addresses.is_empty() { HealthStatus::Elevated } else { HealthStatus::Healthy };
        push_workload(
            workloads,
            WorkloadKind::Ingress,
            item,
            namespace,
            format!("hosts {}  addresses {}", hosts.len(), addresses.len()),
            vec![
                ("Class".to_string(), class.to_string()),
                (
                    "Hosts".to_string(),
                    if hosts.is_empty() { "*".to_string() } else { hosts.join(", ") },
                ),
                (
                    "Addresses".to_string(),
                    if addresses.is_empty() { "pending".to_string() } else { addresses.join(", ") },
                ),
            ],
            status,
        );
    }
}

fn collect_pvcs(resource: &Value, namespace: &str, workloads: &mut Vec<WorkloadSummary>) {
    for item in workload_items(resource) {
        let phase = string_at(item, "/status/phase", "Pending");
        let storage_class = string_at(item, "/spec/storageClassName", "default");
        let requested = string_at(item, "/spec/resources/requests/storage", "-");
        let capacity = string_at(item, "/status/capacity/storage", "-");
        let volume = string_at(item, "/spec/volumeName", "unbound");
        let access_modes = item
            .pointer("/spec/accessModes")
            .and_then(Value::as_array)
            .map(|modes| modes.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "))
            .filter(|modes| !modes.is_empty())
            .unwrap_or_else(|| "-".to_string());
        let status = match phase {
            "Bound" => HealthStatus::Healthy,
            "Lost" => HealthStatus::Critical,
            _ => HealthStatus::Warning,
        };
        push_workload(
            workloads,
            WorkloadKind::PersistentVolumeClaim,
            item,
            namespace,
            format!("{phase}  requested {requested}  capacity {capacity}"),
            vec![
                ("Phase".to_string(), phase.to_string()),
                ("Storage class".to_string(), storage_class.to_string()),
                ("Requested".to_string(), requested.to_string()),
                ("Capacity".to_string(), capacity.to_string()),
                ("Access modes".to_string(), access_modes),
                ("Volume".to_string(), volume.to_string()),
            ],
            status,
        );
    }
}

fn condition_is(item: &Value, condition_type: &str, expected: ConditionStatus) -> bool {
    find_condition_status(item, condition_type) == Some(expected)
}

fn string_at<'a>(item: &'a Value, pointer: &str, fallback: &'a str) -> &'a str {
    item.pointer(pointer).and_then(Value::as_str).unwrap_or(fallback)
}

fn value_at(item: &Value, pointer: &str, fallback: &str) -> String {
    item.pointer(pointer)
        .map(|value| match value {
            Value::String(value) => value.clone(),
            Value::Number(value) => value.to_string(),
            _ => fallback.to_string(),
        })
        .unwrap_or_else(|| fallback.to_string())
}

fn load_balancer_addresses(item: &Value) -> Vec<String> {
    item.pointer("/status/loadBalancer/ingress")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| {
                    entry
                        .get("ip")
                        .and_then(Value::as_str)
                        .or_else(|| entry.get("hostname").and_then(Value::as_str))
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn workload_status_rank(status: &HealthStatus) -> u8 {
    match status {
        HealthStatus::Critical => 4,
        HealthStatus::Warning => 3,
        HealthStatus::Elevated => 2,
        HealthStatus::Healthy => 1,
    }
}

pub fn attach_workload_events(workloads: &mut [WorkloadSummary], events: &[ClusterEvent]) {
    for workload in workloads.iter_mut() {
        let mut recent_events: Vec<ClusterEvent> = events
            .iter()
            .filter(|event| {
                workload
                    .related_event_targets
                    .iter()
                    .any(|(kind, name)| event.kind == *kind && event.name == *name)
            })
            .take(3)
            .cloned()
            .collect();

        if recent_events.is_empty() {
            recent_events = events
                .iter()
                .filter(|event| event.kind == workload.kind.as_str() && event.name == workload.name)
                .take(3)
                .cloned()
                .collect();
        }

        workload.recent_events = recent_events;
    }
}

/// Native sidecars are init containers with `restartPolicy: Always`.
fn is_sidecar(container: &Value) -> bool {
    container.get("restartPolicy").and_then(|v| v.as_str()) == Some("Always")
}

/// Effective pod (requests, limits) per the Kubernetes rules for init
/// containers and native sidecars: the larger of
/// - the app phase: all app containers plus every sidecar, and
/// - the init phase: each regular init container plus the sidecars started
///   before it, and the sidecars on their own.
fn effective_pod_resources(
    app_containers: Option<&Vec<Value>>,
    init_containers: Option<&Vec<Value>>,
    read: impl Fn(&Value) -> (u64, u64),
) -> (u64, u64) {
    let add = |a: (u64, u64), b: (u64, u64)| (a.0 + b.0, a.1 + b.1);
    let max = |a: (u64, u64), b: (u64, u64)| (a.0.max(b.0), a.1.max(b.1));

    let mut sidecars = (0, 0);
    let mut init_peak = (0, 0);
    for container in init_containers.into_iter().flatten() {
        if is_sidecar(container) {
            sidecars = add(sidecars, read(container));
            init_peak = max(init_peak, sidecars);
        } else {
            init_peak = max(init_peak, add(sidecars, read(container)));
        }
    }

    let app = app_containers.into_iter().flatten().map(&read).fold(sidecars, add);
    max(app, init_peak)
}

/// Sum of the limits of the app containers and native sidecars, or None when
/// any of them is unlimited.
fn running_limit(
    app_containers: Option<&Vec<Value>>,
    init_containers: Option<&Vec<Value>>,
    read: impl Fn(&Value) -> (u64, u64),
) -> Option<u64> {
    let sidecars = init_containers.into_iter().flatten().filter(|c| is_sidecar(c));
    let total: Option<u64> = app_containers
        .into_iter()
        .flatten()
        .chain(sidecars)
        .map(|container| Some(read(container).1).filter(|&limit| limit > 0))
        .sum();
    total.filter(|&limit| limit > 0)
}

fn container_cpu(container: &Value) -> (u64, u64) {
    let read = |path| container.pointer(path).and_then(|v| v.as_str()).map(parse_cpu);
    (read("/resources/requests/cpu").unwrap_or(0), read("/resources/limits/cpu").unwrap_or(0))
}

fn container_memory(container: &Value) -> (u64, u64) {
    let read = |path| container.pointer(path).and_then(|v| v.as_str()).map(parse_memory_mb);
    (read("/resources/requests/memory").unwrap_or(0), read("/resources/limits/memory").unwrap_or(0))
}

fn effective_pod_cpu_resources(
    app_containers: Option<&Vec<Value>>,
    init_containers: Option<&Vec<Value>>,
) -> (u64, u64) {
    effective_pod_resources(app_containers, init_containers, container_cpu)
}

fn effective_pod_memory_resources(
    app_containers: Option<&Vec<Value>>,
    init_containers: Option<&Vec<Value>>,
) -> (u64, u64) {
    effective_pod_resources(app_containers, init_containers, container_memory)
}

fn derive_pod_status(
    memory_pct: u8,
    phase: &str,
    status_reason: Option<&str>,
    is_ready: bool,
    crash_looping: bool,
    oom_killed: bool,
) -> HealthStatus {
    // Finished Job/CronJob pods are expected to be unready; evicted pods are
    // tombstones whose replacements run elsewhere.
    if phase == "Succeeded" {
        HealthStatus::Healthy
    } else if phase == "Failed" && status_reason == Some("Evicted") {
        HealthStatus::Warning
    } else if crash_looping || oom_killed || matches!(phase, "Failed" | "Unknown") {
        HealthStatus::Critical
    } else if phase == "Pending" {
        HealthStatus::Warning
    } else if !is_ready {
        HealthStatus::Critical
    } else {
        HealthStatus::from_pct(memory_pct)
    }
}

fn extract_container_info(
    container_statuses: Option<&Vec<Value>>,
    spec_containers: Option<&Vec<Value>>,
) -> Vec<ContainerInfo> {
    let memory_limit_mb = |name: &str| {
        spec_containers
            .into_iter()
            .flatten()
            .find(|c| c.get("name").and_then(|v| v.as_str()) == Some(name))
            .and_then(|c| c.pointer("/resources/limits/memory").and_then(|v| v.as_str()))
            .map(parse_memory_mb)
            .unwrap_or(0)
    };

    container_statuses
        .map(|statuses| {
            statuses
                .iter()
                .map(|status| {
                    let name = status.get("name").and_then(|v| v.as_str()).unwrap_or("unknown");
                    (name, status)
                })
                .map(|(name, status)| ContainerInfo {
                    name: name.to_string(),
                    memory_limit_mb: memory_limit_mb(name),
                    // Older API servers omit `started`; treat a running
                    // container as started then.
                    started: status
                        .get("started")
                        .and_then(|v| v.as_bool())
                        .unwrap_or_else(|| status.pointer("/state/running").is_some()),
                    ready: status.get("ready").and_then(|v| v.as_bool()).unwrap_or(false),
                    restart_count: status.get("restartCount").and_then(|v| v.as_u64()).unwrap_or(0)
                        as u32,
                    state: summarize_container_state(status),
                    last_termination_reason: status
                        .pointer("/lastState/terminated/reason")
                        .and_then(|v| v.as_str())
                        .or_else(|| {
                            status.pointer("/state/terminated/reason").and_then(|v| v.as_str())
                        })
                        .map(|reason| reason.to_string()),
                    last_exit_code: status
                        .pointer("/lastState/terminated/exitCode")
                        .and_then(|v| v.as_i64())
                        .or_else(|| {
                            status.pointer("/state/terminated/exitCode").and_then(|v| v.as_i64())
                        })
                        .map(|code| code as i32),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn summarize_container_state(status: &Value) -> String {
    if let Some(reason) = status.pointer("/state/waiting/reason").and_then(|v| v.as_str()) {
        return format!("Waiting ({reason})");
    }

    if status.pointer("/state/running").is_some() {
        return "Running".to_string();
    }

    if let Some(reason) = status.pointer("/state/terminated/reason").and_then(|v| v.as_str()) {
        return format!("Terminated ({reason})");
    }

    "Unknown".to_string()
}

pub async fn fetch_events(namespace: &str) -> Result<Vec<ClusterEvent>> {
    Ok(build_events(&list_events(namespace).await?.items))
}

/// Parse a `kubectl get events -o json` list; see [`build_events`].
#[cfg(test)]
fn parse_events(json: &Value) -> Vec<ClusterEvent> {
    let items = json.get("items").and_then(|v| v.as_array()).map(Vec::as_slice).unwrap_or(&[]);
    build_events(items)
}

/// The [`MAX_EVENTS_PER_FETCH`] newest events, newest first (Warnings first
/// when filling the cap; see [`newest_events`]).
pub fn build_events<'a>(items: impl IntoIterator<Item = &'a Value>) -> Vec<ClusterEvent> {
    newest_events(items)
        .into_iter()
        .map(|item| {
            let str_at = |path: &str| event_str(item, path);
            let count = item
                .get("count")
                .and_then(|v| v.as_u64())
                .or_else(|| item.pointer("/series/count").and_then(|v| v.as_u64()))
                .unwrap_or(1) as u32;
            ClusterEvent {
                kind: str_at("/involvedObject/kind").unwrap_or("Unknown").to_string(),
                name: str_at("/involvedObject/name").unwrap_or("Unknown").to_string(),
                // Cluster-scoped objects have no involvedObject.namespace; the
                // event itself still lives in one.
                namespace: str_at("/involvedObject/namespace")
                    .or_else(|| str_at("/metadata/namespace"))
                    .unwrap_or("")
                    .to_string(),
                reason: str_at("/reason").unwrap_or("").to_string(),
                message: str_at("/message").unwrap_or("").to_string(),
                event_type: if str_at("/type") == Some("Warning") {
                    EventType::Warning
                } else {
                    EventType::Normal
                },
                count,
                timestamp: event_timestamp(item).to_string(),
            }
        })
        .collect()
}

fn event_str<'a>(item: &'a Value, path: &str) -> Option<&'a str> {
    item.pointer(path).and_then(|v| v.as_str()).filter(|s| !s.is_empty())
}

/// The event's time. Sorting happens here rather than with
/// `--sort-by=.lastTimestamp`: events written through the events.k8s.io API
/// (e.g. the scheduler's FailedScheduling) leave `lastTimestamp` empty and
/// carry their time in `series.lastObservedTime` or `eventTime`, so kubectl
/// would sort them as the oldest and they would be cut off.
fn event_timestamp(item: &Value) -> &str {
    [
        "/lastTimestamp",
        "/series/lastObservedTime",
        "/eventTime",
        "/firstTimestamp",
        "/metadata/creationTimestamp",
    ]
    .iter()
    .find_map(|path| event_str(item, path))
    .unwrap_or("")
}

/// The [`MAX_EVENTS_PER_FETCH`] newest raw events, newest first, filling the
/// cap with Warnings before Normals: incidents and diagnosis are built from
/// Warnings, and in a busy namespace a few minutes of Normal churn (Pulled,
/// Created, Started, ScalingReplicaSet...) would otherwise push out a single
/// older Warning such as FailedScheduling.
pub fn newest_events<'a>(items: impl IntoIterator<Item = &'a Value>) -> Vec<&'a Value> {
    // Parsed, not compared as strings: `eventTime` carries microseconds and
    // `lastTimestamp` does not. Unparsable timestamps sort oldest.
    let (mut warnings, mut normals): (Vec<_>, Vec<_>) = items
        .into_iter()
        .map(|item| (super::timestamp::parse_rfc3339(event_timestamp(item)), item))
        .partition(|(_, item)| event_str(item, "/type") == Some("Warning"));
    warnings.sort_by_key(|(time, _)| std::cmp::Reverse(*time));
    normals.sort_by_key(|(time, _)| std::cmp::Reverse(*time));
    let normal_slots = MAX_EVENTS_PER_FETCH.saturating_sub(warnings.len());
    let mut kept: Vec<_> = warnings
        .into_iter()
        .take(MAX_EVENTS_PER_FETCH)
        .chain(normals.into_iter().take(normal_slots))
        .collect();
    kept.sort_by_key(|(time, _)| std::cmp::Reverse(*time));
    kept.into_iter().map(|(_, item)| item).collect()
}

pub async fn fetch_namespaces() -> Result<Vec<NamespaceSummary>> {
    let (namespace_result, pod_result) = tokio::join!(
        run_cmd("kubectl", &["get", "namespaces", "--no-headers"]),
        run_cmd("kubectl", &["get", "pods", "--all-namespaces", "--no-headers"]),
    );
    let namespace_output = namespace_result?;
    // Users without cluster-wide pod access can still pick a namespace.
    let pod_output = pod_result.unwrap_or_default();

    let pod_counts = namespace_pod_counts(&pod_output);
    let mut namespaces: Vec<NamespaceSummary> = namespace_output
        .lines()
        .filter_map(|line| {
            line.split_whitespace().next().map(|name| NamespaceSummary {
                name: name.to_string(),
                pod_count: pod_counts.get(name).copied().unwrap_or(0),
            })
        })
        .collect();

    namespaces.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(namespaces)
}

fn namespace_pod_counts(output: &str) -> std::collections::HashMap<&str, usize> {
    let mut counts = std::collections::HashMap::new();
    for line in output.lines() {
        if let Some(namespace) = line.split_whitespace().next() {
            *counts.entry(namespace).or_insert(0) += 1;
        }
    }
    counts
}

pub async fn fetch_current_context() -> Result<String> {
    if let Some(context) = context_override() {
        return Ok(context);
    }
    let output = run_cmd("kubectl", &["config", "current-context"]).await?;
    let context = output.trim().to_string();
    if context.is_empty() {
        return Err(KubectlError::with_issue(
            ConnectionIssue {
                kind: ConnectionIssueKind::NoContext,
                namespace: None,
                detail: "No active kubectl context is configured.".to_string(),
            },
            "No active kubectl context is configured.",
        )
        .into());
    }
    Ok(context)
}

/// Names of every context in the kubeconfig, in kubeconfig order.
pub async fn fetch_context_names() -> Result<Vec<String>> {
    let output = run_cmd("kubectl", &["config", "get-contexts", "-o", "name"]).await?;
    Ok(output.lines().map(str::trim).filter(|name| !name.is_empty()).map(str::to_string).collect())
}

pub async fn fetch_current_namespace() -> Result<String> {
    let output = run_cmd(
        "kubectl",
        &["config", "view", "--minify", "-o", "jsonpath={.contexts[0].context.namespace}"],
    )
    .await?;
    let ns = output.trim().to_string();
    if ns.is_empty() {
        Err(KubectlError::with_issue(
            ConnectionIssue {
                kind: ConnectionIssueKind::NamespaceUnavailable,
                namespace: None,
                detail: "No namespace is configured in the current kubectl context.".to_string(),
            },
            "No namespace is configured in the current kubectl context.",
        )
        .into())
    } else {
        Ok(ns)
    }
}

pub fn classify_kubectl_error(err: &anyhow::Error) -> Option<ConnectionIssue> {
    err.downcast_ref::<KubectlError>()
        .and_then(|kubectl_err| kubectl_err.connection_issue().cloned())
}

const NO_CONTEXT_DETAIL: &str = "No active kubectl context is configured. Run `kubectl config use-context <name>` or set KUBECONFIG.";

fn classify_connection_issue(args: &[&str], stderr: &str) -> Option<ConnectionIssue> {
    let stderr = strip_klog_lines(stderr);
    let stderr = stderr.as_str();
    let stderr_lower = stderr.to_ascii_lowercase();

    // Without a context kubectl silently falls back to http://localhost:8080,
    // so a refused connection there almost always means no context is set.
    if stderr_lower.contains("current-context is not set")
        || stderr_lower.contains("no current context")
        || stderr_lower.contains("no context")
        || stderr_lower.contains("localhost:8080 was refused")
    {
        return Some(ConnectionIssue {
            kind: ConnectionIssueKind::NoContext,
            namespace: None,
            detail: NO_CONTEXT_DETAIL.to_string(),
        });
    }

    if stderr_lower.contains("namespace") && stderr_lower.contains("not found") {
        if let Some(namespace) = requested_namespace(args) {
            return Some(ConnectionIssue {
                kind: ConnectionIssueKind::NamespaceUnavailable,
                namespace: Some(namespace),
                detail: stderr_trim_or_default(stderr, "Requested namespace was not found."),
            });
        }
    }

    if stderr_lower.contains("unable to connect to the server")
        || stderr_lower.contains("connection refused")
        || stderr_lower.contains("no such host")
        || stderr_lower.contains("i/o timeout")
        || stderr_lower.contains("timed out")
        || stderr_lower.contains("dial tcp")
        || stderr_lower.contains("certificate")
        || stderr_lower.contains("unauthorized")
    {
        return Some(ConnectionIssue {
            kind: ConnectionIssueKind::Generic,
            namespace: None,
            detail: stderr_trim_or_default(
                stderr,
                "Unable to connect to the Kubernetes API server.",
            ),
        });
    }

    None
}

fn requested_namespace(args: &[&str]) -> Option<String> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if *arg == "-n" || *arg == "--namespace" {
            return iter.next().map(|ns| ns.to_string());
        }
    }
    None
}

/// Drop klog diagnostic lines (e.g. `E1006 21:59:14.025401  32805 memcache.go:265] ...`)
/// that kubectl writes to stderr alongside the real error message.
fn strip_klog_lines(stderr: &str) -> String {
    stderr.lines().filter(|line| !is_klog_line(line.trim_start())).collect::<Vec<_>>().join("\n")
}

fn is_klog_line(line: &str) -> bool {
    let mut chars = line.chars();
    matches!(chars.next(), Some('I' | 'W' | 'E' | 'F'))
        && chars.by_ref().take(4).filter(char::is_ascii_digit).count() == 4
        && chars.next() == Some(' ')
        && line.contains(".go:")
        && line.contains(']')
}

fn stderr_trim_or_default(stderr: &str, default: &str) -> String {
    let trimmed = stderr.trim();
    if trimmed.is_empty() { default.to_string() } else { trimmed.to_string() }
}

pub fn parse_cpu(s: &str) -> u64 {
    if let Some(stripped) = s.strip_suffix('m') {
        stripped.parse().unwrap_or(0)
    } else if let Ok(cores) = s.parse::<f64>() {
        (cores * 1000.0) as u64
    } else {
        0
    }
}

/// Parse a Kubernetes memory quantity (bytes, binary or decimal suffixes,
/// exponent notation, fractions) into MiB.
pub fn parse_memory_mb(s: &str) -> u64 {
    const SUFFIXES: &[(&str, f64)] = &[
        ("Ki", 1024.0),
        ("Mi", 1048576.0),
        ("Gi", 1073741824.0),
        ("Ti", 1099511627776.0),
        ("Pi", 1125899906842624.0),
        ("Ei", 1152921504606846976.0),
        ("k", 1e3),
        ("K", 1e3),
        ("M", 1e6),
        ("G", 1e9),
        ("T", 1e12),
        ("P", 1e15),
        ("E", 1e18),
    ];

    let s = s.trim();
    let (number, multiplier) = SUFFIXES
        .iter()
        .find_map(|(suffix, mult)| s.strip_suffix(suffix).map(|n| (n, *mult)))
        .unwrap_or((s, 1.0));
    let Ok(value) = number.parse::<f64>() else {
        return 0;
    };
    if !value.is_finite() || value <= 0.0 {
        return 0;
    }
    // Round to the nearest MiB; `as` saturates on overflow.
    (value * multiplier / 1048576.0).round() as u64
}

fn metadata_name(item: &Value) -> String {
    item.pointer("/metadata/name").and_then(|v| v.as_str()).unwrap_or("").to_string()
}

fn status_u32(item: &Value, pointer: &str) -> u32 {
    item.pointer(pointer).and_then(|v| v.as_u64()).unwrap_or(0) as u32
}

fn find_condition_reason(item: &Value, condition_type: &str) -> Option<String> {
    item.pointer("/status/conditions").and_then(|v| v.as_array()).and_then(|conditions| {
        conditions.iter().find_map(|condition| {
            if condition.get("type").and_then(|v| v.as_str()) == Some(condition_type) {
                condition.get("reason").and_then(|v| v.as_str()).map(ToString::to_string)
            } else {
                None
            }
        })
    })
}

fn find_condition_status(item: &Value, condition_type: &str) -> Option<ConditionStatus> {
    item.pointer("/status/conditions").and_then(|v| v.as_array()).and_then(|conditions| {
        conditions.iter().find_map(|condition| {
            if condition.get("type").and_then(|v| v.as_str()) == Some(condition_type) {
                Some(parse_condition_status(
                    condition.get("status").and_then(|v| v.as_str()).unwrap_or("Unknown"),
                ))
            } else {
                None
            }
        })
    })
}

fn build_deployment_replicaset_map(replicasets_json: &Value) -> HashMap<String, Vec<String>> {
    let mut map: HashMap<String, Vec<String>> = HashMap::new();

    if let Some(items) = replicasets_json.get("items").and_then(|v| v.as_array()) {
        for item in items {
            let rs_name = metadata_name(item);
            if rs_name.is_empty() {
                continue;
            }

            if let Some(owner_refs) =
                item.pointer("/metadata/ownerReferences").and_then(|v| v.as_array())
            {
                for owner in owner_refs {
                    if owner.get("kind").and_then(|v| v.as_str()) == Some("Deployment") {
                        if let Some(deployment_name) = owner.get("name").and_then(|v| v.as_str()) {
                            map.entry(deployment_name.to_string())
                                .or_default()
                                .push(rs_name.clone());
                        }
                    }
                }
            }
        }
    }

    map
}

fn workload_health(
    unavailable: u32,
    progressing_reason: Option<&str>,
    available_condition: Option<ConditionStatus>,
) -> HealthStatus {
    if unavailable > 0 {
        HealthStatus::Warning
    } else if matches!(progressing_reason, Some("ProgressDeadlineExceeded"))
        || matches!(available_condition, Some(ConditionStatus::False))
    {
        HealthStatus::Critical
    } else {
        HealthStatus::Healthy
    }
}

fn deployment_rollout_status(
    desired: u32,
    ready: u32,
    updated: u32,
    unavailable: u32,
    progressing_reason: Option<&str>,
    available_condition: Option<ConditionStatus>,
) -> String {
    if matches!(progressing_reason, Some("ProgressDeadlineExceeded")) {
        return "deadline exceeded".to_string();
    }
    if desired == 0 {
        return "scaled to zero".to_string();
    }
    if unavailable > 0 {
        return format!("rollout in progress: {ready}/{desired} ready, {unavailable} unavailable");
    }
    if updated < desired {
        return format!("updating replicas: {updated}/{desired} updated");
    }
    if matches!(available_condition, Some(ConditionStatus::False)) {
        return "waiting for available replicas".to_string();
    }
    "rolled out".to_string()
}

fn statefulset_rollout_status(
    desired: u32,
    ready: u32,
    updated: u32,
    current: u32,
    unavailable: u32,
    update_revision: &str,
    current_revision: &str,
) -> String {
    if desired == 0 {
        return "scaled to zero".to_string();
    }
    if unavailable > 0 {
        return format!("rolling update: {ready}/{desired} ready, {unavailable} unavailable");
    }
    if updated < desired {
        return format!("updating pods: {updated}/{desired} updated");
    }
    if !update_revision.is_empty()
        && !current_revision.is_empty()
        && update_revision != current_revision
    {
        return format!("revision shift: {current}/{desired} current");
    }
    "steady".to_string()
}

fn daemonset_rollout_status(
    desired: u32,
    ready: u32,
    available: u32,
    updated: u32,
    unavailable: u32,
) -> String {
    if desired == 0 {
        return "no scheduled pods".to_string();
    }
    if unavailable > 0 {
        return format!("rolling update: {ready}/{desired} ready, {unavailable} unavailable");
    }
    if updated < desired {
        return format!("updating nodes: {updated}/{desired} updated");
    }
    if available < desired {
        return format!("waiting for availability: {available}/{desired}");
    }
    "steady".to_string()
}

fn calculate_age(timestamp: &str) -> String {
    // Try RFC 3339 first, then RFC 2822.
    let parsed = super::timestamp::parse_rfc3339(timestamp)
        .or_else(|| jiff::fmt::rfc2822::DateTimeParser::new().parse_timestamp(timestamp).ok());

    if let Some(t) = parsed {
        let secs = jiff::Timestamp::now().duration_since(t).as_secs().max(0);

        if secs < 60 {
            format!("{secs}s")
        } else if secs < 3600 {
            format!("{}m", secs / 60)
        } else if secs < 86400 {
            format!("{}h", secs / 3600)
        } else {
            format!("{}d", secs / 86400)
        }
    } else {
        "?".to_string()
    }
}

/// Fetch all available kubectl contexts
pub async fn fetch_contexts() -> Result<Vec<String>, KubectlError> {
    let output = run_cmd("kubectl", &["config", "get-contexts", "-o", "name"]).await?;
    Ok(output.lines().map(|s| s.trim().to_string()).collect())
}

#[cfg(test)]
mod tests {
    use super::{
        attach_workload_events, build_node_metrics, classify_connection_issue, collect_cronjobs,
        collect_hpas, collect_ingresses, collect_jobs, collect_pdbs, collect_pvcs,
        collect_services, context_override, deployment_rollout_status, derive_node_status,
        derive_pod_status, effective_pod_cpu_resources, effective_pod_memory_resources,
        ensure_readonly_kubectl_args, expand_all_namespaces, extract_container_info,
        fetch_current_context, inherit_context, namespace_pod_counts, parse_cpu, parse_events,
        parse_memory_mb, parse_pod, parse_top_pod_metrics, parse_workload_resource_result,
        requested_namespace, with_context, workload_health,
    };
    use crate::data::models::{
        ClusterEvent, ConditionStatus, ConnectionIssueKind, EventType, HealthStatus,
        MAX_EVENTS_PER_FETCH, WorkloadKind, WorkloadSummary,
    };
    use serde_json::json;
    use std::collections::HashMap;

    #[test]
    fn allows_readonly_kubectl_commands() {
        assert!(ensure_readonly_kubectl_args("kubectl", &["get", "pods"]).is_ok());
        assert!(ensure_readonly_kubectl_args("kubectl", &["top", "nodes"]).is_ok());
        assert!(ensure_readonly_kubectl_args("kubectl", &["logs", "pod-1", "-f"]).is_ok());
        assert!(ensure_readonly_kubectl_args("kubectl", &["config", "view"]).is_ok());
        assert!(
            ensure_readonly_kubectl_args("kubectl", &["config", "get-contexts", "-o", "name"])
                .is_ok()
        );
    }

    #[tokio::test]
    async fn context_override_is_scoped_to_the_task() {
        assert_eq!(context_override(), None);
        let inside = with_context("prod-eastus".to_string(), async {
            (
                context_override(),
                fetch_current_context().await.expect("override short-circuits kubectl"),
            )
        })
        .await;
        assert_eq!(inside.0.as_deref(), Some("prod-eastus"));
        assert_eq!(inside.1, "prod-eastus");
        assert_eq!(context_override(), None);
    }

    #[test]
    fn all_namespaces_sentinel_expands_to_flag() {
        assert_eq!(
            expand_all_namespaces(&["get", "pods", "-n", "*", "-o", "json"]),
            vec!["get", "pods", "--all-namespaces", "-o", "json"]
        );
        assert_eq!(
            expand_all_namespaces(&["get", "pods", "-n", "default"]),
            vec!["get", "pods", "-n", "default"]
        );
    }

    #[test]
    fn top_pod_metrics_handle_namespace_column() {
        let single = parse_top_pod_metrics("api-1 120m 300Mi\n", false);
        assert_eq!(single.get("api-1"), Some(&(120, 300)));

        let all = parse_top_pod_metrics("payments api-1 120m 300Mi\nweb api-1 5m 10Mi\n", true);
        assert_eq!(all.get("payments/api-1"), Some(&(120, 300)));
        assert_eq!(all.get("web/api-1"), Some(&(5, 10)));
    }

    #[test]
    fn completed_and_evicted_pods_are_not_critical() {
        assert_eq!(
            derive_pod_status(0, "Succeeded", None, false, false, false),
            HealthStatus::Healthy
        );
        assert_eq!(
            derive_pod_status(0, "Failed", Some("Evicted"), false, false, false),
            HealthStatus::Warning
        );
        assert_eq!(
            derive_pod_status(0, "Failed", None, false, false, false),
            HealthStatus::Critical
        );
    }

    #[tokio::test]
    async fn inherit_context_carries_override_into_spawned_tasks() {
        let spawned = with_context("staging".to_string(), async {
            tokio::spawn(inherit_context(async { context_override() }))
                .await
                .expect("task should finish")
        })
        .await;
        assert_eq!(spawned.as_deref(), Some("staging"));
    }

    #[test]
    fn rejects_mutating_or_unknown_kubectl_commands() {
        assert!(ensure_readonly_kubectl_args("kubectl", &["delete", "pod", "x"]).is_err());
        assert!(ensure_readonly_kubectl_args("kubectl", &["apply", "-f", "x.yaml"]).is_err());
        assert!(ensure_readonly_kubectl_args("kubectl", &["config", "set-context", "x"]).is_err());
        assert!(ensure_readonly_kubectl_args("bash", &["-lc", "kubectl get pods"]).is_err());
    }

    #[test]
    fn secret_listings_that_could_carry_data_are_rejected() {
        let rejected: &[&[&str]] = &[
            &["get", "secrets", "-o", "json"],
            &["get", "secret", "-o=yaml"],
            &["get", "secret/db", "--output", "json"],
            &["get", "secrets/db", "--output=yaml"],
            &["get", "secrets", "-A", "-ojson"],
            &["get", "secrets", "-Aoyaml"],
            &["get", "-o", "json", "secrets"],
            &["get", "-n", "prod", "Secrets", "-o", "json"],
            &["get", "secrets.v1.", "--all-namespaces", "-o", "json"],
            &["get", "pods,secrets", "-o", "json"],
            &["get", "secrets", "-o", "jsonpath={.items[*].data}"],
            &["get", "secrets", "-o", "jsonpath-file=x"],
            &["get", "secrets", "-o", "go-template={{.data}}"],
            &["get", "secrets", "-o", "template", "--template={{.data}}"],
            &["get", "secrets", "--template", "{{.data}}"],
            &["get", "secrets", "-o", "custom-columns=D:.data"],
            &["get", "secrets", "-o", "custom-columns=D:.stringData.password"],
            &["get", "secrets", "-o", "custom-columns=N:.metadata.name,D:.data.tls"],
            &["get", "secrets", "-o", "custom-columns=A:.metadata.annotations"],
            &["get", "secrets", "-o", "custom-columns=A:..data"],
            &["get", "secrets", "-o", "custom-columns=A:{.metadata.name}{.data}"],
            &["get", "secrets", "-o", "custom-columns-file=x"],
            &["get", "secrets", "--sort-by", ".metadata.name"],
            &["get", "secrets", "--server-print=false"],
            &["get", "-f", "secret.yaml", "-o", "json"],
        ];
        for args in rejected {
            assert!(ensure_readonly_kubectl_args("kubectl", args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn metadata_only_secret_listings_are_allowed() {
        let allowed: &[&[&str]] = &[
            &["get", "secrets", "--all-namespaces", "-l", "owner=helm", "-L", "status"],
            &["get", "secrets", "-A", "--show-labels", "--no-headers"],
            &["get", "secrets", "-n", "prod", "-o", "wide"],
            &[
                "get",
                "secrets",
                "-o",
                "custom-columns=NS:.metadata.namespace,S:.metadata.labels.status",
            ],
            // A namespace or selector that merely contains the word is not a Secret.
            &["get", "pods", "-n", "secrets", "-o", "json"],
            &["get", "externalsecrets.external-secrets.io", "-o", "json"],
        ];
        for args in allowed {
            assert!(ensure_readonly_kubectl_args("kubectl", args).is_ok(), "{args:?}");
        }
    }

    #[test]
    fn workload_resource_failures_are_reported_with_kind() {
        let command_error =
            parse_workload_resource_result("Jobs", Err(anyhow::anyhow!("forbidden")))
                .expect_err("kubectl error should be reported");
        let parse_error =
            parse_workload_resource_result("Jobs", Ok::<String, anyhow::Error>("{".to_string()))
                .expect_err("invalid JSON should be reported");

        assert!(command_error.contains("Jobs: forbidden"));
        assert!(parse_error.contains("Jobs: invalid JSON"));
    }

    #[test]
    fn deployment_rollout_status_reports_progress_and_deadline_exceeded() {
        assert_eq!(
            deployment_rollout_status(5, 4, 5, 1, None, None),
            "rollout in progress: 4/5 ready, 1 unavailable"
        );
        assert_eq!(
            deployment_rollout_status(5, 2, 2, 3, Some("ProgressDeadlineExceeded"), None,),
            "deadline exceeded"
        );
    }

    #[test]
    fn attach_workload_events_includes_deployment_replicaset_events() {
        let mut workloads = vec![WorkloadSummary {
            kind: WorkloadKind::Deployment,
            name: "api".to_string(),
            namespace: "default".to_string(),
            summary: "ready 2/3  avail 2".to_string(),
            details: vec![("Rollout".to_string(), "rollout in progress".to_string())],
            status: HealthStatus::Warning,
            recent_events: vec![],
            related_event_targets: vec![
                ("Deployment".to_string(), "api".to_string()),
                ("ReplicaSet".to_string(), "api-5d9c7".to_string()),
            ],
        }];

        let events = vec![
            ClusterEvent {
                namespace: "default".to_string(),
                kind: "ReplicaSet".to_string(),
                name: "api-5d9c7".to_string(),
                reason: "SuccessfulCreate".to_string(),
                message: "Created pod: api-abc".to_string(),
                event_type: EventType::Normal,
                count: 1,
                timestamp: "2026-03-09T10:00:00Z".to_string(),
            },
            ClusterEvent {
                namespace: "default".to_string(),
                kind: "Pod".to_string(),
                name: "api-abc".to_string(),
                reason: "Started".to_string(),
                message: "Started container".to_string(),
                event_type: EventType::Normal,
                count: 1,
                timestamp: "2026-03-09T09:59:00Z".to_string(),
            },
        ];

        attach_workload_events(&mut workloads, &events);

        assert_eq!(workloads[0].recent_events.len(), 1);
        assert_eq!(workloads[0].recent_events[0].kind, "ReplicaSet");
    }

    #[test]
    fn workload_health_marks_unavailable_workloads_warning() {
        assert_eq!(workload_health(1, None, None), HealthStatus::Warning);
        assert_eq!(
            workload_health(0, Some("ProgressDeadlineExceeded"), None),
            HealthStatus::Critical
        );
    }

    #[test]
    fn collectors_add_each_non_controller_workload_kind() {
        let mut workloads = Vec::new();
        collect_jobs(
            &json!({"items":[{"metadata":{"name":"backup"},"spec":{"completions":1},"status":{"succeeded":1}}]}),
            "default",
            &mut workloads,
        );
        collect_cronjobs(
            &json!({"items":[{"metadata":{"name":"nightly"},"spec":{"schedule":"0 0 * * *"}}]}),
            "default",
            &mut workloads,
        );
        collect_hpas(
            &json!({"items":[{"metadata":{"name":"api"},"spec":{"minReplicas":2,"maxReplicas":10,"scaleTargetRef":{"kind":"Deployment","name":"api"}},"status":{"currentReplicas":3,"desiredReplicas":4}}]}),
            "default",
            &mut workloads,
        );
        collect_pdbs(
            &json!({"items":[{"metadata":{"name":"api"},"status":{"currentHealthy":3,"desiredHealthy":2,"expectedPods":3,"disruptionsAllowed":1}}]}),
            "default",
            &mut workloads,
        );
        collect_services(
            &json!({"items":[{"metadata":{"name":"api"},"spec":{"type":"ClusterIP","clusterIP":"10.0.0.1","ports":[{"port":80,"targetPort":8080}]}}]}),
            "default",
            &mut workloads,
        );
        collect_ingresses(
            &json!({"items":[{"metadata":{"name":"api"},"spec":{"rules":[{"host":"api.example.com"}]},"status":{"loadBalancer":{"ingress":[{"ip":"203.0.113.1"}]}}}]}),
            "default",
            &mut workloads,
        );
        collect_pvcs(
            &json!({"items":[{"metadata":{"name":"data"},"spec":{"storageClassName":"standard","resources":{"requests":{"storage":"10Gi"}}},"status":{"phase":"Bound","capacity":{"storage":"10Gi"}}}]}),
            "default",
            &mut workloads,
        );

        assert_eq!(
            workloads.iter().map(|workload| workload.kind).collect::<Vec<_>>(),
            vec![
                WorkloadKind::Job,
                WorkloadKind::CronJob,
                WorkloadKind::HorizontalPodAutoscaler,
                WorkloadKind::PodDisruptionBudget,
                WorkloadKind::Service,
                WorkloadKind::Ingress,
                WorkloadKind::PersistentVolumeClaim,
            ]
        );
    }

    #[test]
    fn non_controller_collectors_derive_unhealthy_statuses() {
        let mut workloads = Vec::new();
        collect_jobs(
            &json!({"items":[{"metadata":{"name":"failed"},"status":{"conditions":[{"type":"Failed","status":"True"}]}}]}),
            "default",
            &mut workloads,
        );
        collect_pdbs(
            &json!({"items":[{"metadata":{"name":"blocked"},"status":{"currentHealthy":1,"desiredHealthy":2}}]}),
            "default",
            &mut workloads,
        );
        collect_pvcs(
            &json!({"items":[{"metadata":{"name":"lost"},"status":{"phase":"Lost"}}]}),
            "default",
            &mut workloads,
        );

        assert_eq!(
            workloads.iter().map(|workload| workload.status.clone()).collect::<Vec<_>>(),
            vec![HealthStatus::Critical, HealthStatus::Warning, HealthStatus::Critical,]
        );
    }

    #[test]
    fn pod_resources_use_max_of_init_containers_not_sum() {
        let app_containers = vec![json!({
            "resources": {
                "requests": { "cpu": "300m", "memory": "256Mi" },
                "limits": { "cpu": "600m", "memory": "512Mi" }
            }
        })];
        let init_containers = vec![
            json!({
                "resources": {
                    "requests": { "cpu": "500m", "memory": "1Gi" },
                    "limits": { "cpu": "700m", "memory": "1Gi" }
                }
            }),
            json!({
                "resources": {
                    "requests": { "cpu": "200m", "memory": "128Mi" },
                    "limits": { "cpu": "300m", "memory": "256Mi" }
                }
            }),
        ];

        assert_eq!(
            effective_pod_cpu_resources(Some(&app_containers), Some(&init_containers)),
            (500, 700)
        );
        assert_eq!(
            effective_pod_memory_resources(Some(&app_containers), Some(&init_containers)),
            (1024, 1024)
        );
    }

    #[test]
    fn kubectl_command_disables_user_kuberc() {
        let command = super::kubectl_command();
        let env: Vec<_> = command.as_std().get_envs().collect();
        assert!(env.contains(&(
            std::ffi::OsStr::new("KUBECTL_KUBERC"),
            Some(std::ffi::OsStr::new("false"))
        )));
    }

    #[test]
    fn native_sidecars_add_to_app_resources_and_to_later_init_containers() {
        let sidecar = json!({
            "name": "proxy", "restartPolicy": "Always",
            "resources": { "requests": { "cpu": "300m", "memory": "256Mi" } }
        });
        let migrate = json!({
            "name": "migrate",
            "resources": { "requests": { "cpu": "500m", "memory": "128Mi" } }
        });
        let app = vec![json!({
            "name": "app", "resources": { "requests": { "cpu": "400m", "memory": "512Mi" } }
        })];

        // App phase: app + sidecar = 700m; init phase: migrate + sidecar = 800m.
        let init = vec![sidecar.clone(), migrate.clone()];
        assert_eq!(effective_pod_cpu_resources(Some(&app), Some(&init)), (800, 0));
        assert_eq!(effective_pod_memory_resources(Some(&app), Some(&init)), (768, 0));

        // A regular init container that runs before the sidecar starts does not
        // add it: max(migrate 500m, app + sidecar 700m).
        let init = vec![migrate, sidecar];
        assert_eq!(effective_pod_cpu_resources(Some(&app), Some(&init)), (700, 0));
    }

    #[test]
    fn parse_pod_resolves_owners_to_their_workload() {
        let owned = |kind: &str, name: &str, hash: Option<&str>| {
            let mut labels = serde_json::Map::new();
            if let Some(hash) = hash {
                labels.insert("pod-template-hash".to_string(), json!(hash));
            }
            json!({
                "metadata": {
                    "name": "p", "labels": labels,
                    "ownerReferences": [{ "kind": kind, "name": name, "controller": true }]
                },
                "status": { "phase": "Running" }
            })
        };
        let owner = |item: serde_json::Value| {
            parse_pod(&item, "default", &HashMap::new()).owner.map(|o| (o.kind, o.name))
        };

        assert_eq!(
            owner(owned("ReplicaSet", "web-api-6d4f9c8b7", Some("6d4f9c8b7"))),
            Some(("Deployment".to_string(), "web-api".to_string()))
        );
        // A ReplicaSet that does not follow the Deployment naming stays as is.
        assert_eq!(
            owner(owned("ReplicaSet", "standalone", None)),
            Some(("ReplicaSet".to_string(), "standalone".to_string()))
        );
        assert_eq!(
            owner(owned("StatefulSet", "db", None)),
            Some(("StatefulSet".to_string(), "db".to_string()))
        );
        assert_eq!(owner(json!({ "metadata": { "name": "bare" } })), None);
    }

    #[test]
    fn parse_pod_flags_a_current_oom_kill_after_an_earlier_error() {
        let item = json!({
            "metadata": { "name": "job-run" },
            "spec": { "containers": [{ "name": "worker" }] },
            "status": {
                "phase": "Failed",
                "containerStatuses": [{
                    "name": "worker", "ready": false, "restartCount": 1,
                    "state": { "terminated": { "reason": "OOMKilled", "exitCode": 137 } },
                    "lastState": { "terminated": { "reason": "Error", "exitCode": 1 } }
                }]
            }
        });

        assert!(parse_pod(&item, "default", &HashMap::new()).oom_killed);
    }

    #[test]
    fn parse_pod_records_whether_kubectl_top_measured_it() {
        let item = json!({ "metadata": { "name": "web" }, "status": { "phase": "Running" } });
        let measured = HashMap::from([("web".to_string(), (5, 0))]);

        assert!(!parse_pod(&item, "default", &HashMap::new()).metrics_available);
        let pod = parse_pod(&item, "default", &measured);
        assert!(pod.metrics_available);
        assert_eq!((pod.cpu_millicores, pod.memory_mb), (5, 0));
    }

    #[test]
    fn running_limits_cover_app_containers_and_sidecars_only() {
        let item = json!({
            "metadata": { "name": "web" },
            "spec": {
                "initContainers": [
                    { "name": "migrate",
                      "resources": { "limits": { "cpu": "2", "memory": "2Gi" } } },
                    { "name": "proxy", "restartPolicy": "Always",
                      "resources": { "limits": { "cpu": "100m", "memory": "64Mi" } } }
                ],
                "containers": [
                    { "name": "app", "resources": { "limits": { "cpu": "200m", "memory": "256Mi" } } },
                    { "name": "logger", "resources": { "limits": { "memory": "32Mi" } } }
                ]
            },
            "status": { "phase": "Running" }
        });

        let pod = parse_pod(&item, "default", &HashMap::new());

        // The finished init container's 2-CPU limit dominates the effective
        // pod limit but does not bound the running pod.
        assert_eq!(pod.cpu_limit_millicores, 2000);
        // `logger` has no CPU limit, so the running pod's CPU is unbounded.
        assert_eq!(pod.running_limits.cpu_millicores, None);
        assert_eq!(pod.running_limits.memory_mb, Some(256 + 32 + 64));
    }

    #[test]
    fn parse_pod_tracks_sidecars_like_app_containers() {
        let item = json!({
            "metadata": { "name": "web", "namespace": "prod" },
            "spec": {
                "initContainers": [
                    { "name": "migrate" },
                    { "name": "proxy", "restartPolicy": "Always",
                      "resources": { "limits": { "memory": "64Mi" } } }
                ],
                "containers": [{ "name": "app" }]
            },
            "status": {
                "phase": "Running",
                "initContainerStatuses": [
                    { "name": "migrate", "ready": true, "restartCount": 0,
                      "state": { "terminated": { "reason": "Completed", "exitCode": 0 } } },
                    { "name": "proxy", "ready": false, "restartCount": 4,
                      "state": { "waiting": { "reason": "CrashLoopBackOff" } },
                      "lastState": { "terminated": { "reason": "OOMKilled", "exitCode": 137 } } }
                ],
                "containerStatuses": [
                    { "name": "app", "ready": true, "restartCount": 1,
                      "state": { "running": {} } }
                ]
            }
        });

        let pod = parse_pod(&item, "prod", &HashMap::new());

        assert_eq!(pod.init_containers.len(), 1);
        assert_eq!(pod.init_containers[0].name, "migrate");
        assert_eq!(pod.sidecar_containers.len(), 1);
        assert_eq!(pod.sidecar_containers[0].memory_limit_mb, 64);
        // No `started` field and not running: not started.
        assert!(!pod.sidecar_containers[0].started);
        // No `started` field but running: treated as started.
        assert!(pod.containers[0].started);
        assert_eq!(pod.restarts, 5);
        assert_eq!((pod.ready_containers, pod.total_containers), (1, 2));
        assert!(!pod.is_ready);
        assert!(pod.crash_looping);
        assert!(pod.oom_killed);
        assert_eq!(pod.status, HealthStatus::Critical);
    }

    #[test]
    fn includes_nodes_without_top_metrics() {
        let info_json = json!({
            "items": [{
                "metadata": { "name": "node-a" },
                "spec": { "unschedulable": false },
                "status": {
                    "allocatable": { "memory": "2048Mi" },
                    "capacity": { "cpu": "2", "memory": "4096Mi" },
                    "conditions": [
                        { "type": "Ready", "status": "False" }
                    ]
                }
            }]
        });

        let nodes =
            build_node_metrics("", info_json["items"].as_array().into_iter().flatten(), None);

        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].name, "node-a");
        assert!(!nodes[0].ready);
        assert_eq!(nodes[0].status, HealthStatus::Critical);
    }

    #[test]
    fn node_pool_filter_matches_provider_labels() {
        let info_json = json!({
            "items": [
                {
                    "metadata": {
                        "name": "aks-node",
                        "labels": { "kubernetes.azure.com/agentpool": "system" }
                    }
                },
                {
                    "metadata": {
                        "name": "gke-node",
                        "labels": { "cloud.google.com/gke-nodepool": "workers" }
                    }
                },
                {
                    "metadata": {
                        "name": "eks-node",
                        "labels": { "eks.amazonaws.com/nodegroup": "workers" }
                    }
                },
                {
                    "metadata": {
                        "name": "karpenter-node",
                        "labels": { "karpenter.sh/nodepool": "workers" }
                    }
                },
                {
                    "metadata": {
                        "name": "capi-node",
                        "labels": { "cluster.x-k8s.io/deployment-name": "workers" }
                    }
                },
                {
                    "metadata": {
                        "name": "kops-node",
                        "labels": { "kops.k8s.io/instancegroup": "workers" }
                    }
                }
            ]
        });

        let nodes = build_node_metrics(
            "",
            info_json["items"].as_array().into_iter().flatten(),
            Some("workers"),
        );

        assert_eq!(
            nodes.iter().map(|node| node.name.as_str()).collect::<Vec<_>>(),
            vec!["gke-node", "eks-node", "karpenter-node", "capi-node", "kops-node"]
        );
    }

    #[test]
    fn node_pool_filter_excludes_nodes_without_matching_label() {
        let info_json = json!({
            "items": [{
                "metadata": {
                    "name": "node-a",
                    "labels": { "kubernetes.io/hostname": "node-a" }
                }
            }]
        });

        assert!(
            build_node_metrics(
                "",
                info_json["items"].as_array().into_iter().flatten(),
                Some("workers")
            )
            .is_empty()
        );
    }

    #[test]
    fn absent_node_pool_filter_preserves_all_nodes() {
        let info_json = json!({
            "items": [
                { "metadata": { "name": "node-a" } },
                { "metadata": { "name": "node-b" } }
            ]
        });

        assert_eq!(
            build_node_metrics("", info_json["items"].as_array().into_iter().flatten(), None).len(),
            2
        );
    }

    #[test]
    fn derived_statuses_reflect_runtime_health_not_just_memory() {
        assert_eq!(derive_node_status(10, false, 0), HealthStatus::Critical);
        assert_eq!(
            derive_pod_status(10, "Running", None, false, false, false),
            HealthStatus::Critical
        );
        assert_eq!(
            derive_pod_status(10, "Pending", None, true, false, false),
            HealthStatus::Warning
        );
        assert_eq!(
            derive_pod_status(10, "Running", None, true, false, false),
            HealthStatus::Healthy
        );
        // Pending pods are never container-ready; they should still be Warning.
        assert_eq!(
            derive_pod_status(10, "Pending", None, false, false, false),
            HealthStatus::Warning
        );
        // Completed Job pods have terminated (not ready) containers.
        assert_eq!(
            derive_pod_status(10, "Succeeded", None, false, false, false),
            HealthStatus::Healthy
        );
        assert_eq!(ConditionStatus::True.as_str(), "True");
    }

    #[test]
    fn parse_cpu_variants() {
        assert_eq!(parse_cpu("500m"), 500);
        assert_eq!(parse_cpu("2"), 2000);
        assert_eq!(parse_cpu("1.5"), 1500);
        assert_eq!(parse_cpu(""), 0);
        assert_eq!(parse_cpu("abc"), 0);
    }

    #[test]
    fn parse_events_orders_events_api_events_by_their_real_time() {
        // The scheduler writes through events.k8s.io: no lastTimestamp, time in
        // eventTime/series. kubectl --sort-by=.lastTimestamp put these first.
        let json = serde_json::json!({"items": [
            {"involvedObject": {"kind": "Pod", "name": "web"}, "reason": "FailedScheduling",
             "message": "0/1 nodes are available: 1 Insufficient memory.", "type": "Warning",
             "lastTimestamp": null, "eventTime": "2026-10-14T06:40:00.000000Z",
             "series": {"count": 9, "lastObservedTime": "2026-10-14T06:50:00.000000Z"}},
            {"involvedObject": {"kind": "Pod", "name": "api"}, "reason": "Pulled",
             "message": "pulled", "type": "Normal", "count": 1,
             "lastTimestamp": "2026-10-14T06:45:00Z"},
            {"involvedObject": {"kind": "Pod", "name": "old"}, "reason": "Scheduled",
             "message": "assigned", "type": "Normal", "lastTimestamp": null,
             "eventTime": "2026-10-14T06:00:00.000000Z"}
        ]});

        let events = parse_events(&json);

        let names: Vec<&str> = events.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["web", "api", "old"]);
        assert_eq!(events[0].count, 9);
        assert_eq!(events[0].timestamp, "2026-10-14T06:50:00.000000Z");
    }

    #[test]
    fn parse_events_reads_the_namespace_of_the_involved_object() {
        let events = parse_events(&serde_json::json!({"items": [
            {"metadata": {"namespace": "other"}, "lastTimestamp": "2026-10-14T00:00:02Z",
             "involvedObject": {"kind": "Pod", "name": "a", "namespace": "payments"}},
            {"metadata": {"namespace": "default"}, "lastTimestamp": "2026-10-14T00:00:01Z",
             "involvedObject": {"kind": "Node", "name": "n"}}
        ]}));
        let namespaces: Vec<&str> = events.iter().map(|e| e.namespace.as_str()).collect();
        assert_eq!(namespaces, ["payments", "default"]);
    }

    #[test]
    fn parse_events_keeps_an_older_warning_over_newer_normal_events() {
        let mut items = vec![serde_json::json!({
            "involvedObject": {"kind": "Pod", "name": "stuck"}, "reason": "FailedScheduling",
            "message": "0/1 nodes are available", "type": "Warning",
            "eventTime": "2026-10-14T06:00:00.000000Z"
        })];
        for i in 0..MAX_EVENTS_PER_FETCH + 20 {
            items.push(serde_json::json!({
                "involvedObject": {"kind": "Pod", "name": format!("web-{i}")}, "reason": "Pulled",
                "message": "pulled", "type": "Normal", "lastTimestamp": "2026-10-14T06:05:00Z"
            }));
        }

        let events = parse_events(&serde_json::json!({ "items": items }));

        assert_eq!(events.len(), MAX_EVENTS_PER_FETCH);
        assert_eq!(events.last().map(|e| e.reason.as_str()), Some("FailedScheduling"));
    }

    #[test]
    fn extract_container_info_reads_each_containers_own_memory_limit() {
        let spec = serde_json::json!([
            {"name": "app", "resources": {"limits": {"memory": "512Mi"}}},
            {"name": "proxy"}
        ]);
        let statuses = serde_json::json!([
            {"name": "app", "ready": true, "restartCount": 0, "state": {"running": {}}},
            {"name": "proxy", "ready": false, "restartCount": 2,
             "state": {"waiting": {"reason": "CrashLoopBackOff"}},
             "lastState": {"terminated": {"reason": "OOMKilled", "exitCode": 137}}}
        ]);

        let containers = extract_container_info(statuses.as_array(), spec.as_array());

        assert_eq!(containers[0].memory_limit_mb, 512);
        assert_eq!(containers[1].memory_limit_mb, 0);
        assert_eq!(containers[1].last_termination_reason.as_deref(), Some("OOMKilled"));
    }

    #[test]
    fn parse_memory_mb_variants() {
        assert_eq!(parse_memory_mb("512Mi"), 512);
        assert_eq!(parse_memory_mb("2Gi"), 2048);
        assert_eq!(parse_memory_mb("1024Ki"), 1);
        // Decimal suffixes are powers of 10, not 2.
        assert_eq!(parse_memory_mb("512M"), 488);
        assert_eq!(parse_memory_mb("2G"), 1907);
        assert_eq!(parse_memory_mb("1Ti"), 1024 * 1024);
        assert_eq!(parse_memory_mb("1.5Gi"), 1536);
        assert_eq!(parse_memory_mb("500k"), 0);
        assert_eq!(parse_memory_mb("129e6"), 123);
        // A bare number is bytes.
        assert_eq!(parse_memory_mb("134217728"), 128);
        assert_eq!(parse_memory_mb(""), 0);
        assert_eq!(parse_memory_mb("abc"), 0);
    }

    #[test]
    fn classify_connection_issue_detects_context_and_namespace() {
        let issue = classify_connection_issue(
            &["get", "pods", "-n", "missing"],
            "Error from server (NotFound): namespaces \"missing\" not found",
        );
        assert!(issue.is_some());
        let issue = issue.unwrap();
        assert_eq!(issue.kind, ConnectionIssueKind::NamespaceUnavailable);
        assert_eq!(issue.namespace, Some("missing".to_string()));

        let issue = classify_connection_issue(
            &["config", "current-context"],
            "error: current-context is not set",
        );
        assert_eq!(issue.unwrap().kind, ConnectionIssueKind::NoContext);
    }

    #[test]
    fn classify_connection_issue_treats_localhost_fallback_as_no_context() {
        let stderr = "E1006 22:05:59.691208   43870 memcache.go:265] \"Unhandled Error\" err=\"couldn't get current server API group list: Get \\\"http://localhost:8080/api?timeout=32s\\\": dial tcp [::1]:8080: connect: connection refused\"\n\
E1006 22:05:59.691751   43870 memcache.go:265] \"Unhandled Error\" err=\"couldn't get current server API group list\"\n\
The connection to the server localhost:8080 was refused - did you specify the right host or port?";

        let issue = classify_connection_issue(&["get", "pods", "-n", "default"], stderr).unwrap();

        assert_eq!(issue.kind, ConnectionIssueKind::NoContext);
        assert!(!issue.detail.contains("memcache.go"));
    }

    #[test]
    fn classify_connection_issue_strips_klog_noise_from_detail() {
        let stderr = "E1006 22:05:59.691208   43870 memcache.go:265] \"Unhandled Error\" err=\"dial tcp 10.0.0.1:443: i/o timeout\"\n\
Unable to connect to the server: dial tcp 10.0.0.1:443: i/o timeout";

        let issue = classify_connection_issue(&["get", "pods"], stderr).unwrap();

        assert_eq!(issue.kind, ConnectionIssueKind::Generic);
        assert_eq!(
            issue.detail,
            "Unable to connect to the server: dial tcp 10.0.0.1:443: i/o timeout"
        );
    }

    #[test]
    fn requested_namespace_extracts_flag() {
        assert_eq!(
            requested_namespace(&["get", "pods", "-n", "default"]),
            Some("default".to_string())
        );
        assert_eq!(
            requested_namespace(&["get", "pods", "--namespace", "kube-system"]),
            Some("kube-system".to_string())
        );
        assert_eq!(requested_namespace(&["get", "pods"]), None);
    }

    #[test]
    fn namespace_pod_counts_groups_pods_by_namespace() {
        let output = "default api-7d9f9f6b4c-abcde 1/1 Running 0 1m\nkube-system coredns-abcde 1/1 Running 0 1m\ndefault worker-abcde 1/1 Running 0 1m";

        let counts = namespace_pod_counts(output);

        assert_eq!(counts.get("default"), Some(&2));
        assert_eq!(counts.get("kube-system"), Some(&1));
    }
}
