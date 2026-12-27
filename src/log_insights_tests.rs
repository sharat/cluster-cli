use super::*;
use crate::cli::{Cli, Commands};
use crate::data::log_patterns::Miner;
use crate::data::workload_logs::PodLogs;
use clap::Parser;

fn parse(args: &[&str]) -> Result<(Option<String>, PatternArgs, usize), clap::Error> {
    let cli = Cli::try_parse_from([&["cluster", "logs"], args].concat())?;
    let Some(Commands::Logs { pod, patterns, tail, .. }) = cli.command else {
        panic!("expected the logs command");
    };
    Ok((pod, patterns, tail))
}

#[test]
fn plain_logs_are_not_summarized() {
    let (pod, args, tail) = parse(&["api", "-f", "--timestamps"]).unwrap();
    assert_eq!(pod.as_deref(), Some("api"));
    assert!(!args.summarize());
    assert_eq!(tail, 100);
}

#[test]
fn pattern_flags_parse_for_pods_and_workloads() {
    let (_, args, _) =
        parse(&["api", "--patterns", "--new-since", "15m", "--top", "5", "--json"]).unwrap();
    assert!(args.summarize() && args.json);
    assert_eq!(args.top, Some(5));

    let (pod, args, tail) =
        parse(&["--workload", "deploy/api", "--since-deploy", "-n", "prod", "--tail", "9"])
            .unwrap();
    assert_eq!(pod, None);
    assert!(args.summarize() && args.since_deploy);
    assert_eq!(args.workload.unwrap().name, "api");
    assert_eq!(tail, 9);
}

#[test]
fn contradictory_pattern_flags_are_rejected() {
    for args in [
        &[] as &[&str],
        &["api", "--workload", "deploy/api"],
        &["api", "--patterns", "--follow"],
        &["--workload", "deploy/api", "-f"],
        &["api", "--json"],
        &["api", "--top", "3"],
        &["api", "--since-deploy"],
        &["api", "--new-since", "1h"],
        &["api", "--patterns", "--new-since", "1h", "--since-deploy"],
        &["--workload", "job/api"],
    ] {
        assert!(parse(args).is_err(), "{args:?}");
    }
}

fn report() -> LogReport {
    let mut miner = Miner::new();
    let long = "x".repeat(400);
    for line in [
        format!("2026-01-01T00:00:00Z ERROR boom 1 {long}"),
        format!("2026-01-01T00:00:01Z ERROR boom 2 {long}"),
    ] {
        miner.add(Some("api-1"), &line);
    }
    let mined = miner.finish(None, None);
    LogReport {
        namespace: "default".to_string(),
        total_lines: mined.total_lines,
        total_patterns: mined.patterns.len(),
        pods_total: 1,
        pods: vec![PodLogs { name: "api-1".to_string(), lines: 2, error: None }],
        new_since: None,
        patterns: mined.patterns,
        notes: vec![],
    }
}

#[test]
fn json_shape_uses_the_versioned_envelope() {
    let value = serde_json::to_value(JsonOutput::new(report())).unwrap();
    assert_eq!(value["version"], "1.0.0");
    let pattern = &value["data"]["patterns"][0];
    assert_eq!(pattern["level"], "error");
    assert_eq!(pattern["count"], 2);
    assert_eq!(pattern["new"], false);
    assert_eq!(pattern["pods"]["api-1"], 2);
    assert_eq!(pattern["first_seen"], "2026-01-01T00:00:00Z");
    assert!(pattern["examples"][0]["line"].as_str().unwrap().chars().count() <= 300);
    assert_eq!(value["data"]["pods"][0]["name"], "api-1");
    assert!(value["data"].get("notes").is_none());
    assert!(value["data"].get("new_since").is_none());
}

#[test]
fn mcp_keeps_one_short_example_and_text_output_lists_patterns() {
    let mut report = report();
    assert!(render(&report).contains("ERROR"));
    compact(&mut report);
    assert_eq!(report.patterns[0].examples.len(), 1);
    assert_eq!(report.patterns[0].examples[0].line.chars().count(), 201);
    assert!(report.patterns[0].template.chars().count() <= 201);
}

#[test]
fn mcp_arguments_are_validated() {
    let config = Config::default();
    let request = mcp_request(&config, &json!({"workload": "deploy/api", "top": 50})).unwrap();
    assert_eq!(request.namespace, "default");
    assert_eq!((request.tail, request.top), (200, 50));
    for bad in [
        json!({}),
        json!({"pod_name": "a", "workload": "deploy/a"}),
        json!({"workload": "nope"}),
        json!({"pod_name": "a", "new_since": "1h", "since_deploy": true}),
        json!({"pod_name": "deploy/a"}),
        json!({"pod_name": "-flag"}),
        json!({"pod_name": "a", "namespace": ""}),
        json!({"pod_name": "a", "tail": 0}),
        json!({"pod_name": "a", "tail": 10001}),
        json!({"pod_name": "a", "tail": "5"}),
        json!({"pod_name": "a", "top": 999}),
    ] {
        assert!(mcp_request(&config, &bad).is_err(), "{bad}");
    }
    assert_eq!(mcp_tool()["name"], "log_patterns");
}

#[test]
fn the_largest_mcp_report_stays_under_the_log_cap() {
    let mut report = report();
    let mut pattern = report.patterns[0].clone();
    pattern.template = "é".repeat(5000);
    pattern.pods = (0..10).map(|i| (format!("{}-{i}", "p".repeat(250)), u64::MAX)).collect();
    pattern.trace_ids = vec!["a".repeat(32); 3];
    report.patterns = vec![pattern; MCP_MAX_TOP];
    compact(&mut report);
    let text = serde_json::to_string_pretty(&JsonOutput::new(report)).unwrap();
    assert!(text.len() < 256 * 1024, "{}", text.len());
}
