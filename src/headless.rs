use anyhow::Result;
use std::io::{IsTerminal, Write};
use std::time::Duration;

use crate::cli::KubectlOptions;
use crate::config::Config;
use crate::data::collector;
use crate::data::health::calculate_health;
use crate::data::incidents::build_incident_buckets;
use crate::data::models::{ClusterSignals, ClusterSnapshot};
use crate::data::prometheus::Overrides;
use crate::data::usage::{self, Resources, RightsizingReport};
use crate::data::verify::{
    self, FailOn, Verdict, VerifyOptions, VerifyReport, WorkloadRef, validate_object_name,
};
use crate::json_output::{
    JsonOutput, build_health_output, build_incidents_output, build_nodes_output, build_pods_output,
};

const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// The `verify` arguments other than the kubectl options.
pub struct VerifyRequest {
    pub target: WorkloadRef,
    pub timeout: Duration,
    pub settle: Duration,
    pub fail_on: FailOn,
    pub json: bool,
}

/// The namespace `verify` checks: `-n`, the config file, the context's
/// namespace (where `kubectl apply` would have put the workload), `default`.
pub async fn verify_namespace(explicit: Option<&str>, config: &Config) -> Result<String> {
    let namespace = match explicit.filter(|ns| !ns.is_empty()) {
        Some(ns) => ns.to_string(),
        None if !config.namespace.is_empty() => config.namespace.clone(),
        None => collector::fetch_current_namespace()
            .await
            .ok()
            .filter(|ns| !ns.trim().is_empty())
            .unwrap_or_else(|| "default".to_string()),
    };
    validate_object_name(&namespace).map_err(anyhow::Error::msg)?;
    Ok(namespace)
}

/// Run `cluster verify` and return its exit code. Progress goes to stderr and
/// the verdict to stdout.
pub async fn handle_verify(
    kubectl_opts: &KubectlOptions,
    config: &Config,
    request: VerifyRequest,
) -> Result<u8> {
    let run = async {
        let options = VerifyOptions {
            namespace: verify_namespace(kubectl_opts.namespace.as_deref(), config).await?,
            target: request.target,
            timeout: request.timeout,
            settle: request.settle,
            fail_on: request.fail_on,
        };
        let tty = std::io::stderr().is_terminal();
        let result = verify::verify(options, |elapsed, progress| {
            let line = format!("[{:>4}s] {progress}", elapsed.as_secs());
            if tty {
                // Rewrite one status line; clip it so it cannot wrap.
                let line: String = line.chars().take(78).collect();
                eprint!("\r\x1b[2K{line}");
            } else {
                eprintln!("{line}");
            }
        })
        .await;
        if tty {
            eprint!("\r\x1b[2K");
        }
        result
    };
    let report = match &kubectl_opts.context {
        Some(context) => collector::with_context(context.clone(), run).await?,
        None => run.await?,
    };

    let code = report.exit_code;
    let output = if request.json {
        serde_json::to_string_pretty(&JsonOutput::new(report))? + "\n"
    } else {
        format_verify_report(&report)
    };
    // A closed pipe (`| head`) must not turn the verdict into a panic.
    let _ = std::io::stdout().write_all(output.as_bytes());
    Ok(code)
}

fn format_verify_report(report: &VerifyReport) -> String {
    let verdict = match report.verdict {
        Verdict::Healthy => "HEALTHY",
        Verdict::Failed => "FAILED",
        Verdict::Timeout => "TIMEOUT",
    };
    let revision = |r: Option<u64>| r.map_or_else(|| "-".to_string(), |r| r.to_string());
    let images = |list: &[String]| {
        if list.is_empty() { "-".to_string() } else { list.join(", ") }
    };
    let replicas = report.replicas;
    let mut lines = vec![
        String::new(),
        format!("{verdict}: {} in namespace {}", report.workload, report.namespace),
        format!("  {}", report.summary),
        format!(
            "  Revision:  {} -> {}",
            revision(report.revision.from),
            revision(report.revision.to)
        ),
        format!("  Images:    {} -> {}", images(&report.images.from), images(&report.images.to)),
        format!(
            "  Replicas:  {} desired, {} updated, {} ready, {} available",
            replicas.desired, replicas.updated, replicas.ready, replicas.available
        ),
        format!("  Duration:  {}s", report.duration_secs),
    ];
    if !report.findings.is_empty() {
        lines.push("Findings:".to_string());
        for finding in &report.findings {
            let target = match (&finding.pod, &finding.container) {
                (Some(pod), Some(container)) => format!("{pod}/{container}: "),
                (Some(pod), None) => format!("{pod}: "),
                _ => String::new(),
            };
            lines.push(format!("  [{}] {target}{}", finding.severity, finding.reason));
            lines.push(format!("      {}", finding.cause));
            lines.push(format!("      Next: {}", finding.next_command));
        }
    }
    lines.push(String::new());
    lines.join("\n")
}

/// Fetch a complete cluster snapshot for headless operations
async fn fetch_snapshot(kubectl_opts: &KubectlOptions, config: &Config) -> Result<ClusterSnapshot> {
    let namespace =
        kubectl_opts
            .namespace
            .clone()
            .or_else(|| {
                if !config.namespace.is_empty() { Some(config.namespace.clone()) } else { None }
            })
            .unwrap_or_else(|| "default".to_string());

    // Note: context parameter in kubectl_opts is currently not used because the underlying
    // collector functions don't support passing --context. Users should set their kubectl
    // context before invoking these commands.
    let context_name = collector::fetch_current_context().await.ok();

    // Fetch all data concurrently with timeout
    let fetch_result = tokio::time::timeout(FETCH_TIMEOUT, async {
        tokio::try_join!(
            collector::fetch_node_metrics(None),
            collector::fetch_pod_info(&namespace),
            collector::fetch_events(&namespace),
        )
    })
    .await??;

    let (nodes_result, pods_result, events) = fetch_result;

    let (nodes, node_warning) = nodes_result;
    let (pods, _pod_warning) = pods_result;

    let health = calculate_health(&ClusterSignals::new(&nodes, &pods, &events));
    let incident_buckets = build_incident_buckets(&ClusterSignals::new(&nodes, &pods, &events));

    Ok(ClusterSnapshot {
        nodes,
        workloads: vec![],
        pods,
        events,
        incident_buckets,
        health,
        fetched_at: std::time::Instant::now(),
        error: node_warning,
        context_name,
        coverage: Default::default(),
        resource_problems: vec![],
        metrics_sampled: true,
    })
}

pub async fn handle_status(
    kubectl_opts: &KubectlOptions,
    config: &Config,
    json: bool,
    verbose: bool,
) -> Result<()> {
    let snapshot = fetch_snapshot(kubectl_opts, config).await?;
    let namespace = kubectl_opts.namespace.as_deref().unwrap_or(&config.namespace);

    if json {
        let output = build_health_output(&snapshot, namespace, verbose);
        let json_output = JsonOutput::new(output);
        println!("{}", serde_json::to_string_pretty(&json_output)?);
    } else {
        println!("Cluster Health Status");
        println!("=====================");
        if let Some(ctx) = &snapshot.context_name {
            println!("Context:  {}", ctx);
        }
        println!("Namespace: {}", namespace);
        println!();
        println!("Score: {} (Grade: {})", snapshot.health.score, snapshot.health.grade);
        println!("Critical Nodes: {}", snapshot.health.critical_nodes);
        println!("Critical Pods:  {}", snapshot.health.critical_pods);
        println!("Total Restarts: {}", snapshot.health.total_restarts);

        if !snapshot.incident_buckets.is_empty() {
            println!();
            println!("Top Incidents:");
            for (i, incident) in snapshot.incident_buckets.iter().take(5).enumerate() {
                println!(
                    "  {}. {} ({:?}): {} occurrences, {} resources affected",
                    i + 1,
                    incident.reason,
                    incident.severity,
                    incident.occurrences,
                    incident.affected_resources.len()
                );
            }
        }
    }

    Ok(())
}

pub async fn handle_incidents(
    kubectl_opts: &KubectlOptions,
    config: &Config,
    json: bool,
    verbose: bool,
) -> Result<()> {
    let snapshot = fetch_snapshot(kubectl_opts, config).await?;

    if json {
        let output = build_incidents_output(&snapshot, verbose);
        let json_output = JsonOutput::new(output);
        println!("{}", serde_json::to_string_pretty(&json_output)?);
    } else {
        println!("Cluster Incidents");
        println!("=================");
        println!();
        let limit = if verbose { usize::MAX } else { 10 };
        for (i, incident) in snapshot.incident_buckets.iter().take(limit).enumerate() {
            println!("{}. {} [{:?}]", i + 1, incident.reason, incident.severity);
            println!("   Occurrences: {}", incident.occurrences);
            println!("   Affected: {}", incident.affected_resources.join(", "));
            if let Some(msg) = &incident.sample_message {
                println!("   Message: {}", msg);
            }
            println!();
        }
    }

    Ok(())
}

pub async fn handle_pods(
    kubectl_opts: &KubectlOptions,
    config: &Config,
    json: bool,
    verbose: bool,
) -> Result<()> {
    let snapshot = fetch_snapshot(kubectl_opts, config).await?;

    if json {
        let output = build_pods_output(&snapshot, verbose);
        let json_output = JsonOutput::new(output);
        println!("{}", serde_json::to_string_pretty(&json_output)?);
    } else {
        println!("Pods");
        println!("====");
        println!();
        println!("{:<40} {:<12} {:<8} {:<6} {:<12}", "NAME", "PHASE", "RESTARTS", "READY", "NODE");
        for pod in &snapshot.pods {
            println!(
                "{:<40} {:<12} {:<8} {:<6} {:<12}",
                pod.name,
                pod.phase,
                pod.restarts,
                if pod.is_ready { "Yes" } else { "No" },
                pod.node_name.as_deref().unwrap_or("N/A")
            );
        }
    }

    Ok(())
}

pub async fn handle_nodes(
    kubectl_opts: &KubectlOptions,
    config: &Config,
    json: bool,
    verbose: bool,
) -> Result<()> {
    let snapshot = fetch_snapshot(kubectl_opts, config).await?;

    if json {
        let output = build_nodes_output(&snapshot, verbose);
        let json_output = JsonOutput::new(output);
        println!("{}", serde_json::to_string_pretty(&json_output)?);
    } else {
        println!("Nodes");
        println!("=====");
        println!();
        println!("{:<30} {:<8} {:<10} {:<10} {:<8}", "NAME", "READY", "CPU%", "MEMORY%", "STATUS");
        for node in &snapshot.nodes {
            println!(
                "{:<30} {:<8} {:<10} {:<10} {:<8}",
                node.name,
                if node.ready { "Yes" } else { "No" },
                format!("{}%", node.cpu_pct),
                format!("{}%", node.memory_pct),
                format!("{:?}", node.status)
            );
        }
    }

    Ok(())
}

pub async fn handle_logs(
    kubectl_opts: &KubectlOptions,
    config: &Config,
    pod: &str,
    container: Option<&str>,
    tail: usize,
    follow: bool,
    timestamps: bool,
) -> Result<()> {
    let namespace = kubectl_opts.namespace.as_deref().unwrap_or(&config.namespace);

    let tail_str = tail.to_string();
    let mut args = vec!["logs", pod, "-n", namespace, "--tail", &tail_str];

    if let Some(c) = container {
        args.push("-c");
        args.push(c);
    }

    if follow {
        args.push("--follow");
    }

    if timestamps {
        args.push("--timestamps");
    }

    if let Some(ctx) = &kubectl_opts.context {
        args.push("--context");
        args.push(ctx);
    }

    // For logs, we stream directly instead of capturing
    let mut cmd = crate::data::collector::kubectl_command();
    cmd.args(&args).kill_on_drop(true);

    let status = cmd.status().await?;

    if !status.success() {
        anyhow::bail!("kubectl logs failed with exit code: {:?}", status.code());
    }

    Ok(())
}

pub async fn handle_rightsizing(
    kubectl_opts: &KubectlOptions,
    config: &Config,
    overrides: Overrides<'_>,
    json: bool,
) -> Result<()> {
    let namespace = kubectl_opts
        .namespace
        .clone()
        .or_else(|| (!config.namespace.is_empty()).then(|| config.namespace.clone()))
        .unwrap_or_else(|| "default".to_string());

    let run = usage::rightsizing(&namespace, &config.prometheus, overrides);
    let result = match &kubectl_opts.context {
        Some(context) => collector::with_context(context.clone(), run).await?,
        None => run.await?,
    };
    let report = result.report();

    if json {
        println!("{}", serde_json::to_string_pretty(&JsonOutput::new(report))?);
    } else {
        print!("{}", rightsizing_text(&report));
    }
    Ok(())
}

/// The human-readable form of `cluster rightsizing`.
fn rightsizing_text(report: &RightsizingReport) -> String {
    let pair = |r: Resources| format!("{}m / {}Mi", r.cpu_millicores, r.memory_mb);
    let source = &report.usage_source;
    let mut lines = vec![
        "Right-sizing".to_string(),
        "============".to_string(),
        format!("Namespace: {}", report.namespace),
    ];
    match (&source.window, source.percentile) {
        (Some(window), Some(percentile)) => lines.push(format!(
            "Usage:     p{} over {window} from Prometheus",
            (percentile * 10_000.0).round() / 100.0
        )),
        _ => lines.push("Usage:     kubectl top (one current sample)".to_string()),
    }
    if let Some(reason) = &source.fallback_reason {
        lines.push(format!("Note:      {reason}"));
    }
    lines.extend(report.notes.iter().map(|note| format!("Note:      {note}")));
    lines.push(String::new());
    lines.push(format!(
        "{:<40} {:<18} {:<18} {:<18} {:<18} {}",
        "WORKLOAD", "VERDICT", "REQUESTED", "USED", "MAX", "SUGGESTED PER POD"
    ));
    for workload in &report.workloads {
        let suggested = |value: Option<u64>, unit: &str, at_limit: bool| {
            value.map(|v| format!("{v}{unit}{}", if at_limit { "*" } else { "" }))
        };
        let suggestion: Vec<String> = [
            suggested(workload.suggestion.cpu_millicores, "m", workload.at_limit.cpu),
            suggested(workload.suggestion.memory_mb, "Mi", workload.at_limit.memory),
        ]
        .into_iter()
        .flatten()
        .collect();
        lines.push(format!(
            "{:<40} {:<18} {:<18} {:<18} {:<18} {}",
            format!("{}/{}", workload.kind, workload.name),
            workload.verdict,
            pair(workload.requests),
            workload.usage.map_or_else(|| "-".to_string(), pair),
            workload.max_usage.map_or_else(|| "-".to_string(), pair),
            suggestion.join(" ")
        ));
    }
    lines.push(String::new());
    lines.push(format!(
        "Reclaimable: {}   Flagged workloads: {}",
        pair(report.summary.reclaimable),
        report.summary.workloads_flagged
    ));
    if report.workloads.iter().any(|w| w.at_limit.cpu || w.at_limit.memory) {
        lines.push("* capped at the current limit; raise the limit too".to_string());
    }
    lines.push(String::new());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::models::IncidentSeverity;
    use crate::data::verify::{Change, Replicas, VerifyFinding};

    fn report() -> VerifyReport {
        VerifyReport {
            workload: "deployment/api".to_string(),
            namespace: "prod".to_string(),
            verdict: Verdict::Failed,
            exit_code: 1,
            summary: "New pods are failing: CrashLoopBackOff".to_string(),
            revision: Change { from: Some(1), to: Some(2) },
            images: Change { from: vec!["api:1".to_string()], to: vec!["api:2".to_string()] },
            replicas: Replicas { desired: 3, updated: 1, ready: 3, available: 3 },
            duration_secs: 12,
            findings: vec![VerifyFinding {
                severity: "critical",
                pod: Some("api-2-x".to_string()),
                container: Some("app".to_string()),
                reason: "CrashLoopBackOff".to_string(),
                cause: "exit 1".to_string(),
                next_command: "kubectl logs api-2-x -n prod --previous".to_string(),
                level: IncidentSeverity::Critical,
            }],
            new_warning_events: Vec::new(),
        }
    }

    #[test]
    fn verify_json_shape_is_stable() {
        let value = serde_json::to_value(JsonOutput::new(report())).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "version": "1.0.0",
                "data": {
                    "workload": "deployment/api",
                    "namespace": "prod",
                    "verdict": "failed",
                    "exit_code": 1,
                    "summary": "New pods are failing: CrashLoopBackOff",
                    "revision": {"from": 1, "to": 2},
                    "images": {"from": ["api:1"], "to": ["api:2"]},
                    "replicas": {"desired": 3, "updated": 1, "ready": 3, "available": 3},
                    "duration_secs": 12,
                    "findings": [{
                        "severity": "critical",
                        "pod": "api-2-x",
                        "container": "app",
                        "reason": "CrashLoopBackOff",
                        "cause": "exit 1",
                        "next_command": "kubectl logs api-2-x -n prod --previous"
                    }],
                    "new_warning_events": []
                }
            })
        );
    }

    #[test]
    fn verify_verdict_block_lists_findings_with_next_commands() {
        let text = format_verify_report(&report());
        assert!(text.contains("FAILED: deployment/api in namespace prod"), "{text}");
        assert!(text.contains("Revision:  1 -> 2"), "{text}");
        assert!(text.contains("api:1 -> api:2"), "{text}");
        assert!(text.contains("[critical] api-2-x/app: CrashLoopBackOff"), "{text}");
        assert!(text.contains("Next: kubectl logs api-2-x -n prod --previous"), "{text}");
    }
}
