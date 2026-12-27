use std::time::Instant;

/// Memory/CPU percentage at which a resource is considered under pressure.
/// Used for health score penalties and percentage cell coloring.
pub const RESOURCE_PRESSURE_PCT: u8 = 85;

/// Namespace value meaning "every namespace" (`kubectl --all-namespaces`).
/// `*` can never be a real namespace name.
pub const ALL_NAMESPACES: &str = "*";

/// Health score grade boundaries (score out of 100).
/// Also used by `HealthStatus::from_pct` for percentage-to-status mapping.
pub const GRADE_A_THRESHOLD: u8 = 90;
pub const GRADE_B_THRESHOLD: u8 = 75;
pub const GRADE_C_THRESHOLD: u8 = 60;
pub const GRADE_D_THRESHOLD: u8 = 45;

// Retention limits. These bound in-memory buffers that would otherwise grow for
// the lifetime of the process. Collected here so the ceilings are visible in one
// place rather than scattered as literals across the data, event, and UI layers.

/// Per-pod CPU/memory samples retained for sparkline history.
pub const MAX_HISTORY_SAMPLES: usize = 20;

/// Namespaces (keyed by context+namespace) whose events are cached to survive a
/// failed refresh.
pub const MAX_EVENT_CACHE_ENTRIES: usize = 20;

/// Lines retained in the pod log buffer while streaming. The oldest are dropped
/// once this is exceeded.
pub const MAX_LOG_BUFFER_LINES: usize = 1000;

/// Most recent cluster events parsed from a single `kubectl get events` result.
pub const MAX_EVENTS_PER_FETCH: usize = 50;

/// A namespace and the total number of pods currently present in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamespaceSummary {
    pub name: String,
    pub pod_count: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub enum HealthStatus {
    Critical,
    Warning,
    Elevated,
    Healthy,
}

impl HealthStatus {
    pub fn from_pct(pct: u8) -> Self {
        // Critical matches the pressure threshold used for health penalties and
        // red usage cells; lower bands follow the grade boundaries.
        if pct >= RESOURCE_PRESSURE_PCT {
            Self::Critical
        } else if pct >= GRADE_B_THRESHOLD {
            Self::Warning
        } else if pct >= GRADE_C_THRESHOLD {
            Self::Elevated
        } else {
            Self::Healthy
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConditionStatus {
    True,
    False,
    Unknown,
}

impl ConditionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::True => "True",
            Self::False => "False",
            Self::Unknown => "Unknown",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct NodeConditions {
    pub ready: ConditionStatus,
    pub memory_pressure: ConditionStatus,
    pub disk_pressure: ConditionStatus,
    pub pid_pressure: ConditionStatus,
    pub network_unavailable: ConditionStatus,
}

#[derive(Debug, Clone)]
pub struct NodeMetric {
    pub name: String,
    pub cpu_millicores: u64,
    pub memory_mb: u64,
    pub memory_total_mb: u64,
    pub memory_pct: u8,
    pub cpu_pct: u8,
    pub status: HealthStatus,
    pub cpu_capacity: u64,
    pub memory_capacity_mb: u64,
    pub unhealthy_conditions: u8,
    pub ready: bool,
    pub conditions: NodeConditions,
    pub cordoned: bool,
    pub draining: bool,
    pub node_info: Option<NodeInfo>,
}

#[derive(Debug, Clone)]
pub struct NodeInfo {
    pub kernel_version: String,
    pub os_image: String,
    pub container_runtime: String,
    pub kubelet_version: String,
    pub architecture: String,
    pub operating_system: String,
    /// Parsed from kubectl node info but not yet displayed in the UI.
    #[allow(dead_code)]
    pub kernel: String,
}

#[derive(Debug, Clone)]
pub struct ContainerInfo {
    pub name: String,
    pub ready: bool,
    pub restart_count: u32,
    pub state: String,
    pub last_termination_reason: Option<String>,
    pub last_exit_code: Option<i32>,
    /// This container's own memory limit in MB; 0 when none is set.
    pub memory_limit_mb: u64,
    /// Whether the kubelet considers the container started (its startup probe,
    /// if any, has passed). A native sidecar must start, not become ready,
    /// before the containers after it run.
    pub started: bool,
}

/// The workload that owns a pod. A ReplicaSet owner is resolved to its
/// Deployment when the pod-template-hash label shows the usual naming.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PodOwner {
    pub kind: String,
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct PodInfo {
    pub uid: String,
    pub name: String,
    pub namespace: String,
    pub phase: String,
    pub restarts: u32,
    pub age: String,
    pub cpu_millicores: u64,
    pub cpu_request_millicores: u64,
    pub cpu_limit_millicores: u64,
    pub memory_mb: u64,
    pub memory_request_mb: u64,
    pub memory_limit_mb: u64,
    #[allow(dead_code)]
    pub memory_request_pct: u8,
    pub memory_pct: u8,
    #[allow(dead_code)]
    pub cpu_request_pct: u8,
    pub cpu_pct: u8,
    pub status: HealthStatus,
    #[allow(dead_code)]
    pub ready_containers: u32,
    #[allow(dead_code)]
    pub total_containers: u32,
    pub is_ready: bool,
    pub crash_looping: bool,
    pub oom_killed: bool,
    pub node_name: Option<String>,
    pub containers: Vec<ContainerInfo>,
    /// `status.reason`, e.g. `Evicted`, `NodeLost`, `Shutdown`.
    pub status_reason: Option<String>,
    /// Regular init container statuses, kept apart so app-container views are
    /// unchanged.
    pub init_containers: Vec<ContainerInfo>,
    /// Native sidecars: init containers with `restartPolicy: Always`, which
    /// keep running alongside the app containers.
    pub sidecar_containers: Vec<ContainerInfo>,
    /// Controlling owner from ownerReferences; None for a bare pod.
    pub owner: Option<PodOwner>,
    /// Whether `kubectl top` reported usage for this pod. When false,
    /// `cpu_millicores` and `memory_mb` are 0 because nothing was measured.
    pub metrics_available: bool,
    /// Limits of the containers that run for the pod's life.
    pub running_limits: RunningLimits,
}

/// Combined limits of the app containers and native sidecars (regular init
/// containers have finished by then). A resource is None when any of those
/// containers has no limit for it, since the pod as a whole is then unbounded.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunningLimits {
    pub cpu_millicores: Option<u64>,
    pub memory_mb: Option<u64>,
}

impl PodInfo {
    /// Finished Job/CronJob pod.
    pub fn is_completed(&self) -> bool {
        self.phase == "Succeeded"
    }

    /// Evicted pod left behind as a record; its replacement runs elsewhere.
    pub fn is_evicted(&self) -> bool {
        self.phase == "Failed" && self.status_reason.as_deref() == Some("Evicted")
    }

    /// App containers followed by native sidecars: everything that runs for the
    /// pod's life (regular init containers excluded).
    pub fn running_containers(&self) -> impl Iterator<Item = &ContainerInfo> {
        self.containers.iter().chain(&self.sidecar_containers)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WorkloadKind {
    Deployment,
    StatefulSet,
    DaemonSet,
    Job,
    CronJob,
    HorizontalPodAutoscaler,
    PodDisruptionBudget,
    Service,
    Ingress,
    PersistentVolumeClaim,
    /// A cluster-scoped object or configured custom resource that failed a
    /// health check. Only failing ones are listed; the real kind lives in
    /// `related_event_targets` and `details`.
    Resource,
}

impl WorkloadKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Deployment => "Deployment",
            Self::StatefulSet => "StatefulSet",
            Self::DaemonSet => "DaemonSet",
            Self::Job => "Job",
            Self::CronJob => "CronJob",
            Self::HorizontalPodAutoscaler => "HorizontalPodAutoscaler",
            Self::PodDisruptionBudget => "PodDisruptionBudget",
            Self::Service => "Service",
            Self::Ingress => "Ingress",
            Self::PersistentVolumeClaim => "PersistentVolumeClaim",
            Self::Resource => "Resource",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Deployment => "Deploy",
            Self::StatefulSet => "Sts",
            Self::DaemonSet => "Ds",
            Self::Job => "Job",
            Self::CronJob => "Cron",
            Self::HorizontalPodAutoscaler => "HPA",
            Self::PodDisruptionBudget => "PDB",
            Self::Service => "Svc",
            Self::Ingress => "Ing",
            Self::PersistentVolumeClaim => "PVC",
            Self::Resource => "Res",
        }
    }
}

#[derive(Debug, Clone)]
pub struct WorkloadSummary {
    pub kind: WorkloadKind,
    pub name: String,
    pub namespace: String,
    pub summary: String,
    pub details: Vec<(String, String)>,
    pub status: HealthStatus,
    pub recent_events: Vec<ClusterEvent>,
    pub related_event_targets: Vec<(String, String)>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ResourceUsageSummary {
    pub pod_count: usize,
    pub cpu_usage_millicores: u64,
    pub cpu_request_millicores: u64,
    pub cpu_limit_millicores: u64,
    pub memory_usage_mb: u64,
    pub memory_request_mb: u64,
    pub memory_limit_mb: u64,
}

/// Historical memory samples per pod, intended for sparkline rendering.
/// Currently only exercised in tests; the UI uses in-memory vecs in AppState instead.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct PodHistory {
    pub name: String,
    pub namespace: String,
    pub memory_samples: std::collections::VecDeque<u8>,
}

#[allow(dead_code)]
impl PodHistory {
    pub fn new(name: String, namespace: String) -> Self {
        Self { name, namespace, memory_samples: std::collections::VecDeque::new() }
    }

    pub fn add_sample(&mut self, memory_pct: u8, max_samples: usize) {
        self.memory_samples.push_back(memory_pct);
        if self.memory_samples.len() > max_samples {
            self.memory_samples.pop_front();
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum EventType {
    Warning,
    Normal,
}

#[derive(Debug, Clone)]
pub struct ClusterEvent {
    pub kind: String,
    pub name: String,
    /// Namespace of the object the event is about; empty when unknown.
    pub namespace: String,
    pub reason: String,
    pub message: String,
    pub event_type: EventType,
    pub count: u32,
    pub timestamp: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum IncidentSeverity {
    Critical,
    Warning,
    Elevated,
}

impl IncidentSeverity {
    pub fn rank(self) -> u8 {
        match self {
            Self::Critical => 3,
            Self::Warning => 2,
            Self::Elevated => 1,
        }
    }

    #[allow(dead_code)]
    pub fn label(self) -> &'static str {
        match self {
            Self::Critical => "critical",
            Self::Warning => "warning",
            Self::Elevated => "elevated",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum IncidentTarget {
    Pod {
        pod_name: String,
    },
    Node {
        node_name: String,
    },
    Workload {
        kind: String,
        name: String,
    },
    Container {
        pod_name: String,
        container_name: String,
    },
    /// A failing cluster-scoped object or custom resource; see
    /// [`ResourceProblem`]. Kept apart from `Workload` so it never drives
    /// the name-based pod focus.
    Resource {
        kind: String,
        name: String,
        namespace: Option<String>,
    },
}

impl IncidentTarget {
    pub fn display_label(&self) -> String {
        match self {
            Self::Pod { pod_name } => format!("Pod/{pod_name}"),
            Self::Node { node_name } => format!("Node/{node_name}"),
            Self::Workload { kind, name } => format!("{kind}/{name}"),
            Self::Container { pod_name, container_name } => {
                format!("Pod/{pod_name}/{container_name}")
            }
            Self::Resource { kind, name, namespace: Some(namespace) } => {
                format!("{kind}/{namespace}/{name}")
            }
            Self::Resource { kind, name, namespace: None } => format!("{kind}/{name}"),
        }
    }

    pub fn pod_name(&self) -> Option<&str> {
        match self {
            Self::Pod { pod_name } | Self::Container { pod_name, .. } => Some(pod_name),
            _ => None,
        }
    }

    pub fn node_name(&self) -> Option<&str> {
        match self {
            Self::Node { node_name } => Some(node_name),
            _ => None,
        }
    }

    pub fn workload_key(&self) -> Option<(&str, &str)> {
        match self {
            Self::Workload { kind, name } => Some((kind, name)),
            _ => None,
        }
    }

    /// `(kind, name, namespace)` of a [`Self::Resource`] target.
    pub fn resource_key(&self) -> Option<(&str, &str, Option<&str>)> {
        match self {
            Self::Resource { kind, name, namespace } => Some((kind, name, namespace.as_deref())),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct IncidentBucket {
    pub reason: String,
    pub severity: IncidentSeverity,
    pub occurrences: u32,
    pub targets: Vec<IncidentTarget>,
    pub affected_resources: Vec<String>,
    pub latest_timestamp: String,
    pub sample_message: Option<String>,
}

/// A cluster-scoped object (APIService, PersistentVolume, Namespace) or a
/// configured custom resource that is failing its health check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceProblem {
    pub kind: String,
    pub name: String,
    /// `None` for cluster-scoped objects.
    pub namespace: Option<String>,
    /// Incident bucket reason, e.g. `APIServiceUnavailable`.
    pub reason: String,
    pub severity: IncidentSeverity,
    pub message: String,
}

/// Everything the health score and incident queue are derived from.
#[derive(Debug, Clone, Copy)]
pub struct ClusterSignals<'a> {
    pub nodes: &'a [NodeMetric],
    pub pods: &'a [PodInfo],
    pub events: &'a [ClusterEvent],
    pub resource_problems: &'a [ResourceProblem],
}

impl<'a> ClusterSignals<'a> {
    pub fn new(nodes: &'a [NodeMetric], pods: &'a [PodInfo], events: &'a [ClusterEvent]) -> Self {
        Self { nodes, pods, events, resource_problems: &[] }
    }

    pub fn with_problems(self, resource_problems: &'a [ResourceProblem]) -> Self {
        Self { resource_problems, ..self }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionIssueKind {
    KubectlMissing,
    NoContext,
    NamespaceUnavailable,
    Generic,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionIssue {
    pub kind: ConnectionIssueKind,
    pub namespace: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct HealthScore {
    pub score: u8,
    pub grade: char,
    pub critical_nodes: u32,
    pub critical_pods: u32,
    pub total_restarts: u32,
}

/// How complete a snapshot is, so a UI can flag scores computed from
/// partial data instead of presenting them as the whole picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataCoverage {
    /// `kubectl top` returned usage (false without metrics-server).
    pub metrics_available: bool,
    /// Nodes could be listed (false when RBAC forbids cluster-scoped reads).
    pub nodes_visible: bool,
}

impl Default for DataCoverage {
    fn default() -> Self {
        Self { metrics_available: true, nodes_visible: true }
    }
}

impl DataCoverage {
    pub fn is_complete(&self) -> bool {
        self.metrics_available && self.nodes_visible
    }
}

#[derive(Debug, Clone)]
pub struct ClusterSnapshot {
    pub nodes: Vec<NodeMetric>,
    pub workloads: Vec<WorkloadSummary>,
    pub pods: Vec<PodInfo>,
    pub events: Vec<ClusterEvent>,
    pub incident_buckets: Vec<IncidentBucket>,
    pub health: HealthScore,
    pub fetched_at: Instant,
    pub error: Option<String>,
    pub context_name: Option<String>,
    pub coverage: DataCoverage,
    pub resource_problems: Vec<ResourceProblem>,
    /// True when this snapshot carries a fresh `kubectl top` sample. Watch
    /// updates between polls reuse the previous sample, so per-sample history
    /// (sparklines, score trends) should only advance when this is set.
    pub metrics_sampled: bool,
}
