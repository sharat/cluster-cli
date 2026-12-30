//! State of the TUI Delivery view: what is listed, selected and opened.

use std::cell::Cell;

use crate::app::AppState;
use crate::data::delivery::{ArgoApp, DeliverySnapshot, FluxItem, HelmRelease, WorkloadRef};
use crate::data::diagnosis::{PodFinding, diagnose_pod};
use crate::data::models::{ALL_NAMESPACES, IncidentSeverity, PodInfo};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DeliveryTab {
    #[default]
    GitOps,
    Helm,
}

/// One listed item of either tab.
#[derive(Debug, Clone, Copy)]
pub enum Item<'a> {
    Argo(&'a ArgoApp),
    Flux(&'a FluxItem),
    Helm(&'a HelmRelease),
}

/// Identifies an item across refreshes, which may reorder the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemKey {
    pub kind: String,
    pub namespace: String,
    pub name: String,
}

impl<'a> Item<'a> {
    pub fn kind(self) -> &'a str {
        match self {
            Self::Argo(_) => "Application",
            Self::Flux(item) => &item.kind,
            Self::Helm(_) => "Release",
        }
    }

    pub fn namespace(self) -> &'a str {
        match self {
            Self::Argo(app) => &app.namespace,
            Self::Flux(item) => &item.namespace,
            Self::Helm(release) => &release.namespace,
        }
    }

    pub fn name(self) -> &'a str {
        match self {
            Self::Argo(app) => &app.name,
            Self::Flux(item) => &item.name,
            Self::Helm(release) => &release.name,
        }
    }

    pub fn severity(self) -> Option<IncidentSeverity> {
        match self {
            Self::Argo(app) => app.severity,
            Self::Flux(item) => item.severity,
            Self::Helm(release) => release.severity,
        }
    }

    pub fn key(self) -> ItemKey {
        ItemKey {
            kind: self.kind().to_string(),
            namespace: self.namespace().to_string(),
            name: self.name().to_string(),
        }
    }
}

/// The items of a tab, most severe first.
pub fn items(snapshot: &DeliverySnapshot, tab: DeliveryTab) -> Vec<Item<'_>> {
    let mut items: Vec<Item<'_>> = match tab {
        DeliveryTab::GitOps => (snapshot.argo.iter().map(Item::Argo))
            .chain(snapshot.flux.iter().map(Item::Flux))
            .collect(),
        DeliveryTab::Helm => snapshot.helm.iter().map(Item::Helm).collect(),
    };
    items.sort_by(|a, b| {
        let rank = |i: &Item<'_>| i.severity().map_or(0, IncidentSeverity::rank);
        rank(b)
            .cmp(&rank(a))
            .then_with(|| (a.namespace(), a.name()).cmp(&(b.namespace(), b.name())))
    });
    items
}

/// Argo CD applications deployed elsewhere have no pods in this cluster.
pub fn deploys_elsewhere(app: &ArgoApp) -> bool {
    app.destination_server.as_deref().is_some_and(|server| {
        server != "in-cluster" && !server.starts_with("https://kubernetes.default.svc")
    })
}

/// The workloads and pods behind an item.
pub fn targets(snapshot: &DeliverySnapshot, item: Item<'_>) -> Vec<WorkloadRef> {
    match item {
        Item::Argo(app) if deploys_elsewhere(app) => Vec::new(),
        Item::Argo(app) => app
            .resources
            .iter()
            .filter(|r| {
                matches!(
                    r.kind.as_str(),
                    "Deployment" | "StatefulSet" | "DaemonSet" | "Job" | "Pod"
                )
            })
            .map(|r| WorkloadRef {
                kind: r.kind.clone(),
                namespace: r.namespace.clone(),
                name: r.name.clone(),
            })
            .collect(),
        Item::Flux(flux) => {
            let release = flux.helm_release.as_ref().and_then(|(namespace, name)| {
                snapshot.helm.iter().find(|r| &r.namespace == namespace && &r.name == name)
            });
            let released = release.into_iter().flat_map(|r| r.workloads.iter());
            flux.workloads.iter().chain(released).cloned().collect()
        }
        Item::Helm(release) => release.workloads.clone(),
    }
}

fn runs(pod: &PodInfo, target: &WorkloadRef) -> bool {
    pod.namespace == target.namespace
        && if target.kind == "Pod" {
            pod.name == target.name
        } else {
            pod.owner.as_ref().is_some_and(|o| o.kind == target.kind && o.name == target.name)
        }
}

#[derive(Debug)]
pub struct DeliveryState {
    pub snapshot: Option<DeliverySnapshot>,
    pub tab: DeliveryTab,
    pub cursor: usize,
    /// The item being drilled into.
    pub open: Option<ItemKey>,
    pub pod_cursor: usize,
    pub scroll: usize,
    /// Largest useful `scroll`, recorded by the view when it draws.
    pub scroll_max: Cell<usize>,
    /// List every namespace; GitOps objects usually live in their own.
    pub all_namespaces: bool,
    pub loading: bool,
    /// Esc from pod detail returns here rather than to the dashboard.
    pub return_from_pod: bool,
    requested: String,
}

impl Default for DeliveryState {
    fn default() -> Self {
        Self {
            snapshot: None,
            tab: DeliveryTab::default(),
            cursor: 0,
            open: None,
            pod_cursor: 0,
            scroll: 0,
            scroll_max: Cell::new(0),
            all_namespaces: true,
            loading: false,
            return_from_pod: false,
            requested: String::new(),
        }
    }
}

impl DeliveryState {
    /// The namespace to query, given the dashboard's.
    pub fn scope(&self, current: &str) -> String {
        if self.all_namespaces { ALL_NAMESPACES } else { current }.to_string()
    }

    /// Note that `namespace` was asked for; results of another scope are stale.
    pub fn request(&mut self, namespace: &str) {
        if self.requested != namespace {
            self.requested = namespace.to_string();
            self.snapshot = None;
            self.cursor = 0;
            self.open = None;
        }
        self.loading = true;
    }

    pub fn receive(&mut self, namespace: &str, snapshot: DeliverySnapshot) {
        if namespace != self.requested {
            return;
        }
        let selected = self.selected().map(Item::key);
        let position = selected
            .and_then(|key| items(&snapshot, self.tab).iter().position(|item| item.key() == key));
        let last = items(&snapshot, self.tab).len().saturating_sub(1);
        self.cursor = position.unwrap_or(self.cursor).min(last);
        self.snapshot = Some(snapshot);
        self.loading = false;
    }

    pub fn selected(&self) -> Option<Item<'_>> {
        items(self.snapshot.as_ref()?, self.tab).get(self.cursor).copied()
    }

    /// The opened item, if it still exists.
    pub fn opened(&self) -> Option<Item<'_>> {
        let key = self.open.as_ref()?;
        items(self.snapshot.as_ref()?, self.tab).into_iter().find(|item| &item.key() == key)
    }

    pub fn switch_tab(&mut self) {
        self.tab = match self.tab {
            DeliveryTab::GitOps => DeliveryTab::Helm,
            DeliveryTab::Helm => DeliveryTab::GitOps,
        };
        self.cursor = 0;
    }

    pub fn open_selected(&mut self) {
        self.open = self.selected().map(Item::key);
        self.pod_cursor = 0;
        self.scroll = 0;
    }

    /// Down in the list; in an open item, down its pods or its text.
    pub fn down(&mut self, pods: usize) {
        if self.open.is_none() {
            let len = self.snapshot.as_ref().map_or(0, |s| items(s, self.tab).len());
            self.cursor = (self.cursor + 1).min(len.saturating_sub(1));
        } else if pods > 0 {
            self.pod_cursor = (self.pod_cursor + 1).min(pods - 1);
        } else {
            self.page_down();
        }
    }

    pub fn up(&mut self, pods: usize) {
        if self.open.is_none() {
            self.cursor = self.cursor.saturating_sub(1);
        } else if pods > 0 {
            self.pod_cursor = self.pod_cursor.min(pods - 1).saturating_sub(1);
        } else {
            self.page_up();
        }
    }

    pub fn page_down(&mut self) {
        self.scroll = (self.scroll + 1).min(self.scroll_max.get());
    }

    pub fn page_up(&mut self) {
        self.scroll = self.scroll.saturating_sub(1);
    }
}

impl AppState {
    /// Pods behind the opened item with their most severe finding, troubled
    /// pods first. Only pods of the dashboard's namespace are loaded.
    pub fn delivery_pod_findings(&self) -> Vec<(&PodInfo, Option<PodFinding>)> {
        let (Some(delivery), Some(cluster), Some(item)) =
            (self.delivery.snapshot.as_ref(), self.snapshot.as_ref(), self.delivery.opened())
        else {
            return Vec::new();
        };
        let targets = targets(delivery, item);
        let mut pods: Vec<(&PodInfo, Option<PodFinding>)> = cluster
            .pods
            .iter()
            .filter(|pod| targets.iter().any(|target| runs(pod, target)))
            .map(|pod| (pod, diagnose_pod(pod, cluster).into_iter().next()))
            .collect();
        pods.sort_by(|(a, fa), (b, fb)| {
            let rank = |f: &Option<PodFinding>| f.as_ref().map_or(0, |f| f.severity.rank());
            rank(fb).cmp(&rank(fa)).then_with(|| a.name.cmp(&b.name))
        });
        pods
    }

    pub fn delivery_pods(&self) -> Vec<&PodInfo> {
        self.delivery_pod_findings().into_iter().map(|(pod, _)| pod).collect()
    }
}
