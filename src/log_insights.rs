//! `cluster logs --patterns` and the `log_patterns` MCP tool.

use anyhow::Result;
use clap::Args;
use serde_json::{Value, json};

use crate::cli::KubectlOptions;
use crate::config::Config;
use crate::data::collector::{self, MAX_LOG_TAIL, MIN_LOG_TAIL, PodLogRequest};
use crate::data::workload_logs::{
    LogReport, LogTarget, PatternRequest, Workload, collect_patterns,
};
use crate::json_output::JsonOutput;

const DEFAULT_TOP: usize = 20;
const MCP_DEFAULT_TAIL: u64 = 200;
const MCP_MAX_TOP: usize = 50;
const MCP_EXAMPLE_CHARS: usize = 200;

/// The pattern-summary flags of `cluster logs`.
#[derive(Args, Debug, Clone)]
#[command(group = clap::ArgGroup::new("summary").args(["patterns", "workload"]).multiple(true))]
pub struct PatternArgs {
    /// Summarize the logs as patterns instead of streaming them
    #[arg(long, conflicts_with = "follow")]
    pub patterns: bool,

    /// Read all pods of a workload (deploy/NAME, sts/NAME or ds/NAME); implies --patterns
    #[arg(long, value_name = "KIND/NAME", value_parser = Workload::parse, conflicts_with = "follow")]
    pub workload: Option<Workload>,

    /// Mark patterns first seen after this RFC3339 time or duration ago (e.g. 15m)
    #[arg(long, value_name = "TIME", requires = "summary", conflicts_with = "since_deploy")]
    pub new_since: Option<String>,

    /// Mark patterns first seen since the workload's latest rollout
    #[arg(long, requires = "summary")]
    pub since_deploy: bool,

    /// Number of patterns to show [default: 20]
    #[arg(long, value_name = "N", requires = "summary")]
    pub top: Option<usize>,

    /// Output the pattern summary as JSON
    #[arg(long, requires = "summary")]
    pub json: bool,
}

impl PatternArgs {
    pub fn summarize(&self) -> bool {
        self.patterns || self.workload.is_some()
    }
}

fn namespace_or_default(namespace: Option<&str>, config: &Config) -> String {
    namespace
        .or(Some(config.namespace.as_str()))
        .filter(|ns| !ns.is_empty())
        .unwrap_or("default")
        .to_string()
}

pub async fn handle_patterns(
    kubectl_opts: &KubectlOptions,
    config: &Config,
    pod: Option<&str>,
    container: Option<&str>,
    tail: usize,
    args: &PatternArgs,
) -> Result<()> {
    let target = match (&args.workload, pod) {
        (Some(workload), _) => LogTarget::Workload(workload.clone()),
        (None, Some(pod)) => LogTarget::Pod(pod.to_string()),
        (None, None) => anyhow::bail!("a pod name or --workload is required"),
    };
    let request = PatternRequest {
        target,
        namespace: namespace_or_default(kubectl_opts.namespace.as_deref(), config),
        container: container.map(str::to_string),
        tail,
        new_since: args.new_since.clone(),
        since_deploy: args.since_deploy,
        top: args.top.unwrap_or(DEFAULT_TOP),
    };
    let collect = collect_patterns(&request, &config.logs);
    let report = match &kubectl_opts.context {
        Some(context) => collector::with_context(context.clone(), collect).await?,
        None => collect.await?,
    };

    if args.json {
        println!("{}", serde_json::to_string_pretty(&JsonOutput::new(report))?);
    } else {
        print!("{}", render(&report));
    }
    Ok(())
}

fn render(report: &LogReport) -> String {
    let mut out = format!(
        "{} lines from {} pod(s) in {}, {} pattern(s)\n",
        report.total_lines,
        report.pods.len(),
        report.namespace,
        report.total_patterns
    );
    if let Some(since) = &report.new_since {
        out += &format!("New since {} ({})\n", since.cutoff, since.source);
    }
    for note in &report.notes {
        out += &format!("Note: {note}\n");
    }
    out += &format!("\n{:>7}  {:<5}  {:<3}  PATTERN\n", "COUNT", "LEVEL", "NEW");
    for pattern in &report.patterns {
        out += &format!(
            "{:>7}  {:<5}  {:<3}  {}\n",
            pattern.count,
            pattern.level.label(),
            if pattern.new { "new" } else { "" },
            pattern.template
        );
        if let Some(example) = pattern.examples.last() {
            out += &format!("{:22}e.g. {}\n", "", example.line);
        }
        if let Some(url) = &pattern.trace_url {
            out += &format!("{:22}trace {url}\n", "");
        } else if let Some(id) = pattern.trace_ids.last() {
            out += &format!("{:22}trace_id {id}\n", "");
        }
    }
    out
}

/// Keep the MCP response small: one short example per pattern and bounded
/// templates, so even the largest report stays well under `get_logs`' 256 KiB.
fn compact(report: &mut LogReport) {
    for pattern in &mut report.patterns {
        shorten(&mut pattern.template);
        if pattern.examples.len() > 1 {
            pattern.examples.remove(0);
        }
        pattern.examples.iter_mut().for_each(|example| shorten(&mut example.line));
    }
}

fn shorten(text: &mut String) {
    if let Some((end, _)) = text.char_indices().nth(MCP_EXAMPLE_CHARS) {
        text.truncate(end);
        text.push('…');
    }
}

pub fn mcp_tool() -> Value {
    json!({
        "name": "log_patterns",
        "description": "Summarize the logs of a pod or workload (at most 4 MiB read per pod) as patterns with counts, levels, examples and trace IDs, optionally marking patterns that are new since a time or the latest rollout. Much smaller than raw logs. Give pod_name or workload.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "pod_name": {"type": "string", "description": "Name of the pod"},
                "workload": {"type": "string", "description": "deploy/<name>, sts/<name> or ds/<name>; reads up to 10 pods"},
                "namespace": {"type": "string", "description": "Kubernetes namespace"},
                "container": {"type": "string", "description": "Container name"},
                "tail": {"type": "integer", "description": "Lines read per pod", "default": MCP_DEFAULT_TAIL, "minimum": MIN_LOG_TAIL, "maximum": MAX_LOG_TAIL},
                "new_since": {"type": "string", "description": "RFC3339 time or duration ago, e.g. 15m"},
                "since_deploy": {"type": "boolean", "description": "Mark patterns new since the latest rollout", "default": false},
                "top": {"type": "integer", "description": "Number of patterns", "default": DEFAULT_TOP, "minimum": 1, "maximum": MCP_MAX_TOP}
            }
        }
    })
}

/// The same argument rules as `get_logs`: wrong types and out-of-range values
/// are errors rather than silently replaced by defaults.
fn mcp_request(config: &Config, arguments: &Value) -> Result<PatternRequest> {
    let text = |key: &str| {
        arguments
            .get(key)
            .map(|v| v.as_str().ok_or_else(|| anyhow::anyhow!("{key} must be a string")))
            .transpose()
    };
    let integer = |key: &str, default: u64, min: u64, max: u64| match arguments.get(key) {
        None => Ok(default),
        Some(value) => value
            .as_u64()
            .filter(|n| (min..=max).contains(n))
            .ok_or_else(|| anyhow::anyhow!("{key} must be an integer from {min} to {max}")),
    };

    // Like the other tools, an explicit namespace is validated even when empty.
    let namespace = match arguments.get("namespace") {
        Some(value) => {
            value.as_str().ok_or_else(|| anyhow::anyhow!("namespace must be a string"))?.to_string()
        }
        None => namespace_or_default(None, config),
    };
    collector::validate_namespace(&namespace)?;

    let target = match (text("pod_name")?, text("workload")?) {
        (Some(pod), None) => {
            collector::validate_pod_name(pod)?;
            LogTarget::Pod(pod.to_string())
        }
        (None, Some(spec)) => {
            LogTarget::Workload(Workload::parse(spec).map_err(anyhow::Error::msg)?)
        }
        _ => anyhow::bail!("exactly one of pod_name and workload is required"),
    };
    let new_since = text("new_since")?.map(str::to_string);
    let since_deploy = match arguments.get("since_deploy") {
        None => false,
        Some(value) => {
            value.as_bool().ok_or_else(|| anyhow::anyhow!("since_deploy must be a boolean"))?
        }
    };
    if since_deploy && new_since.is_some() {
        anyhow::bail!("use either new_since or since_deploy");
    }
    let tail = integer("tail", MCP_DEFAULT_TAIL, MIN_LOG_TAIL, MAX_LOG_TAIL)?;
    let top = integer("top", DEFAULT_TOP as u64, 1, MCP_MAX_TOP as u64)?;
    let container = text("container")?;
    // Reject a bad container before anything is read, as `get_logs` does.
    PodLogRequest::new(&namespace, "pod", container, tail)?;
    let container = container.map(str::to_string);
    Ok(PatternRequest {
        target,
        namespace,
        container,
        tail: tail as usize,
        new_since,
        since_deploy,
        top: top as usize,
    })
}

/// The `log_patterns` tool; the caller wraps it in the bounded tool response.
pub async fn mcp_report(config: &Config, arguments: &Value) -> Result<LogReport> {
    let request = mcp_request(config, arguments)?;
    let mut report = collect_patterns(&request, &config.logs).await?;
    compact(&mut report);
    Ok(report)
}

#[cfg(test)]
#[path = "log_insights_tests.rs"]
mod tests;
