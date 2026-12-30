use jiff::Timestamp;
use serde_json::{Value, json};

use crate::data::delivery::*;
use crate::data::models::IncidentSeverity::{Critical, Elevated, Warning};

fn fixture(text: &str) -> Value {
    serde_json::from_str(text).expect("fixture is valid JSON")
}

macro_rules! fixture {
    ($name:literal) => {
        include_str!(concat!("fixtures/delivery/", $name))
    };
}

#[test]
fn healthy_argo_application() {
    let app = parse_argo_app(&fixture(fixture!("argo_healthy.json")));
    assert_eq!(app.severity, None);
    assert_eq!(app.project, "shop");
    assert_eq!(app.destination_namespace.as_deref(), Some("shop"));
    assert_eq!(app.revision.as_deref(), Some("4f2a9c1"));
    assert_eq!(app.path.as_deref(), Some("apps/web"));
    assert_eq!(app.target_revision.as_deref(), Some("main"));
    assert_eq!(app.operation_phase.as_deref(), Some("Succeeded"));
    assert_eq!(app.last_synced_at.as_deref(), Some("2026-12-01T10:00:00Z"));
    assert!(app.resources.is_empty());
}

#[test]
fn out_of_sync_multi_source_application() {
    let app = parse_argo_app(&fixture(fixture!("argo_out_of_sync.json")));
    assert_eq!(app.severity, Some(Warning));
    assert_eq!(app.project, "default");
    assert_eq!(app.destination_server.as_deref(), Some("in-cluster"));
    assert_eq!(app.repo.as_deref(), Some("https://git.example.com/deploy.git"));
    assert_eq!(app.path.as_deref(), Some("api"));
    assert_eq!(app.revision.as_deref(), Some("1.4.2"));
    assert_eq!(app.resources.len(), 1);
    assert_eq!(app.resources[0].name, "api-config");
}

#[test]
fn degraded_application_is_critical_with_its_resources() {
    let app = parse_argo_app(&fixture(fixture!("argo_degraded.json")));
    assert_eq!(app.severity, Some(Critical));
    assert_eq!(app.operation_phase.as_deref(), Some("Failed"));
    assert_eq!(app.resources[0].message.as_deref(), Some("Progress deadline exceeded"));
}

#[test]
fn argo_severity_mapping() {
    let severity = |sync: &str, health: &str| {
        parse_argo_app(&json!({"status": {"sync": {"status": sync}, "health": {"status": health}}}))
            .severity
    };
    assert_eq!(severity("Synced", "Progressing"), Some(Warning));
    assert_eq!(severity("Synced", "Missing"), Some(Warning));
    assert_eq!(severity("Synced", "Suspended"), Some(Elevated));
    assert_eq!(severity("Unknown", "Healthy"), Some(Elevated));
    assert_eq!(severity("OutOfSync", "Degraded"), Some(Critical));
    assert_eq!(parse_argo_app(&json!({})).severity, Some(Elevated));
}

#[test]
fn flux_items() {
    let kustomization = parse_flux_item(&fixture(fixture!("flux_kustomization_failed.json")));
    assert_eq!(kustomization.severity, Some(Critical));
    assert_eq!(kustomization.reason.as_deref(), Some("BuildFailed"));
    assert_eq!(kustomization.applied_revision.as_deref(), Some("main@sha1:aaaa"));
    assert_eq!(kustomization.attempted_revision.as_deref(), Some("main@sha1:bbbb"));
    assert_eq!(kustomization.source.as_deref(), Some("GitRepository/flux-system"));

    let release = parse_flux_item(&fixture(fixture!("flux_helmrelease_v2.json")));
    assert_eq!(release.severity, Some(Critical));
    assert_eq!(release.applied_revision.as_deref(), Some("6.7.0"));
    assert_eq!(release.attempted_revision.as_deref(), Some("6.7.1"));
    assert_eq!(release.source.as_deref(), Some("HelmRepository/podinfo"));

    let suspended = parse_flux_item(&fixture(fixture!("flux_suspended.json")));
    assert_eq!(suspended.severity, Some(Elevated));
    assert!(suspended.suspended);
    assert_eq!(suspended.applied_revision.as_deref(), Some("1.0.0"));
    assert_eq!(suspended.source.as_deref(), Some("OCIRepository/old"));

    let git = parse_flux_item(&fixture(fixture!("flux_git_healthy.json")));
    assert_eq!(git.severity, None);
    assert_eq!(git.applied_revision.as_deref(), Some("main@sha1:bbbb"));
    assert_eq!(git.source.as_deref(), Some("ssh://github.com/example/fleet"));
}

#[test]
fn flux_progressing_and_unknown_states() {
    let item = |conditions: Value, kind: &str, kind_type: &str| {
        parse_flux_item(&json!({
            "kind": kind, "spec": {"type": kind_type}, "status": {"conditions": conditions}
        }))
    };
    let progressing = json!([{"type": "Ready", "status": "Unknown", "reason": "Progressing"}]);
    assert_eq!(item(progressing, "Kustomization", "").severity, Some(Warning));
    assert_eq!(item(json!([]), "Kustomization", "").severity, Some(Elevated));
    assert_eq!(item(json!([]), "HelmRepository", "oci").severity, None);
}

#[test]
fn helm_releases_from_table_output() {
    let revisions = parse_helm_table(fixture!("helm_secrets_table.txt"), "*");
    assert_eq!(revisions.len(), 6, "non-Helm rows are ignored");

    let now = Timestamp::from_second(1_796_800_000).unwrap();
    let releases = build_helm_releases(revisions, now);
    let find = |name: &str| releases.iter().find(|r| r.name == name).unwrap();

    let web = find("web");
    assert_eq!((web.namespace.as_str(), web.revision, web.history), ("shop", 2, 2));
    assert_eq!(web.severity, None);
    assert_eq!(
        web.last_modified,
        Timestamp::from_second(1_796_500_000).ok().map(|at| at.to_string()),
        "falls back to createdAt"
    );

    let api = find("api");
    assert_eq!(api.revision, 10, "revisions compare as numbers");
    assert!(api.failed);
    assert_eq!(api.severity, Some(Critical));

    let stuck = find("my.app");
    assert!(stuck.stuck_pending);
    assert_eq!(stuck.severity, Some(Warning));

    assert!(!find("new").stuck_pending, "pending for under ten minutes");
}

#[test]
fn namespaced_helm_listing_has_no_namespace_column() {
    let revisions = parse_helm_table(fixture!("helm_configmaps_table.txt"), "apps");
    assert_eq!(revisions.len(), 1);
    assert_eq!(revisions[0].namespace, "apps");
    assert_eq!(revisions[0].status, "deployed");
    assert_eq!(revisions[0].modified, Some(1_796_000_000));
    assert!(parse_helm_table("", "apps").is_empty());
}

#[test]
fn chart_labels_split_at_the_version() {
    assert_eq!(split_chart_label("demo-0.1.0"), Some(("demo", "0.1.0".into())));
    assert_eq!(
        split_chart_label("kube-prometheus-stack-65.1.0"),
        Some(("kube-prometheus-stack", "65.1.0".into()))
    );
    assert_eq!(split_chart_label("s3-v2-1.2.3-rc.1_5"), Some(("s3-v2", "1.2.3-rc.1+5".into())));
    assert_eq!(split_chart_label("unknown"), None);
}

#[test]
fn chart_metadata_comes_only_from_agreeing_workload_labels() {
    let now = Timestamp::from_second(1_796_800_000).unwrap();
    let mut releases =
        build_helm_releases(parse_helm_table(fixture!("helm_secrets_table.txt"), "*"), now);
    let workload = |release: &str, chart: &str| {
        json!({"metadata": {
            "namespace": "shop",
            "annotations": {"meta.helm.sh/release-name": release, "meta.helm.sh/release-namespace": "shop"},
            "labels": {"helm.sh/chart": chart, "app.kubernetes.io/version": "2.0"},
        }})
    };
    apply_chart_metadata(
        &mut releases,
        &[workload("web", "web-1.2.3"), workload("api", "api-1.0.0"), workload("api", "db-3.0.0")],
    );
    let find = |name: &str| releases.iter().find(|r| r.name == name).unwrap();
    assert_eq!((find("web").chart.as_str(), find("web").chart_version.as_str()), ("web", "1.2.3"));
    assert_eq!(find("web").app_version, "2.0");
    assert_eq!(find("api").chart, "unknown", "subcharts disagree");
    assert_eq!(find("new").app_version, "unknown");
}

#[test]
fn severity_serializes_as_a_name() {
    let app = parse_argo_app(&fixture(fixture!("argo_healthy.json")));
    assert_eq!(serde_json::to_value(&app).unwrap()["severity"], "healthy");
    let app = parse_argo_app(&fixture(fixture!("argo_degraded.json")));
    assert_eq!(serde_json::to_value(&app).unwrap()["severity"], "critical");
}

#[test]
fn unavailable_reasons() {
    let classify = classify_unavailable;
    assert_eq!(
        classify("error: the server doesn't have a resource type \"applications\""),
        Availability::NotInstalled
    );
    assert_eq!(
        classify("Error from server (NotFound): Unable to list"),
        Availability::NotInstalled
    );
    assert_eq!(classify("secrets is forbidden: User"), Availability::Forbidden);
    assert_eq!(classify("Unable to connect to the server"), Availability::Error);
}
