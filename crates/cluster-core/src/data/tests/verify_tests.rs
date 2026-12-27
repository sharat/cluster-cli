//! Verification rules over hand-written `kubectl get -o json` fixtures.

use std::time::Duration;

use serde_json::{Value, json};

use crate::data::verify::{
    FailOn, RolloutSnapshot, Step, Verdict, Verifier, VerifyOptions, VerifyReport, WorkloadRef,
    parse_duration,
};

fn verifier(target: &str, fail_on: FailOn) -> Verifier {
    Verifier::new(VerifyOptions {
        target: target.parse().unwrap(),
        namespace: "prod".to_string(),
        timeout: Duration::from_secs(300),
        settle: Duration::from_secs(60),
        fail_on,
    })
}

fn at(secs: u64) -> Duration {
    Duration::from_secs(secs)
}

fn template(image: &str) -> Value {
    json!({"spec": {"containers": [{"name": "app", "image": image}]}})
}

fn deployment(updated: u64, total: u64, available: u64) -> Value {
    json!({
        "metadata": {"name": "api", "uid": "d1", "generation": 2,
                     "annotations": {"deployment.kubernetes.io/revision": "2"}},
        "spec": {"replicas": 2, "selector": {"matchLabels": {"app": "api"}},
                 "template": template("api:2")},
        "status": {"observedGeneration": 2, "replicas": total, "updatedReplicas": updated,
                   "readyReplicas": available, "availableReplicas": available}
    })
}

fn replica_set(revision: &str) -> Value {
    json!({
        "metadata": {"name": format!("api-h{revision}"),
                     "labels": {"pod-template-hash": format!("h{revision}")},
                     "annotations": {"deployment.kubernetes.io/revision": revision},
                     "ownerReferences": [{"kind": "Deployment", "name": "api", "uid": "d1"}]},
        "spec": {"template": template(&format!("api:{revision}"))}
    })
}

fn container(ready: bool, restarts: u64) -> Value {
    json!({"name": "app", "ready": ready, "restartCount": restarts, "state": {"running": {}}})
}

fn waiting(reason: &str) -> Value {
    json!({"name": "app", "ready": false, "restartCount": 1,
           "state": {"waiting": {"reason": reason}}})
}

/// A pod of the Deployment's revision `revision`.
fn pod(name: &str, revision: &str, status: Value) -> Value {
    let ready = status["ready"] == true;
    json!({
        "metadata": {"name": name, "uid": name, "namespace": "prod",
                     "labels": {"app": "api", "pod-template-hash": format!("h{revision}")},
                     "ownerReferences": [{"kind": "ReplicaSet", "controller": true,
                                          "name": format!("api-h{revision}")}]},
        "spec": {"containers": [{"name": "app"}]},
        "status": {"phase": if ready { "Running" } else { "Pending" },
                   "containerStatuses": [status]}
    })
}

fn new_pods() -> Vec<Value> {
    vec![pod("new-a", "2", container(true, 0)), pod("new-b", "2", container(true, 0))]
}

fn snapshot(workload: Value, pods: Vec<Value>) -> RolloutSnapshot {
    RolloutSnapshot {
        workload,
        pods,
        revisions: vec![replica_set("1"), replica_set("2")],
        events: Vec::new(),
    }
}

fn healthy() -> RolloutSnapshot {
    snapshot(deployment(2, 2, 2), new_pods())
}

fn warning(uid: &str, pod: &str, reason: &str, message: &str, count: u64) -> Value {
    json!({
        "metadata": {"uid": uid}, "type": "Warning", "reason": reason, "message": message,
        "count": count, "lastTimestamp": "2026-10-14T00:00:00Z",
        "involvedObject": {"kind": "Pod", "name": pod, "namespace": "prod"}
    })
}

fn done(step: Step) -> VerifyReport {
    match step {
        Step::Done(report) => *report,
        Step::Continue(progress) => panic!("not decided yet: {progress}"),
    }
}

fn pending(step: Step) -> String {
    match step {
        Step::Continue(progress) => progress,
        Step::Done(report) => panic!("unexpected verdict: {report:?}"),
    }
}

#[test]
fn progressing_then_complete_then_healthy_after_the_settle_window() {
    let mut verifier = verifier("deploy/api", FailOn::Critical);
    let mixed = vec![pod("old-a", "1", container(true, 0)), new_pods().remove(0)];
    let progress = pending(verifier.observe(snapshot(deployment(1, 2, 2), mixed), at(0)));
    assert_eq!(progress, "1/2 replicas updated");
    assert!(pending(verifier.observe(healthy(), at(10))).contains("settling 0s/60s"));
    assert!(pending(verifier.observe(healthy(), at(69))).contains("settling 59s/60s"));

    let report = done(verifier.observe(healthy(), at(70)));
    assert_eq!((report.verdict, report.exit_code), (Verdict::Healthy, 0), "{report:?}");
    assert_eq!((report.revision.from, report.revision.to), (Some(1), Some(2)));
    assert_eq!(report.images.from, ["api:1"]);
    assert_eq!(report.images.to, ["api:2"]);
    assert_eq!(report.duration_secs, 70);
    assert_eq!(report.replicas.ready, 2);
    assert!(report.findings.is_empty());
}

#[test]
fn old_replica_set_pods_keep_the_rollout_progressing() {
    let mut verifier = verifier("deploy/api", FailOn::Critical);
    let mut pods = new_pods();
    let mut old = pod("old-a", "1", container(true, 0));
    old["metadata"]["deletionTimestamp"] = json!("2026-10-14T00:00:00Z");
    pods.push(old);
    let lingering = snapshot(deployment(2, 2, 2), pods.clone());
    assert_eq!(pending(verifier.observe(lingering, at(0))), "1 old pod(s) still running");

    let report = done(verifier.observe(snapshot(deployment(2, 2, 2), pods), at(300)));
    assert_eq!((report.verdict, report.exit_code), (Verdict::Timeout, 2));
}

#[test]
fn progress_deadline_exceeded_fails_without_waiting_for_the_timeout() {
    let mut workload = deployment(1, 3, 2);
    workload["status"]["conditions"] = json!([{
        "type": "Progressing", "status": "False", "reason": "ProgressDeadlineExceeded",
        "message": "ReplicaSet \"api-h2\" has timed out progressing."
    }]);
    let report = done(
        verifier("deploy/api", FailOn::Critical).observe(snapshot(workload, Vec::new()), at(5)),
    );
    assert_eq!((report.verdict, report.exit_code), (Verdict::Failed, 1));
    assert_eq!(report.findings[0].reason, "ProgressDeadlineExceeded");
}

#[test]
fn broken_new_pods_fail_fast_with_a_diagnosis_while_old_pods_stay_up() {
    let mut oom = container(false, 1);
    oom["lastState"] = json!({"terminated": {"reason": "OOMKilled", "exitCode": 137}});
    for (status, reason) in [
        (waiting("CrashLoopBackOff"), "CrashLoopBackOff"),
        (oom, "OOMKilled"),
        (waiting("ImagePullBackOff"), "ImagePullBackOff"),
        (waiting("ErrImagePull"), "ErrImagePull"),
        (waiting("CreateContainerConfigError"), "CreateContainerConfigError"),
    ] {
        let pods = vec![
            pod("old-a", "1", container(true, 0)),
            pod("old-b", "1", container(true, 0)),
            pod("new-a", "2", status),
        ];
        let step = verifier("deploy/api", FailOn::Critical)
            .observe(snapshot(deployment(1, 3, 2), pods), at(3));
        let report = done(step);
        assert_eq!((report.verdict, report.exit_code), (Verdict::Failed, 1), "{reason}");
        let finding = &report.findings[0];
        assert_eq!(finding.reason, reason);
        assert_eq!(finding.severity, "critical");
        assert_eq!(finding.pod.as_deref(), Some("new-a"));
        assert_eq!(finding.container.as_deref(), Some("app"));
        assert!(!finding.cause.is_empty());
        assert!(finding.next_command.starts_with("kubectl "), "{}", finding.next_command);
    }
}

#[test]
fn broken_old_pods_do_not_fail_the_rollout_that_replaces_them() {
    // Not observed yet: the "current" revision is still the broken one.
    let mut unobserved = deployment(2, 2, 0);
    unobserved["metadata"]["generation"] = json!(3);
    let broken = vec![pod("new-a", "2", waiting("CrashLoopBackOff"))];
    let mut first = verifier("deploy/api", FailOn::Critical);
    let progress = pending(first.observe(snapshot(unobserved, broken), at(0)));
    assert!(progress.contains("observe the new spec"), "{progress}");

    // Observed: only the old revision is broken.
    let mut pods = new_pods();
    pods.push(pod("old-a", "1", waiting("CrashLoopBackOff")));
    let step = verifier("deploy/api", FailOn::Critical)
        .observe(snapshot(deployment(2, 3, 2), pods), at(0));
    assert_eq!(pending(step), "1 old pod(s) still running");
}

#[test]
fn restarts_rising_during_the_settle_window_fail() {
    let mut verifier = verifier("deploy/api", FailOn::Critical);
    pending(verifier.observe(healthy(), at(0)));
    let restarted = vec![pod("new-a", "2", container(true, 1)), new_pods().remove(1)];
    let report = done(verifier.observe(snapshot(deployment(2, 2, 2), restarted), at(20)));
    assert_eq!(report.verdict, Verdict::Failed);
    assert_eq!(report.findings[0].reason, "RestartsIncreased");
}

#[test]
fn native_sidecar_restarts_count() {
    let sidecar_pod = |restarts: u64| {
        let mut pod = pod("new-a", "2", container(true, 0));
        pod["spec"]["initContainers"] = json!([{"name": "proxy", "restartPolicy": "Always"}]);
        pod["status"]["initContainerStatuses"] = json!([
            {"name": "proxy", "ready": true, "restartCount": restarts, "state": {"running": {}}}
        ]);
        pod
    };
    let mut verifier = verifier("deploy/api", FailOn::Critical);
    pending(verifier.observe(snapshot(deployment(2, 2, 2), vec![sidecar_pod(0)]), at(0)));
    let step = verifier.observe(snapshot(deployment(2, 2, 2), vec![sidecar_pod(1)]), at(5));
    let report = done(step);
    assert_eq!(report.findings[0].reason, "RestartsIncreased");
    assert_eq!(report.findings[0].container.as_deref(), Some("proxy"));
}

#[test]
fn a_pod_not_ready_at_the_end_of_the_window_fails() {
    let mut verifier = verifier("deploy/api", FailOn::Critical);
    pending(verifier.observe(healthy(), at(0)));
    let unready = vec![pod("new-a", "2", container(false, 0)), new_pods().remove(1)];
    pending(verifier.observe(snapshot(deployment(2, 2, 1), unready.clone()), at(30)));
    let report = done(verifier.observe(snapshot(deployment(2, 2, 1), unready), at(60)));
    assert_eq!(report.verdict, Verdict::Failed);
    assert_eq!(report.findings[0].reason, "NotReady");
}

#[test]
fn a_spec_change_during_the_window_restarts_it() {
    let mut verifier = verifier("deploy/api", FailOn::Critical);
    pending(verifier.observe(healthy(), at(0)));
    let mut scaled = healthy();
    scaled.workload["metadata"]["generation"] = json!(3);
    scaled.workload["status"]["observedGeneration"] = json!(3);
    assert!(pending(verifier.observe(scaled.clone(), at(50))).contains("settling 0s/60s"));
    assert!(pending(verifier.observe(scaled.clone(), at(70))).contains("settling 20s/60s"));
    assert_eq!(done(verifier.observe(scaled, at(110))).verdict, Verdict::Healthy);
}

/// Run a rollout in which `events` appear on a new pod after the first poll.
fn run_with_events(fail_on: FailOn, events: Vec<Value>) -> VerifyReport {
    let mut verifier = verifier("deploy/api", fail_on);
    pending(verifier.observe(healthy(), at(0)));
    let mut last = healthy();
    last.events = events;
    done(verifier.observe(last, at(60)))
}

#[test]
fn fail_on_decides_whether_warning_findings_fail() {
    let probe = || vec![warning("e1", "new-a", "Unhealthy", "Readiness probe failed: 503", 2)];
    let report = run_with_events(FailOn::Critical, probe());
    assert_eq!(report.verdict, Verdict::Healthy, "{report:?}");
    assert_eq!(report.findings[0].severity, "warning");
    assert_eq!(report.new_warning_events[0].reason, "Unhealthy");
    assert!(report.findings[0].next_command.contains("involvedObject.name=new-a"));

    let report = run_with_events(FailOn::Warning, probe());
    assert_eq!((report.verdict, report.exit_code), (Verdict::Failed, 1));
}

#[test]
fn critical_warning_events_fail_by_default() {
    let events = vec![warning("e1", "new-a", "BackOff", "Back-off restarting failed container", 1)];
    let report = run_with_events(FailOn::Critical, events);
    assert_eq!(report.verdict, Verdict::Failed);
    assert_eq!(report.findings[0].reason, "CrashLoopBackOff");
}

#[test]
fn only_new_events_about_new_pods_are_reported() {
    let seen = warning("seen", "new-a", "Unhealthy", "Liveness probe failed", 1);
    let mut verifier = verifier("deploy/api", FailOn::Warning);
    let mut first = healthy();
    first.events = vec![seen.clone()];
    pending(verifier.observe(first, at(0)));
    let mut last = healthy();
    last.events = vec![
        seen,
        warning("old", "old-a", "BackOff", "Back-off restarting failed container", 1),
        warning("other", "someone-else", "FailedScheduling", "0/3 nodes", 1),
    ];
    let report = done(verifier.observe(last, at(60)));
    assert_eq!(report.verdict, Verdict::Healthy, "{report:?}");
    assert!(report.new_warning_events.is_empty());
}

#[test]
fn restarts_before_completion_are_a_warning_only() {
    let pods = |restarts| vec![pod("new-a", "2", container(true, restarts))];
    for (fail_on, verdict) in
        [(FailOn::Critical, Verdict::Healthy), (FailOn::Warning, Verdict::Failed)]
    {
        let mut verifier = verifier("deploy/api", fail_on);
        pending(verifier.observe(snapshot(deployment(1, 3, 2), pods(0)), at(0)));
        pending(verifier.observe(snapshot(deployment(2, 2, 2), pods(1)), at(10)));
        let report = done(verifier.observe(snapshot(deployment(2, 2, 2), pods(1)), at(70)));
        assert_eq!(report.verdict, verdict, "{report:?}");
        assert_eq!(report.findings[0].reason, "RestartsDuringRollout");
    }
}

#[test]
fn a_paused_deployment_exits_2_at_once() {
    let mut workload = deployment(0, 2, 2);
    workload["spec"]["paused"] = json!(true);
    let report = done(
        verifier("deploy/api", FailOn::Critical).observe(snapshot(workload, new_pods()), at(0)),
    );
    assert_eq!((report.verdict, report.exit_code), (Verdict::Timeout, 2));
    assert!(report.summary.contains("paused"));
}

fn statefulset(strategy: Value, updated: u64) -> Value {
    json!({
        "metadata": {"name": "db", "uid": "s1", "generation": 4},
        "spec": {"replicas": 3, "updateStrategy": strategy, "template": template("db:2"),
                 "selector": {"matchLabels": {"app": "db"}}},
        "status": {"observedGeneration": 4, "replicas": 3, "readyReplicas": 3,
                   "updatedReplicas": updated, "currentRevision": "db-old",
                   "updateRevision": "db-new"}
    })
}

/// A StatefulSet/DaemonSet pod with the given controller-revision-hash.
fn owned_pod(kind: &str, name: &str, owner: &str, hash: &str) -> Value {
    json!({
        "metadata": {"name": name, "uid": name, "labels": {"controller-revision-hash": hash},
                     "ownerReferences": [{"kind": kind, "name": owner, "controller": true}]},
        "spec": {"containers": [{"name": "app"}]},
        "status": {"phase": "Running", "containerStatuses": [container(true, 0)]}
    })
}

fn controller_revision(name: &str, hash: &str, owner: &str, revision: u64, image: &str) -> Value {
    json!({
        "metadata": {"name": name, "labels": {"controller-revision-hash": hash},
                     "ownerReferences": [{"uid": owner}]},
        "revision": revision,
        "data": {"spec": {"template": template(image)}}
    })
}

fn sts_snapshot(workload: Value, hashes: [&str; 3]) -> RolloutSnapshot {
    RolloutSnapshot {
        workload,
        pods: hashes
            .iter()
            .enumerate()
            .map(|(i, hash)| owned_pod("StatefulSet", &format!("db-{i}"), "db", hash))
            .collect(),
        revisions: vec![
            controller_revision("db-old", "db-old", "s1", 1, "db:1"),
            controller_revision("db-new", "db-new", "s1", 2, "db:2"),
        ],
        events: Vec::new(),
    }
}

#[test]
fn statefulset_partition_and_on_delete_are_reported_as_unverifiable() {
    for (strategy, word) in [
        (json!({"type": "RollingUpdate", "rollingUpdate": {"partition": 2}}), "partition"),
        (json!({"type": "OnDelete"}), "OnDelete"),
    ] {
        let snapshot = sts_snapshot(statefulset(strategy, 1), ["db-old", "db-old", "db-new"]);
        let report = done(verifier("sts/db", FailOn::Critical).observe(snapshot, at(0)));
        assert_eq!((report.verdict, report.exit_code), (Verdict::Timeout, 2));
        assert!(report.summary.contains(word), "{}", report.summary);
        assert_eq!(report.findings[0].reason, "Unverifiable");
    }
}

#[test]
fn statefulset_completes_when_the_revisions_match() {
    let mut verifier = verifier("sts/db", FailOn::Critical);
    let rolling = json!({"type": "RollingUpdate"});
    let step = verifier.observe(
        sts_snapshot(statefulset(rolling.clone(), 1), ["db-old", "db-old", "db-new"]),
        at(0),
    );
    assert_eq!(pending(step), "1/3 pods on the new revision");
    let mut finished = statefulset(rolling, 3);
    finished["status"]["currentRevision"] = json!("db-new");
    let new = ["db-new", "db-new", "db-new"];
    pending(verifier.observe(sts_snapshot(finished.clone(), new), at(30)));
    let report = done(verifier.observe(sts_snapshot(finished, new), at(90)));
    assert_eq!(report.verdict, Verdict::Healthy, "{report:?}");
    assert_eq!((report.revision.from, report.revision.to), (Some(1), Some(2)));
    assert_eq!(report.images.from, ["db:1"]);
}

#[test]
fn daemonset_waits_for_every_node_then_passes() {
    let daemonset = |updated: u64, available: u64| {
        json!({
            "metadata": {"name": "agent", "uid": "a1", "generation": 2},
            "spec": {"template": template("agent:2"),
                     "selector": {"matchLabels": {"app": "agent"}}},
            "status": {"observedGeneration": 2, "desiredNumberScheduled": 2,
                       "updatedNumberScheduled": updated, "numberReady": available,
                       "numberAvailable": available}
        })
    };
    let state = |updated, available, hash: &str| RolloutSnapshot {
        workload: daemonset(updated, available),
        pods: vec![owned_pod("DaemonSet", "agent-x", "agent", hash)],
        revisions: vec![
            controller_revision("agent-111", "111", "a1", 1, "agent:1"),
            controller_revision("agent-222", "222", "a1", 2, "agent:2"),
        ],
        events: Vec::new(),
    };
    let mut verifier = verifier("ds/agent", FailOn::Critical);
    assert_eq!(pending(verifier.observe(state(1, 2, "111"), at(0))), "1/2 nodes updated");
    assert_eq!(pending(verifier.observe(state(2, 1, "222"), at(5))), "1/2 nodes available");
    pending(verifier.observe(state(2, 2, "222"), at(10)));
    let report = done(verifier.observe(state(2, 2, "222"), at(70)));
    assert_eq!(report.verdict, Verdict::Healthy, "{report:?}");
    assert_eq!(report.replicas.desired, 2);
    assert_eq!(report.images.from, ["agent:1"]);
}

#[test]
fn durations_parse_with_units() {
    for (input, secs) in [("90s", 90), ("5m", 300), ("1h30m", 5400), ("45", 45), ("0s", 0)] {
        assert_eq!(parse_duration(input), Ok(at(secs)), "{input}");
    }
    for input in ["", "s", "5x", "1m30", "-5s", "25h", "99999999999999999999s"] {
        assert!(parse_duration(input).is_err(), "{input}");
    }
    assert!("deploy".parse::<WorkloadRef>().is_err());
}
