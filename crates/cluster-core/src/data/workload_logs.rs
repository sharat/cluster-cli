//! Fetch the logs of a pod or of every pod of a workload and mine them into
//! patterns. Read-only: only `kubectl get` and `kubectl logs`.

use anyhow::{Context as _, Result, bail};
use futures::future::join_all;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::data::collector::{
    MAX_LOG_TAIL, MIN_LOG_TAIL, PodLogRequest, fetch_pod_logs, run_cmd, validate_namespace,
    validate_pod_name,
};
use crate::data::log_patterns::{LogPattern, LogsConfig, Miner, TraceLinker, parse_since};
use crate::data::timestamp::parse_rfc3339;

/// Most pods read for one workload, newest first.
pub const MAX_PODS: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkloadKind {
    Deployment,
    StatefulSet,
    DaemonSet,
}

impl WorkloadKind {
    fn resource(self) -> &'static str {
        match self {
            Self::Deployment => "deployment",
            Self::StatefulSet => "statefulset",
            Self::DaemonSet => "daemonset",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workload {
    pub kind: WorkloadKind,
    pub name: String,
}

impl Workload {
    /// Parse `deploy/<name>`, `sts/<name>` or `ds/<name>`.
    pub fn parse(value: &str) -> Result<Self, String> {
        let (kind, name) = value
            .split_once('/')
            .ok_or_else(|| format!("'{value}' is not <kind>/<name>, e.g. deploy/api"))?;
        let kind = match kind.to_ascii_lowercase().as_str() {
            "deploy" | "deployment" | "deployments" => WorkloadKind::Deployment,
            "sts" | "statefulset" | "statefulsets" => WorkloadKind::StatefulSet,
            "ds" | "daemonset" | "daemonsets" => WorkloadKind::DaemonSet,
            _ => return Err(format!("unsupported workload kind '{kind}': use deploy, sts or ds")),
        };
        if validate_pod_name(name).is_err() {
            return Err(format!("invalid workload name '{name}'"));
        }
        Ok(Self { kind, name: name.to_string() })
    }
}

#[derive(Debug, Clone)]
pub enum LogTarget {
    Pod(String),
    Workload(Workload),
}

#[derive(Debug, Clone)]
pub struct PatternRequest {
    pub target: LogTarget,
    pub namespace: String,
    pub container: Option<String>,
    pub tail: usize,
    /// RFC3339 time or duration; see [`parse_since`].
    pub new_since: Option<String>,
    /// Use the workload's latest rollout as the cutoff.
    pub since_deploy: bool,
    /// Number of patterns to return.
    pub top: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewSince {
    pub cutoff: Timestamp,
    /// `explicit` or `deploy`.
    pub source: String,
    /// Fetched lines at or before the cutoff. With none, newness is unknown.
    pub baseline_lines: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PodLogs {
    pub name: String,
    pub lines: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogReport {
    pub namespace: String,
    pub total_lines: u64,
    /// Number of patterns found; `patterns` holds the top ones.
    pub total_patterns: usize,
    /// Pods of the target, of which at most [`MAX_PODS`] are read.
    pub pods_total: usize,
    pub pods: Vec<PodLogs>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_since: Option<NewSince>,
    pub patterns: Vec<LogPattern>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

async fn get_json(args: &[&str]) -> Result<Value> {
    let output = run_cmd("kubectl", args).await?;
    serde_json::from_str(&output).context("kubectl returned invalid JSON")
}

fn items(value: &Value) -> &[Value] {
    value.get("items").and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

fn str_at<'a>(value: &'a Value, pointer: &str) -> &'a str {
    value.pointer(pointer).and_then(Value::as_str).unwrap_or("")
}

fn owner(item: &Value) -> Option<(&str, &str)> {
    let owners = item.pointer("/metadata/ownerReferences")?.as_array()?;
    let owner = owners.iter().find(|o| o["controller"] == true).or_else(|| owners.first())?;
    Some((owner.get("kind")?.as_str()?, owner.get("name")?.as_str()?))
}

/// The workload a pod belongs to, if it is one that can be rolled out.
fn workload_of(pod: &Value) -> Option<Workload> {
    let (kind, name) = owner(pod)?;
    let (kind, name) = match kind {
        "ReplicaSet" => {
            let hash = str_at(pod, "/metadata/labels/pod-template-hash");
            let name = name.strip_suffix(hash).filter(|_| !hash.is_empty())?;
            (WorkloadKind::Deployment, name.strip_suffix('-')?)
        }
        "StatefulSet" => (WorkloadKind::StatefulSet, name),
        "DaemonSet" => (WorkloadKind::DaemonSet, name),
        _ => return None,
    };
    Some(Workload { kind, name: name.to_string() })
}

fn belongs_to(pod: &Value, workload: &Workload) -> bool {
    workload_of(pod).as_ref() == Some(workload)
}

/// `spec.selector` in `kubectl -l` syntax.
fn label_selector(selector: &Value) -> Result<String> {
    let mut terms = Vec::new();
    if let Some(labels) = selector.get("matchLabels").and_then(Value::as_object) {
        for (key, value) in labels {
            terms.push(format!("{key}={}", value.as_str().unwrap_or("")));
        }
    }
    for expression in selector["matchExpressions"].as_array().into_iter().flatten() {
        let key = str_at(expression, "/key");
        let values: Vec<&str> = expression["values"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let values = values.join(",");
        terms.push(match str_at(expression, "/operator") {
            "In" => format!("{key} in ({values})"),
            "NotIn" => format!("{key} notin ({values})"),
            "Exists" => key.to_string(),
            "DoesNotExist" => format!("!{key}"),
            other => bail!("unsupported selector operator '{other}'"),
        });
    }
    if terms.is_empty() {
        bail!("the workload has no pod selector");
    }
    Ok(terms.join(","))
}

/// The pods of a workload, newest first.
async fn workload_pods(namespace: &str, workload: &Workload) -> Result<Vec<String>> {
    let resource = workload.kind.resource();
    let object =
        get_json(&["get", resource, &workload.name, "-n", namespace, "-o", "json"]).await?;
    let selector = label_selector(&object["spec"]["selector"])?;
    let pods = get_json(&["get", "pods", "-n", namespace, "-l", &selector, "-o", "json"]).await?;
    let mut pods: Vec<&Value> =
        items(&pods).iter().filter(|pod| belongs_to(pod, workload)).collect();
    pods.sort_by(|a, b| {
        let created = |p| str_at(p, "/metadata/creationTimestamp");
        created(*b)
            .cmp(created(*a))
            .then_with(|| str_at(a, "/metadata/name").cmp(str_at(b, "/metadata/name")))
    });
    Ok(pods.iter().map(|pod| str_at(pod, "/metadata/name").to_string()).collect())
}

/// Creation time of the workload's current revision: the Deployment's
/// ReplicaSet (or the ControllerRevision) with the highest revision number.
fn latest_rollout(list: &Value, workload: &Workload) -> Option<Timestamp> {
    let kind = match workload.kind {
        WorkloadKind::Deployment => "Deployment",
        WorkloadKind::StatefulSet => "StatefulSet",
        WorkloadKind::DaemonSet => "DaemonSet",
    };
    items(list)
        .iter()
        .filter(|item| owner(item) == Some((kind, workload.name.as_str())))
        .max_by_key(|item| {
            let revision = match workload.kind {
                WorkloadKind::Deployment => {
                    str_at(item, "/metadata/annotations/deployment.kubernetes.io~1revision")
                        .parse()
                        .unwrap_or(0)
                }
                _ => item["revision"].as_u64().unwrap_or(0),
            };
            (revision, str_at(item, "/metadata/creationTimestamp"))
        })
        .and_then(|item| parse_rfc3339(str_at(item, "/metadata/creationTimestamp")))
}

async fn deploy_time(namespace: &str, workload: &Workload) -> Result<Timestamp> {
    let resource = match workload.kind {
        WorkloadKind::Deployment => "replicasets",
        _ => "controllerrevisions",
    };
    let list = get_json(&["get", resource, "-n", namespace, "-o", "json"]).await?;
    latest_rollout(&list, workload).with_context(|| {
        format!("no rollout found for {}/{}", workload.kind.resource(), workload.name)
    })
}

/// Read the logs of the target and mine them. Every pod is read with
/// [`fetch_pod_logs`], so its identifier, tail and output-size limits apply.
pub async fn collect_patterns(request: &PatternRequest, logs: &LogsConfig) -> Result<LogReport> {
    let namespace = request.namespace.as_str();
    validate_namespace(namespace)?;
    let container = request.container.as_deref();
    let tail = request.tail as u64;
    if !(MIN_LOG_TAIL..=MAX_LOG_TAIL).contains(&tail) {
        bail!("tail must be from {MIN_LOG_TAIL} to {MAX_LOG_TAIL}");
    }
    let explicit = request
        .new_since
        .as_deref()
        .map(|value| parse_since(value, Timestamp::now()))
        .transpose()
        .map_err(anyhow::Error::msg)?;
    let mut notes = Vec::new();
    let linker = logs
        .trace_url_template
        .as_deref()
        .and_then(|template| TraceLinker::new(template).map_err(|err| notes.push(err)).ok());

    let (mut names, workload) = match &request.target {
        LogTarget::Pod(name) => {
            validate_pod_name(name)?;
            let workload = if request.since_deploy {
                let pod = get_json(&["get", "pod", name, "-n", namespace, "-o", "json"]).await?;
                Some(workload_of(&pod).with_context(|| {
                    format!("pod {name} is not part of a Deployment, StatefulSet or DaemonSet")
                })?)
            } else {
                None
            };
            (vec![name.clone()], workload)
        }
        LogTarget::Workload(workload) => {
            (workload_pods(namespace, workload).await?, Some(workload.clone()))
        }
    };
    if names.is_empty() {
        bail!("the workload has no pods");
    }

    let cutoff = match &workload {
        Some(workload) if request.since_deploy => {
            Some((deploy_time(namespace, workload).await?, "deploy"))
        }
        _ => explicit.map(|time| (time, "explicit")),
    };

    let pods_total = names.len();
    if pods_total > MAX_PODS {
        names.truncate(MAX_PODS);
        notes.push(format!("read the {MAX_PODS} newest of {pods_total} pods"));
    }

    // Validate every request before reading anything.
    let requests = names
        .iter()
        .map(|name| PodLogRequest::new(namespace, name, container, tail))
        .collect::<Result<Vec<_>, _>>()?;
    let outputs =
        join_all(requests.into_iter().map(|request| fetch_pod_logs(request.with_timestamps())))
            .await;

    let mut miner = Miner::new();
    let mut pods = Vec::with_capacity(names.len());
    let mut first_error = None;
    for (name, output) in names.iter().zip(outputs) {
        match output {
            Ok(output) => {
                for line in output.lines() {
                    miner.add(Some(name), line);
                }
                let lines = output.lines().count() as u64;
                pods.push(PodLogs { name: name.clone(), lines, error: None });
            }
            Err(err) => {
                let error = Some(err.to_string());
                pods.push(PodLogs { name: name.clone(), lines: 0, error });
                first_error.get_or_insert(err);
            }
        }
    }
    if let Some(err) = first_error {
        if pods.iter().all(|pod| pod.error.is_some()) {
            return Err(anyhow::Error::from(err)
                .context("could not read logs; if they are too large, lower the tail"));
        }
        notes.push("some pods could not be read; see pods[].error".to_string());
    }

    let mined = miner.finish(cutoff.map(|(time, _)| time), linker.as_ref());
    let new_since = cutoff.map(|(cutoff, source)| NewSince {
        cutoff,
        source: source.to_string(),
        baseline_lines: mined.baseline_lines,
    });
    if new_since.as_ref().is_some_and(|since| since.baseline_lines == 0) {
        notes.push(
            "no fetched line is older than the cutoff, so nothing can be marked new \
             (raise --tail, or the older pods are already gone)"
                .to_string(),
        );
    }

    let total_patterns = mined.patterns.len();
    let mut patterns = mined.patterns;
    patterns.truncate(request.top);
    Ok(LogReport {
        namespace: namespace.to_string(),
        total_lines: mined.total_lines,
        total_patterns,
        pods_total,
        pods,
        new_since,
        patterns,
        notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn deployment(name: &str) -> Workload {
        Workload { kind: WorkloadKind::Deployment, name: name.to_string() }
    }

    #[test]
    fn workload_specs_parse_and_reject_flags() {
        assert_eq!(Workload::parse("deploy/api").unwrap(), deployment("api"));
        assert_eq!(Workload::parse("sts/db").unwrap().kind, WorkloadKind::StatefulSet);
        assert_eq!(Workload::parse("ds/agent").unwrap().kind, WorkloadKind::DaemonSet);
        for bad in ["api", "pod/api", "deploy/", "deploy/--kubeconfig=x", "deploy/a b"] {
            assert!(Workload::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn pods_are_matched_to_their_own_workload_only() {
        let pod = |owner: &str| {
            json!({"metadata": {
                "labels": {"pod-template-hash": "7d9f8b6c5"},
                "ownerReferences": [{"kind": "ReplicaSet", "name": owner, "controller": true}]
            }})
        };
        assert!(belongs_to(&pod("api-7d9f8b6c5"), &deployment("api")));
        assert!(!belongs_to(&pod("api-worker-7d9f8b6c5"), &deployment("api")));
        assert!(!belongs_to(&json!({"metadata": {}}), &deployment("api")));
    }

    #[test]
    fn selectors_use_kubectl_syntax() {
        let selector = json!({
            "matchLabels": {"app": "api"},
            "matchExpressions": [
                {"key": "tier", "operator": "In", "values": ["web", "edge"]},
                {"key": "canary", "operator": "DoesNotExist"}
            ]
        });
        assert_eq!(label_selector(&selector).unwrap(), "app=api,tier in (web,edge),!canary");
        assert!(label_selector(&json!({})).is_err());
    }

    #[test]
    fn latest_rollout_follows_the_highest_revision() {
        let rs = |owner: &str, revision: &str, created: &str| {
            json!({"metadata": {
                "creationTimestamp": created,
                "annotations": {"deployment.kubernetes.io/revision": revision},
                "ownerReferences": [{"kind": "Deployment", "name": owner}]
            }})
        };
        let list = json!({"items": [
            rs("api", "9", "2026-01-01T00:00:00Z"),
            rs("api", "10", "2026-02-01T00:00:00Z"),
            rs("other", "11", "2026-03-01T00:00:00Z"),
        ]});
        let time = latest_rollout(&list, &deployment("api")).unwrap();
        assert_eq!(time.to_string(), "2026-02-01T00:00:00Z");
        assert_eq!(latest_rollout(&list, &deployment("missing")), None);
    }
}
