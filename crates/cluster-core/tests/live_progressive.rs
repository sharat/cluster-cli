//! Checks the change correlation and progressive delivery parsers against
//! objects captured from real controllers by `examples/e2e/test-progressive.sh`,
//! which sets `CLUSTER_E2E_DIR` and runs these ignored tests.

use std::path::PathBuf;

use cluster_core::data::changes::*;
use cluster_core::data::models::HealthStatus;
use cluster_core::data::progressive::*;
use jiff::{SignedDuration, Timestamp};
use serde_json::Value;

const OLD: &str = "registry.k8s.io/pause:3.9";
const NEW: &str = "registry.k8s.io/pause:3.10";

fn load(name: &str) -> Value {
    let dir = PathBuf::from(std::env::var("CLUSTER_E2E_DIR").expect("CLUSTER_E2E_DIR"));
    let raw = std::fs::read_to_string(dir.join(format!("{name}.json"))).expect(name);
    serde_json::from_str(&raw).expect(name)
}

fn items(list: &Value) -> &[Value] {
    list["items"].as_array().expect("a list")
}

fn named<'a>(list: &'a Value, name: &str) -> &'a Value {
    items(list).iter().find(|o| o["metadata"]["name"] == name).unwrap_or_else(|| panic!("{name}"))
}

fn at(value: &Value) -> Timestamp {
    value.as_str().expect("a timestamp").parse().expect("RFC 3339")
}

fn rollout(name: &str) -> ProgressiveStatus {
    parse_rollouts(&load("rollouts"), &load("analysisruns"))
        .into_iter()
        .find(|r| r.name == name)
        .unwrap_or_else(|| panic!("{name}"))
}

fn canary(file: &str, name: &str) -> ProgressiveStatus {
    parse_canaries(&load(file)).into_iter().find(|c| c.name == name).expect(name)
}

fn changes_of(changes: &[ChangeEvent], name: &str) -> Vec<ChangeEvent> {
    changes.iter().filter(|c| c.workload.name == name).cloned().collect()
}

#[test]
#[ignore = "needs objects captured by examples/e2e/test-progressive.sh"]
fn paused_canary() {
    let r = rollout("canary-paused");
    assert_eq!((r.phase, r.severity), (ProgressivePhase::Paused, HealthStatus::Warning));
    assert_eq!(r.strategy, ProgressiveStrategy::Canary);
    assert_eq!((r.step, r.desired_weight), (Some((1, 4)), Some(25)));
    assert_eq!(r.pause_reasons, ["CanaryPauseStep"]);
    assert!(r.stable_hash.is_some() && r.canary_hash.is_some());
    assert_ne!(r.stable_hash, r.canary_hash);
    assert!(r.last_transition.is_some());
    assert!(!r.stale);
}

#[test]
#[ignore = "needs objects captured by examples/e2e/test-progressive.sh"]
fn finished_rollouts_are_healthy() {
    for (name, steps) in [("canary-done", 2), ("canary-ref", 2), ("canary-rollback", 2)] {
        let r = rollout(name);
        assert_eq!((r.phase, r.severity), (ProgressivePhase::Healthy, HealthStatus::Healthy));
        assert_eq!((r.step, r.desired_weight), (Some((steps, steps)), Some(100)), "{name}");
        assert_eq!(r.stable_hash, r.canary_hash, "{name}");
        assert!(!r.stale, "{name}");
    }
    let target = rollout("canary-ref").target_workload;
    assert_eq!((target.kind.as_str(), target.name.as_str()), ("Deployment", "ref-target"));
}

#[test]
#[ignore = "needs objects captured by examples/e2e/test-progressive.sh"]
fn failed_analysis_aborts_the_rollout() {
    let r = rollout("canary-analysis");
    assert_eq!((r.phase, r.severity), (ProgressivePhase::Aborted, HealthStatus::Critical));
    assert!(r.message.is_some());
    let analysis = r.analysis.expect("the AnalysisRun of this revision");
    assert!(analysis.has_failed());
    assert_eq!(analysis.failed_metrics.len(), 1);
    assert_eq!(analysis.failed_metrics[0].name, "smoke-test");
    assert_eq!(analysis.failed_metrics[0].phase, "Failed");
}

#[test]
#[ignore = "needs objects captured by examples/e2e/test-progressive.sh"]
fn missed_deadline_is_degraded() {
    let r = rollout("canary-degraded");
    assert_eq!((r.phase, r.severity), (ProgressivePhase::Degraded, HealthStatus::Critical));
    assert!(r.message.is_some());
}

#[test]
#[ignore = "needs objects captured by examples/e2e/test-progressive.sh"]
fn blue_green_waits_for_promotion() {
    let r = rollout("bluegreen-paused");
    assert_eq!((r.phase, r.strategy), (ProgressivePhase::Paused, ProgressiveStrategy::BlueGreen));
    assert_eq!(r.pause_reasons, ["BlueGreenPause"]);
    assert_ne!(r.stable_hash, r.canary_hash);
}

#[test]
#[ignore = "needs objects captured by examples/e2e/test-progressive.sh"]
fn flagger_blue_green() {
    let running = canary("canaries-progressing", "bg-succeeds");
    assert_eq!(running.phase, ProgressivePhase::Progressing);
    assert_eq!(running.strategy, ProgressiveStrategy::BlueGreen);
    assert_eq!(running.step.map(|(_, total)| total), Some(3));

    let done = canary("canaries", "bg-succeeds");
    let failed = canary("canaries", "bg-fails");
    for c in [&done, &failed] {
        assert!(c.message.is_some() && c.last_transition.is_some());
        assert!(!c.stale);
    }
    assert_eq!((done.phase, done.severity), (ProgressivePhase::Succeeded, HealthStatus::Healthy));
    let target = &done.target_workload;
    assert_eq!((target.kind.as_str(), target.name.as_str()), ("Deployment", "bg-succeeds"));

    assert_eq!((failed.phase, failed.severity), (ProgressivePhase::Failed, HealthStatus::Critical));
    assert!(failed.analysis.is_some_and(|a| a.has_failed()));
}

#[test]
#[ignore = "needs objects captured by examples/e2e/test-progressive.sh"]
fn workload_changes_are_classified() {
    let changes = workload_changes(&load("revisions"), &load("events"));
    for (kind, name, expected) in [
        ("Deployment", "image", ChangeKind::Image),
        ("StatefulSet", "sts-image", ChangeKind::Image),
        ("DaemonSet", "ds-image", ChangeKind::Image),
        ("Deployment", "crash", ChangeKind::Image),
        ("Deployment", "config", ChangeKind::Config),
        ("Deployment", "restart", ChangeKind::Restart),
    ] {
        let found = changes_of(&changes, name);
        assert_eq!(found.len(), 2, "{name}: {found:#?}");
        let last = &found[1];
        assert_eq!((last.workload.kind.as_str(), last.kind), (kind, expected), "{name}");
        assert!(last.at > found[0].at, "{name}");
    }
    let image = &changes_of(&changes, "image")[1];
    assert_eq!((image.from.as_deref(), image.to.as_deref()), (Some(OLD), Some(NEW)));
}

/// Undoing to the first image reuses the first ReplicaSet as the newest
/// revision, so the change must be timed by the scaling event.
#[test]
#[ignore = "needs objects captured by examples/e2e/test-progressive.sh"]
fn rollbacks_are_timed_when_they_happened() {
    for (revisions, events, name) in [
        ("revisions", "events", "rollback"),
        ("rollout-replicasets", "rollout-events", "canary-rollback"),
    ] {
        let revisions = load(revisions);
        let forward = items(&revisions)
            .iter()
            .filter(|r| r["metadata"]["ownerReferences"][0]["name"] == name)
            .map(|r| at(&r["metadata"]["creationTimestamp"]))
            .max()
            .expect("ReplicaSets");
        let changes = changes_of(&workload_changes(&revisions, &load(events)), name);
        let back = changes.last().unwrap_or_else(|| panic!("no rollback for {name}"));
        assert_eq!(back.to.as_deref(), Some(OLD), "{name}: {changes:#?}");
        assert!(back.at > forward, "{name}: {} is not after {forward}", back.at);
    }
}

#[test]
#[ignore = "needs objects captured by examples/e2e/test-progressive.sh"]
fn scaling_is_reported_once() {
    let events = load("events");
    // The Deployment was created minutes before it was scaled in CI and maybe
    // seconds before it locally, so do not treat the creation as a rollout.
    let changes = scale_changes(&events, &[], SignedDuration::from_secs(1));
    let scaled = changes_of(&changes, "scale");
    assert_eq!(scaled.len(), 1, "{changes:#?}");
    assert_eq!((scaled[0].from.as_deref(), scaled[0].to.as_deref()), (Some("1"), Some("3")));
}

#[test]
#[ignore = "needs objects captured by examples/e2e/test-progressive.sh"]
fn release_owners_are_found() {
    let expect = |file: &str, object: &str, manager, namespace: Option<&str>, name: &str| {
        let list = load(file);
        let refs = release_refs(named(&list, object));
        assert!(
            refs.iter().any(|r| r.manager == manager
                && r.namespace.as_deref() == namespace
                && r.name == name),
            "{file}/{object}: {refs:?}"
        );
    };
    expect("helm-owned", "demo", ReleaseManager::Helm, Some("helm-demo"), "demo");
    expect("argo-owned", "podinfo", ReleaseManager::ArgoCd, None, "podinfo-argo");
    expect(
        "flux-owned",
        "podinfo",
        ReleaseManager::FluxKustomization,
        Some("flux-system"),
        "podinfo-flux",
    );
    expect("flux-owned", "podinfo-hr", ReleaseManager::FluxHelm, Some("flux-system"), "podinfo-hr");
}

/// The whole path: a bad image is named as the top cause of the crash loop.
#[test]
#[ignore = "needs objects captured by examples/e2e/test-progressive.sh"]
fn a_bad_image_explains_the_crash_loop() {
    let pods = load("pods");
    let pod = items(&pods)
        .iter()
        .find(|p| {
            p["metadata"]["labels"]["app"] == "crash"
                && p["spec"]["containers"][0]["image"] == "busybox:1.37"
        })
        .expect("the crashing pod");
    let state = &pod["status"]["containerStatuses"][0];
    let incident = Incident {
        namespace: "changes".to_string(),
        started_at: at(&state["lastState"]["terminated"]["finishedAt"]),
        symptom: "CrashLoopBackOff".to_string(),
        chain: owner_chain(pod),
        releases: release_refs(pod),
    };
    assert!(incident.chain.iter().any(|w| w.kind == "Deployment" && w.name == "crash"));

    let changes = workload_changes(&load("revisions"), &load("events"));
    let causes = correlate(&incident, &changes, SignedDuration::from_secs(DEFAULT_WINDOW_SECS));
    let top = causes.first().expect("a cause");
    assert_eq!((top.change.workload.name.as_str(), top.change.kind), ("crash", ChangeKind::Image));
    assert_eq!(top.change.to.as_deref(), Some("busybox:1.37"));
    println!("{}", top.reason);
}
