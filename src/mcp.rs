use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};

use crate::config::Config;
use crate::data::collector;
use crate::data::diagnosis::diagnose_pod;
use crate::data::health::calculate_health;
use crate::data::incidents::build_incident_buckets;
use crate::data::models::{ClusterSignals, ClusterSnapshot};
use crate::data::verify::{self, FailOn, VerifyOptions, WorkloadRef};
use crate::json_output::{
    JSON_SCHEMA_VERSION, JsonOutput, build_health_output, build_incidents_output,
    build_nodes_output, build_pods_output,
};

/// `verify_rollout` blocks the (sequential) server while it polls, so its
/// durations are capped far below the CLI defaults.
const MCP_VERIFY_TIMEOUT_SECS: u64 = 60;
const MCP_VERIFY_MAX_TIMEOUT_SECS: u64 = 120;
const MCP_VERIFY_SETTLE_SECS: u64 = 15;
const MCP_VERIFY_MAX_SETTLE_SECS: u64 = 30;

const MCP_SERVER_NAME: &str = "cluster-cli";
const MCP_SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Serialize, Deserialize)]
struct JsonRpcRequest {
    jsonrpc: String,
    /// `None` only when the member is absent (a notification); an explicit
    /// `null` is still a request.
    #[serde(default, deserialize_with = "present")]
    id: Option<Value>,
    method: String,
    params: Option<Value>,
}

fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

/// JSON-RPC "Method not found".
const METHOD_NOT_FOUND: i32 = -32601;

#[derive(Debug, Serialize)]
struct JsonRpcResponse {
    jsonrpc: String,
    id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Debug, Serialize)]
struct JsonRpcError {
    code: i32,
    message: String,
}

struct ClusterMcpServer {
    config: Config,
}

impl ClusterMcpServer {
    fn new(config: Config) -> Self {
        Self { config }
    }

    async fn fetch_snapshot(&self, namespace: Option<&str>) -> Result<ClusterSnapshot> {
        let namespace = namespace
            .map(String::from)
            .or_else(|| {
                if !self.config.namespace.is_empty() {
                    Some(self.config.namespace.clone())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| "default".to_string());

        let context_name = collector::fetch_current_context().await.ok();

        let fetch_result = tokio::try_join!(
            collector::fetch_node_metrics(None),
            collector::fetch_pod_info(&namespace),
            collector::fetch_events(&namespace),
        )?;

        let (nodes_result, pods_result, events) = fetch_result;
        let (nodes, node_warning) = nodes_result;
        let (pods, _) = pods_result;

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

    async fn verify_rollout(&self, arguments: &Value) -> Result<verify::VerifyReport> {
        let text = |key: &str| arguments.get(key).and_then(Value::as_str);
        let request = verify_arguments(arguments)?;
        let run = async {
            let namespace =
                crate::headless::verify_namespace(text("namespace"), &self.config).await?;
            verify::verify(VerifyOptions { namespace, ..request }, |_, _| {}).await
        };
        match text("context") {
            Some(context) => collector::with_context(context.to_string(), run).await,
            None => run.await,
        }
    }

    fn handle_initialize(&self) -> Value {
        json!({
            "protocolVersion": "2024-11-05",
            "serverInfo": {
                "name": MCP_SERVER_NAME,
                "version": MCP_SERVER_VERSION
            },
            "capabilities": {
                "tools": {}
            }
        })
    }

    fn handle_list_tools(&self) -> Value {
        json!({
            "tools": [
                {
                    "name": "get_cluster_health",
                    "description": "Get overall cluster health score, grade, and critical resource counts. Returns ranked findings when verbose=true. Uses the current kubectl context.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "namespace": {
                                "type": "string",
                                "description": "Kubernetes namespace to check (defaults to configured namespace or 'default')"
                            },
                            "verbose": {
                                "type": "boolean",
                                "description": "Include detailed findings",
                                "default": false
                            }
                        }
                    }
                },
                {
                    "name": "list_incidents",
                    "description": "List cluster incidents ranked by severity and occurrence count. Returns top 10 by default or all with verbose=true.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "namespace": {"type": "string", "description": "Kubernetes namespace to check"},
                            "verbose": {"type": "boolean", "description": "Include all incidents instead of top 10", "default": false}
                        }
                    }
                },
                {
                    "name": "list_pods",
                    "description": "List all pods with status, resource usage, and readiness. Include container details with verbose=true.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "namespace": {"type": "string", "description": "Kubernetes namespace"},
                            "verbose": {"type": "boolean", "description": "Include per-container details", "default": false}
                        }
                    }
                },
                {
                    "name": "describe_pod",
                    "description": "Get detailed information about a specific pod including its containers, status, and events.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "pod_name": {"type": "string", "description": "Name of the pod"},
                            "namespace": {"type": "string", "description": "Kubernetes namespace"}
                        },
                        "required": ["pod_name"]
                    }
                },
                {
                    "name": "explain_pod",
                    "description": "Explain the likely cause of pod issues by analyzing its state, events, node, and related incidents. Returns findings ordered most severe first, each with a likely cause and a read-only kubectl command to run next.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "pod_name": {"type": "string", "description": "Name of the pod"},
                            "namespace": {"type": "string", "description": "Kubernetes namespace"}
                        },
                        "required": ["pod_name"]
                    }
                },
                {
                    "name": "get_logs",
                    "description": "Fetch recent logs from a pod container. Returns last 100 lines by default.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "pod_name": {"type": "string", "description": "Name of the pod"},
                            "namespace": {"type": "string", "description": "Kubernetes namespace"},
                            "container": {"type": "string", "description": "Container name (required if pod has multiple containers)"},
                            "tail": {"type": "integer", "description": "Number of lines to fetch from the end", "default": 100, "minimum": 1, "maximum": 10000}
                        },
                        "required": ["pod_name"]
                    }
                },
                {
                    "name": "list_nodes",
                    "description": "List all nodes with CPU/memory usage, conditions, and health status. Include full conditions with verbose=true.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "verbose": {"type": "boolean", "description": "Include detailed node conditions", "default": false}
                        }
                    }
                },
                {
                    "name": "verify_rollout",
                    "description": "Check whether a Deployment, StatefulSet or DaemonSet rollout is healthy (read-only). Waits for the rollout to complete and watches the new pods, so the call blocks for up to timeout_seconds + settle_seconds (at most 150s). Verdict is healthy, failed, or timeout (still progressing: call again).",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "kind": {"type": "string", "enum": ["deployment", "statefulset", "daemonset"]},
                            "name": {"type": "string", "description": "Workload name"},
                            "namespace": {"type": "string", "description": "Kubernetes namespace (defaults to the configured or context namespace)"},
                            "context": {"type": "string", "description": "kubectl context"},
                            "timeout_seconds": {"type": "integer", "default": MCP_VERIFY_TIMEOUT_SECS, "minimum": 0, "maximum": MCP_VERIFY_MAX_TIMEOUT_SECS},
                            "settle_seconds": {"type": "integer", "default": MCP_VERIFY_SETTLE_SECS, "minimum": 0, "maximum": MCP_VERIFY_MAX_SETTLE_SECS},
                            "fail_on": {"type": "string", "enum": ["critical", "warning"], "default": "critical"}
                        },
                        "required": ["kind", "name"]
                    }
                },
                {
                    "name": "list_contexts",
                    "description": "List available kubectl contexts and show the current context.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {}
                    }
                }
            ]
        })
    }

    async fn handle_call_tool(&self, name: &str, arguments: Value) -> Result<Value> {
        let namespace = arguments.get("namespace").and_then(|v| v.as_str());
        let verbose = arguments.get("verbose").and_then(|v| v.as_bool()).unwrap_or(false);

        match name {
            "get_cluster_health" => {
                let snapshot = self.fetch_snapshot(namespace).await?;
                let ns = namespace.unwrap_or(&self.config.namespace);
                let output = build_health_output(&snapshot, ns, verbose);
                let json_output = JsonOutput::new(output);
                Ok(json!({
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string_pretty(&json_output)?
                    }]
                }))
            }

            "list_incidents" => {
                let snapshot = self.fetch_snapshot(namespace).await?;
                let output = build_incidents_output(&snapshot, verbose);
                let json_output = JsonOutput::new(output);
                Ok(json!({
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string_pretty(&json_output)?
                    }]
                }))
            }

            "list_pods" => {
                let snapshot = self.fetch_snapshot(namespace).await?;
                let output = build_pods_output(&snapshot, verbose);
                let json_output = JsonOutput::new(output);
                Ok(json!({
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string_pretty(&json_output)?
                    }]
                }))
            }

            "describe_pod" => {
                let pod_name = arguments
                    .get("pod_name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("pod_name is required"))?;

                let snapshot = self.fetch_snapshot(namespace).await?;
                let pod = snapshot
                    .pods
                    .iter()
                    .find(|p| p.name == pod_name)
                    .ok_or_else(|| anyhow::anyhow!("Pod not found: {}", pod_name))?;

                let mut output = crate::json_output::PodOutput::from(pod);
                output.containers = Some(
                    pod.running_containers()
                        .map(|c| crate::json_output::ContainerOutput {
                            name: c.name.clone(),
                            ready: c.ready,
                            restart_count: c.restart_count,
                            state: c.state.clone(),
                            last_termination_reason: c.last_termination_reason.clone(),
                            last_exit_code: c.last_exit_code,
                        })
                        .collect(),
                );

                let json_output = JsonOutput::new(output);
                Ok(json!({
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string_pretty(&json_output)?
                    }]
                }))
            }

            "explain_pod" => {
                let pod_name = arguments
                    .get("pod_name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("pod_name is required"))?;

                let snapshot = self.fetch_snapshot(namespace).await?;
                let pod = snapshot
                    .pods
                    .iter()
                    .find(|p| p.name == pod_name)
                    .ok_or_else(|| anyhow::anyhow!("Pod not found: {}", pod_name))?;

                let findings = diagnose_pod(pod, &snapshot);

                let mut explanation = Vec::new();
                explanation.push(format!("Pod: {}", pod.name));
                explanation.push(format!("Phase: {}", pod.phase));
                explanation.push(format!("Ready: {}", pod.is_ready));

                if findings.is_empty() {
                    explanation.push("\nNo problems detected".to_string());
                }
                for finding in &findings {
                    explanation.push(format!(
                        "\nIssue ({}): {}",
                        finding.severity.label(),
                        finding.issue
                    ));
                    explanation.push(format!("Likely cause: {}", finding.likely_cause));
                    explanation.push(format!("Next: {}", finding.next_command));
                }

                for incident in &snapshot.incident_buckets {
                    if incident.targets.iter().any(|t| {
                        matches!(t, crate::data::models::IncidentTarget::Pod { pod_name: name } if name == &pod.name)
                    }) {
                        explanation.push(format!("\nRelated incident: {} ({} occurrences)", incident.reason, incident.occurrences));
                        if let Some(msg) = &incident.sample_message {
                            explanation.push(format!("  {}", msg));
                        }
                    }
                }

                let result = json!({
                    "version": JSON_SCHEMA_VERSION,
                    "data": {
                        "pod_name": pod.name,
                        "explanation": explanation.join("\n"),
                        "phase": pod.phase,
                        "crash_looping": pod.crash_looping,
                        "oom_killed": pod.oom_killed,
                        "restarts": pod.restarts,
                        "findings": findings
                            .iter()
                            .map(|f| json!({
                                "severity": f.severity.label(),
                                "issue": f.issue,
                                "likely_cause": f.likely_cause,
                                "next_command": f.next_command,
                            }))
                            .collect::<Vec<_>>(),
                    }
                });

                Ok(json!({
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string_pretty(&result)?
                    }]
                }))
            }

            "get_logs" => {
                let pod_name = arguments
                    .get("pod_name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("pod_name is required"))?;
                let container = arguments.get("container").and_then(|v| v.as_str());
                let tail = arguments.get("tail").and_then(|v| v.as_u64()).unwrap_or(100) as usize;

                let ns = namespace.unwrap_or(&self.config.namespace);
                let tail_str = tail.to_string();

                let mut args = vec!["logs", pod_name, "-n", ns, "--tail", &tail_str];

                if let Some(c) = container {
                    args.push("-c");
                    args.push(c);
                }

                let output = collector::run_kubectl_output(&args).await?;

                let result = json!({
                    "version": JSON_SCHEMA_VERSION,
                    "data": {
                        "pod_name": pod_name,
                        "container": container,
                        "lines": tail,
                        "logs": output
                    }
                });

                Ok(json!({
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string_pretty(&result)?
                    }]
                }))
            }

            "list_nodes" => {
                let snapshot = self.fetch_snapshot(namespace).await?;
                let output = build_nodes_output(&snapshot, verbose);
                let json_output = JsonOutput::new(output);
                Ok(json!({
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string_pretty(&json_output)?
                    }]
                }))
            }

            "verify_rollout" => {
                let report = self.verify_rollout(&arguments).await?;
                Ok(json!({
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string_pretty(&JsonOutput::new(report))?
                    }]
                }))
            }

            "list_contexts" => {
                let contexts_output = collector::fetch_contexts().await?;
                let current_context = collector::fetch_current_context().await.ok();

                let result = json!({
                    "version": JSON_SCHEMA_VERSION,
                    "data": {
                        "current": current_context,
                        "contexts": contexts_output
                    }
                });

                Ok(json!({
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string_pretty(&result)?
                    }]
                }))
            }

            _ => Err(anyhow::anyhow!("Unknown tool: {}", name)),
        }
    }

    /// The response to `req`, or `None` for a notification (a message without
    /// an `id`, such as `notifications/initialized`), which must not be
    /// answered. Every method served here only reads, so a notification has
    /// nothing to do either.
    async fn handle_request(&self, req: JsonRpcRequest) -> Option<JsonRpcResponse> {
        let id = Some(req.id?);
        let failure = |code, message: String| Some(JsonRpcError { code, message });

        let (result, error) = match req.method.as_str() {
            "initialize" => (Some(self.handle_initialize()), None),
            "ping" => (Some(json!({})), None),
            "tools/list" => (Some(self.handle_list_tools()), None),
            "tools/call" => {
                let params = req.params.unwrap_or(json!({}));
                let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let arguments = params.get("arguments").cloned().unwrap_or(json!({}));

                match self.handle_call_tool(name, arguments).await {
                    Ok(result) => (Some(result), None),
                    Err(err) => (None, failure(-32000, err.to_string())),
                }
            }
            method => (None, failure(METHOD_NOT_FOUND, format!("Method not found: {method}"))),
        };

        Some(JsonRpcResponse { jsonrpc: "2.0".to_string(), id, result, error })
    }

    /// Answer newline-delimited JSON-RPC messages until `input` ends.
    async fn serve(&self, input: impl BufRead, mut output: impl Write) -> Result<()> {
        for line in input.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }

            let request: JsonRpcRequest = match serde_json::from_str(&line) {
                Ok(req) => req,
                Err(e) => {
                    eprintln!("Failed to parse request: {}", e);
                    continue;
                }
            };

            if let Some(response) = self.handle_request(request).await {
                writeln!(output, "{}", serde_json::to_string(&response)?)?;
                output.flush()?;
            }
        }
        Ok(())
    }
}

/// The `verify_rollout` arguments with durations capped; `namespace` is left
/// for the caller to resolve.
fn verify_arguments(arguments: &Value) -> Result<VerifyOptions> {
    let text = |key: &str| arguments.get(key).and_then(Value::as_str);
    let seconds = |key: &str, default: u64, max: u64| {
        let value = arguments.get(key).and_then(Value::as_u64).unwrap_or(default);
        std::time::Duration::from_secs(value.min(max))
    };
    let (Some(kind), Some(name)) = (text("kind"), text("name")) else {
        anyhow::bail!("kind and name are required");
    };
    let fail_on = match text("fail_on") {
        None | Some("critical") => FailOn::Critical,
        Some("warning") => FailOn::Warning,
        Some(other) => anyhow::bail!("fail_on must be critical or warning, got '{other}'"),
    };
    Ok(VerifyOptions {
        target: WorkloadRef::new(kind, name).map_err(anyhow::Error::msg)?,
        namespace: String::new(),
        timeout: seconds("timeout_seconds", MCP_VERIFY_TIMEOUT_SECS, MCP_VERIFY_MAX_TIMEOUT_SECS),
        settle: seconds("settle_seconds", MCP_VERIFY_SETTLE_SECS, MCP_VERIFY_MAX_SETTLE_SECS),
        fail_on,
    })
}

pub async fn run_mcp_server(config: Config) -> Result<()> {
    eprintln!("Starting cluster-cli MCP server v{}", MCP_SERVER_VERSION);
    ClusterMcpServer::new(config).serve(io::stdin().lock(), io::stdout()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_rollout_durations_are_bounded() {
        let options = verify_arguments(&json!({
            "kind": "deployment", "name": "api",
            "timeout_seconds": 3600, "settle_seconds": 600
        }))
        .unwrap();
        assert_eq!((options.timeout.as_secs(), options.settle.as_secs()), (120, 30));

        let options = verify_arguments(&json!({"kind": "sts", "name": "db"})).unwrap();
        assert_eq!((options.timeout.as_secs(), options.settle.as_secs()), (60, 15));
        assert_eq!(options.fail_on, FailOn::Critical);
    }

    #[test]
    fn verify_rollout_rejects_bad_arguments() {
        for arguments in [
            json!({"name": "api"}),
            json!({"kind": "pod", "name": "api"}),
            json!({"kind": "deployment", "name": "--all"}),
            json!({"kind": "deployment", "name": "api", "fail_on": "never"}),
        ] {
            assert!(verify_arguments(&arguments).is_err(), "{arguments}");
        }
    }

    /// Feed `messages` to the server loop and collect what it writes back.
    async fn exchange(messages: &[&str]) -> Vec<Value> {
        let input = messages.join("\n");
        let mut output = Vec::new();
        ClusterMcpServer::new(Config::default())
            .serve(input.as_bytes(), &mut output)
            .await
            .unwrap();
        let output = String::from_utf8(output).unwrap();
        output.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
    }

    #[tokio::test]
    async fn notifications_get_no_response() {
        let responses = exchange(&[
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/unknown"}"#,
            r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#,
        ])
        .await;
        assert_eq!(responses, [json!({"jsonrpc": "2.0", "id": 7, "result": {}})]);
    }

    #[tokio::test]
    async fn unknown_methods_are_method_not_found() {
        let responses = exchange(&[
            r#"{"jsonrpc":"2.0","id":"a","method":"resources/list"}"#,
            r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#,
        ])
        .await;
        assert_eq!(responses[0]["error"]["code"], -32601);
        assert_eq!(responses[0]["id"], "a");
        assert!(responses[0].get("result").is_none());
        assert_eq!(responses[1], json!({"jsonrpc": "2.0", "id": null, "result": {}}));
    }
}
