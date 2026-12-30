use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};

use crate::cli::KubectlOptions;
use crate::config::Config;
use crate::cost_cmd::{CostArgs, collect_report};
use crate::data::collector;
use crate::data::cost::GroupBy;
use crate::data::diagnosis::diagnose_pod;
use crate::data::health::calculate_health;
use crate::data::incidents::build_incident_buckets;
use crate::data::models::{ClusterSignals, ClusterSnapshot};
use crate::data::prometheus::Overrides;
use crate::data::usage;
use crate::data::verify::{self, FailOn, VerifyOptions, WorkloadRef};
use crate::json_output::{
    JSON_SCHEMA_VERSION, JsonOutput, build_health_output, build_incidents_output,
    build_nodes_output, build_pods_output,
};
use crate::log_insights;

/// `verify_rollout` blocks the (sequential) server while it polls, so its
/// durations are capped far below the CLI defaults.
const MCP_VERIFY_TIMEOUT_SECS: u64 = 60;
const MCP_VERIFY_MAX_TIMEOUT_SECS: u64 = 120;
const MCP_VERIFY_SETTLE_SECS: u64 = 15;
const MCP_VERIFY_MAX_SETTLE_SECS: u64 = 30;

const MCP_SERVER_NAME: &str = "cluster-cli";
const MCP_SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_REQUEST_BYTES: usize = 64 * 1024;
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

fn response_size_error() -> String {
    format!("MCP response exceeds {MAX_RESPONSE_BYTES} bytes")
}

#[derive(Default)]
struct ResponseBuffer(Vec<u8>);

impl Write for ResponseBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_RESPONSE_BYTES - self.0.len() {
            return Err(io::Error::new(io::ErrorKind::WriteZero, response_size_error()));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn tool_text(value: &impl Serialize) -> Result<Value> {
    let mut buffer = ResponseBuffer::default();
    if let Err(err) = serde_json::to_writer_pretty(&mut buffer, value) {
        if err.io_error_kind() == Some(io::ErrorKind::WriteZero) {
            anyhow::bail!(response_size_error());
        }
        return Err(err.into());
    }
    Ok(json!({ "content": [{ "type": "text", "text": String::from_utf8(buffer.0)? }] }))
}

fn optional_string<'a>(arguments: &'a Value, field: &str) -> Result<Option<&'a str>> {
    arguments
        .get(field)
        .map(|value| value.as_str().ok_or_else(|| anyhow::anyhow!("{field} must be a string")))
        .transpose()
}

fn pod_name(arguments: &Value) -> Result<&str> {
    let name = optional_string(arguments, "pod_name")?
        .ok_or_else(|| anyhow::anyhow!("pod_name is required"))?;
    collector::validate_pod_name(name)?;
    Ok(name)
}

fn log_tail(arguments: &Value) -> Result<u64> {
    let Some(value) = arguments.get("tail") else {
        return Ok(collector::DEFAULT_LOG_TAIL);
    };
    value
        .as_u64()
        .filter(|tail| (collector::MIN_LOG_TAIL..=collector::MAX_LOG_TAIL).contains(tail))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "tail must be an integer from {} to {}",
                collector::MIN_LOG_TAIL,
                collector::MAX_LOG_TAIL
            )
        })
}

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

    fn namespace<'a>(&'a self, requested: Option<&'a str>) -> Result<&'a str> {
        let namespace = match requested {
            Some(value) => value,
            None if self.config.namespace.is_empty() => "default",
            None => &self.config.namespace,
        };
        collector::validate_namespace(namespace)?;
        Ok(namespace)
    }

    async fn fetch_snapshot(&self, namespace: &str) -> Result<ClusterSnapshot> {
        let context_name = collector::fetch_current_context().await.ok();

        let fetch_result = tokio::try_join!(
            collector::fetch_node_metrics(None),
            collector::fetch_pod_info(namespace),
            collector::fetch_events(namespace),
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
        let namespace = optional_string(arguments, "namespace")?;
        if let Some(namespace) = namespace {
            collector::validate_namespace(namespace)?;
        }
        let context = optional_string(arguments, "context")?;
        let request = verify_arguments(arguments)?;
        let run = async {
            let namespace = crate::headless::verify_namespace(namespace, &self.config).await?;
            verify::verify(VerifyOptions { namespace, ..request }, |_, _| {}).await
        };
        match context {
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
                            "tail": {"type": "integer", "description": "Number of lines to fetch from the end", "default": collector::DEFAULT_LOG_TAIL, "minimum": collector::MIN_LOG_TAIL, "maximum": collector::MAX_LOG_TAIL}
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
                crate::delivery::tool_definition(),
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
                },
                {
                    "name": "get_rightsizing",
                    "description": "Compare each workload's CPU and memory requests with its usage and suggest requests. Uses a usage percentile from Prometheus when the user configured one, otherwise a single kubectl top sample; usage_source says which.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "namespace": {"type": "string", "description": "Kubernetes namespace"},
                            "window": {"type": "string", "description": "Prometheus lookback such as 12h or 7d (default: configured window, then 7d)"},
                            "percentile": {"type": "number", "description": "Prometheus usage percentile, above 0 and at most 1 (default: 0.95)"}
                        }
                    }
                },
                log_insights::mcp_tool(),
                {
                    "name": "get_costs",
                    "description": "Estimate monthly allocated, used and reclaimable cost by workload, with chargeback and optionally idle resources. Figures are estimates; each names its pricing source (example defaults, configured prices, or OpenCost).",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "namespace": {"type": "string", "description": "Kubernetes namespace (defaults to configured namespace or 'default')"},
                            "all_namespaces": {"type": "boolean", "description": "Report on all namespaces", "default": false},
                            "by": {"type": "string", "description": "Chargeback grouping: 'namespace' or 'label=<key>'", "default": "namespace"},
                            "include_waste": {"type": "boolean", "description": "Also list idle and wasted resources", "default": false}
                        }
                    }
                }
            ]
        })
    }

    async fn handle_call_tool(&self, name: &str, arguments: &Value) -> Result<Value> {
        anyhow::ensure!(arguments.is_object(), "tool arguments must be an object");
        let requested_namespace = optional_string(arguments, "namespace")?;
        let namespace = || self.namespace(requested_namespace);
        let verbose = arguments.get("verbose").and_then(Value::as_bool).unwrap_or(false);

        match name {
            "get_cluster_health" => {
                let namespace = namespace()?;
                let snapshot = self.fetch_snapshot(namespace).await?;
                let output = build_health_output(&snapshot, namespace, verbose);
                tool_text(&JsonOutput::new(output))
            }

            "list_incidents" => {
                let snapshot = self.fetch_snapshot(namespace()?).await?;
                let output = build_incidents_output(&snapshot, verbose);
                tool_text(&JsonOutput::new(output))
            }

            "list_pods" => {
                let snapshot = self.fetch_snapshot(namespace()?).await?;
                let output = build_pods_output(&snapshot, verbose);
                tool_text(&JsonOutput::new(output))
            }

            "describe_pod" => {
                let pod_name = pod_name(arguments)?;

                let snapshot = self.fetch_snapshot(namespace()?).await?;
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

                tool_text(&JsonOutput::new(output))
            }

            "explain_pod" => {
                let pod_name = pod_name(arguments)?;

                let snapshot = self.fetch_snapshot(namespace()?).await?;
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

                tool_text(&result)
            }

            "get_logs" => {
                let pod_name = pod_name(arguments)?;
                let container = optional_string(arguments, "container")?;
                let tail = log_tail(arguments)?;
                let request =
                    collector::PodLogRequest::new(namespace()?, pod_name, container, tail)?;
                let output = collector::fetch_pod_logs(request).await?;

                let result = json!({
                    "version": JSON_SCHEMA_VERSION,
                    "data": {
                        "pod_name": pod_name,
                        "container": container,
                        "lines": tail,
                        "logs": output
                    }
                });

                tool_text(&result)
            }

            "list_nodes" => {
                let snapshot = self.fetch_snapshot(namespace()?).await?;
                let output = build_nodes_output(&snapshot, verbose);
                tool_text(&JsonOutput::new(output))
            }

            "list_deliveries" => {
                // Unlike the other tools, no namespace means all of them.
                if let Some(namespace) = requested_namespace {
                    collector::validate_namespace(namespace)?;
                }
                let source = optional_string(arguments, "source")?;
                let unhealthy_only =
                    arguments.get("unhealthy_only").and_then(Value::as_bool).unwrap_or(false);
                let output =
                    crate::delivery::tool_output(source, requested_namespace, unhealthy_only)
                        .await?;
                tool_text(&output)
            }

            "verify_rollout" => {
                let report = self.verify_rollout(arguments).await?;
                tool_text(&JsonOutput::new(report))
            }

            "list_contexts" => {
                if let Some(namespace) = requested_namespace {
                    collector::validate_namespace(namespace)?;
                }
                let contexts_output = collector::fetch_contexts().await?;
                let current_context = collector::fetch_current_context().await.ok();

                let result = json!({
                    "version": JSON_SCHEMA_VERSION,
                    "data": {
                        "current": current_context,
                        "contexts": contexts_output
                    }
                });

                tool_text(&result)
            }

            "get_rightsizing" => {
                let namespace = namespace()?;
                let percentile = arguments
                    .get("percentile")
                    .map(|v| {
                        v.as_f64().ok_or_else(|| anyhow::anyhow!("percentile must be a number"))
                    })
                    .transpose()?;
                // No URL argument: a client must not be able to redirect the
                // configured token.
                let overrides = Overrides {
                    url: None,
                    window: optional_string(arguments, "window")?,
                    percentile,
                };
                let result =
                    usage::rightsizing(namespace, &self.config.prometheus, overrides).await?;
                tool_text(&JsonOutput::new(result.report()))
            }

            "get_costs" => {
                let flag = |key| arguments.get(key).and_then(Value::as_bool).unwrap_or(false);
                let all_namespaces = flag("all_namespaces");
                let args = CostArgs {
                    all_namespaces,
                    waste: flag("include_waste"),
                    by: optional_string(arguments, "by")?
                        .map(GroupBy::parse)
                        .transpose()
                        .map_err(anyhow::Error::msg)?,
                    kubectl_opts: KubectlOptions {
                        context: None,
                        namespace: (!all_namespaces)
                            .then(|| namespace().map(String::from))
                            .transpose()?,
                    },
                    ..CostArgs::default()
                };
                tool_text(&JsonOutput::new(collect_report(&self.config, &args).await?))
            }

            "log_patterns" => {
                let report = log_insights::mcp_report(&self.config, arguments).await?;
                tool_text(&JsonOutput::new(report))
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
                let params = req.params.unwrap_or(Value::Null);
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let empty = json!({});
                let arguments = params.get("arguments").unwrap_or(&empty);

                match self.handle_call_tool(name, arguments).await {
                    Ok(result) => (Some(result), None),
                    Err(err) => (None, failure(-32000, err.to_string())),
                }
            }
            method => (None, failure(METHOD_NOT_FOUND, format!("Method not found: {method}"))),
        };

        Some(JsonRpcResponse { jsonrpc: "2.0".to_string(), id, result, error })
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

enum RequestLine {
    Eof,
    Ready,
    TooLarge,
}

fn read_request_line(input: &mut impl BufRead, line: &mut Vec<u8>) -> io::Result<RequestLine> {
    line.clear();
    let mut oversized = false;
    loop {
        let available = input.fill_buf()?;
        if available.is_empty() {
            return Ok(if oversized {
                RequestLine::TooLarge
            } else if line.is_empty() {
                RequestLine::Eof
            } else {
                RequestLine::Ready
            });
        }

        let newline = available.iter().position(|&byte| byte == b'\n');
        let len = newline.unwrap_or(available.len());
        if len > MAX_REQUEST_BYTES - line.len() {
            oversized = true;
        }
        if !oversized {
            line.extend_from_slice(&available[..len]);
        }
        // Discard the rest of an oversized frame without buffering it, so a
        // later request can still be read on the same stream.
        input.consume(len + usize::from(newline.is_some()));
        if newline.is_some() {
            return Ok(if oversized { RequestLine::TooLarge } else { RequestLine::Ready });
        }
    }
}

impl JsonRpcResponse {
    fn error(id: Option<Value>, code: i32, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id,
            result: None,
            error: Some(JsonRpcError { code, message: message.into() }),
        }
    }
}

fn write_response(output: &mut impl Write, response: JsonRpcResponse) -> Result<()> {
    let mut buffer = ResponseBuffer::default();
    if let Err(err) = serde_json::to_writer(&mut buffer, &response) {
        if err.io_error_kind() != Some(io::ErrorKind::WriteZero) {
            return Err(err.into());
        }
        buffer.0.clear();
        let error = JsonRpcResponse::error(response.id, -32000, response_size_error());
        serde_json::to_writer(&mut buffer, &error)?;
    }
    output.write_all(&buffer.0)?;
    output.write_all(b"\n")?;
    output.flush()?;
    Ok(())
}

async fn serve(
    server: &ClusterMcpServer,
    mut input: impl BufRead,
    mut output: impl Write,
) -> Result<()> {
    let mut line = Vec::new();
    loop {
        let response = match read_request_line(&mut input, &mut line)? {
            RequestLine::Eof => return Ok(()),
            RequestLine::TooLarge => JsonRpcResponse::error(
                None,
                -32600,
                format!("MCP request exceeds {MAX_REQUEST_BYTES} bytes"),
            ),
            RequestLine::Ready if line.iter().all(u8::is_ascii_whitespace) => continue,
            RequestLine::Ready => match serde_json::from_slice(&line) {
                Ok(request) => match server.handle_request(request).await {
                    Some(response) => response,
                    None => continue,
                },
                Err(_) => JsonRpcResponse::error(None, -32700, "Invalid JSON-RPC request"),
            },
        };
        write_response(&mut output, response)?;
    }
}

pub async fn run_mcp_server(config: Config) -> Result<()> {
    let server = ClusterMcpServer::new(config);
    eprintln!("Starting cluster-cli MCP server v{}", MCP_SERVER_VERSION);
    serve(&server, io::stdin().lock(), io::stdout().lock()).await
}

#[cfg(test)]
mod tests;
