//! Progressive delivery status from Argo Rollouts and Flagger.
//!
//! Pure functions over the JSON of `kubectl get rollouts.argoproj.io`,
//! `analysisruns.argoproj.io` and `canaries.flagger.app`. Nothing here runs
//! kubectl.
//!
//! Severity mapping ([`ProgressivePhase::severity`]):
//! - Degraded, Aborted, Failed: `Critical`
//! - Paused: `Warning`, since it may be waiting for someone to promote it
//! - Initializing, Progressing, Promoting, Finalising, Unknown: `Elevated`,
//!   an expected transient state
//! - Healthy, Succeeded: `Healthy`
//!
//! A failed or errored AnalysisRun raises any non-healthy rollout to
//! `Critical`.

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::data::models::HealthStatus;
pub use crate::data::models::PodOwner as WorkloadRef;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressiveKind {
    ArgoRollout,
    FlaggerCanary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressiveStrategy {
    Canary,
    BlueGreen,
    AbTest,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressivePhase {
    Initializing,
    Progressing,
    Paused,
    Promoting,
    Finalising,
    Healthy,
    Succeeded,
    Degraded,
    Aborted,
    Failed,
    Unknown,
}

impl ProgressivePhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Initializing => "Initializing",
            Self::Progressing => "Progressing",
            Self::Paused => "Paused",
            Self::Promoting => "Promoting",
            Self::Finalising => "Finalising",
            Self::Healthy => "Healthy",
            Self::Succeeded => "Succeeded",
            Self::Degraded => "Degraded",
            Self::Aborted => "Aborted",
            Self::Failed => "Failed",
            Self::Unknown => "Unknown",
        }
    }

    pub fn severity(self) -> HealthStatus {
        match self {
            Self::Degraded | Self::Aborted | Self::Failed => HealthStatus::Critical,
            Self::Paused => HealthStatus::Warning,
            Self::Initializing
            | Self::Progressing
            | Self::Promoting
            | Self::Finalising
            | Self::Unknown => HealthStatus::Elevated,
            Self::Healthy | Self::Succeeded => HealthStatus::Healthy,
        }
    }
}

/// An analysis metric that did not pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetricFailure {
    pub name: String,
    pub phase: String,
    pub message: Option<String>,
}

/// The latest AnalysisRun of a Rollout, or the check counters of a Canary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnalysisSummary {
    /// AnalysisRun name; `None` for Flagger, which has no such object.
    pub name: Option<String>,
    pub phase: String,
    pub message: Option<String>,
    pub failed_metrics: Vec<MetricFailure>,
    /// Flagger `status.failedChecks`.
    pub failed_checks: Option<u32>,
    /// Flagger `spec.analysis.threshold`: failed checks before rollback.
    pub threshold: Option<u32>,
}

impl AnalysisSummary {
    pub fn has_failed(&self) -> bool {
        matches!(self.phase.as_str(), "Failed" | "Error")
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProgressiveStatus {
    pub kind: ProgressiveKind,
    pub namespace: String,
    pub name: String,
    /// Flagger `spec.targetRef`, or the Rollout's `spec.workloadRef`, else the
    /// Rollout itself.
    pub target_workload: WorkloadRef,
    pub strategy: ProgressiveStrategy,
    pub phase: ProgressivePhase,
    /// (completed or current step, total steps).
    pub step: Option<(u32, u32)>,
    /// Traffic weight the canary currently has, percent.
    pub weight: Option<u32>,
    /// Weight the current step asks for (Argo `setWeight`), percent.
    pub desired_weight: Option<u32>,
    pub pause_reasons: Vec<String>,
    /// ReplicaSet pod-template hash serving stable (blue-green: active) traffic.
    pub stable_hash: Option<String>,
    /// ReplicaSet pod-template hash being rolled out (blue-green: preview).
    pub canary_hash: Option<String>,
    pub analysis: Option<AnalysisSummary>,
    pub severity: HealthStatus,
    pub message: Option<String>,
    pub last_transition: Option<DateTime<Utc>>,
    /// The controller has not yet observed the latest spec, so `phase`
    /// describes an earlier generation and must not be read as success.
    pub stale: bool,
}

/// Parse a `rollouts.argoproj.io` list, matching each rollout to its latest
/// AnalysisRun from an `analysisruns.argoproj.io` list (`Value::Null` if none).
pub fn parse_rollouts(rollouts: &Value, analysis_runs: &Value) -> Vec<ProgressiveStatus> {
    items(rollouts).iter().filter_map(|r| parse_rollout(r, analysis_runs)).collect()
}

/// Parse a `canaries.flagger.app` list.
pub fn parse_canaries(canaries: &Value) -> Vec<ProgressiveStatus> {
    items(canaries).iter().filter_map(parse_canary).collect()
}

pub fn parse_rollout(rollout: &Value, analysis_runs: &Value) -> Option<ProgressiveStatus> {
    let name = text(rollout, "/metadata/name")?;
    let namespace = text(rollout, "/metadata/namespace").unwrap_or_default();

    let canary = rollout.pointer("/spec/strategy/canary");
    let blue_green = rollout.pointer("/spec/strategy/blueGreen");
    let strategy = if blue_green.is_some() {
        ProgressiveStrategy::BlueGreen
    } else if canary.is_some() {
        ProgressiveStrategy::Canary
    } else {
        ProgressiveStrategy::Unknown
    };

    let aborted = flag(rollout, "/status/abort");
    let phase = if aborted {
        ProgressivePhase::Aborted
    } else {
        match text(rollout, "/status/phase").as_deref() {
            Some("Healthy") => ProgressivePhase::Healthy,
            Some("Progressing") => ProgressivePhase::Progressing,
            Some("Paused") => ProgressivePhase::Paused,
            Some("Degraded") => ProgressivePhase::Degraded,
            _ => ProgressivePhase::Unknown,
        }
    };

    let steps = canary.and_then(|c| c.get("steps")).and_then(Value::as_array);
    let index = number(rollout, "/status/currentStepIndex");
    let step = match (steps, index) {
        (Some(steps), Some(index)) if !steps.is_empty() => {
            let total = steps.len() as u32;
            Some((index.min(total), total))
        }
        _ => None,
    };
    // As the Argo plugin does: 100 past the last step, else the latest
    // setWeight at or before the current step.
    let desired_weight = match (steps, step) {
        (Some(_), Some((index, total))) if index >= total => Some(100),
        (Some(steps), Some((index, _))) => Some(
            steps
                .iter()
                .take(index as usize + 1)
                .rev()
                .find_map(|s| number(s, "/setWeight"))
                .unwrap_or(0),
        ),
        _ => None,
    };

    let mut pause_reasons: Vec<String> = rollout
        .pointer("/status/pauseConditions")
        .and_then(Value::as_array)
        .map(|conditions| conditions.iter().filter_map(|c| text(c, "/reason")).collect())
        .unwrap_or_default();
    if flag(rollout, "/spec/paused") {
        pause_reasons.push("ManuallyPaused".to_string());
    }

    let canary_hash = text(rollout, "/status/blueGreen/previewSelector")
        .or_else(|| text(rollout, "/status/currentPodHash"));
    let stable_hash = text(rollout, "/status/blueGreen/activeSelector")
        .or_else(|| text(rollout, "/status/stableRS"));
    let current_hash = text(rollout, "/status/currentPodHash");
    let analysis =
        latest_analysis_run(rollout, analysis_runs, &namespace, &name, current_hash.as_deref());

    let mut severity = phase.severity();
    if severity != HealthStatus::Healthy && analysis.as_ref().is_some_and(|a| a.has_failed()) {
        severity = HealthStatus::Critical;
    }

    // observedGeneration is a string in the Rollout CRD.
    let generation = rollout.pointer("/metadata/generation").and_then(Value::as_i64);
    let observed = rollout
        .pointer("/status/observedGeneration")
        .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())));
    let stale = generation.is_some_and(|g| observed != Some(g));

    let target_workload = workload_ref(rollout, "/spec/workloadRef")
        .unwrap_or_else(|| WorkloadRef { kind: "Rollout".to_string(), name: name.clone() });

    Some(ProgressiveStatus {
        kind: ProgressiveKind::ArgoRollout,
        namespace,
        name,
        target_workload,
        strategy,
        phase,
        step,
        weight: number(rollout, "/status/canary/weights/canary/weight"),
        desired_weight,
        pause_reasons,
        stable_hash,
        canary_hash,
        analysis,
        severity,
        message: text(rollout, "/status/message"),
        last_transition: condition(rollout, "Progressing").and_then(|c| time(c, "/lastUpdateTime")),
        stale,
    })
}

/// The newest AnalysisRun belonging to this rollout's current revision. Runs
/// match by owner reference; a run without a Rollout owner matches by
/// pod-template hash. Runs labelled with another revision's hash are ignored.
fn latest_analysis_run(
    rollout: &Value,
    runs: &Value,
    namespace: &str,
    name: &str,
    current_hash: Option<&str>,
) -> Option<AnalysisSummary> {
    let uid = text(rollout, "/metadata/uid");
    let run = items(runs)
        .iter()
        .filter(|run| text(run, "/metadata/namespace").unwrap_or_default() == namespace)
        .filter(|run| {
            let hash = text(run, "/metadata/labels/rollouts-pod-template-hash");
            if matches!((hash.as_deref(), current_hash), (Some(a), Some(b)) if a != b) {
                return false;
            }
            let owner =
                run.pointer("/metadata/ownerReferences").and_then(Value::as_array).and_then(
                    |owners| owners.iter().find(|o| text(o, "/kind").as_deref() == Some("Rollout")),
                );
            match owner {
                Some(owner) => {
                    let owner_uid = text(owner, "/uid");
                    text(owner, "/name").as_deref() == Some(name)
                        && (uid.is_none() || owner_uid.is_none() || uid == owner_uid)
                }
                None => hash.is_some() && hash.as_deref() == current_hash,
            }
        })
        .max_by_key(|run| time(run, "/metadata/creationTimestamp"))?;

    let failed_metrics = run
        .pointer("/status/metricResults")
        .and_then(Value::as_array)
        .map(|metrics| {
            metrics
                .iter()
                // Dry-run metrics never affect the outcome.
                .filter(|m| !flag(m, "/dryRun"))
                .filter_map(|m| {
                    let phase = text(m, "/phase")?;
                    if !matches!(phase.as_str(), "Failed" | "Error" | "Inconclusive") {
                        return None;
                    }
                    Some(MetricFailure {
                        name: text(m, "/name").unwrap_or_default(),
                        phase,
                        message: text(m, "/message"),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    Some(AnalysisSummary {
        name: text(run, "/metadata/name"),
        phase: text(run, "/status/phase").unwrap_or_else(|| "Pending".to_string()),
        message: text(run, "/status/message"),
        failed_metrics,
        failed_checks: None,
        threshold: None,
    })
}

pub fn parse_canary(canary: &Value) -> Option<ProgressiveStatus> {
    let name = text(canary, "/metadata/name")?;
    let namespace = text(canary, "/metadata/namespace").unwrap_or_default();

    let phase = match text(canary, "/status/phase").as_deref() {
        Some("Initializing") => ProgressivePhase::Initializing,
        // Initialized is the steady state before the first rollout.
        Some("Initialized") => ProgressivePhase::Healthy,
        Some("Progressing") => ProgressivePhase::Progressing,
        Some("Waiting" | "WaitingPromotion") => ProgressivePhase::Paused,
        Some("Promoting") => ProgressivePhase::Promoting,
        Some("Finalising") => ProgressivePhase::Finalising,
        Some("Succeeded") => ProgressivePhase::Succeeded,
        Some("Failed") => ProgressivePhase::Failed,
        _ => ProgressivePhase::Unknown,
    };
    let pause_reasons = match text(canary, "/status/phase") {
        Some(p) if phase == ProgressivePhase::Paused => vec![p],
        _ => Vec::new(),
    };

    // A fixed iteration count means A/B (with match conditions) or blue-green;
    // otherwise traffic shifts by weight.
    let iterations = number(canary, "/spec/analysis/iterations").filter(|n| *n > 0);
    let strategy = match iterations {
        Some(_) if canary.pointer("/spec/analysis/match").is_some() => ProgressiveStrategy::AbTest,
        Some(_) => ProgressiveStrategy::BlueGreen,
        None => ProgressiveStrategy::Canary,
    };
    let weight = number(canary, "/status/canaryWeight");
    let step = match iterations {
        Some(total) => number(canary, "/status/iterations").map(|i| (i.min(total), total)),
        None => {
            let step_weight = number(canary, "/spec/analysis/stepWeight").filter(|n| *n > 0);
            let max_weight = number(canary, "/spec/analysis/maxWeight").unwrap_or(100);
            step_weight
                .zip(weight)
                .map(|(s, w)| (w.div_ceil(s).min(max_weight.div_ceil(s)), max_weight.div_ceil(s)))
        }
    };

    let message = condition(canary, "Promoted").and_then(|c| text(c, "/message"));
    let analysis = number(canary, "/status/failedChecks").map(|failed| AnalysisSummary {
        name: None,
        phase: if phase == ProgressivePhase::Failed {
            "Failed"
        } else if matches!(phase, ProgressivePhase::Succeeded | ProgressivePhase::Healthy) {
            "Successful"
        } else {
            "Running"
        }
        .to_string(),
        message: None,
        failed_metrics: Vec::new(),
        failed_checks: Some(failed),
        threshold: number(canary, "/spec/analysis/threshold"),
    });

    let generation = canary.pointer("/metadata/generation").and_then(Value::as_i64);
    let observed = canary.pointer("/status/observedGeneration").and_then(Value::as_i64);
    // Older Flagger versions report no observedGeneration.
    let stale = matches!((generation, observed), (Some(g), Some(o)) if o < g);

    let target_workload = workload_ref(canary, "/spec/targetRef")
        .unwrap_or_else(|| WorkloadRef { kind: "Deployment".to_string(), name: name.clone() });

    Some(ProgressiveStatus {
        kind: ProgressiveKind::FlaggerCanary,
        namespace,
        name,
        target_workload,
        strategy,
        phase,
        step,
        weight,
        desired_weight: None,
        pause_reasons,
        stable_hash: text(canary, "/status/lastPromotedSpec"),
        canary_hash: text(canary, "/status/lastAppliedSpec"),
        analysis,
        severity: phase.severity(),
        message,
        last_transition: time(canary, "/status/lastTransitionTime"),
        stale,
    })
}

/// The `items` of a list response; empty for anything else.
pub(crate) fn items(list: &Value) -> &[Value] {
    list.get("items").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default()
}

/// A non-empty string at `pointer`.
pub(crate) fn text(value: &Value, pointer: &str) -> Option<String> {
    value.pointer(pointer).and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from)
}

pub(crate) fn time(value: &Value, pointer: &str) -> Option<DateTime<Utc>> {
    let raw = value.pointer(pointer)?.as_str()?;
    DateTime::parse_from_rfc3339(raw).ok().map(|t| t.with_timezone(&Utc))
}

fn number(value: &Value, pointer: &str) -> Option<u32> {
    value.pointer(pointer).and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok())
}

fn flag(value: &Value, pointer: &str) -> bool {
    value.pointer(pointer).and_then(Value::as_bool).unwrap_or(false)
}

fn condition<'a>(value: &'a Value, kind: &str) -> Option<&'a Value> {
    value
        .pointer("/status/conditions")?
        .as_array()?
        .iter()
        .find(|c| c.get("type").and_then(Value::as_str) == Some(kind))
}

fn workload_ref(value: &Value, pointer: &str) -> Option<WorkloadRef> {
    let reference = value.pointer(pointer)?;
    Some(WorkloadRef { kind: text(reference, "/kind")?, name: text(reference, "/name")? })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rollout(status: Value) -> Value {
        json!({
            "metadata": { "name": "api", "namespace": "shop", "uid": "u1", "generation": 3 },
            "spec": { "strategy": { "canary": { "steps": [
                { "setWeight": 20 }, { "pause": {} }, { "setWeight": 60 }, { "pause": {} }
            ] } } },
            "status": status,
        })
    }

    fn analysis_run(name: &str, created: &str, phase: &str, hash: &str) -> Value {
        json!({
            "metadata": {
                "name": name, "namespace": "shop", "creationTimestamp": created,
                "labels": { "rollouts-pod-template-hash": hash },
                "ownerReferences": [{ "kind": "Rollout", "name": "api", "uid": "u1" }],
            },
            "status": { "phase": phase, "message": "metric assessed", "metricResults": [
                { "name": "success-rate", "phase": phase, "message": "0.71 < 0.95" },
                { "name": "latency", "phase": "Successful" },
                { "name": "shadow", "phase": "Failed", "dryRun": true },
            ] },
        })
    }

    fn parse(status: Value) -> ProgressiveStatus {
        parse_rollout(&rollout(status), &Value::Null).unwrap()
    }

    #[test]
    fn rollout_phases_map_to_severity() {
        let cases = [
            ("Healthy", ProgressivePhase::Healthy, HealthStatus::Healthy),
            ("Progressing", ProgressivePhase::Progressing, HealthStatus::Elevated),
            ("Paused", ProgressivePhase::Paused, HealthStatus::Warning),
            ("Degraded", ProgressivePhase::Degraded, HealthStatus::Critical),
            ("Novel", ProgressivePhase::Unknown, HealthStatus::Elevated),
        ];
        for (raw, phase, severity) in cases {
            let status = parse(json!({ "phase": raw }));
            assert_eq!((status.phase, status.severity), (phase, severity), "{raw}");
        }
    }

    #[test]
    fn abort_overrides_the_degraded_phase() {
        let status = parse(json!({
            "phase": "Degraded", "abort": true, "message": "RolloutAborted: metric failed"
        }));
        assert_eq!(status.phase, ProgressivePhase::Aborted);
        assert_eq!(status.severity, HealthStatus::Critical);
        assert_eq!(status.message.as_deref(), Some("RolloutAborted: metric failed"));
    }

    #[test]
    fn paused_canary_reports_step_weights_hashes_and_reasons() {
        let status = parse(json!({
            "phase": "Paused", "currentStepIndex": 3, "observedGeneration": "3",
            "stableRS": "aaa", "currentPodHash": "bbb",
            "canary": { "weights": { "canary": { "weight": 58 } } },
            "pauseConditions": [{ "reason": "CanaryPauseStep" }],
        }));
        assert_eq!(status.strategy, ProgressiveStrategy::Canary);
        assert_eq!(status.step, Some((3, 4)));
        assert_eq!((status.desired_weight, status.weight), (Some(60), Some(58)));
        assert_eq!(status.pause_reasons, ["CanaryPauseStep"]);
        assert_eq!(status.stable_hash.as_deref(), Some("aaa"));
        assert_eq!(status.canary_hash.as_deref(), Some("bbb"));
        assert!(!status.stale);
        assert_eq!(status.target_workload.kind, "Rollout");
    }

    #[test]
    fn completed_steps_mean_full_weight_and_old_generation_is_stale() {
        let status = parse(json!({
            "phase": "Healthy", "currentStepIndex": 4, "observedGeneration": "2"
        }));
        assert_eq!((status.step, status.desired_weight), (Some((4, 4)), Some(100)));
        assert!(status.stale);
    }

    #[test]
    fn blue_green_uses_active_and_preview_selectors() {
        let status = parse_rollout(
            &json!({
                "metadata": { "name": "web", "namespace": "shop" },
                "spec": {
                    "paused": true,
                    "workloadRef": { "kind": "Deployment", "name": "web-deploy" },
                    "strategy": { "blueGreen": { "activeService": "web" } },
                },
                "status": { "phase": "Paused", "blueGreen": {
                    "activeSelector": "old", "previewSelector": "new"
                } },
            }),
            &Value::Null,
        )
        .unwrap();
        assert_eq!(status.strategy, ProgressiveStrategy::BlueGreen);
        assert_eq!(status.step, None);
        assert_eq!(status.stable_hash.as_deref(), Some("old"));
        assert_eq!(status.canary_hash.as_deref(), Some("new"));
        assert_eq!(status.pause_reasons, ["ManuallyPaused"]);
        assert_eq!(status.target_workload.name, "web-deploy");
    }

    #[test]
    fn failed_analysis_run_of_current_revision_is_critical() {
        let runs = json!({ "items": [
            analysis_run("old-revision", "2026-01-01T12:00:00Z", "Error", "aaa"),
            analysis_run("first", "2026-01-01T10:00:00Z", "Successful", "bbb"),
            analysis_run("latest", "2026-01-01T11:00:00Z", "Failed", "bbb"),
        ] });
        let status = parse_rollout(
            &rollout(json!({ "phase": "Progressing", "currentPodHash": "bbb" })),
            &runs,
        )
        .unwrap();
        assert_eq!(status.severity, HealthStatus::Critical);
        let analysis = status.analysis.unwrap();
        assert!(analysis.has_failed());
        assert_eq!(analysis.name.as_deref(), Some("latest"));
        assert_eq!(analysis.failed_metrics.len(), 1);
        assert_eq!(analysis.failed_metrics[0].name, "success-rate");
    }

    #[test]
    fn analysis_runs_of_other_rollouts_are_ignored() {
        let mut other_owner = analysis_run("x", "2026-01-01T10:00:00Z", "Failed", "bbb");
        other_owner["metadata"]["ownerReferences"][0]["name"] = json!("web");
        let mut other_namespace = analysis_run("y", "2026-01-01T10:00:00Z", "Failed", "bbb");
        other_namespace["metadata"]["namespace"] = json!("prod");
        let status = parse_rollout(
            &rollout(json!({ "phase": "Progressing", "currentPodHash": "bbb" })),
            &json!({ "items": [other_owner, other_namespace] }),
        )
        .unwrap();
        assert_eq!(status.analysis, None);
    }

    #[test]
    fn unowned_analysis_run_matches_by_pod_hash() {
        let mut run = analysis_run("z", "2026-01-01T10:00:00Z", "Running", "bbb");
        run["metadata"]["ownerReferences"] = json!([]);
        let status = parse_rollout(
            &rollout(json!({ "phase": "Progressing", "currentPodHash": "bbb" })),
            &json!({ "items": [run] }),
        )
        .unwrap();
        assert_eq!(status.analysis.unwrap().phase, "Running");
    }

    fn canary(phase: &str) -> Value {
        json!({
            "metadata": { "name": "api", "namespace": "shop", "generation": 2 },
            "spec": {
                "targetRef": { "kind": "Deployment", "name": "api" },
                "analysis": { "stepWeight": 10, "maxWeight": 50, "threshold": 5 },
            },
            "status": {
                "phase": phase, "canaryWeight": 20, "failedChecks": 1, "iterations": 0,
                "observedGeneration": 2, "lastTransitionTime": "2026-01-01T10:00:00Z",
                "conditions": [{ "type": "Promoted", "message": "advancing" }],
            },
        })
    }

    #[test]
    fn canary_phases_map_to_severity() {
        use ProgressivePhase as P;
        let cases = [
            ("Initializing", P::Initializing, HealthStatus::Elevated),
            ("Initialized", P::Healthy, HealthStatus::Healthy),
            ("Progressing", P::Progressing, HealthStatus::Elevated),
            ("Waiting", P::Paused, HealthStatus::Warning),
            ("WaitingPromotion", P::Paused, HealthStatus::Warning),
            ("Promoting", P::Promoting, HealthStatus::Elevated),
            ("Finalising", P::Finalising, HealthStatus::Elevated),
            ("Succeeded", P::Succeeded, HealthStatus::Healthy),
            ("Failed", P::Failed, HealthStatus::Critical),
        ];
        for (raw, phase, severity) in cases {
            let status = parse_canary(&canary(raw)).unwrap();
            assert_eq!((status.phase, status.severity), (phase, severity), "{raw}");
        }
    }

    #[test]
    fn canary_reports_weight_step_checks_and_transition() {
        let status = parse_canaries(&json!({ "items": [canary("Progressing")] })).remove(0);
        assert_eq!(status.weight, Some(20));
        assert_eq!(status.step, Some((2, 5)));
        assert_eq!(status.message.as_deref(), Some("advancing"));
        assert!(status.last_transition.is_some());
        assert!(!status.stale);
        let analysis = status.analysis.unwrap();
        assert_eq!((analysis.failed_checks, analysis.threshold), (Some(1), Some(5)));
    }

    #[test]
    fn canary_with_iterations_is_blue_green_or_ab() {
        let mut blue_green = canary("Progressing");
        blue_green["spec"]["analysis"] = json!({ "iterations": 10 });
        blue_green["status"]["iterations"] = json!(4);
        let status = parse_canary(&blue_green).unwrap();
        assert_eq!(status.strategy, ProgressiveStrategy::BlueGreen);
        assert_eq!(status.step, Some((4, 10)));

        blue_green["spec"]["analysis"]["match"] = json!([{ "headers": {} }]);
        assert_eq!(parse_canary(&blue_green).unwrap().strategy, ProgressiveStrategy::AbTest);
    }

    #[test]
    fn empty_and_malformed_lists_parse_to_nothing() {
        assert!(parse_rollouts(&Value::Null, &Value::Null).is_empty());
        assert!(parse_canaries(&json!({ "items": [{}] })).is_empty());
    }
}
