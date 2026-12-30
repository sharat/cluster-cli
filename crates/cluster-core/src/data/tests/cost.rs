use jiff::Timestamp;
use serde_json::{Value, json};

use super::*;

fn now() -> Timestamp {
    "2026-06-30T00:00:00Z".parse().expect("timestamp")
}

fn pod(namespace: &str, name: &str, node: &str, team: Option<&str>) -> Value {
    let labels = team.map_or_else(|| json!({}), |team| json!({"team": team}));
    json!({
        "metadata": {"name": name, "namespace": namespace, "labels": labels},
        "spec": {"nodeName": node, "containers": [{
            "name": "app",
            "resources": {"requests": {"cpu": "1", "memory": "1Gi"}}
        }]},
        "status": {"phase": "Running"}
    })
}

fn node(name: &str, pool: &str) -> Value {
    json!({"metadata": {"name": name, "labels": {"agentpool": pool}}})
}

fn pricing(toml: &str) -> Pricing {
    let config: CostConfig = toml::from_str(toml).expect("cost config");
    Pricing::resolve(&config, None, None).expect("pricing")
}

fn report(
    inputs: &CostInputs,
    pricing: &Pricing,
    by: GroupBy,
    opencost: Option<Result<OpenCostData, String>>,
) -> CostReport {
    let options =
        ReportOptions { scope: ALL_NAMESPACES, context: None, by, include_waste: true, now: now() };
    build_report(inputs, pricing, opencost, options)
}

/// Two pods requesting 1 core and 1 GiB: one idle, one without metrics.
fn inputs() -> CostInputs {
    CostInputs {
        pods: vec![pod("shop", "api", "n1", Some("web")), pod("ops", "cron", "n2", None)],
        top_output: "shop api 0m 0Mi\n".to_string(),
        nodes: Some(vec![node("n1", "Spot"), node("n2", "system")]),
        ..CostInputs::default()
    }
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 0.011
}

#[test]
fn a_month_is_730_hours_of_each_price() {
    let rate = Rate { cpu_core_hour: 0.031611, memory_gib_hour: 0.004237 };
    assert!(close(rate.cpu_month(1000), 23.08));
    assert!(close(rate.memory_month(1024), 3.09));
    assert!(close(rate.month(500, 2048), 17.72));
}

#[test]
fn money_is_grouped_and_respects_minor_units() {
    assert_eq!(format_money("USD", 1_234_567.891), "USD 1,234,567.89");
    assert_eq!(format_money("EUR", 0.0), "EUR 0.00");
    assert_eq!(format_money("JPY", 1234.4), "JPY 1,234");
    assert_eq!(format_money("USD", -12.5), "USD -12.50");
    assert_eq!(format_money("USD", -0.001), "USD 0.00");
}

#[test]
fn example_defaults_are_labelled_as_such() {
    let report = report(&inputs(), &pricing(""), GroupBy::Namespace, None);
    assert_eq!(report.pricing.source, PriceSource::ExampleDefaults);
    assert_eq!(report.totals.allocated_source, PriceSource::ExampleDefaults);
    // 2 x (1 core + 1 GiB).
    assert!(close(report.totals.allocated_monthly, 52.34));
    assert_eq!(
        serde_json::to_value(report.pricing.source).expect("json"),
        json!("price model (example defaults)")
    );
}

#[test]
fn node_pool_prices_override_the_base_price() {
    let pricing = pricing(
        "cpu_core_hour = 0.1\nmemory_gib_hour = 0.01\n[node_pools.spot]\ncpu_core_hour = 0.02\n",
    );
    let report = report(&inputs(), &pricing, GroupBy::Namespace, None);
    let row = |key: &str| {
        report.chargeback.rows.iter().find(|r| r.key == key).expect("row").allocated_monthly
    };
    // The `Spot` pool matches case-insensitively and keeps the base memory price.
    assert!(close(row("shop"), (0.02 + 0.01) * 730.0));
    assert!(close(row("ops"), (0.1 + 0.01) * 730.0));
    assert_eq!(report.pricing.source, PriceSource::Configured);
}

#[test]
fn command_line_prices_beat_config_and_pool_prices() {
    let config: CostConfig =
        toml::from_str("cpu_core_hour = 0.5\n[node_pools.spot]\ncpu_core_hour = 0.02\n")
            .expect("cost config");
    let pricing = Pricing::resolve(&config, Some(1.0), Some(0.0)).expect("pricing");
    let report = report(&inputs(), &pricing, GroupBy::Namespace, None);
    assert!(close(report.totals.allocated_monthly, 2.0 * 730.0));
}

#[test]
fn a_pool_price_that_matches_no_node_leaves_the_defaults_labelled() {
    let report = report(
        &inputs(),
        &pricing("[node_pools.gpu]\ncpu_core_hour = 9.0\n"),
        GroupBy::Namespace,
        None,
    );
    assert_eq!(report.pricing.source, PriceSource::ExampleDefaults);
}

#[test]
fn negative_and_non_finite_prices_are_rejected() {
    for toml in ["cpu_core_hour = -1.0", "storage_gib_month = nan"] {
        let config: CostConfig = toml::from_str(toml).expect("cost config");
        assert!(Pricing::resolve(&config, None, None).is_err(), "{toml}");
    }
}

#[test]
fn reclaimable_cost_prices_the_rightsizing_result() {
    let report = report(&inputs(), &pricing(""), GroupBy::Namespace, None);
    let api = &report.workloads[0];
    assert_eq!(api.name, "api");
    assert_eq!(api.verdict, "over");
    // Right-sizing suggests 10m and 16Mi, so 990m and 1008Mi are reclaimable.
    assert_eq!((api.reclaimable_cpu_millicores, api.reclaimable_memory_mb), (990, 1008));
    let rate = Rate { cpu_core_hour: 0.031611, memory_gib_hour: 0.004237 };
    assert!(close(api.reclaimable_monthly, rate.month(990, 1008)));
    assert!(close(report.totals.reclaimable_monthly, api.reclaimable_monthly));
    // The unmeasured pod costs money but is neither used nor reclaimable.
    assert_eq!(report.totals.used_monthly, 0.0);
    assert_eq!(report.workloads[1].verdict, "no metrics");
}

#[test]
fn chargeback_by_label_has_an_unallocated_bucket() {
    let by = GroupBy::parse("label=team").expect("group");
    let report = report(&inputs(), &pricing(""), by, None);
    assert_eq!(report.chargeback.by, "label=team");
    let mut keys: Vec<_> = report.chargeback.rows.iter().map(|r| r.key.as_str()).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["unallocated", "web"]);
    let web = report.chargeback.rows.iter().find(|r| r.key == "web").expect("web");
    assert!(close(web.reclaimable_monthly, report.totals.reclaimable_monthly));
    let total: f64 = report.chargeback.rows.iter().map(|r| r.allocated_monthly).sum();
    assert!(close(total, report.totals.allocated_monthly));
}

#[test]
fn group_by_rejects_unknown_forms() {
    assert_eq!(GroupBy::parse("namespace"), Ok(GroupBy::Namespace));
    for bad in ["label=", "label", "node", "owner=x"] {
        assert!(GroupBy::parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn csv_has_a_row_per_group_and_defuses_formulas() {
    let mut report = report(&inputs(), &pricing(""), GroupBy::Namespace, None);
    report.currency = "=cmd,1".to_string();
    let csv = chargeback_csv(&report);
    let lines: Vec<_> = csv.lines().collect();
    assert_eq!(lines.len(), 3);
    assert!(lines[0].starts_with("namespace,pods,allocated_monthly"));
    assert!(lines[1].contains("\"'=cmd,1\""));
    assert!(lines[1].ends_with("price model (example defaults),price model (example defaults)"));
    assert!(write_chargeback_csv(&report, "../escape.csv").is_err());
}

/// A day of data, so the window is scaled by 730/24.
const OPENCOST_NAMESPACES: &str = r#"{"code":200,"data":[{
    "shop": {"name":"shop","minutes":1440,"totalCost":2.4},
    "ops": {"name":"ops","minutes":60,"totalCost":0.24},
    "__idle__": {"name":"__idle__","minutes":1440,"totalCost":100}
}]}"#;
const OPENCOST_CONTROLLERS: &str = r#"{"code":200,"data":[{
    "pod:api": {"name":"pod:api","minutes":1440,"totalCost":1.2,
                "properties":{"namespace":"shop","controller":"api","controllerKind":"pod"}},
    "cron": {"name":"cron","minutes":1440,"totalCost":5.0}
}]}"#;

#[test]
fn opencost_allocations_are_scaled_to_a_month_without_idle() {
    let data = parse_opencost(OPENCOST_NAMESPACES, OPENCOST_CONTROLLERS).expect("parse");
    assert!(close(data.namespaces["shop"], 73.0));
    assert!(close(data.namespaces["ops"], 7.3));
    assert!(!data.namespaces.contains_key("__idle__"));
    // Entries without a namespace are not attributed to a workload.
    assert_eq!(data.controllers.len(), 1);
}

#[test]
fn opencost_errors_are_rejected() {
    for body in ["nope", r#"{"code":500,"data":[]}"#, r#"{"code":200}"#, r#"{"data":[{}]}"#] {
        assert!(parse_opencost(body, OPENCOST_CONTROLLERS).is_err(), "{body}");
    }
}

#[test]
fn opencost_replaces_allocated_cost_only() {
    let data = parse_opencost(OPENCOST_NAMESPACES, OPENCOST_CONTROLLERS).expect("parse");
    let report = report(&inputs(), &pricing(""), GroupBy::Namespace, Some(Ok(data)));
    assert_eq!(report.totals.allocated_source, PriceSource::OpenCost);
    assert!(close(report.totals.allocated_monthly, 80.3));
    assert_eq!(report.totals.reclaimable_source, PriceSource::ExampleDefaults);
    let api = report.workloads.iter().find(|w| w.name == "api").expect("api");
    assert_eq!(api.allocated_source, PriceSource::OpenCost);
    assert!(close(api.allocated_monthly, 36.5));
    let cron = report.workloads.iter().find(|w| w.name == "cron").expect("cron");
    assert_eq!(cron.allocated_source, PriceSource::ExampleDefaults);
}

#[test]
fn an_opencost_error_falls_back_to_the_price_model() {
    let report = report(
        &inputs(),
        &pricing(""),
        GroupBy::Namespace,
        Some(Err("connection refused".to_string())),
    );
    assert_eq!(report.totals.allocated_source, PriceSource::ExampleDefaults);
    assert!(close(report.totals.allocated_monthly, 52.34));
    assert!(report.notes.iter().any(|n| n.contains("connection refused")));
}

fn waste(inputs: CostInputs, pricing: &Pricing) -> Vec<WasteFinding> {
    report(&inputs, pricing, GroupBy::Namespace, None).waste.expect("waste was requested")
}

fn rules<'a>(findings: &'a [WasteFinding], rule: &str) -> Vec<&'a WasteFinding> {
    findings.iter().filter(|f| f.rule == rule).collect()
}

fn claim(name: &str, phase: &str) -> Value {
    json!({"metadata": {"name": name, "namespace": "shop"},
           "status": {"phase": phase, "capacity": {"storage": "10Gi"}}})
}

#[test]
fn bound_claims_no_pod_uses_are_reported_with_their_price() {
    let mut consumer = pod("shop", "api", "n1", None);
    consumer["spec"]["volumes"] = json!([
        {"name": "data", "persistentVolumeClaim": {"claimName": "used"}},
        {"name": "scratch", "ephemeral": {}},
    ]);
    let found = waste(
        CostInputs {
            pods: vec![consumer],
            pvcs: Some(vec![
                claim("used", "Bound"),
                claim("api-scratch", "Bound"),
                claim("orphan", "Bound"),
                claim("waiting", "Pending"),
            ]),
            ..CostInputs::default()
        },
        &pricing("storage_gib_month = 0.1"),
    );
    let claims = rules(&found, "unmounted-pvc");
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].name, "orphan");
    assert_eq!(claims[0].severity, "warning");
    assert_eq!(claims[0].monthly_cost, Some(1.0));
    assert_eq!(claims[0].command, "kubectl get pvc orphan -n shop -o yaml");
}

#[test]
fn released_and_available_volumes_are_reported() {
    let volume = |name: &str, phase: &str| {
        json!({"metadata": {"name": name}, "spec": {"capacity": {"storage": "1Gi"}},
               "status": {"phase": phase}})
    };
    let found = waste(
        CostInputs {
            pvs: Some(vec![
                volume("free", "Available"),
                volume("old", "Released"),
                volume("live", "Bound"),
            ]),
            ..CostInputs::default()
        },
        &pricing(""),
    );
    let volumes = rules(&found, "idle-pv");
    let summary: Vec<_> = volumes.iter().map(|f| (f.name.as_str(), f.severity)).collect();
    assert_eq!(summary, [("old", "warning"), ("free", "elevated")]);
    assert_eq!(volumes[0].monthly_cost, None);
}

#[test]
fn load_balancers_without_ready_endpoints_are_reported() {
    let service = |name: &str, kind: &str| json!({"metadata": {"name": name, "namespace": "shop"}, "spec": {"type": kind}});
    let slice = |service: &str, ready: bool| {
        json!({"metadata": {"namespace": "shop",
                            "labels": {"kubernetes.io/service-name": service}},
               "endpoints": [{"conditions": {"ready": ready}}]})
    };
    let mut inputs = CostInputs {
        services: Some(vec![
            service("live", "LoadBalancer"),
            service("down", "LoadBalancer"),
            service("empty", "LoadBalancer"),
            service("internal", "ClusterIP"),
        ]),
        endpoint_slices: Some(vec![slice("live", true), slice("down", false)]),
        ..CostInputs::default()
    };
    let found = waste(inputs.clone(), &pricing("load_balancer_month = 18.0"));
    let names: Vec<_> =
        rules(&found, "idle-load-balancer").iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["down", "empty"]);
    assert_eq!(found[0].monthly_cost, Some(18.0));

    // Without EndpointSlices nothing can be concluded.
    inputs.endpoint_slices = None;
    assert!(waste(inputs, &pricing("")).is_empty());
}

#[test]
fn workloads_scaled_to_zero_are_reported() {
    let workload = |name: &str, replicas: u64, conditions: Value| {
        json!({"metadata": {"name": name, "namespace": "shop"},
               "spec": {"replicas": replicas}, "status": {"conditions": conditions}})
    };
    let found = waste(
        CostInputs {
            deployments: Some(vec![
                workload("off", 0, json!([{"lastUpdateTime": "2026-06-20T00:00:00Z"}])),
                workload("on", 2, json!([])),
            ]),
            statefulsets: Some(vec![workload("db", 0, json!([]))]),
            ..CostInputs::default()
        },
        &pricing(""),
    );
    let details: Vec<_> =
        rules(&found, "scaled-to-zero").iter().map(|f| (f.kind, f.detail.as_str())).collect();
    assert_eq!(
        details,
        [("Deployment", "scaled to 0; last status update 10d ago"), ("StatefulSet", "scaled to 0")]
    );
}

#[test]
fn namespaces_need_every_pod_measured_and_idle() {
    let mut inputs = CostInputs {
        pods: vec![pod("quiet", "a", "n1", None), pod("busy", "b", "n1", None)],
        top_output: "quiet a 1m 10Mi\nbusy b 900m 900Mi\n".to_string(),
        ..CostInputs::default()
    };
    let found = waste(inputs.clone(), &pricing(""));
    let idle = rules(&found, "idle-namespace");
    assert_eq!(idle.len(), 1);
    assert_eq!(idle[0].name, "quiet");
    assert_eq!(idle[0].command, "kubectl top pods -n quiet");

    inputs.pods.push(pod("quiet", "unmeasured", "n1", None));
    assert!(rules(&waste(inputs, &pricing("")), "idle-namespace").is_empty());
}

#[test]
fn finished_jobs_and_pods_are_reported_after_a_week() {
    let job = |name: &str, done: &str| {
        json!({"metadata": {"name": name, "namespace": "shop"},
               "status": {"completionTime": done}})
    };
    let finished = |name: &str, done: &str, owner: Option<&str>| {
        let owners = owner.map(|owner| json!([{"kind": "Job", "name": owner}]));
        json!({"metadata": {"name": name, "namespace": "shop", "ownerReferences": owners},
               "status": {"phase": "Succeeded", "containerStatuses": [
                   {"state": {"terminated": {"finishedAt": done}}}]}})
    };
    let (old, recent) = ("2026-06-01T00:00:00Z", "2026-06-29T00:00:00Z");
    let found = waste(
        CostInputs {
            jobs: Some(vec![job("old-job", old), job("new-job", recent)]),
            pods: vec![
                finished("old-job-x", old, Some("old-job")),
                finished("stray", old, None),
                finished("fresh", recent, None),
            ],
            ..CostInputs::default()
        },
        &pricing(""),
    );
    let names: Vec<_> = found.iter().map(|f| (f.rule, f.name.as_str())).collect();
    assert_eq!(names, [("lingering-job", "old-job"), ("lingering-pod", "stray")]);
}

#[test]
fn every_suggested_command_is_read_only() {
    let found = waste(
        CostInputs { pvcs: Some(vec![claim("orphan", "Bound")]), ..CostInputs::default() },
        &pricing(""),
    );
    for finding in found {
        let args: Vec<_> = finding.command.split(' ').skip(1).collect();
        assert!(
            crate::data::collector::ensure_readonly_kubectl_args("kubectl", &args).is_ok(),
            "{}",
            finding.command
        );
    }
}

#[cfg(unix)]
#[test]
fn csv_export_is_private_and_never_overwrites() {
    use std::os::unix::fs::PermissionsExt;

    let report = report(&inputs(), &pricing(""), GroupBy::Namespace, None);
    let path = format!("cost-export-test-{}.csv", std::process::id());
    write_chargeback_csv(&report, &path).expect("first export");
    let mode = std::fs::metadata(&path).expect("metadata").permissions().mode();
    let again = write_chargeback_csv(&report, &path);
    std::fs::remove_file(&path).expect("cleanup");
    assert_eq!(mode & 0o777, 0o600);
    assert!(again.is_err());
}
