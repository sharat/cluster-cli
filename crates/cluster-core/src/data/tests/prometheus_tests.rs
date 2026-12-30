use super::*;

fn config(url: Option<&str>) -> PrometheusConfig {
    PrometheusConfig { url: url.map(str::to_string), ..Default::default() }
}

fn window(text: &str) -> Window {
    Window::parse(text).unwrap()
}

#[test]
fn queries_are_exact_promql() {
    let q = build_queries(&JobLabels::default(), "prod", &window("7d"), 0.95);
    assert_eq!(
        q.cpu_percentile,
        r#"quantile_over_time(0.95, max by (namespace, pod, container) (rate(container_cpu_usage_seconds_total{namespace="prod",container!="",container!="POD"}[5m]))[7d:5m])"#
    );
    assert_eq!(
        q.cpu_max,
        r#"max_over_time(max by (namespace, pod, container) (rate(container_cpu_usage_seconds_total{namespace="prod",container!="",container!="POD"}[5m]))[7d:5m])"#
    );
    assert_eq!(
        q.memory_percentile,
        r#"quantile_over_time(0.95, max by (namespace, pod, container) (container_memory_working_set_bytes{namespace="prod",container!="",container!="POD"})[7d:5m])"#
    );
    assert_eq!(
        q.memory_max,
        r#"max by (namespace, pod, container) (max_over_time(container_memory_working_set_bytes{namespace="prod",container!="",container!="POD"}[7d]))"#
    );
}

#[test]
fn queries_honor_label_overrides_all_namespaces_and_short_windows() {
    let labels = JobLabels {
        namespace: "kubernetes_namespace".to_string(),
        pod: "pod_name".to_string(),
        container: "container_name".to_string(),
        job: Some(r#"kubelet"x\"#.to_string()),
    };
    let q = build_queries(&labels, ALL_NAMESPACES, &window("5m"), 0.5);
    assert_eq!(
        q.cpu_percentile,
        r#"quantile_over_time(0.5, max by (kubernetes_namespace, pod_name, container_name) (rate(container_cpu_usage_seconds_total{container_name!="",container_name!="POD",job="kubelet\"x\\"}[5m]))[5m:30s])"#
    );
}

#[test]
fn subquery_step_scales_with_the_window() {
    for (text, step) in [("1m", "15s"), ("5m", "30s"), ("30m", "3m"), ("1h", "5m"), ("2w", "5m")] {
        assert_eq!(window(text).step(), step, "{text}");
    }
}

#[test]
fn windows_and_percentiles_are_validated() {
    assert_eq!(window("1h30m").secs, 5400);
    for bad in ["", "7", "d", "7x", "30s", "7d]) or vector(1", "99999999999999999999d"] {
        assert!(Window::parse(bad).is_err(), "{bad}");
    }
    for bad in [0.0, -1.0, 1.5, f64::NAN] {
        let overrides = Overrides { percentile: Some(bad), ..Default::default() };
        assert!(resolve(&config(None), overrides, None).is_err(), "{bad}");
    }
}

#[test]
fn url_precedence_is_flag_then_env_then_config() {
    let config = config(Some("https://config.example"));
    let url = |flag: Option<&str>, env: Option<&str>| {
        let overrides = Overrides { url: flag, ..Default::default() };
        resolve(&config, overrides, env).unwrap().unwrap().url.host_str().unwrap().to_string()
    };
    assert_eq!(url(Some("https://flag.example"), Some("https://env.example")), "flag.example");
    assert_eq!(url(None, Some("https://env.example")), "env.example");
    assert_eq!(url(None, Some("  ")), "config.example");
    assert!(resolve(&PrometheusConfig::default(), Overrides::default(), None).unwrap().is_none());
}

#[test]
fn window_and_percentile_flags_override_the_config() {
    let mut config = config(Some("https://p.example"));
    config.window = "3d".to_string();
    config.percentile = 0.9;
    let settings = resolve(&config, Overrides::default(), None).unwrap().unwrap();
    assert_eq!((settings.window.as_str(), settings.percentile), ("3d", 0.9));
    let overrides = Overrides { window: Some("12h"), percentile: Some(0.99), url: None };
    let settings = resolve(&config, overrides, None).unwrap().unwrap();
    assert_eq!((settings.window.as_str(), settings.percentile), ("12h", 0.99));
}

#[test]
fn plain_http_is_only_allowed_to_the_local_machine() {
    for ok in [
        "https://prometheus.example",
        "http://localhost:9090",
        "http://127.0.0.1:9090/prom",
        "http://[::1]:9090",
    ] {
        assert!(validate_url(ok, false).is_ok(), "{ok}");
    }
    for bad in [
        "http://prometheus.monitoring.svc:9090",
        "http://10.0.0.5:9090",
        "http://localhost.example.com",
        "http://127.0.0.1.nip.io",
        "ftp://localhost",
        "localhost:9090",
        "https://p.example?x=1",
    ] {
        assert!(validate_url(bad, false).is_err(), "{bad}");
    }
    assert!(validate_url("http://10.0.0.5:9090", true).is_ok());
    let err = validate_url("https://user:hunter2@p.example", false).unwrap_err().to_string();
    assert!(!err.contains("hunter2"));
}

#[test]
fn config_table_parses_and_never_holds_a_token() {
    let config: crate::config::Config = toml::from_str(
        "[prometheus]\nurl = \"https://p.example\"\ntoken_env = \"PROM_TOKEN\"\n\
         [prometheus.job_labels]\npod = \"pod_name\"\n",
    )
    .unwrap();
    assert_eq!(config.prometheus.token_env.as_deref(), Some("PROM_TOKEN"));
    assert_eq!(config.prometheus.job_labels.pod, "pod_name");
    assert_eq!(config.prometheus.job_labels.namespace, "namespace");
    assert_eq!(config.prometheus.window, DEFAULT_WINDOW);
    assert_eq!(config.prometheus.timeout_secs, DEFAULT_TIMEOUT_SECS);
}

#[test]
fn token_comes_from_the_environment_and_stays_redacted() {
    let lookup = |name: &str| (name == "PROM_TOKEN").then(|| " s3cret\n".to_string());
    let token = Secret::from_env("PROM_TOKEN", lookup).unwrap();
    assert_eq!(token.0, "s3cret");
    assert_eq!(format!("{token:?}"), "Secret(<redacted>)");
    assert_eq!(token.scrub("bad token s3cret"), "bad token <redacted>");
    let err = Secret::from_env("MISSING", lookup).unwrap_err().to_string();
    assert!(err.contains("MISSING"));

    let settings =
        resolve(&config(Some("https://p.example")), Overrides::default(), None).unwrap().unwrap();
    let client = Client::new(&settings, Some(token)).unwrap();
    assert!(!format!("{client:?}").contains("s3cret"));
}

#[test]
fn parses_a_vector_and_drops_non_finite_samples() {
    let data = parse_response(
        r#"{"status":"success","warnings":["partial"],"data":{"resultType":"vector","result":[
            {"metric":{"namespace":"d","pod":"a","container":"c"},"value":[1,"0.25"]},
            {"metric":{"pod":"nan"},"value":[1,"NaN"]},
            {"metric":{"pod":"inf"},"value":[1,"+Inf"]},
            {"metric":{"pod":"junk"},"value":[1]}
        ]}}"#,
    )
    .unwrap();
    assert_eq!(data.series.len(), 1);
    assert_eq!(data.series[0].labels["pod"], "a");
    assert_eq!(data.series[0].values, vec![0.25]);
    assert_eq!(data.warnings, vec!["partial"]);
}

#[test]
fn parses_a_matrix_with_gaps() {
    let data = parse_response(
        r#"{"status":"success","data":{"resultType":"matrix","result":[
            {"metric":{"pod":"a"},"values":[[1,"1"],[2,"NaN"],[3,"3"]]},
            {"metric":{"pod":"b"},"values":[[1,"-Inf"]]}
        ]}}"#,
    )
    .unwrap();
    assert_eq!(data.series.len(), 1);
    assert_eq!(data.series[0].values, vec![1.0, 3.0]);
}

#[test]
fn parses_empty_results_and_reports_errors() {
    let empty =
        parse_response(r#"{"status":"success","data":{"resultType":"vector","result":[]}}"#)
            .unwrap();
    assert!(empty.series.is_empty());
    let err = parse_response(r#"{"status":"error","errorType":"bad_data","error":"parse error"}"#)
        .unwrap_err()
        .to_string();
    assert!(err.contains("bad_data") && err.contains("parse error"));
    assert!(parse_response("<html>").is_err());
    assert!(
        parse_response(r#"{"status":"success","data":{"resultType":"scalar","result":[1,"1"]}}"#)
            .is_err()
    );
}

fn series(pod: &str, container: &str, value: f64) -> Series {
    let labels = [("namespace", "default"), ("pod", pod), ("container", container)]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    Series { labels, values: vec![value] }
}

const MI: f64 = 1_048_576.0;

#[test]
fn containers_add_up_into_pods_and_gaps_are_not_zero() {
    let data = UsageData {
        cpu_percentile: vec![
            series("a", "app", 0.1001),
            series("a", "proxy", 0.02),
            series("cpu-only", "app", 1.0),
        ],
        cpu_max: vec![series("a", "app", 0.5)],
        memory_percentile: vec![series("a", "app", 10.0 * MI), series("a", "proxy", 5.0 * MI)],
        memory_max: Vec::new(),
    };
    let pods = pod_usage(&data, &JobLabels::default());
    assert_eq!(pods.len(), 1);
    assert_eq!(
        pods[&("default".to_string(), "a".to_string())],
        PodUsage { cpu_millicores: 121, memory_mb: 15, max_cpu_millicores: 500, max_memory_mb: 15 }
    );
}

#[test]
fn replaced_pods_count_towards_their_workload_only() {
    let usage = |cpu| PodUsage { cpu_millicores: cpu, ..Default::default() };
    let history: BTreeMap<PodKey, PodUsage> = [
        ("web-7d9f8b6c54-x2k4v", 100),
        ("web-6b8c9d7f55-qqq7p", 300),
        ("web-api-6b8c9d7f55-qqq7p", 900),
        ("web-0", 800),
        ("agent-x7k2p", 40),
    ]
    .into_iter()
    .map(|(pod, cpu)| (("default".to_string(), pod.to_string()), usage(cpu)))
    .collect();
    let current = HashSet::from([("default".to_string(), "web-7d9f8b6c54-x2k4v".to_string())]);
    let owner =
        |kind: &str, name: &str| PodOwner { kind: kind.to_string(), name: name.to_string() };
    let found = |kind, name| {
        predecessor_usage(&history, "default", &owner(kind, name), &current)
            .map(|u| u.cpu_millicores)
    };
    assert_eq!(found("Deployment", "web"), Some(300));
    assert_eq!(found("DaemonSet", "agent"), Some(40));
    assert_eq!(found("StatefulSet", "web"), None);
    assert_eq!(predecessor_usage(&history, "other", &owner("Deployment", "web"), &current), None);
}
