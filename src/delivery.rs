//! `cluster delivery` and the `list_deliveries` MCP tool.

use std::fmt::Write as _;

use anyhow::Result;
use serde::Serialize;
use serde_json::{Value, json};

use crate::data::collector;
use crate::data::delivery::{
    ArgoApp, Availability, DeliverySnapshot, FluxItem, HelmRelease, SourceStatus, severity_name,
};
use crate::data::delivery_fetch::{Sources, fetch_delivery};
use crate::data::models::{ALL_NAMESPACES, IncidentSeverity};
use crate::json_output::{JSON_SCHEMA_VERSION, JsonOutput};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Source {
    Argo,
    Flux,
    Helm,
}

impl Source {
    fn sources(source: Option<Self>) -> Sources {
        match source {
            None => Sources::ALL,
            Some(source) => Sources {
                argo: source == Self::Argo,
                flux: source == Self::Flux,
                helm: source == Self::Helm,
            },
        }
    }
}

#[derive(Debug, Default, Serialize)]
pub struct Summary {
    pub critical: usize,
    pub warning: usize,
    pub elevated: usize,
    pub healthy: usize,
}

/// Only the sources that were queried are present.
#[derive(Debug, Serialize)]
pub struct SourceStatuses {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub argo: Option<SourceStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flux: Option<SourceStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub helm: Option<SourceStatus>,
}

/// The `data` of the delivery JSON output, documented in `docs/headless.md`.
#[derive(Debug, Serialize)]
pub struct DeliveryOutput {
    pub context: Option<String>,
    /// The namespace queried, or `all`.
    pub namespace: String,
    /// Counts over every item found, whether or not it is listed.
    pub summary: Summary,
    pub sources: SourceStatuses,
    pub argo: Vec<ArgoApp>,
    pub flux: Vec<FluxItem>,
    pub helm: Vec<HelmRelease>,
}

fn severities(snapshot: &DeliverySnapshot) -> impl Iterator<Item = Option<IncidentSeverity>> + '_ {
    let argo = snapshot.argo.iter().map(|a| a.severity);
    let flux = snapshot.flux.iter().map(|f| f.severity);
    let helm = snapshot.helm.iter().map(|h| h.severity);
    argo.chain(flux).chain(helm)
}

fn build_output(
    mut snapshot: DeliverySnapshot,
    context: Option<String>,
    namespace: &str,
    unhealthy_only: bool,
) -> DeliveryOutput {
    let mut summary = Summary::default();
    for severity in severities(&snapshot) {
        match severity {
            Some(IncidentSeverity::Critical) => summary.critical += 1,
            Some(IncidentSeverity::Warning) => summary.warning += 1,
            Some(IncidentSeverity::Elevated) => summary.elevated += 1,
            None => summary.healthy += 1,
        }
    }
    if unhealthy_only {
        snapshot.argo.retain(|a| a.severity.is_some());
        snapshot.flux.retain(|f| f.severity.is_some());
        snapshot.helm.retain(|h| h.severity.is_some());
    }
    DeliveryOutput {
        context,
        namespace: if namespace == ALL_NAMESPACES { "all" } else { namespace }.to_string(),
        summary,
        sources: SourceStatuses {
            argo: snapshot.argo_status,
            flux: snapshot.flux_status,
            helm: snapshot.helm_status,
        },
        argo: snapshot.argo,
        flux: snapshot.flux,
        helm: snapshot.helm,
    }
}

/// Fails only when every queried source failed for a reason other than a
/// missing CRD or an RBAC denial, such as an unreachable cluster.
fn ensure_reachable(snapshot: &DeliverySnapshot) -> Result<()> {
    let statuses: Vec<&SourceStatus> =
        [&snapshot.argo_status, &snapshot.flux_status, &snapshot.helm_status]
            .into_iter()
            .flatten()
            .collect();
    if statuses.iter().all(|s| s.status == Availability::Error) {
        let detail = statuses.iter().find_map(|s| s.detail.as_deref()).unwrap_or("unknown error");
        anyhow::bail!("Could not read delivery state: {detail}");
    }
    Ok(())
}

async fn fetch(
    context: Option<&str>,
    namespace: Option<&str>,
    source: Option<Source>,
    unhealthy_only: bool,
) -> Result<DeliveryOutput> {
    let namespace = namespace.filter(|ns| !ns.is_empty()).unwrap_or(ALL_NAMESPACES);
    let run = async {
        let context_name = collector::fetch_current_context().await.ok();
        let snapshot = fetch_delivery(namespace, Source::sources(source)).await;
        ensure_reachable(&snapshot)?;
        Ok(build_output(snapshot, context_name, namespace, unhealthy_only))
    };
    match context {
        Some(context) => collector::with_context(context.to_string(), run).await,
        None => run.await,
    }
}

pub async fn handle_delivery(
    context: Option<&str>,
    namespace: Option<&str>,
    source: Option<Source>,
    json: bool,
    verbose: bool,
) -> Result<()> {
    let output = fetch(context, namespace, source, false).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&JsonOutput::new(output))?);
    } else {
        print!("{}", render_text(&output, verbose));
    }
    Ok(())
}

fn marker(severity: Option<IncidentSeverity>) -> &'static str {
    match severity {
        Some(IncidentSeverity::Critical) => "!!",
        Some(IncidentSeverity::Warning) => "! ",
        Some(IncidentSeverity::Elevated) => "~ ",
        None => "✓ ",
    }
}

/// Cluster text is untrusted: keep it from moving the cursor or recoloring.
fn clean(text: &str) -> String {
    text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

fn section(out: &mut String, title: &str, status: Option<&SourceStatus>, count: usize) -> bool {
    let Some(status) = status else {
        return false;
    };
    let _ = write!(out, "\n{title}");
    let detail = status.detail.as_deref().map(clean).unwrap_or_default();
    match status.status {
        Availability::NotInstalled => out.push_str(": not_installed\n"),
        Availability::Forbidden => {
            let _ = writeln!(out, ": forbidden ({detail})");
        }
        Availability::Error => {
            let _ = writeln!(out, ": error ({detail})");
        }
        Availability::Available if count == 0 => out.push_str(": none found\n"),
        Availability::Available => {
            let _ = writeln!(out, " ({count})");
            return true;
        }
    }
    false
}

fn message_line(out: &mut String, message: Option<&str>) {
    if let Some(message) = message {
        let _ = writeln!(out, "       {}", clean(message));
    }
}

fn render_text(output: &DeliveryOutput, verbose: bool) -> String {
    let mut out = String::from("Delivery\n========\n");
    if let Some(context) = &output.context {
        let _ = writeln!(out, "Context:   {}", clean(context));
    }
    let _ = writeln!(out, "Namespace: {}", output.namespace);
    let s = &output.summary;
    let _ = writeln!(
        out,
        "Summary:   {} critical, {} warning, {} elevated, {} healthy",
        s.critical, s.warning, s.elevated, s.healthy
    );

    if section(&mut out, "Argo CD", output.sources.argo.as_ref(), output.argo.len()) {
        for app in &output.argo {
            let _ = writeln!(
                out,
                "  {} {}/{}  {} / {}  {}",
                marker(app.severity),
                clean(&app.namespace),
                clean(&app.name),
                clean(&app.sync),
                clean(&app.health),
                clean(app.revision.as_deref().unwrap_or("-")),
            );
            if verbose {
                message_line(&mut out, app.operation_message.as_deref());
                for r in &app.resources {
                    let _ = writeln!(
                        out,
                        "       - {} {}/{}  {} {}  {}",
                        clean(&r.kind),
                        clean(&r.namespace),
                        clean(&r.name),
                        clean(r.sync.as_deref().unwrap_or("")),
                        clean(r.health.as_deref().unwrap_or("")),
                        clean(r.message.as_deref().unwrap_or("")),
                    );
                }
            }
        }
    }

    if section(&mut out, "Flux", output.sources.flux.as_ref(), output.flux.len()) {
        for item in &output.flux {
            let _ = writeln!(
                out,
                "  {} {} {}/{}  Ready={}{}{}",
                marker(item.severity),
                clean(&item.kind),
                clean(&item.namespace),
                clean(&item.name),
                clean(&item.ready),
                item.reason.as_deref().map(|r| format!(" ({})", clean(r))).unwrap_or_default(),
                if item.suspended { "  suspended" } else { "" },
            );
            if verbose {
                message_line(&mut out, item.message.as_deref());
            }
        }
    }

    if section(&mut out, "Helm", output.sources.helm.as_ref(), output.helm.len()) {
        for release in &output.helm {
            let _ = writeln!(
                out,
                "  {} {}/{}  rev {} {}{}  chart {} {}  app {}  {}",
                marker(release.severity),
                clean(&release.namespace),
                clean(&release.name),
                release.revision,
                clean(&release.status),
                if release.stuck_pending { " (stuck)" } else { "" },
                clean(&release.chart),
                clean(&release.chart_version),
                clean(&release.app_version),
                release.last_modified.as_deref().unwrap_or("-"),
            );
            if verbose {
                let _ = writeln!(
                    out,
                    "       {} stored revision(s), severity {}",
                    release.history,
                    severity_name(release.severity)
                );
            }
        }
    }
    out
}

pub fn tool_definition() -> Value {
    json!({
        "name": "list_deliveries",
        "description": "List GitOps and Helm delivery state: Argo CD Applications, Flux Kustomizations/HelmReleases/sources and Helm releases, each with a severity. Read-only; Helm secret data is never read.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "source": {"type": "string", "enum": ["argo", "flux", "helm"], "description": "Only query one source"},
                "namespace": {"type": "string", "description": "Kubernetes namespace (defaults to all namespaces)"},
                "unhealthy_only": {"type": "boolean", "description": "Only list items with a severity", "default": false}
            }
        }
    })
}

pub async fn call_tool(arguments: &Value) -> Result<Value> {
    let source = match arguments.get("source").and_then(Value::as_str) {
        None => None,
        Some(name) => Some(
            <Source as clap::ValueEnum>::from_str(name, true)
                .map_err(|_| anyhow::anyhow!("source must be argo, flux or helm"))?,
        ),
    };
    let namespace = arguments.get("namespace").and_then(Value::as_str);
    let unhealthy_only = arguments.get("unhealthy_only").and_then(Value::as_bool).unwrap_or(false);
    let output = fetch(None, namespace, source, unhealthy_only).await?;
    let envelope = JsonOutput { version: JSON_SCHEMA_VERSION.to_string(), data: output };
    Ok(json!({
        "content": [{"type": "text", "text": serde_json::to_string_pretty(&envelope)?}]
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::delivery::parse_argo_app;

    fn snapshot() -> DeliverySnapshot {
        let app = |name: &str, sync: &str, health: &str| {
            parse_argo_app(&json!({
                "metadata": {"name": name, "namespace": "argocd"},
                "status": {"sync": {"status": sync}, "health": {"status": health}},
            }))
        };
        DeliverySnapshot {
            argo: vec![app("bad", "OutOfSync", "Degraded"), app("good", "Synced", "Healthy")],
            argo_status: Some(SourceStatus::default()),
            flux_status: Some(SourceStatus {
                status: Availability::NotInstalled,
                ..SourceStatus::default()
            }),
            ..DeliverySnapshot::default()
        }
    }

    #[test]
    fn json_output_shape() {
        let output = build_output(snapshot(), Some("kind".into()), ALL_NAMESPACES, false);
        let value = serde_json::to_value(JsonOutput::new(output)).unwrap();
        assert_eq!(value["version"], JSON_SCHEMA_VERSION);
        let data = &value["data"];
        assert_eq!(data["namespace"], "all");
        assert_eq!(
            data["summary"],
            json!({"critical": 1, "warning": 0, "elevated": 0, "healthy": 1})
        );
        assert_eq!(data["sources"]["argo"], json!({"status": "available"}));
        assert_eq!(data["sources"]["flux"]["status"], "not_installed");
        assert!(data["sources"].get("helm").is_none(), "unqueried sources are omitted");
        assert_eq!(data["argo"][0]["severity"], "critical");
        assert_eq!(data["argo"][1]["severity"], "healthy");
        assert_eq!(data["flux"], json!([]));
        assert_eq!(data["helm"], json!([]));
    }

    #[test]
    fn unhealthy_only_filters_items_but_not_the_summary() {
        let output = build_output(snapshot(), None, "argocd", true);
        assert_eq!(output.argo.len(), 1);
        assert_eq!(output.summary.healthy, 1);
    }

    #[test]
    fn text_output_marks_severity_and_missing_sources() {
        let text = render_text(&build_output(snapshot(), None, ALL_NAMESPACES, false), false);
        assert!(text.contains("!! argocd/bad  OutOfSync / Degraded"), "{text}");
        assert!(text.contains("✓  argocd/good"), "{text}");
        assert!(text.contains("Flux: not_installed"), "{text}");
        assert!(!text.contains("Helm"), "{text}");
    }

    #[test]
    fn only_an_unreadable_cluster_is_an_error() {
        assert!(ensure_reachable(&snapshot()).is_ok());
        let failed = DeliverySnapshot {
            argo_status: Some(SourceStatus {
                status: Availability::Error,
                detail: Some("connection refused".into()),
                ..SourceStatus::default()
            }),
            ..DeliverySnapshot::default()
        };
        assert!(ensure_reachable(&failed).is_err());
    }
}
