//! Deploy verification: decide whether a Deployment, StatefulSet or DaemonSet
//! rollout is healthy (`cluster verify`, MCP `verify_rollout`).
//!
//! The rules live in [`Verifier`], a state machine over parsed `kubectl get`
//! output that needs no cluster and is unit-tested directly. [`verify`] is the
//! thin polling loop around it. Every cluster read goes through the read-only
//! kubectl wrapper in [`collector`](crate::data::collector).

use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::Value;
use tokio::time::Instant;

use crate::data::collector::{
    build_events, build_pods, context_override, list_events, list_items, newest_events, run_cmd,
};
use crate::data::diagnosis::{PodFinding, diagnose_pod_from};
use crate::data::incidents::canonical_event_reason;
use crate::data::models::{ClusterEvent, ContainerInfo, IncidentSeverity, PodInfo};

/// Time between two polls of the workload.
const POLL_INTERVAL: Duration = Duration::from_secs(3);
/// Consecutive failed polls after which verification gives up.
const MAX_POLL_FAILURES: u32 = 5;
/// Upper bound for `--timeout` and `--settle`.
const MAX_DURATION: Duration = Duration::from_secs(24 * 60 * 60);

/// Exit code for a healthy rollout.
pub const EXIT_HEALTHY: u8 = 0;
/// Exit code for a rollout that failed or regressed.
pub const EXIT_FAILED: u8 = 1;
/// Exit code for a rollout that did not finish (or cannot be verified) in time.
pub const EXIT_TIMEOUT: u8 = 2;
/// Exit code for usage and kubectl errors.
pub const EXIT_ERROR: u8 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetKind {
    Deployment,
    StatefulSet,
    DaemonSet,
}

impl TargetKind {
    /// The lowercase resource name kubectl accepts.
    pub fn resource(self) -> &'static str {
        match self {
            Self::Deployment => "deployment",
            Self::StatefulSet => "statefulset",
            Self::DaemonSet => "daemonset",
        }
    }

    /// The API `kind`, as found in ownerReferences and events.
    pub fn api_kind(self) -> &'static str {
        match self {
            Self::Deployment => "Deployment",
            Self::StatefulSet => "StatefulSet",
            Self::DaemonSet => "DaemonSet",
        }
    }
}

/// The workload named on the command line, e.g. `deploy/api`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkloadRef {
    pub kind: TargetKind,
    pub name: String,
}

impl WorkloadRef {
    pub fn new(kind: &str, name: &str) -> Result<Self, String> {
        let kind = match kind.to_ascii_lowercase().as_str() {
            "deploy" | "deployment" => TargetKind::Deployment,
            "sts" | "statefulset" => TargetKind::StatefulSet,
            "ds" | "daemonset" => TargetKind::DaemonSet,
            other => {
                return Err(format!(
                    "unsupported kind '{other}' (use deploy|deployment, sts|statefulset or \
                     ds|daemonset)"
                ));
            }
        };
        validate_object_name(name)?;
        Ok(Self { kind, name: name.to_string() })
    }
}

impl FromStr for WorkloadRef {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (kind, name) = value
            .split_once('/')
            .ok_or_else(|| format!("expected <kind>/<name>, such as deploy/api, got '{value}'"))?;
        Self::new(kind, name)
    }
}

/// Reject anything that is not a Kubernetes object name, so a name or namespace
/// can never be read by kubectl as a flag.
pub fn validate_object_name(name: &str) -> Result<(), String> {
    let valid_char = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "-.".contains(c);
    let starts_well = name.starts_with(|c: char| c.is_ascii_alphanumeric());
    if starts_well && name.len() <= 253 && name.chars().all(valid_char) {
        Ok(())
    } else {
        Err(format!("'{name}' is not a valid Kubernetes object name"))
    }
}

/// Parse `90s`, `5m`, `1h30m` or a plain number of seconds.
pub fn parse_duration(value: &str) -> Result<Duration, String> {
    let invalid = || format!("invalid duration '{value}' (use e.g. 90s, 5m or 1h30m)");
    let mut total: u64 = 0;
    let mut digits = String::new();
    for c in value.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        let unit = match c {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            _ => return Err(invalid()),
        };
        let amount: u64 = digits.parse().map_err(|_| invalid())?;
        total = amount.checked_mul(unit).and_then(|s| total.checked_add(s)).ok_or_else(invalid)?;
        digits.clear();
    }
    if !digits.is_empty() {
        // A bare number is seconds; digits trailing a unit (`1m30`) are not.
        if digits.len() != value.len() {
            return Err(invalid());
        }
        total = digits.parse().map_err(|_| invalid())?;
    } else if value.is_empty() {
        return Err(invalid());
    }
    let duration = Duration::from_secs(total);
    if duration > MAX_DURATION {
        return Err(format!("duration '{value}' is longer than 24h"));
    }
    Ok(duration)
}

/// Least severe finding that fails the verification.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum FailOn {
    Warning,
    #[default]
    Critical,
}

impl FailOn {
    fn fails(self, severity: IncidentSeverity) -> bool {
        match self {
            Self::Critical => severity == IncidentSeverity::Critical,
            Self::Warning => severity.rank() >= IncidentSeverity::Warning.rank(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct VerifyOptions {
    pub target: WorkloadRef,
    pub namespace: String,
    /// How long the rollout may take to complete.
    pub timeout: Duration,
    /// How long new pods are watched after the rollout completes.
    pub settle: Duration,
    pub fail_on: FailOn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Healthy,
    Failed,
    Timeout,
}

impl Verdict {
    pub fn exit_code(self) -> u8 {
        match self {
            Self::Healthy => EXIT_HEALTHY,
            Self::Failed => EXIT_FAILED,
            Self::Timeout => EXIT_TIMEOUT,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Change<T> {
    pub from: T,
    pub to: T,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Replicas {
    pub desired: u64,
    pub updated: u64,
    pub ready: u64,
    pub available: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VerifyFinding {
    /// `critical`, `warning` or `elevated`.
    pub severity: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pod: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    pub reason: String,
    pub cause: String,
    /// A read-only kubectl command to dig further.
    pub next_command: String,
    #[serde(skip)]
    pub level: IncidentSeverity,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WarningEvent {
    pub severity: &'static str,
    pub kind: String,
    pub name: String,
    pub reason: String,
    pub message: String,
    pub count: u32,
    pub timestamp: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VerifyReport {
    /// `deployment/name`, `statefulset/name` or `daemonset/name`.
    pub workload: String,
    pub namespace: String,
    pub verdict: Verdict,
    pub exit_code: u8,
    /// One sentence saying why the verdict was reached.
    pub summary: String,
    /// Previous and verified revision numbers.
    pub revision: Change<Option<u64>>,
    /// Container images of those revisions (app containers and native sidecars).
    pub images: Change<Vec<String>>,
    pub replicas: Replicas,
    pub duration_secs: u64,
    pub findings: Vec<VerifyFinding>,
    pub new_warning_events: Vec<WarningEvent>,
}

/// The `kubectl get -o json` results one poll works from.
#[derive(Debug, Clone, Default)]
pub struct RolloutSnapshot {
    /// The Deployment, StatefulSet or DaemonSet itself.
    pub workload: Value,
    /// Pods matching its selector.
    pub pods: Vec<Value>,
    /// ReplicaSets (Deployment) or ControllerRevisions (the others).
    pub revisions: Vec<Value>,
    /// Events of the namespace.
    pub events: Vec<Value>,
}

/// What one poll of the [`Verifier`] concluded.
#[derive(Debug)]
pub enum Step {
    /// Not decided yet; a one-line description of where the rollout stands.
    Continue(String),
    Done(Box<VerifyReport>),
}

#[derive(Debug, PartialEq, Eq)]
enum RolloutStatus {
    Paused,
    /// The controller has not processed the latest spec, so its status and
    /// revisions still describe the previous one.
    NotObserved,
    Unverifiable(String),
    DeadlineExceeded(String),
    Progressing(String),
    Complete,
}

/// The snapshot, interpreted.
struct Analysis {
    status: RolloutStatus,
    generation: u64,
    replicas: Replicas,
    /// Every pod of the workload.
    pods: Vec<PodState>,
    revision: Change<Option<u64>>,
    images: Change<Vec<String>>,
    /// Name of the current ReplicaSet (Deployments only).
    replica_set: Option<String>,
}

struct PodState {
    info: PodInfo,
    /// Belongs to the revision being rolled out.
    new: bool,
    terminating: bool,
}

impl PodState {
    /// Finished or evicted pods are records, not replicas.
    fn terminal(&self) -> bool {
        matches!(self.info.phase.as_str(), "Succeeded" | "Failed")
    }

    /// A pod of the new revision that is supposed to be serving.
    fn is_candidate(&self) -> bool {
        self.new && !self.terminating && !self.terminal()
    }
}

struct Settle {
    since: Duration,
    generation: u64,
    restarts: HashMap<String, u32>,
}

/// Applies the verification rules to successive snapshots.
pub struct Verifier {
    options: VerifyOptions,
    /// Restart counts and Warning events (id -> count) seen by the first poll.
    baseline: Option<(HashMap<String, u32>, HashMap<String, u64>)>,
    settle: Option<Settle>,
    last: Option<RolloutSnapshot>,
}

impl Verifier {
    pub fn new(options: VerifyOptions) -> Self {
        Self { options, baseline: None, settle: None, last: None }
    }

    /// Evaluate the snapshot taken `elapsed` after verification started.
    pub fn observe(&mut self, snapshot: RolloutSnapshot, elapsed: Duration) -> Step {
        let analysis = self.analyze(&snapshot);
        if self.baseline.is_none() {
            let restarts =
                analysis.pods.iter().map(|p| (p.info.uid.clone(), p.info.restarts)).collect();
            let events = self
                .warning_events(&snapshot, &analysis, false)
                .iter()
                .map(|e| (event_id(e), event_count(e)))
                .collect();
            self.baseline = Some((restarts, events));
        }
        let step = self.decide(&snapshot, &analysis, elapsed);
        self.last = Some(snapshot);
        step
    }

    /// The report for a run that ends without a new snapshot (the last polls
    /// failed or the deadline passed during one).
    pub fn timed_out(&mut self, elapsed: Duration) -> Option<VerifyReport> {
        let snapshot = self.last.take()?;
        let analysis = self.analyze(&snapshot);
        let findings = self.unready_findings(&snapshot, &analysis, None);
        let summary = "Timed out before the rollout could be confirmed".to_string();
        Some(self.report(&snapshot, &analysis, Verdict::Timeout, summary, findings, elapsed))
    }

    fn decide(&mut self, snapshot: &RolloutSnapshot, a: &Analysis, elapsed: Duration) -> Step {
        let done = |v: &Self, verdict, summary: String, findings| {
            Step::Done(Box::new(v.report(snapshot, a, verdict, summary, findings, elapsed)))
        };

        if a.status == RolloutStatus::Paused {
            let summary = "The rollout is paused, so it cannot complete".to_string();
            return done(self, Verdict::Timeout, summary, Vec::new());
        }

        // Before the controller observes the spec, the "new" pods are still the
        // previous ones (which may be broken: that is often why one deploys).
        if a.status != RolloutStatus::NotObserved {
            let fatal = self.fatal_findings(snapshot, a);
            if !fatal.is_empty() {
                let summary = format!("New pods are failing: {}", fatal[0].reason);
                return done(self, Verdict::Failed, summary, fatal);
            }
        }

        match &a.status {
            RolloutStatus::DeadlineExceeded(message) => {
                let mut findings = vec![self.workload_finding(
                    IncidentSeverity::Critical,
                    "ProgressDeadlineExceeded",
                    message.clone(),
                )];
                findings.extend(self.unready_findings(snapshot, a, None));
                let summary = "The Deployment exceeded its progress deadline".to_string();
                return done(self, Verdict::Failed, summary, findings);
            }
            RolloutStatus::Unverifiable(why) => {
                let findings = vec![self.workload_finding(
                    IncidentSeverity::Warning,
                    "Unverifiable",
                    why.clone(),
                )];
                let summary = format!("Cannot be verified automatically: {why}");
                return done(self, Verdict::Timeout, summary, findings);
            }
            _ => {}
        }

        // A spec change (including a scale) restarts the settle window.
        if self.settle.as_ref().is_some_and(|s| s.generation != a.generation) {
            self.settle = None;
        }

        if self.settle.is_none() {
            if a.status == RolloutStatus::Complete && elapsed <= self.options.timeout {
                let restarts = a
                    .pods
                    .iter()
                    .filter(|p| p.new)
                    .map(|p| (p.info.uid.clone(), p.info.restarts))
                    .collect();
                self.settle = Some(Settle { since: elapsed, generation: a.generation, restarts });
            } else if elapsed >= self.options.timeout {
                let findings = self.unready_findings(snapshot, a, None);
                let summary =
                    format!("Timed out, still progressing: {}", progress_text(&a.status, a));
                return done(self, Verdict::Timeout, summary, findings);
            } else {
                return Step::Continue(progress_text(&a.status, a));
            }
        }

        let Some(settle) = &self.settle else {
            return Step::Continue(progress_text(&a.status, a));
        };
        let restarted = self.restart_findings(snapshot, a, &settle.restarts);
        if !restarted.is_empty() {
            let summary = "Restarts increased during the settle window".to_string();
            return done(self, Verdict::Failed, summary, restarted);
        }
        let watched = elapsed.saturating_sub(settle.since);
        if watched < self.options.settle {
            let ready = a.pods.iter().filter(|p| p.is_candidate() && p.info.is_ready).count();
            return Step::Continue(format!(
                "rolled out, settling {}s/{}s: {ready}/{} new pods ready",
                watched.as_secs(),
                self.options.settle.as_secs(),
                a.replicas.desired,
            ));
        }
        self.conclude(snapshot, a, elapsed)
    }

    /// The verdict at the end of the settle window.
    fn conclude(&self, snapshot: &RolloutSnapshot, a: &Analysis, elapsed: Duration) -> Step {
        let mut findings = self.unready_findings(snapshot, a, Some(IncidentSeverity::Critical));
        if findings.is_empty() && a.status != RolloutStatus::Complete {
            findings.push(self.workload_finding(
                IncidentSeverity::Critical,
                "RolloutRegressed",
                progress_text(&a.status, a),
            ));
        }
        let start = self.baseline.as_ref().map(|(restarts, _)| restarts);
        if let (Some(start), Some(settle)) = (start, &self.settle) {
            for pod in a.pods.iter().filter(|p| p.new) {
                let before = start.get(&pod.info.uid).copied().unwrap_or(0);
                let after = settle.restarts.get(&pod.info.uid).copied().unwrap_or(0);
                if after > before {
                    let mut finding = self.pod_finding(snapshot, &pod.info, None);
                    finding.level = IncidentSeverity::Warning;
                    finding.severity = finding.level.label();
                    finding.reason = "RestartsDuringRollout".to_string();
                    findings.push(finding);
                }
            }
        }
        let mut report =
            self.report(snapshot, a, Verdict::Healthy, String::new(), findings, elapsed);
        let failing: Vec<&str> = report
            .findings
            .iter()
            .filter(|f| self.options.fail_on.fails(f.level))
            .map(|f| f.reason.as_str())
            .collect();
        report.summary = if let Some(reason) = failing.first() {
            report.verdict = Verdict::Failed;
            format!("{} failing finding(s), first: {reason}", failing.len())
        } else {
            format!("Rolled out and stayed healthy for {}s", self.options.settle.as_secs())
        };
        report.exit_code = report.verdict.exit_code();
        Step::Done(Box::new(report))
    }

    fn analyze(&self, snapshot: &RolloutSnapshot) -> Analysis {
        let kind = self.options.target.kind;
        let workload = &snapshot.workload;
        let uid = str_at(workload, "/metadata/uid");
        let generation = num(workload, "/metadata/generation");
        let observed = num(workload, "/status/observedGeneration") >= generation;

        let owned: Vec<&Value> = snapshot.revisions.iter().filter(|r| owned_by(r, uid)).collect();
        let number = |r: &Value| match kind {
            TargetKind::Deployment => r
                .pointer("/metadata/annotations/deployment.kubernetes.io~1revision")
                .and_then(Value::as_str)
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            _ => num(r, "/revision"),
        };
        let newest = owned.iter().copied().max_by_key(|r| number(r));
        let current = match kind {
            TargetKind::Deployment => {
                let wanted = number(workload);
                owned.iter().copied().find(|r| number(r) == wanted).or(newest)
            }
            TargetKind::StatefulSet => {
                let wanted = str_at(workload, "/status/updateRevision");
                owned.iter().copied().find(|r| str_at(r, "/metadata/name") == wanted).or(newest)
            }
            TargetKind::DaemonSet => newest,
        };
        let previous = current.and_then(|current| {
            owned.iter().copied().filter(|r| number(r) < number(current)).max_by_key(|r| number(r))
        });

        // The pod label identifying the new revision.
        let (label, wanted) = match kind {
            TargetKind::Deployment => (
                "pod-template-hash",
                current.map_or("", |r| str_at(r, "/metadata/labels/pod-template-hash")),
            ),
            TargetKind::StatefulSet => {
                ("controller-revision-hash", str_at(workload, "/status/updateRevision"))
            }
            TargetKind::DaemonSet => (
                "controller-revision-hash",
                current.map_or("", |r| str_at(r, "/metadata/labels/controller-revision-hash")),
            ),
        };
        let parsed = build_pods(&snapshot.pods, "", &self.options.namespace);
        let pods: Vec<PodState> = snapshot
            .pods
            .iter()
            .zip(parsed)
            .filter(|(_, info)| {
                info.owner.as_ref().is_some_and(|o| {
                    o.kind == kind.api_kind() && o.name == self.options.target.name
                })
            })
            .map(|(raw, info)| PodState {
                new: !wanted.is_empty()
                    && raw
                        .pointer("/metadata/labels")
                        .and_then(|l| l.get(label))
                        .and_then(Value::as_str)
                        == Some(wanted),
                terminating: raw.pointer("/metadata/deletionTimestamp").is_some(),
                info,
            })
            .collect();

        let replicas = replicas(kind, workload);
        let status = rollout_status(kind, workload, observed, replicas, &pods);
        let template_images = |r: &Value| match kind {
            TargetKind::Deployment => images(r.pointer("/spec/template")),
            _ => images(r.pointer("/data/spec/template")),
        };
        Analysis {
            status,
            generation,
            replicas,
            revision: Change { from: previous.map(number), to: current.map(number) },
            images: Change {
                from: previous.map(template_images).unwrap_or_default(),
                to: images(workload.pointer("/spec/template")),
            },
            replica_set: current
                .filter(|_| kind == TargetKind::Deployment)
                .map(|r| str_at(r, "/metadata/name").to_string()),
            pods,
        }
    }

    /// Raw Warning events about the workload: its pods (only the new ones when
    /// `new_only`), the current ReplicaSet and the workload object itself.
    fn warning_events<'a>(
        &self,
        snapshot: &'a RolloutSnapshot,
        a: &Analysis,
        new_only: bool,
    ) -> Vec<&'a Value> {
        let pods: HashSet<&str> =
            a.pods.iter().filter(|p| p.new || !new_only).map(|p| p.info.name.as_str()).collect();
        snapshot
            .events
            .iter()
            .filter(|e| str_at(e, "/type") == "Warning")
            .filter(|e| {
                let name = str_at(e, "/involvedObject/name");
                match str_at(e, "/involvedObject/kind") {
                    "Pod" => pods.contains(name),
                    "ReplicaSet" => a.replica_set.as_deref() == Some(name),
                    kind => {
                        kind == self.options.target.kind.api_kind()
                            && name == self.options.target.name
                    }
                }
            })
            .collect()
    }

    /// Warning events that appeared, or recurred, since the first poll.
    fn new_events(&self, snapshot: &RolloutSnapshot, a: &Analysis) -> Vec<ClusterEvent> {
        if a.status == RolloutStatus::NotObserved {
            return Vec::new();
        }
        let fresh = self.warning_events(snapshot, a, true).into_iter().filter(|e| {
            self.baseline
                .as_ref()
                .and_then(|(_, events)| events.get(&event_id(e)))
                .is_none_or(|&count| event_count(e) > count)
        });
        build_events(newest_events(fresh))
    }

    /// Diagnosis of one pod; `container` picks the finding about it.
    fn pod_finding(
        &self,
        snapshot: &RolloutSnapshot,
        pod: &PodInfo,
        container: Option<&str>,
    ) -> VerifyFinding {
        let events = build_events(newest_events(snapshot.events.iter().filter(|e| {
            str_at(e, "/involvedObject/kind") == "Pod"
                && str_at(e, "/involvedObject/name") == pod.name
        })));
        let diagnoses = diagnose_pod_from(pod, &events, &[]);
        let top: Option<&PodFinding> = container
            .and_then(|name| diagnoses.iter().find(|f| f.issue.contains(&format!(" {name} "))))
            .or_else(|| diagnoses.first());
        let level = top.map_or(IncidentSeverity::Warning, |f| f.severity);
        VerifyFinding {
            severity: level.label(),
            pod: Some(pod.name.clone()),
            container: container.map(str::to_string),
            reason: top.map_or_else(|| "NotReady".to_string(), |f| f.issue.clone()),
            cause: top
                .map_or_else(|| "The pod is not ready yet".to_string(), |f| f.likely_cause.clone()),
            next_command: with_context_flag(top.map_or_else(
                || format!("kubectl describe pod {} -n {}", pod.name, pod.namespace),
                |f| f.next_command.clone(),
            )),
            level,
        }
    }

    /// New pods in a state that will not fix itself in time.
    fn fatal_findings(&self, snapshot: &RolloutSnapshot, a: &Analysis) -> Vec<VerifyFinding> {
        a.pods
            .iter()
            .filter(|p| p.is_candidate())
            .filter_map(|p| {
                let (container, reason) = fatal_state(&p.info)?;
                let mut finding = self.pod_finding(snapshot, &p.info, Some(&container));
                finding.level = IncidentSeverity::Critical;
                finding.severity = finding.level.label();
                finding.reason = reason;
                Some(finding)
            })
            .collect()
    }

    /// The top diagnosis of every new pod that is not ready. `level` overrides
    /// the diagnosed severity.
    fn unready_findings(
        &self,
        snapshot: &RolloutSnapshot,
        a: &Analysis,
        level: Option<IncidentSeverity>,
    ) -> Vec<VerifyFinding> {
        if a.status == RolloutStatus::NotObserved {
            return Vec::new();
        }
        a.pods
            .iter()
            .filter(|p| p.is_candidate() && !p.info.is_ready)
            .map(|p| {
                let mut finding = self.pod_finding(snapshot, &p.info, None);
                if let Some(level) = level {
                    finding.level = level;
                    finding.severity = level.label();
                    finding.reason = "NotReady".to_string();
                }
                finding
            })
            .collect()
    }

    fn restart_findings(
        &self,
        snapshot: &RolloutSnapshot,
        a: &Analysis,
        before: &HashMap<String, u32>,
    ) -> Vec<VerifyFinding> {
        a.pods
            .iter()
            .filter(|p| p.new)
            .filter(|p| p.info.restarts > before.get(&p.info.uid).copied().unwrap_or(0))
            .map(|p| {
                let container = p
                    .info
                    .running_containers()
                    .max_by_key(|c| c.restart_count)
                    .map(|c| c.name.clone());
                let mut finding = self.pod_finding(snapshot, &p.info, container.as_deref());
                finding.level = IncidentSeverity::Critical;
                finding.severity = finding.level.label();
                finding.reason = "RestartsIncreased".to_string();
                finding
            })
            .collect()
    }

    fn workload_finding(
        &self,
        level: IncidentSeverity,
        reason: &str,
        cause: String,
    ) -> VerifyFinding {
        let VerifyOptions { target, namespace, .. } = &self.options;
        VerifyFinding {
            severity: level.label(),
            pod: None,
            container: None,
            reason: reason.to_string(),
            cause,
            next_command: with_context_flag(format!(
                "kubectl describe {} {} -n {namespace}",
                target.kind.resource(),
                target.name
            )),
            level,
        }
    }

    fn report(
        &self,
        snapshot: &RolloutSnapshot,
        a: &Analysis,
        verdict: Verdict,
        summary: String,
        mut findings: Vec<VerifyFinding>,
        elapsed: Duration,
    ) -> VerifyReport {
        let mut new_warning_events = Vec::new();
        for event in self.new_events(snapshot, a) {
            let Some((reason, level)) = canonical_event_reason(&event) else {
                continue;
            };
            let pod = (event.kind == "Pod").then(|| event.name.clone());
            // One line per problem: skip what an equal or worse finding covers.
            let covered = findings.iter().any(|f| {
                f.pod == pod && (f.reason == reason || (pod.is_some() && f.level <= level))
            });
            if !covered && level.rank() >= IncidentSeverity::Warning.rank() {
                findings.push(VerifyFinding {
                    severity: level.label(),
                    pod,
                    container: None,
                    reason: reason.to_string(),
                    cause: event.message.clone(),
                    next_command: with_context_flag(format!(
                        "kubectl get events -n {} --field-selector involvedObject.name={}",
                        self.options.namespace, event.name
                    )),
                    level,
                });
            }
            new_warning_events.push(WarningEvent {
                severity: level.label(),
                kind: event.kind,
                name: event.name,
                reason: event.reason,
                message: event.message,
                count: event.count,
                timestamp: event.timestamp,
            });
        }
        findings.sort_by_key(|f| f.level);
        let target = &self.options.target;
        VerifyReport {
            workload: format!("{}/{}", target.kind.resource(), target.name),
            namespace: self.options.namespace.clone(),
            verdict,
            exit_code: verdict.exit_code(),
            summary,
            revision: a.revision.clone(),
            images: a.images.clone(),
            replicas: a.replicas,
            duration_secs: elapsed.as_secs(),
            findings,
            new_warning_events,
        }
    }
}

/// The first container in a state that fails the rollout outright.
fn fatal_state(pod: &PodInfo) -> Option<(String, String)> {
    let running = pod.running_containers().map(|c| (c, false));
    let init = pod.init_containers.iter().map(|c| (c, true));
    init.chain(running).find_map(|(container, is_init): (&ContainerInfo, bool)| {
        // A completed init container's lastState describes an earlier attempt.
        if is_init && container.state == "Terminated (Completed)" {
            return None;
        }
        let waiting = container.state.strip_prefix("Waiting (").and_then(|s| s.strip_suffix(')'));
        let reason = match waiting {
            Some(
                reason @ ("ImagePullBackOff"
                | "ErrImagePull"
                | "InvalidImageName"
                | "CreateContainerConfigError"),
            ) => reason,
            _ if container.last_termination_reason.as_deref() == Some("OOMKilled")
                || container.state == "Terminated (OOMKilled)" =>
            {
                "OOMKilled"
            }
            Some("CrashLoopBackOff") => "CrashLoopBackOff",
            _ => return None,
        };
        Some((container.name.clone(), reason.to_string()))
    })
}

fn replicas(kind: TargetKind, workload: &Value) -> Replicas {
    let status = |field: &str| num(workload, &format!("/status/{field}"));
    let desired = workload.pointer("/spec/replicas").and_then(Value::as_u64).unwrap_or(1);
    match kind {
        TargetKind::Deployment => Replicas {
            desired,
            updated: status("updatedReplicas"),
            ready: status("readyReplicas"),
            available: status("availableReplicas"),
        },
        TargetKind::StatefulSet => Replicas {
            desired,
            updated: status("updatedReplicas"),
            ready: status("readyReplicas"),
            available: status("availableReplicas"),
        },
        TargetKind::DaemonSet => Replicas {
            desired: status("desiredNumberScheduled"),
            updated: status("updatedNumberScheduled"),
            ready: status("numberReady"),
            available: status("numberAvailable"),
        },
    }
}

fn rollout_status(
    kind: TargetKind,
    workload: &Value,
    observed: bool,
    replicas: Replicas,
    pods: &[PodState],
) -> RolloutStatus {
    use RolloutStatus::{Complete, Progressing};

    let paused = workload.pointer("/spec/paused").and_then(Value::as_bool) == Some(true);
    if kind == TargetKind::Deployment && paused {
        return RolloutStatus::Paused;
    }
    if !observed {
        return RolloutStatus::NotObserved;
    }
    let Replicas { desired, updated, ready, available } = replicas;
    let total = num(workload, "/status/replicas");
    let on_delete = str_at(workload, "/spec/updateStrategy/type") == "OnDelete";
    let old_pods = pods.iter().filter(|p| !p.new && !p.terminal()).count();

    match kind {
        TargetKind::Deployment => {
            let exceeded = workload
                .pointer("/status/conditions")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .find(|c| {
                    str_at(c, "/type") == "Progressing"
                        && str_at(c, "/reason") == "ProgressDeadlineExceeded"
                });
            if let Some(condition) = exceeded {
                return RolloutStatus::DeadlineExceeded(str_at(condition, "/message").to_string());
            }
            if updated != desired {
                Progressing(format!("{updated}/{desired} replicas updated"))
            } else if total != desired || old_pods > 0 {
                let remaining = old_pods.max(total.saturating_sub(desired) as usize);
                Progressing(format!("{remaining} old pod(s) still running"))
            } else if available != desired {
                Progressing(format!("{available}/{desired} replicas available"))
            } else {
                Complete
            }
        }
        TargetKind::StatefulSet => {
            let update = str_at(workload, "/status/updateRevision");
            let pending = update != str_at(workload, "/status/currentRevision");
            // currentRevision only moves once every pod is updated, and never
            // with OnDelete, so look at the pods too.
            let all_updated = updated == desired && old_pods == 0;
            let partition = num(workload, "/spec/updateStrategy/rollingUpdate/partition");
            if pending && !all_updated && on_delete {
                return RolloutStatus::Unverifiable(
                    "updateStrategy is OnDelete and some pods still run the old revision; \
                     delete them to roll out"
                        .to_string(),
                );
            }
            if pending && !all_updated && partition > 0 {
                return RolloutStatus::Unverifiable(format!(
                    "updateStrategy partition is {partition}, so pods below that ordinal stay on \
                     the old revision"
                ));
            }
            if pending && !(on_delete && all_updated) {
                Progressing(format!("{updated}/{desired} pods on the new revision"))
            } else if total != desired || ready != desired {
                Progressing(format!("{ready}/{desired} replicas ready"))
            } else if num(workload, "/spec/minReadySeconds") > 0 && available != desired {
                Progressing(format!("{available}/{desired} replicas available"))
            } else {
                Complete
            }
        }
        TargetKind::DaemonSet => {
            if updated < desired && on_delete {
                RolloutStatus::Unverifiable(
                    "updateStrategy is OnDelete and some pods still run the old revision; \
                     delete them to roll out"
                        .to_string(),
                )
            } else if updated != desired {
                Progressing(format!("{updated}/{desired} nodes updated"))
            } else if available != desired {
                Progressing(format!("{available}/{desired} nodes available"))
            } else {
                Complete
            }
        }
    }
}

fn progress_text(status: &RolloutStatus, a: &Analysis) -> String {
    match status {
        RolloutStatus::NotObserved => {
            "waiting for the controller to observe the new spec".to_string()
        }
        RolloutStatus::Progressing(text) => text.clone(),
        _ => format!("{}/{} replicas ready", a.replicas.ready, a.replicas.desired),
    }
}

/// Container images of a pod template: app containers and native sidecars.
fn images(template: Option<&Value>) -> Vec<String> {
    let list = |path: &str| {
        template.and_then(|t| t.pointer(path)).and_then(Value::as_array).into_iter().flatten()
    };
    list("/spec/containers")
        .chain(list("/spec/initContainers").filter(|c| str_at(c, "/restartPolicy") == "Always"))
        .map(|c| str_at(c, "/image").to_string())
        .collect()
}

/// The `-l` value selecting the workload's pods.
fn label_selector(workload: &Value) -> Result<String> {
    let mut terms: Vec<String> = workload
        .pointer("/spec/selector/matchLabels")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(key, value)| format!("{key}={}", value.as_str().unwrap_or("")))
        .collect();
    let expressions = workload
        .pointer("/spec/selector/matchExpressions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    for expression in expressions {
        let key = str_at(expression, "/key");
        let values = expression
            .get("values")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(",");
        terms.push(match str_at(expression, "/operator") {
            "In" => format!("{key} in ({values})"),
            "NotIn" => format!("{key} notin ({values})"),
            "Exists" => key.to_string(),
            "DoesNotExist" => format!("!{key}"),
            other => bail!("unsupported selector operator '{other}'"),
        });
    }
    if terms.is_empty() {
        bail!("the workload has no pod selector");
    }
    Ok(terms.join(","))
}

fn with_context_flag(command: String) -> String {
    match context_override() {
        Some(context) => format!("{command} --context {context}"),
        None => command,
    }
}

fn str_at<'a>(value: &'a Value, pointer: &str) -> &'a str {
    value.pointer(pointer).and_then(Value::as_str).unwrap_or("")
}

fn num(value: &Value, pointer: &str) -> u64 {
    value.pointer(pointer).and_then(Value::as_u64).unwrap_or(0)
}

fn owned_by(object: &Value, uid: &str) -> bool {
    object
        .pointer("/metadata/ownerReferences")
        .and_then(Value::as_array)
        .is_some_and(|owners| owners.iter().any(|o| str_at(o, "/uid") == uid))
}

fn event_id(event: &Value) -> String {
    let uid = str_at(event, "/metadata/uid");
    if uid.is_empty() { str_at(event, "/metadata/name").to_string() } else { uid.to_string() }
}

fn event_count(event: &Value) -> u64 {
    event
        .get("count")
        .or_else(|| event.pointer("/series/count"))
        .and_then(Value::as_u64)
        .unwrap_or(1)
}

async fn fetch_snapshot(target: &WorkloadRef, namespace: &str) -> Result<RolloutSnapshot> {
    let output = run_cmd(
        "kubectl",
        &["get", target.kind.resource(), &target.name, "-n", namespace, "-o", "json"],
    )
    .await?;
    let workload: Value = serde_json::from_str(&output).context("kubectl returned invalid JSON")?;
    let selector = label_selector(&workload)?;
    let history = match target.kind {
        TargetKind::Deployment => "replicasets",
        TargetKind::StatefulSet | TargetKind::DaemonSet => "controllerrevisions",
    };
    let pod_args = ["get", "pods", "-n", namespace, "-l", &selector, "-o", "json"];
    let history_args = ["get", history, "-n", namespace, "-l", &selector, "-o", "json"];
    let (pods, revisions, events) =
        tokio::try_join!(list_items(&pod_args), list_items(&history_args), list_events(namespace))?;
    Ok(RolloutSnapshot {
        workload,
        pods: pods.items,
        revisions: revisions.items,
        events: events.items,
    })
}

/// Poll the workload until [`Verifier`] reaches a verdict, reporting one
/// progress line per poll. Errors mean kubectl could not be queried.
///
/// Wrap in [`with_context`](crate::data::collector::with_context) to target a
/// context other than the current one.
pub async fn verify(
    options: VerifyOptions,
    mut on_progress: impl FnMut(Duration, &str),
) -> Result<VerifyReport> {
    let start = Instant::now();
    let deadline = options.timeout + options.settle;
    let (target, namespace) = (options.target.clone(), options.namespace.clone());
    let mut verifier = Verifier::new(options);
    let mut failures = 0;
    let mut polled = false;
    loop {
        // The first poll gets the full kubectl timeout even with a tiny
        // `--timeout`; later ones may not overrun the deadline by much.
        let budget = if polled {
            deadline.saturating_sub(start.elapsed()) + POLL_INTERVAL * 2
        } else {
            Duration::from_secs(60)
        };
        let fetched = tokio::time::timeout(budget, fetch_snapshot(&target, &namespace))
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("kubectl did not answer in time")));
        match fetched {
            Ok(snapshot) => {
                failures = 0;
                polled = true;
                match verifier.observe(snapshot, start.elapsed()) {
                    Step::Done(report) => return Ok(*report),
                    Step::Continue(progress) => on_progress(start.elapsed(), &progress),
                }
            }
            // Fail at once if kubectl never worked (typo, RBAC, no cluster).
            Err(err) if !polled => return Err(err),
            Err(err) => {
                failures += 1;
                if failures >= MAX_POLL_FAILURES {
                    return Err(err);
                }
                on_progress(start.elapsed(), &format!("retrying after: {err}"));
            }
        }
        if start.elapsed() >= deadline + POLL_INTERVAL {
            if failures > 0 {
                bail!("kubectl kept failing until the deadline");
            }
            return verifier.timed_out(start.elapsed()).context("no snapshot was collected");
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}
