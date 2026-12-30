//! "What changed?": a normalized change model and incident correlation.
//!
//! Everything here is a pure function of data the caller already has. No Secret
//! or ConfigMap contents are read: configuration changes are inferred from
//! pod-template annotations and from object metadata (`resourceVersion`,
//! `generation`). Annotation values are compared but never stored.
//!
//! # Scoring
//!
//! A change is a candidate only if it happened at or before the incident and no
//! more than the window earlier, and is either in the incident's namespace or
//! explicitly owns the affected object through its release labels.
//!
//! `score = recency + relation + namespace + kind`
//! - recency: `40 * (window - age) / window`
//! - relation: 40 for the object or its owner chain, 30 for an owning
//!   Helm/Argo CD/Flux release, 20 for a match on the generic
//!   `app.kubernetes.io/instance` label only, else 0
//! - namespace: 10 when the same
//! - kind: see [`ChangeKind::weight`]

use std::collections::{BTreeMap, BTreeSet};

use jiff::{SignedDuration, Timestamp};
use serde_json::Value;

pub use crate::data::progressive::WorkloadRef;
use crate::data::progressive::{ProgressiveKind, ProgressiveStatus, items, text, time};

/// Matches the precursor window used by the incident timeline.
pub const DEFAULT_WINDOW_SECS: i64 = 600;
/// How many candidates [`correlate`] returns.
pub const MAX_CAUSES: usize = 3;

const RECENCY_POINTS: i64 = 40;
const CHAIN_POINTS: u32 = 40;
const RELEASE_POINTS: u32 = 30;
const INSTANCE_POINTS: u32 = 20;
const NAMESPACE_POINTS: u32 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Image,
    /// Helm revision, Argo CD sync or Flux apply.
    Release,
    /// New pod template with the same images and annotations.
    Template,
    Config,
    ProgressiveStep,
    Restart,
    Scale,
}

impl ChangeKind {
    pub fn weight(self) -> u32 {
        match self {
            Self::Image => 20,
            Self::Release => 16,
            Self::Template => 14,
            Self::Config => 12,
            Self::ProgressiveStep => 10,
            Self::Restart => 8,
            Self::Scale => 4,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeSource {
    Kubernetes,
    Helm,
    ArgoCd,
    Flux,
    ArgoRollouts,
    Flagger,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeEvent {
    pub at: Timestamp,
    pub kind: ChangeKind,
    pub namespace: String,
    /// The changed object. For releases this is the release itself (kind
    /// `HelmRelease`, `Application` or `Kustomization`).
    pub workload: WorkloadRef,
    pub from: Option<String>,
    pub to: Option<String>,
    pub source: ChangeSource,
    /// One-line human description.
    pub detail: String,
}

// ---------------------------------------------------------------------------
// Release inputs
//
// Local stand-ins so this module does not depend on how releases are fetched;
// the delivery layer adapts its own types to these.
// ---------------------------------------------------------------------------

/// One Helm revision.
#[derive(Debug, Clone)]
pub struct HelmRevision {
    pub namespace: String,
    pub name: String,
    pub revision: u32,
    pub status: String,
    pub modified_at: Timestamp,
}

/// The last sync operation of an Argo CD Application.
#[derive(Debug, Clone)]
pub struct ArgoSync {
    /// Destination namespace of the application.
    pub namespace: String,
    pub app: String,
    pub revision: String,
    pub previous_revision: Option<String>,
    /// `status.operationState.finishedAt`
    pub finished_at: Timestamp,
}

/// State of a Flux Kustomization or HelmRelease.
#[derive(Debug, Clone)]
pub struct FluxApply {
    /// `Kustomization` or `HelmRelease`
    pub kind: String,
    pub namespace: String,
    pub name: String,
    pub revision: String,
    pub previous_revision: Option<String>,
    pub ready: bool,
    /// `lastTransitionTime` of the Ready condition.
    pub transitioned_at: Timestamp,
}

/// Changes for Helm revisions, in any order. `from` is the next lower revision
/// seen for the release, else `revision - 1`.
pub fn helm_changes(revisions: &[HelmRevision]) -> Vec<ChangeEvent> {
    revisions
        .iter()
        .map(|r| {
            let previous = revisions
                .iter()
                .filter(|o| {
                    o.namespace == r.namespace && o.name == r.name && o.revision < r.revision
                })
                .map(|o| o.revision)
                .max()
                .or_else(|| (r.revision > 1).then(|| r.revision - 1));
            let mut detail = match previous {
                Some(previous) => {
                    format!("Helm upgrade {} rev {previous} -> {}", r.name, r.revision)
                }
                None => format!("Helm install {} rev {}", r.name, r.revision),
            };
            if r.status != "deployed" && r.status != "superseded" {
                detail.push_str(&format!(" [{}]", r.status));
            }
            ChangeEvent {
                at: r.modified_at,
                kind: ChangeKind::Release,
                namespace: r.namespace.clone(),
                workload: reference("HelmRelease", &r.name),
                from: previous.map(|p| p.to_string()),
                to: Some(r.revision.to_string()),
                source: ChangeSource::Helm,
                detail,
            }
        })
        .collect()
}

/// Changes for Argo CD syncs. A re-sync of the same revision (self-heal) is not
/// a change.
pub fn argo_changes(syncs: &[ArgoSync]) -> Vec<ChangeEvent> {
    syncs
        .iter()
        .filter(|s| s.previous_revision.as_ref() != Some(&s.revision))
        .map(|s| ChangeEvent {
            at: s.finished_at,
            kind: ChangeKind::Release,
            namespace: s.namespace.clone(),
            workload: reference("Application", &s.app),
            from: s.previous_revision.clone(),
            to: Some(s.revision.clone()),
            source: ChangeSource::ArgoCd,
            detail: format!(
                "Argo CD sync {} {}",
                s.app,
                transition(s.previous_revision.as_deref(), &s.revision)
            ),
        })
        .collect()
}

/// Changes for Flux applies. A new revision and a transition to not-ready are
/// changes; a ready object re-reporting the same revision is not.
pub fn flux_changes(applies: &[FluxApply]) -> Vec<ChangeEvent> {
    applies
        .iter()
        .filter(|a| !a.ready || a.previous_revision.as_ref() != Some(&a.revision))
        .map(|a| {
            let what = transition(a.previous_revision.as_deref(), &a.revision);
            let state = if a.ready { "" } else { " [not ready]" };
            ChangeEvent {
                at: a.transitioned_at,
                kind: ChangeKind::Release,
                namespace: a.namespace.clone(),
                workload: reference(&a.kind, &a.name),
                from: a.previous_revision.clone(),
                to: Some(a.revision.clone()),
                source: ChangeSource::Flux,
                detail: format!("Flux {} {} {what}{state}", a.kind, a.name),
            }
        })
        .collect()
}

/// A change when a Rollout or Canary moved to another step, weight, phase or
/// revision since `previous`. Without `previous`, only objects that record a
/// transition time are reported.
pub fn progressive_change(
    previous: Option<&ProgressiveStatus>,
    current: &ProgressiveStatus,
    observed_at: Timestamp,
) -> Option<ChangeEvent> {
    let at = match previous {
        Some(p)
            if p.step == current.step
                && p.weight == current.weight
                && p.phase == current.phase
                && p.canary_hash == current.canary_hash =>
        {
            return None;
        }
        Some(_) => current.last_transition.unwrap_or(observed_at),
        None => current.last_transition?,
    };
    let (source, workload) = match current.kind {
        ProgressiveKind::ArgoRollout => {
            (ChangeSource::ArgoRollouts, reference("Rollout", &current.name))
        }
        ProgressiveKind::FlaggerCanary => (ChangeSource::Flagger, current.target_workload.clone()),
    };
    let describe = |s: &ProgressiveStatus| {
        let mut out = s.phase.as_str().to_string();
        if let Some((step, total)) = s.step {
            out.push_str(&format!(" step {step}/{total}"));
        }
        if let Some(weight) = s.weight {
            out.push_str(&format!(" at {weight}%"));
        }
        out
    };
    let to = describe(current);
    Some(ChangeEvent {
        at,
        kind: ChangeKind::ProgressiveStep,
        namespace: current.namespace.clone(),
        detail: format!("{} {} now {to}", workload.kind, workload.name),
        workload,
        from: previous.map(describe),
        to: Some(to),
        source,
    })
}

/// The only parts of an object needed to notice that it changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectVersion {
    pub kind: String,
    pub namespace: String,
    pub name: String,
    pub resource_version: String,
    pub generation: Option<i64>,
}

impl ObjectVersion {
    /// Reads `kind` and `metadata` only; `data` is never touched.
    pub fn from_object(object: &Value) -> Option<Self> {
        Some(Self {
            kind: text(object, "/kind")?,
            namespace: text(object, "/metadata/namespace").unwrap_or_default(),
            name: text(object, "/metadata/name")?,
            resource_version: text(object, "/metadata/resourceVersion")?,
            generation: object.pointer("/metadata/generation").and_then(Value::as_i64),
        })
    }

    /// A change between two observations of one object, timed at the later one.
    /// Note that `resourceVersion` also moves on metadata-only edits.
    pub fn change_to(&self, next: &Self, observed_at: Timestamp) -> Option<ChangeEvent> {
        let same_object =
            self.kind == next.kind && self.namespace == next.namespace && self.name == next.name;
        if !same_object || self.resource_version == next.resource_version {
            return None;
        }
        Some(ChangeEvent {
            at: observed_at,
            kind: ChangeKind::Config,
            namespace: next.namespace.clone(),
            workload: reference(&next.kind, &next.name),
            from: Some(self.resource_version.clone()),
            to: Some(next.resource_version.clone()),
            source: ChangeSource::Kubernetes,
            detail: format!("{} {} modified", next.kind, next.name),
        })
    }
}

// ---------------------------------------------------------------------------
// Workload revisions
// ---------------------------------------------------------------------------

/// Set on a ReplicaSet once a rollback has made it current again.
const REVISION_HISTORY: [&str; 2] =
    ["deployment.kubernetes.io/revision-history", "rollout.argoproj.io/revision-history"];

struct Revision<'a> {
    object: &'a Value,
    number: u64,
    created: Timestamp,
}

/// Rollouts of Deployments, Argo Rollouts (from their ReplicaSets),
/// StatefulSets and DaemonSets (from their ControllerRevisions).
///
/// `revisions` is a list of ReplicaSets and/or ControllerRevisions. A rollback
/// reuses an old object, whose creation time then says nothing about when it
/// happened; such a revision is timed from the `ScalingReplicaSet` event in
/// `events` (a `kubectl get events` list) and omitted if there is none.
pub fn workload_changes(revisions: &Value, events: &Value) -> Vec<ChangeEvent> {
    let mut by_owner: BTreeMap<(String, String, String), Vec<Revision>> = BTreeMap::new();
    for object in items(revisions) {
        let Some(owner) = controller(object) else { continue };
        let number = object.get("revision").and_then(Value::as_u64).or_else(|| {
            let annotations = object.get("metadata")?.get("annotations")?;
            ["deployment.kubernetes.io/revision", "rollout.argoproj.io/revision"]
                .iter()
                .find_map(|key| annotations.get(key)?.as_str()?.parse().ok())
        });
        let (Some(number), Some(created)) = (number, time(object, "/metadata/creationTimestamp"))
        else {
            continue;
        };
        let namespace = text(object, "/metadata/namespace").unwrap_or_default();
        by_owner.entry((namespace, owner.kind, owner.name)).or_default().push(Revision {
            object,
            number,
            created,
        });
    }

    let mut changes = Vec::new();
    for ((namespace, kind, name), mut history) in by_owner {
        history.sort_by_key(|r| r.number);
        for (i, current) in history.iter().enumerate() {
            let previous = i.checked_sub(1).map(|p| &history[p]);
            let reused = previous.is_some_and(|p| current.created < p.created)
                || current
                    .object
                    .pointer("/metadata/annotations")
                    .is_some_and(|a| REVISION_HISTORY.iter().any(|key| a.get(key).is_some()));
            let at = if reused {
                // Only the newest revision's event can be attributed to it.
                if i + 1 != history.len() {
                    continue;
                }
                let replica_set = text(current.object, "/metadata/name").unwrap_or_default();
                match scaled_up_at(events, &namespace, &replica_set) {
                    Some(at) => at,
                    None => continue,
                }
            } else {
                current.created
            };
            changes.push(revision_change(
                at,
                &namespace,
                reference(&kind, &name),
                previous,
                current,
            ));
        }
    }
    changes
}

fn revision_change(
    at: Timestamp,
    namespace: &str,
    workload: WorkloadRef,
    previous: Option<&Revision>,
    current: &Revision,
) -> ChangeEvent {
    let number = current.number;
    let mut change = ChangeEvent {
        at,
        kind: ChangeKind::Template,
        namespace: namespace.to_string(),
        from: previous.map(|p| format!("rev {}", p.number)),
        to: Some(format!("rev {number}")),
        source: ChangeSource::Kubernetes,
        detail: format!("{} {} rolled out rev {number}", workload.kind, workload.name),
        workload,
    };
    let Some(previous) = previous else { return change };
    let title = format!("{} {}", change.workload.kind, change.workload.name);

    let (old_images, new_images) = (images(previous.object), images(current.object));
    if old_images != new_images {
        let changed = |from: &BTreeMap<String, String>, other: &BTreeMap<String, String>| {
            from.iter()
                .filter(|(container, image)| other.get(*container) != Some(*image))
                .map(|(_, image)| image.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let from = changed(&old_images, &new_images);
        let to = changed(&new_images, &old_images);
        change.kind = ChangeKind::Image;
        change.detail = format!("{title} image {from} -> {to}");
        change.from = Some(from);
        change.to = Some(to);
        return change;
    }

    let (old, new) = (annotations(previous.object), annotations(current.object));
    let keys: BTreeSet<&String> =
        old.keys().chain(new.keys()).filter(|k| old.get(*k) != new.get(*k)).collect();
    if keys.iter().any(|k| *k != "kubectl.kubernetes.io/restartedAt") {
        let names: Vec<&str> = keys.iter().map(|k| k.as_str()).collect();
        change.kind = ChangeKind::Config;
        change.detail = format!("{title} config changed ({})", names.join(", "));
    } else if !keys.is_empty() {
        change.kind = ChangeKind::Restart;
        change.detail = format!("{title} restarted");
    }
    change
}

/// The pod template of a ReplicaSet (`spec.template`) or ControllerRevision
/// (`data.spec.template`). `data` there is a template patch, not Secret data.
fn template(object: &Value) -> Option<&Value> {
    object.pointer("/spec/template").or_else(|| object.pointer("/data/spec/template"))
}

fn images(object: &Value) -> BTreeMap<String, String> {
    let Some(template) = template(object) else { return BTreeMap::new() };
    ["/spec/initContainers", "/spec/containers"]
        .iter()
        .filter_map(|p| template.pointer(p).and_then(Value::as_array))
        .flatten()
        .filter_map(|c| Some((text(c, "/name")?, text(c, "/image")?)))
        .collect()
}

fn annotations(object: &Value) -> BTreeMap<String, String> {
    template(object)
        .and_then(|t| t.pointer("/metadata/annotations"))
        .and_then(Value::as_object)
        .map(|map| map.iter().map(|(k, v)| (k.clone(), v.to_string())).collect())
        .unwrap_or_default()
}

fn scaled_up_at(events: &Value, namespace: &str, replica_set: &str) -> Option<Timestamp> {
    items(events)
        .iter()
        .filter(|e| {
            text(e, "/involvedObject/namespace").unwrap_or_default() == namespace
                && text(e, "/message").as_deref().and_then(parse_scaling).is_some_and(|s| {
                    // Later canary steps and manual scaling start above zero.
                    s.replica_set == replica_set && s.to > 0 && s.from.unwrap_or(0) == 0
                })
        })
        .filter_map(event_time)
        .max()
}

struct Scaling<'a> {
    replica_set: &'a str,
    /// Absent in the messages of old Kubernetes versions.
    from: Option<u32>,
    to: u32,
}

/// Parses the message of a `ScalingReplicaSet` event. The wording differs by
/// controller and version:
/// - Deployment: `Scaled up replica set api-abc from 1 to 3`, or in older
///   versions `Scaled up replica set api-abc to 3 from 1` and `... to 3`
/// - Argo Rollouts: `Scaled up ReplicaSet api-abc (revision 2) from 1 to 3`
fn parse_scaling(message: &str) -> Option<Scaling<'_>> {
    let rest =
        message.strip_prefix("Scaled up ").or_else(|| message.strip_prefix("Scaled down "))?;
    let rest = rest.strip_prefix("replica set ").or_else(|| rest.strip_prefix("ReplicaSet "))?;
    let mut words = rest.split_whitespace();
    let replica_set = words.next()?;
    let (mut from, mut to) = (None, None);
    while let Some(word) = words.next() {
        match word {
            "from" => from = Some(words.next()?.parse().ok()?),
            "to" => to = Some(words.next()?.parse().ok()?),
            _ => {}
        }
    }
    Some(Scaling { replica_set, from, to: to? })
}

/// Replica count changes from Deployment `ScalingReplicaSet` events. Scaling
/// that is part of a rollout (within a window of a revision change of the same
/// Deployment) is skipped.
pub fn scale_changes(
    events: &Value,
    rollouts: &[ChangeEvent],
    window: SignedDuration,
) -> Vec<ChangeEvent> {
    items(events)
        .iter()
        .filter(|e| {
            text(e, "/reason").as_deref() == Some("ScalingReplicaSet")
                && text(e, "/involvedObject/kind").as_deref() == Some("Deployment")
        })
        .filter_map(|event| {
            let message = text(event, "/message")?;
            let Scaling { from, to, .. } = parse_scaling(&message)?;
            let from = from?;
            if from == 0 {
                return None;
            }
            let at = event_time(event)?;
            let namespace = text(event, "/involvedObject/namespace").unwrap_or_default();
            let name = text(event, "/involvedObject/name")?;
            let during_rollout = rollouts.iter().any(|r| {
                r.namespace == namespace
                    && r.workload.name == name
                    && r.workload.kind == "Deployment"
                    && at.duration_since(r.at).abs() <= window
            });
            (!during_rollout).then(|| ChangeEvent {
                at,
                kind: ChangeKind::Scale,
                namespace,
                detail: format!("Deployment {name} scaled {from} -> {to}"),
                workload: reference("Deployment", &name),
                from: Some(from.to_string()),
                to: Some(to.to_string()),
                source: ChangeSource::Kubernetes,
            })
        })
        .collect()
}

fn event_time(event: &Value) -> Option<Timestamp> {
    ["/lastTimestamp", "/eventTime", "/metadata/creationTimestamp"]
        .iter()
        .find_map(|p| time(event, p))
}

// ---------------------------------------------------------------------------
// Ownership
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseManager {
    Helm,
    ArgoCd,
    FluxKustomization,
    FluxHelm,
    /// Only the generic `app.kubernetes.io/instance` label, which both Helm
    /// charts and Argo CD set.
    Instance,
}

/// A release that an object says it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseRef {
    pub manager: ReleaseManager,
    /// The release object's namespace, when the object records it.
    pub namespace: Option<String>,
    pub name: String,
}

/// Release ownership from an object's labels and annotations.
pub fn release_refs(object: &Value) -> Vec<ReleaseRef> {
    let get = |section: &str, key: &str| {
        object
            .get("metadata")?
            .get(section)?
            .get(key)?
            .as_str()
            .filter(|s| !s.is_empty())
            .map(String::from)
    };
    let mut refs = Vec::new();
    let mut push = |manager, namespace, name: Option<String>| {
        if let Some(name) = name {
            refs.push(ReleaseRef { manager, namespace, name });
        }
    };
    push(
        ReleaseManager::Helm,
        get("annotations", "meta.helm.sh/release-namespace"),
        get("annotations", "meta.helm.sh/release-name"),
    );
    // Apps outside the Argo CD namespace are recorded as `<namespace>_<app>`;
    // the tracking id is `<app>:<group>/<kind>:<namespace>/<name>`.
    let argo = get("labels", "argocd.argoproj.io/instance").or_else(|| {
        get("annotations", "argocd.argoproj.io/tracking-id")
            .and_then(|id| id.split_once(':').map(|(app, _)| app.to_string()))
    });
    push(
        ReleaseManager::ArgoCd,
        None,
        argo.map(|a| a.rsplit('_').next().unwrap_or_default().to_string()),
    );
    push(
        ReleaseManager::FluxKustomization,
        get("labels", "kustomize.toolkit.fluxcd.io/namespace"),
        get("labels", "kustomize.toolkit.fluxcd.io/name"),
    );
    push(
        ReleaseManager::FluxHelm,
        get("labels", "helm.toolkit.fluxcd.io/namespace"),
        get("labels", "helm.toolkit.fluxcd.io/name"),
    );
    push(ReleaseManager::Instance, None, get("labels", "app.kubernetes.io/instance"));
    refs
}

/// A pod followed by its controllers, as far as the pod alone tells: the
/// ReplicaSet and the Deployment or Rollout named by its pod-template hash.
pub fn owner_chain(pod: &Value) -> Vec<WorkloadRef> {
    let mut chain = Vec::new();
    if let Some(name) = text(pod, "/metadata/name") {
        chain.push(reference("Pod", &name));
    }
    let Some(owner) = controller(pod) else { return chain };
    if owner.kind == "ReplicaSet" {
        for (label, kind) in
            [("pod-template-hash", "Deployment"), ("rollouts-pod-template-hash", "Rollout")]
        {
            let parent = pod
                .pointer(&format!("/metadata/labels/{label}"))
                .and_then(Value::as_str)
                .filter(|h| !h.is_empty())
                .and_then(|h| owner.name.strip_suffix(h))
                .and_then(|n| n.strip_suffix('-'));
            if let Some(parent) = parent {
                chain.push(reference(kind, parent));
            }
        }
    }
    chain.insert(chain.len().min(1), owner);
    chain
}

fn controller(object: &Value) -> Option<WorkloadRef> {
    let owners = object.pointer("/metadata/ownerReferences")?.as_array()?;
    let owner = owners
        .iter()
        .find(|o| o.get("controller").and_then(Value::as_bool) == Some(true))
        .or_else(|| owners.first())?;
    Some(WorkloadRef { kind: text(owner, "/kind")?, name: text(owner, "/name")? })
}

fn reference(kind: &str, name: &str) -> WorkloadRef {
    WorkloadRef { kind: kind.to_string(), name: name.to_string() }
}

fn transition(from: Option<&str>, to: &str) -> String {
    // Full commit ids are unreadable in a one-line reason.
    let short = |r: &str| {
        if r.len() == 40 && r.bytes().all(|b| b.is_ascii_hexdigit()) {
            r[..8].to_string()
        } else {
            r.to_string()
        }
    };
    match from {
        Some(from) if from != to => format!("{} -> {}", short(from), short(to)),
        _ => format!("at {}", short(to)),
    }
}

// ---------------------------------------------------------------------------
// Correlation
// ---------------------------------------------------------------------------

/// What is failing, and what it belongs to.
#[derive(Debug, Clone)]
pub struct Incident {
    pub namespace: String,
    /// When the symptom first appeared.
    pub started_at: Timestamp,
    /// e.g. `CrashLoopBackOff`
    pub symptom: String,
    /// The failing object, its owners and any configuration it references.
    pub chain: Vec<WorkloadRef>,
    pub releases: Vec<ReleaseRef>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cause {
    pub change: ChangeEvent,
    pub score: u32,
    pub reason: String,
}

/// The changes most likely to have caused `incident`, best first; ties go to
/// the more recent change. At most [`MAX_CAUSES`].
pub fn correlate(
    incident: &Incident,
    changes: &[ChangeEvent],
    window: SignedDuration,
) -> Vec<Cause> {
    let window_ms = window.as_millis();
    if window_ms <= 0 {
        return Vec::new();
    }
    let mut causes: Vec<Cause> = changes
        .iter()
        .filter_map(|change| {
            let age = incident.started_at.duration_since(change.at);
            if age.is_negative() || age > window {
                return None;
            }
            let same_namespace = change.namespace == incident.namespace;
            let relation = relation_points(incident, change);
            // Across namespaces only explicit ownership counts.
            if !same_namespace && relation < RELEASE_POINTS {
                return None;
            }
            let recency = i128::from(RECENCY_POINTS) * (window_ms - age.as_millis()) / window_ms;
            let score = recency as u32
                + relation
                + if same_namespace { NAMESPACE_POINTS } else { 0 }
                + change.kind.weight();
            let reason =
                format!("{} ({} before first {})", change.detail, age_label(age), incident.symptom);
            Some(Cause { change: change.clone(), score, reason })
        })
        .collect();
    causes.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| b.change.at.cmp(&a.change.at))
            .then_with(|| a.change.detail.cmp(&b.change.detail))
    });
    causes.truncate(MAX_CAUSES);
    causes
}

fn relation_points(incident: &Incident, change: &ChangeEvent) -> u32 {
    use ReleaseManager as M;
    let same_namespace = change.namespace == incident.namespace;
    let is_release = change.kind == ChangeKind::Release;
    if !is_release {
        let in_chain = same_namespace && incident.chain.contains(&change.workload);
        return if in_chain { CHAIN_POINTS } else { 0 };
    }
    let kind = change.workload.kind.as_str();
    incident
        .releases
        .iter()
        .filter(|r| r.name == change.workload.name)
        .filter_map(|r| {
            // A recorded release namespace decides; without one, Helm releases
            // live beside their objects and Argo CD destinations may not.
            let namespace_matches = match &r.namespace {
                Some(namespace) => *namespace == change.namespace,
                None => same_namespace || r.manager == M::ArgoCd,
            };
            let points = match (r.manager, change.source, kind) {
                (M::Helm, ChangeSource::Helm, _)
                | (M::ArgoCd, ChangeSource::ArgoCd, _)
                | (M::FluxKustomization, ChangeSource::Flux, "Kustomization")
                | (M::FluxHelm, ChangeSource::Flux, "HelmRelease") => RELEASE_POINTS,
                (M::Instance, ChangeSource::Helm | ChangeSource::ArgoCd, _) => INSTANCE_POINTS,
                _ => return None,
            };
            namespace_matches.then_some(points)
        })
        .max()
        .unwrap_or(0)
}

fn age_label(age: SignedDuration) -> String {
    let secs = age.as_secs();
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        _ => format!("{}h{}m", secs / 3600, secs % 3600 / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::progressive::{parse_canary, parse_rollout};
    use crate::data::timestamp::parse_rfc3339;
    use serde_json::json;

    fn at(minute: u32) -> Timestamp {
        parse_rfc3339(&format!("2026-01-01T10:{minute:02}:00Z")).unwrap()
    }

    fn window() -> SignedDuration {
        SignedDuration::from_secs(DEFAULT_WINDOW_SECS)
    }

    fn change(minute: u32, kind: ChangeKind, namespace: &str, name: &str) -> ChangeEvent {
        ChangeEvent {
            at: at(minute),
            kind,
            namespace: namespace.to_string(),
            workload: reference("Deployment", name),
            from: None,
            to: None,
            source: ChangeSource::Kubernetes,
            detail: format!("{kind:?} {name}"),
        }
    }

    fn pod() -> Value {
        json!({ "metadata": {
            "name": "api-7d9-x1", "namespace": "shop",
            "labels": { "pod-template-hash": "7d9", "app.kubernetes.io/instance": "api" },
            "annotations": {},
            "ownerReferences": [{ "kind": "ReplicaSet", "name": "api-7d9", "controller": true }],
        } })
    }

    fn incident(releases: Vec<ReleaseRef>) -> Incident {
        Incident {
            namespace: "shop".to_string(),
            started_at: at(20),
            symptom: "CrashLoopBackOff".to_string(),
            chain: owner_chain(&pod()),
            releases,
        }
    }

    fn release(manager: ReleaseManager, namespace: Option<&str>, name: &str) -> ReleaseRef {
        ReleaseRef { manager, namespace: namespace.map(String::from), name: name.to_string() }
    }

    fn helm(namespace: &str, name: &str, revision: u32, minute: u32) -> HelmRevision {
        HelmRevision {
            namespace: namespace.to_string(),
            name: name.to_string(),
            revision,
            status: "deployed".to_string(),
            modified_at: at(minute),
        }
    }

    #[test]
    fn owner_chain_resolves_deployments_and_rollouts() {
        assert_eq!(
            owner_chain(&pod()),
            [
                reference("Pod", "api-7d9-x1"),
                reference("ReplicaSet", "api-7d9"),
                reference("Deployment", "api"),
            ]
        );
        let mut rollout_pod = pod();
        rollout_pod["metadata"]["labels"] = json!({ "rollouts-pod-template-hash": "7d9" });
        assert_eq!(owner_chain(&rollout_pod)[2], reference("Rollout", "api"));
    }

    #[test]
    fn image_change_beats_a_more_recent_unrelated_scale() {
        let changes = [
            change(19, ChangeKind::Scale, "shop", "worker"),
            change(15, ChangeKind::Image, "shop", "api"),
        ];
        let causes = correlate(&incident(vec![]), &changes, window());
        assert_eq!(causes[0].change.kind, ChangeKind::Image);
        // recency 20 + chain 40 + namespace 10 + image 20
        assert_eq!(causes[0].score, 90);
        // recency 36 + namespace 10 + scale 4
        assert_eq!(causes[1].score, 50);
    }

    #[test]
    fn kind_weights_order_image_config_scale() {
        let changes = [
            change(18, ChangeKind::Scale, "shop", "api"),
            change(18, ChangeKind::Config, "shop", "api"),
            change(18, ChangeKind::Image, "shop", "api"),
        ];
        let kinds: Vec<ChangeKind> = correlate(&incident(vec![]), &changes, window())
            .iter()
            .map(|c| c.change.kind)
            .collect();
        assert_eq!(kinds, [ChangeKind::Image, ChangeKind::Config, ChangeKind::Scale]);
    }

    #[test]
    fn excludes_other_namespaces_later_changes_and_changes_before_the_window() {
        let changes = [
            change(19, ChangeKind::Image, "prod", "api"),
            change(21, ChangeKind::Image, "shop", "api"),
            change(9, ChangeKind::Image, "shop", "api"),
        ];
        assert!(correlate(&incident(vec![]), &changes, window()).is_empty());
        // The window edge itself is included.
        let edge = [change(10, ChangeKind::Image, "shop", "api")];
        assert_eq!(correlate(&incident(vec![]), &edge, window()).len(), 1);
        assert!(correlate(&incident(vec![]), &edge, SignedDuration::ZERO).is_empty());
    }

    #[test]
    fn ties_go_to_recency() {
        // Equal scores: 12 points of kind weight offset 12 points of recency.
        let changes = [
            change(15, ChangeKind::Image, "shop", "a"),
            change(18, ChangeKind::Restart, "shop", "b"),
        ];
        let causes = correlate(&incident(vec![]), &changes, window());
        assert_eq!(causes[0].score, causes[1].score);
        assert_eq!(causes[0].change.workload.name, "b");
    }

    #[test]
    fn only_the_top_three_are_returned() {
        let changes: Vec<ChangeEvent> =
            (12..17).map(|minute| change(minute, ChangeKind::Image, "shop", "api")).collect();
        let causes = correlate(&incident(vec![]), &changes, window());
        assert_eq!(causes.len(), MAX_CAUSES);
        assert_eq!(causes[0].change.at, at(16));
    }

    #[test]
    fn helm_upgrade_of_the_owning_release_is_explained() {
        let changes = helm_changes(&[helm("shop", "api", 7, 1), helm("shop", "api", 8, 18)]);
        let releases = vec![release(ReleaseManager::Helm, Some("shop"), "api")];
        let causes = correlate(&incident(releases), &changes, window());
        assert_eq!(causes.len(), 1);
        assert_eq!(
            causes[0].reason,
            "Helm upgrade api rev 7 -> 8 (2m before first CrashLoopBackOff)"
        );
        // recency 32 + release 30 + namespace 10 + release kind 16
        assert_eq!(causes[0].score, 88);
    }

    #[test]
    fn instance_label_alone_scores_less_than_release_annotation() {
        let changes = helm_changes(&[helm("shop", "api", 2, 18)]);
        let weak = vec![release(ReleaseManager::Instance, None, "api")];
        assert_eq!(correlate(&incident(weak), &changes, window())[0].score, 78);
    }

    #[test]
    fn gitops_ownership_crosses_namespaces_only_when_labelled() {
        let syncs = [ArgoSync {
            namespace: "argocd-dest".to_string(),
            app: "shop-app".to_string(),
            revision: "b".repeat(40),
            previous_revision: Some("a".repeat(40)),
            finished_at: at(18),
        }];
        let changes = argo_changes(&syncs);
        assert!(correlate(&incident(vec![]), &changes, window()).is_empty());
        let releases = vec![release(ReleaseManager::ArgoCd, None, "shop-app")];
        let causes = correlate(&incident(releases), &changes, window());
        assert!(causes[0].reason.starts_with("Argo CD sync shop-app aaaaaaaa -> bbbbbbbb"));
    }

    #[test]
    fn flux_ownership_checks_kind_and_namespace() {
        let apply = FluxApply {
            kind: "Kustomization".to_string(),
            namespace: "flux-system".to_string(),
            name: "apps".to_string(),
            revision: "main@sha1:2".to_string(),
            previous_revision: Some("main@sha1:1".to_string()),
            ready: true,
            transitioned_at: at(18),
        };
        let changes = flux_changes(std::slice::from_ref(&apply));
        let owned = release(ReleaseManager::FluxKustomization, Some("flux-system"), "apps");
        assert_eq!(correlate(&incident(vec![owned]), &changes, window()).len(), 1);
        for wrong in [
            release(ReleaseManager::FluxHelm, Some("flux-system"), "apps"),
            release(ReleaseManager::FluxKustomization, Some("other"), "apps"),
        ] {
            assert!(correlate(&incident(vec![wrong]), &changes, window()).is_empty());
        }

        let mut unchanged = apply.clone();
        unchanged.previous_revision = Some(unchanged.revision.clone());
        assert!(flux_changes(std::slice::from_ref(&unchanged)).is_empty());
        unchanged.ready = false;
        assert!(flux_changes(&[unchanged])[0].detail.ends_with("[not ready]"));
    }

    #[test]
    fn argo_resync_of_same_revision_is_not_a_change() {
        let sync = ArgoSync {
            namespace: "shop".to_string(),
            app: "api".to_string(),
            revision: "v1".to_string(),
            previous_revision: Some("v1".to_string()),
            finished_at: at(18),
        };
        assert!(argo_changes(&[sync]).is_empty());
    }

    #[test]
    fn release_refs_read_labels_and_annotations() {
        let object = json!({ "metadata": {
            "annotations": {
                "meta.helm.sh/release-name": "api",
                "meta.helm.sh/release-namespace": "shop",
                "argocd.argoproj.io/tracking-id": "team_shop:apps/Deployment:shop/api",
            },
            "labels": {
                "app.kubernetes.io/instance": "api",
                "kustomize.toolkit.fluxcd.io/name": "apps",
                "kustomize.toolkit.fluxcd.io/namespace": "flux-system",
                "helm.toolkit.fluxcd.io/name": "hr",
            },
        } });
        assert_eq!(
            release_refs(&object),
            [
                release(ReleaseManager::Helm, Some("shop"), "api"),
                release(ReleaseManager::ArgoCd, None, "shop"),
                release(ReleaseManager::FluxKustomization, Some("flux-system"), "apps"),
                release(ReleaseManager::FluxHelm, None, "hr"),
                release(ReleaseManager::Instance, None, "api"),
            ]
        );
    }

    fn replica_set(revision: u32, minute: u32, image: &str, annotations: Value) -> Value {
        json!({
            "metadata": {
                "name": format!("api-{revision}"), "namespace": "shop",
                "creationTimestamp": at(minute).to_string(),
                "annotations": { "deployment.kubernetes.io/revision": revision.to_string() },
                "ownerReferences": [{ "kind": "Deployment", "name": "api", "controller": true }],
            },
            "spec": { "template": {
                "metadata": { "annotations": annotations },
                "spec": { "containers": [{ "name": "app", "image": image }] },
            } },
        })
    }

    #[test]
    fn revisions_classify_image_config_restart_and_template_changes() {
        let restarted = "kubectl.kubernetes.io/restartedAt";
        let list = json!({ "items": [
            replica_set(3, 3, "api:v2", json!({ "checksum/config": "two" })),
            replica_set(1, 1, "api:v1", json!({ "checksum/config": "one" })),
            replica_set(2, 2, "api:v2", json!({ "checksum/config": "one" })),
            replica_set(4, 4, "api:v2", json!({ "checksum/config": "two", restarted: "now" })),
            replica_set(5, 5, "api:v2", json!({ "checksum/config": "two", restarted: "now" })),
        ] });
        let changes = workload_changes(&list, &Value::Null);
        let kinds: Vec<ChangeKind> = changes.iter().map(|c| c.kind).collect();
        use ChangeKind as K;
        assert_eq!(kinds, [K::Template, K::Image, K::Config, K::Restart, K::Template]);
        assert_eq!(changes[1].detail, "Deployment api image api:v1 -> api:v2");
        assert_eq!(changes[2].detail, "Deployment api config changed (checksum/config)");
        assert_eq!(changes[2].from.as_deref(), Some("rev 2"));
    }

    #[test]
    fn rollback_is_timed_from_the_scaling_event() {
        // Revision 3 reuses the object created at minute 1.
        let list = json!({ "items": [
            replica_set(2, 2, "api:v2", json!({})),
            replica_set(3, 1, "api:v1", json!({})),
        ] });
        let without_event = workload_changes(&list, &Value::Null);
        assert_eq!(without_event.len(), 1);
        let events = json!({ "items": [{
            "involvedObject": { "kind": "Deployment", "name": "api", "namespace": "shop" },
            "message": "Scaled up replica set api-3 to 1", "lastTimestamp": at(30).to_string(),
        }] });
        let changes = workload_changes(&list, &events);
        assert_eq!(changes[1].at, at(30));
        assert_eq!(changes[1].kind, ChangeKind::Image);
    }

    #[test]
    fn controller_revisions_cover_stateful_sets() {
        let revision = |number: u32, image: &str| {
            json!({
                "metadata": {
                    "namespace": "shop", "creationTimestamp": at(number).to_string(),
                    "ownerReferences": [{ "kind": "StatefulSet", "name": "db" }],
                },
                "revision": number,
                "data": { "spec": { "template": { "spec": {
                    "containers": [{ "name": "db", "image": image }]
                } } } },
            })
        };
        let list = json!({ "items": [revision(1, "pg:15"), revision(2, "pg:16")] });
        let changes = workload_changes(&list, &Value::Null);
        assert_eq!(changes[1].detail, "StatefulSet db image pg:15 -> pg:16");
    }

    #[test]
    fn scale_events_outside_rollouts_become_changes() {
        let event = |minute: u32, message: &str| {
            json!({
                "reason": "ScalingReplicaSet", "message": message, "lastTimestamp": at(minute).to_string(),
                "involvedObject": { "kind": "Deployment", "name": "api", "namespace": "shop" },
            })
        };
        let events = json!({ "items": [
            event(5, "Scaled up replica set api-1 to 5 from 3"),
            event(31, "Scaled down replica set api-1 to 1 from 3"),
            event(50, "Scaled up replica set api-2 to 1"),
        ] });
        let rollouts = [change(30, ChangeKind::Image, "shop", "api")];
        let changes = scale_changes(&events, &rollouts, window());
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].detail, "Deployment api scaled 3 -> 5");
    }

    #[test]
    fn progressive_changes_report_step_movement() {
        let rollout = |step: u32| {
            parse_rollout(
                &json!({
                    "metadata": { "name": "api", "namespace": "shop" },
                    "spec": { "strategy": { "canary": { "steps": [{}, {}] } } },
                    "status": { "phase": "Progressing", "currentStepIndex": step },
                }),
                &Value::Null,
            )
            .unwrap()
        };
        let (first, second) = (rollout(0), rollout(1));
        assert!(progressive_change(Some(&first), &first, at(5)).is_none());
        assert!(progressive_change(None, &first, at(5)).is_none());
        let change = progressive_change(Some(&first), &second, at(5)).unwrap();
        assert_eq!(change.detail, "Rollout api now Progressing step 1/2");
        assert_eq!(change.from.as_deref(), Some("Progressing step 0/2"));

        let canary = parse_canary(&json!({
            "metadata": { "name": "web", "namespace": "shop" },
            "spec": { "targetRef": { "kind": "Deployment", "name": "web" } },
            "status": { "phase": "Failed", "lastTransitionTime": at(7).to_string() },
        }))
        .unwrap();
        let change = progressive_change(None, &canary, at(9)).unwrap();
        assert_eq!((change.at, change.source), (at(7), ChangeSource::Flagger));
        assert_eq!(change.workload, reference("Deployment", "web"));
    }

    #[test]
    fn config_objects_change_by_resource_version_only() {
        let secret = |version: &str| {
            json!({
                "kind": "Secret",
                "metadata": { "name": "db", "namespace": "shop", "resourceVersion": version },
                "data": { "password": "c2VudGluZWw=" },
            })
        };
        let old = ObjectVersion::from_object(&secret("1")).unwrap();
        let new = ObjectVersion::from_object(&secret("2")).unwrap();
        assert!(old.change_to(&old, at(1)).is_none());
        let change = old.change_to(&new, at(1)).unwrap();
        assert_eq!(change.detail, "Secret db modified");
        assert!(!format!("{old:?}{new:?}{change:?}").contains("c2VudGluZWw"));
    }

    #[test]
    fn models_carry_no_object_data() {
        // Exhaustive destructuring: a new field fails to compile here, so that
        // whoever adds one checks it cannot hold Secret or ConfigMap contents.
        let ChangeEvent {
            at: _,
            kind: _,
            namespace: _,
            workload: _,
            from: _,
            to: _,
            source: _,
            detail: _,
        } = change(1, ChangeKind::Config, "shop", "api");
        let ObjectVersion { kind: _, namespace: _, name: _, resource_version: _, generation: _ } =
            ObjectVersion {
                kind: String::new(),
                namespace: String::new(),
                name: String::new(),
                resource_version: String::new(),
                generation: None,
            };

        // Annotation values and env values in a template never reach a change.
        let mut first = replica_set(1, 1, "api:v1", json!({ "vault/token": "sentinel-old" }));
        first["spec"]["template"]["spec"]["containers"][0]["env"] =
            json!([{ "name": "PASSWORD", "value": "sentinel-env" }]);
        let second = replica_set(2, 2, "api:v1", json!({ "vault/token": "sentinel-new" }));
        let changes = workload_changes(&json!({ "items": [first, second] }), &Value::Null);
        assert_eq!(changes[1].kind, ChangeKind::Config);
        assert!(!format!("{changes:?}").contains("sentinel"));
    }

    /// Messages recorded from Kubernetes 1.37 and Argo Rollouts 1.11, plus the
    /// two older Deployment wordings.
    #[test]
    fn scaling_messages_of_every_controller_are_parsed() {
        for (message, expected) in [
            ("Scaled up replica set api-1 from 1 to 3", Some(("api-1", Some(1), 3))),
            ("Scaled down replica set api-1 from 1 to 0", Some(("api-1", Some(1), 0))),
            ("Scaled up replica set api-1 to 5 from 3", Some(("api-1", Some(3), 5))),
            ("Scaled up replica set api-1 to 1", Some(("api-1", None, 1))),
            ("Scaled up ReplicaSet api-1 (revision 3) from 0 to 1", Some(("api-1", Some(0), 1))),
            ("Rollout updated to revision 3", None),
            ("Scaled up replica set api-1", None),
        ] {
            let parsed = parse_scaling(message).map(|s| (s.replica_set, s.from, s.to));
            assert_eq!(parsed, expected, "{message}");
        }
    }

    /// The reused ReplicaSet is scaled up again later; the rollback is still
    /// timed by its first scale-up from zero.
    #[test]
    fn argo_rollback_is_timed_by_its_scale_up_from_zero() {
        let replica_set = |name: &str, revision: &str, created: &str, image: &str| {
            json!({
                "metadata": {
                    "name": name, "namespace": "shop", "creationTimestamp": created,
                    "annotations": { "rollout.argoproj.io/revision": revision },
                    "ownerReferences": [{ "kind": "Rollout", "name": "api", "controller": true }],
                },
                "spec": { "template": { "spec": {
                    "containers": [{ "name": "app", "image": image }]
                } } },
            })
        };
        let event = |time: &str, message: &str| {
            json!({
                "reason": "ScalingReplicaSet", "message": message, "lastTimestamp": time,
                "involvedObject": { "kind": "Rollout", "name": "api", "namespace": "shop" },
            })
        };
        let revisions = json!({ "items": [
            replica_set("api-a", "3", "2026-01-01T10:00:00Z", "api:1"),
            replica_set("api-b", "2", "2026-01-01T11:00:00Z", "api:2"),
        ] });
        let events = json!({ "items": [
            event("2026-01-01T12:00:00Z", "Scaled up ReplicaSet api-a (revision 3) from 0 to 1"),
            event("2026-01-01T12:05:00Z", "Scaled up ReplicaSet api-a (revision 3) from 1 to 4"),
        ] });

        let changes = workload_changes(&revisions, &events);
        let back = changes.last().unwrap();
        assert_eq!(back.at, "2026-01-01T12:00:00Z".parse::<Timestamp>().unwrap());
        assert_eq!((back.from.as_deref(), back.to.as_deref()), (Some("api:2"), Some("api:1")));
    }
}
