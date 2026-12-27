//! The read-only `kubectl get` calls behind [`crate::data::delivery`].

use jiff::Timestamp;
use serde_json::Value;

use crate::data::collector::{list_items, run_cmd};
use crate::data::delivery::*;

const ARGO_APPS: &str = "applications.argoproj.io";

const FLUX_KINDS: &[&str] = &[
    "kustomizations.kustomize.toolkit.fluxcd.io",
    "helmreleases.helm.toolkit.fluxcd.io",
    "gitrepositories.source.toolkit.fluxcd.io",
    "ocirepositories.source.toolkit.fluxcd.io",
    "helmrepositories.source.toolkit.fluxcd.io",
];

const HELM_WORKLOADS: &str = "deployments,statefulsets,daemonsets";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sources {
    pub argo: bool,
    pub flux: bool,
    pub helm: bool,
}

impl Sources {
    pub const ALL: Self = Self { argo: true, flux: true, helm: true };
}

/// The first line of a kubectl error, for the `detail` of a source.
fn detail(message: &str) -> String {
    message.lines().next().unwrap_or_default().to_string()
}

async fn list(resource: &str, namespace: &str) -> Result<Vec<Value>, String> {
    list_items(&["get", resource, "-n", namespace, "-o", "json"])
        .await
        .map(|list| list.items)
        .map_err(|err| err.to_string())
}

/// Fold the listings of one source's resource types into items and a status.
/// The source is available when any type could be listed.
fn collect(results: Vec<(&str, Result<Vec<Value>, String>)>) -> (Vec<Value>, SourceStatus) {
    let mut items = Vec::new();
    let mut status = SourceStatus::default();
    let mut any_listed = false;
    for (resource, result) in results {
        match result {
            Ok(found) => {
                any_listed = true;
                items.extend(found);
            }
            Err(message) => {
                let reason = classify_unavailable(&message);
                if reason != Availability::NotInstalled && status.detail.is_none() {
                    status.detail = Some(detail(&message));
                }
                status.unavailable.insert(resource.to_string(), reason);
            }
        }
    }
    if !any_listed {
        // Report the most actionable reason.
        status.status = [Availability::Error, Availability::Forbidden]
            .into_iter()
            .find(|reason| status.unavailable.values().any(|r| r == reason))
            .unwrap_or(Availability::NotInstalled);
    }
    (items, status)
}

async fn fetch_argo(namespace: &str) -> (Vec<ArgoApp>, SourceStatus) {
    let (items, status) = collect(vec![(ARGO_APPS, list(ARGO_APPS, namespace).await)]);
    let mut apps: Vec<ArgoApp> = items.iter().map(parse_argo_app).collect();
    sort_by_severity(&mut apps, |a| (a.severity, &a.namespace, &a.name));
    (apps, status)
}

async fn fetch_flux(namespace: &str) -> (Vec<FluxItem>, SourceStatus) {
    let results = futures::future::join_all(
        FLUX_KINDS.iter().map(|kind| async move { (*kind, list(kind, namespace).await) }),
    )
    .await;
    let (items, status) = collect(results);
    let mut flux: Vec<FluxItem> = items.iter().map(parse_flux_item).collect();
    sort_by_severity(&mut flux, |f| (f.severity, &f.namespace, &f.name));
    (flux, status)
}

/// Lists Helm's storage objects as a server-side table: names and labels only.
/// Never add `-o` here; the collector rejects it for secrets.
async fn helm_table(resource: &str, namespace: &str) -> Result<String, String> {
    run_cmd(
        "kubectl",
        &[
            "get",
            resource,
            "-n",
            namespace,
            "-l",
            "owner=helm",
            "-L",
            "status,modifiedAt,createdAt",
        ],
    )
    .await
    .map_err(|err| err.to_string())
}

async fn fetch_helm(namespace: &str) -> (Vec<HelmRelease>, SourceStatus) {
    // Secrets are Helm's default storage; ConfigMaps serve HELM_DRIVER=configmap.
    let (secrets, configmaps) =
        tokio::join!(helm_table("secrets", namespace), helm_table("configmaps", namespace));

    let mut status = SourceStatus::default();
    let mut revisions = Vec::new();
    for (resource, result) in [("secrets", secrets), ("configmaps", configmaps)] {
        match result {
            Ok(table) => revisions.extend(parse_helm_table(&table, namespace)),
            Err(message) => {
                status.unavailable.insert(resource.to_string(), classify_unavailable(&message));
                status.detail.get_or_insert_with(|| detail(&message));
            }
        }
    }
    // An empty ConfigMap listing says nothing about releases stored in Secrets
    // that could not be read.
    if revisions.is_empty() {
        if let Some(reason) = status.unavailable.get("secrets") {
            status.status = *reason;
        }
    }

    let mut releases = build_helm_releases(revisions, Timestamp::now());
    if !releases.is_empty() {
        // Best-effort: without it chart and app versions stay `unknown`.
        if let Ok(workloads) = list(HELM_WORKLOADS, namespace).await {
            apply_chart_metadata(&mut releases, &workloads);
        }
    }
    sort_by_severity(&mut releases, |r| (r.severity, &r.namespace, &r.name));
    (releases, status)
}

/// Fetch the requested sources concurrently. `namespace` may be
/// [`crate::data::models::ALL_NAMESPACES`].
pub async fn fetch_delivery(namespace: &str, sources: Sources) -> DeliverySnapshot {
    let (argo, flux, helm) = tokio::join!(
        async { if sources.argo { Some(fetch_argo(namespace).await) } else { None } },
        async { if sources.flux { Some(fetch_flux(namespace).await) } else { None } },
        async { if sources.helm { Some(fetch_helm(namespace).await) } else { None } },
    );

    let mut snapshot = DeliverySnapshot::default();
    if let Some((items, status)) = argo {
        snapshot.argo = items;
        snapshot.argo_status = Some(status);
    }
    if let Some((items, status)) = flux {
        snapshot.flux = items;
        snapshot.flux_status = Some(status);
    }
    if let Some((items, status)) = helm {
        snapshot.helm = items;
        snapshot.helm_status = Some(status);
    }
    snapshot
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed(message: &str) -> Result<Vec<Value>, String> {
        Err(message.to_string())
    }

    const MISSING: &str =
        "kubectl failed: error: the server doesn't have a resource type \"applications\"";
    const DENIED: &str = "kubectl failed: Error from server (Forbidden): applications.argoproj.io is forbidden: User \"u\" cannot list resource";

    #[test]
    fn missing_crd_and_rbac_denial_are_distinguished() {
        let (items, status) = collect(vec![("a", failed(MISSING))]);
        assert!(items.is_empty());
        assert_eq!(status.status, Availability::NotInstalled);
        assert_eq!(status.detail, None);

        let (_, status) = collect(vec![("a", failed(MISSING)), ("b", failed(DENIED))]);
        assert_eq!(status.status, Availability::Forbidden);
        assert!(status.detail.unwrap().contains("Forbidden"));

        let (_, status) = collect(vec![("a", failed("kubectl failed: connection refused"))]);
        assert_eq!(status.status, Availability::Error);
    }

    #[test]
    fn a_source_is_available_when_any_type_lists() {
        let (_, status) = collect(vec![("a", Ok(vec![])), ("b", failed(MISSING))]);
        assert_eq!(status.status, Availability::Available);
        assert_eq!(status.unavailable.get("b"), Some(&Availability::NotInstalled));
    }
}
