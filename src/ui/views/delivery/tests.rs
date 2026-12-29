use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend, buffer::Buffer, style::Color};
use serde_json::json;

use crate::app::{AppState, AppView, Overlay};
use crate::config::Config;
use crate::data::delivery::*;
use crate::data::models::{ClusterSnapshot, HealthScore};
use crate::delivery_state::{DeliveryTab, items};
use crate::events::handler::{AppCommand, handle_data_event, handle_key};
use crate::events::{DataEvent, FetchCommand};

fn argo(name: &str, sync: &str, health: &str) -> ArgoApp {
    parse_argo_app(&json!({
        "metadata": {"name": name, "namespace": "argocd"},
        "status": {
            "sync": {"status": sync}, "health": {"status": health},
            "resources": [{"kind": "Deployment", "namespace": "default", "name": "demo",
                "status": sync, "health": {"status": health, "message": "image pull failed"}}],
        },
    }))
}

fn delivery() -> DeliverySnapshot {
    let kustomization = parse_flux_item(&json!({
        "kind": "Kustomization",
        "metadata": {"name": "infra", "namespace": "flux-system"},
        "status": {"conditions": [{"type": "Ready", "status": "False", "reason": "BuildFailed"}]},
    }));
    let revisions = parse_helm_table(
        "NAMESPACE   NAME                        STATUS\n\
         default     sh.helm.release.v1.web.v1   deployed\n\
         default     sh.helm.release.v1.demo.v2  failed\n",
        "*",
    );
    DeliverySnapshot {
        argo: vec![
            argo("healthy-web", "Synced", "Healthy"),
            argo("broken-api", "OutOfSync", "Degraded"),
        ],
        flux: vec![kustomization],
        helm: build_helm_releases(revisions, jiff::Timestamp::now()),
        argo_status: Some(SourceStatus::default()),
        flux_status: Some(SourceStatus::default()),
        helm_status: Some(SourceStatus::default()),
    }
}

fn cluster() -> ClusterSnapshot {
    let pods = crate::data::collector::build_pods(
        [&json!({
            "metadata": {"name": "demo-abc", "namespace": "default",
                "ownerReferences": [{"kind": "ReplicaSet", "name": "demo-5d8f9c7b6d", "controller": true}],
                "labels": {"pod-template-hash": "5d8f9c7b6d"}},
            "spec": {"containers": [{"name": "app"}]},
            "status": {"phase": "Pending", "containerStatuses": [{"name": "app", "ready": false,
                "restartCount": 0, "state": {"waiting": {"reason": "ImagePullBackOff"}}}]},
        })],
        "default",
        "",
    );
    ClusterSnapshot {
        nodes: vec![],
        workloads: vec![],
        pods,
        events: vec![],
        incident_buckets: vec![],
        health: HealthScore {
            score: 100,
            grade: 'A',
            critical_nodes: 0,
            critical_pods: 0,
            total_restarts: 0,
        },
        fetched_at: std::time::Instant::now(),
        error: None,
        context_name: None,
        coverage: Default::default(),
        resource_problems: vec![],
        metrics_sampled: true,
    }
}

fn press(app: &mut AppState, code: KeyCode) -> Option<AppCommand> {
    handle_key(app, KeyEvent::new(code, KeyModifiers::NONE))
}

fn receive(app: &mut AppState, namespace: &str, snapshot: DeliverySnapshot) {
    let event = DataEvent::Delivery { namespace: namespace.into(), snapshot: Box::new(snapshot) };
    handle_data_event(app, event);
}

/// An app with the Delivery view open and loaded.
fn opened() -> AppState {
    let mut app = AppState::new(Config { namespace: "default".into(), ..Config::default() });
    app.snapshot = Some(cluster());
    app.is_loading = false;
    press(&mut app, KeyCode::Char('D'));
    receive(&mut app, "*", delivery());
    app
}

fn draw(app: &mut AppState, width: u16, height: u16) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|f| crate::ui::render(f, app)).unwrap();
    terminal.backend().buffer().clone()
}

fn text(app: &mut AppState, width: u16, height: u16) -> String {
    let buffer = draw(app, width, height);
    (0..height)
        .map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn d_opens_the_view_and_esc_stops_refreshing() {
    let mut app = AppState::new(Config::default());
    let command = press(&mut app, KeyCode::Char('D'));
    assert!(
        matches!(command, Some(AppCommand::Fetch(FetchCommand::WatchDelivery { namespace })) if namespace == "*")
    );
    assert_eq!(app.view, AppView::Delivery);
    assert!(text(&mut app, 80, 24).contains("Reading delivery state"));

    let command = press(&mut app, KeyCode::Esc);
    assert!(matches!(command, Some(AppCommand::Fetch(FetchCommand::StopDelivery))));
    assert_eq!(app.view, AppView::Dashboard);
}

#[test]
fn help_opens_and_scope_toggles_in_the_view() {
    let mut app = opened();
    press(&mut app, KeyCode::Char('?'));
    assert_eq!(app.overlay, Overlay::Help);
    press(&mut app, KeyCode::Esc);
    assert_eq!((app.overlay.clone(), app.view.clone()), (Overlay::None, AppView::Delivery));

    let command = press(&mut app, KeyCode::Char('a'));
    assert!(
        matches!(command, Some(AppCommand::Fetch(FetchCommand::WatchDelivery { namespace })) if namespace == "default")
    );
    assert!(app.delivery.snapshot.is_none(), "another scope's items are not shown");
    receive(&mut app, "*", delivery());
    assert!(app.delivery.snapshot.is_none(), "a stale result is dropped");
}

#[test]
fn both_tabs_sort_by_severity_and_refresh_keeps_the_selection() {
    let mut app = opened();
    let names = |app: &AppState, tab| {
        let snapshot = app.delivery.snapshot.as_ref().unwrap();
        items(snapshot, tab).iter().map(|i| i.name().to_string()).collect::<Vec<_>>()
    };
    assert_eq!(names(&app, DeliveryTab::GitOps), ["broken-api", "infra", "healthy-web"]);
    assert_eq!(names(&app, DeliveryTab::Helm), ["demo", "web"]);

    press(&mut app, KeyCode::Char('j'));
    let mut refreshed = delivery();
    refreshed.argo = vec![argo("broken-api", "Synced", "Healthy")];
    receive(&mut app, "*", refreshed);
    assert_eq!(app.delivery.selected().unwrap().name(), "infra");

    press(&mut app, KeyCode::Tab);
    assert_eq!((app.delivery.tab, app.delivery.cursor), (DeliveryTab::Helm, 0));
}

#[test]
fn enter_drills_to_pods_and_pod_detail_returns() {
    let mut app = opened();
    press(&mut app, KeyCode::Enter);
    let detail = text(&mut app, 120, 40);
    assert!(detail.contains("Application argocd/broken-api"), "{detail}");
    assert!(detail.contains("image pull failed"), "{detail}");
    assert!(detail.contains("demo-abc"), "{detail}");
    assert!(detail.contains("Diagnosis"), "{detail}");
    assert!(detail.contains("Likely cause:"), "{detail}");
    assert!(detail.contains("Next:"), "{detail}");
    let narrow = text(&mut app, 80, 24);
    assert!(narrow.contains("demo-abc") && narrow.contains("Likely cause:"), "{narrow}");

    let command = press(&mut app, KeyCode::Enter);
    assert!(
        matches!(command, Some(AppCommand::Fetch(FetchCommand::StartLogStream { pod, .. })) if pod == "demo-abc")
    );
    assert_eq!(app.view, AppView::PodDetail { pod_name: "demo-abc".into() });

    press(&mut app, KeyCode::Esc);
    assert_eq!(app.view, AppView::Delivery);
    assert!(app.delivery.open.is_some());
    press(&mut app, KeyCode::Esc);
    assert!(app.delivery.open.is_none());
    assert_eq!(app.view, AppView::Delivery);
}

#[test]
fn pods_of_another_cluster_are_not_matched() {
    let mut app = opened();
    let mut snapshot = delivery();
    snapshot.argo[1].destination_server = Some("https://prod.example.com".into());
    receive(&mut app, "*", snapshot);
    press(&mut app, KeyCode::Enter);
    assert!(app.delivery_pods().is_empty());
    assert!(text(&mut app, 100, 30).contains("another cluster"));
}

#[test]
fn renders_at_80x24_and_wide() {
    let mut app = opened();
    let narrow = text(&mut app, 80, 24);
    for expected in [
        "[GitOps]",
        "ns:all",
        ">!!",
        "argocd/broken-api",
        "OutOfSync / Degraded",
        "BuildFailed",
        " ✓ ",
    ] {
        assert!(narrow.contains(expected), "{expected} missing:\n{narrow}");
    }
    assert!(!narrow.contains("App version"));

    press(&mut app, KeyCode::Tab);
    let wide = text(&mut app, 160, 40);
    for expected in ["[Helm]", "default/demo", "failed", "Chart", "App version"] {
        assert!(wide.contains(expected), "{expected} missing:\n{wide}");
    }
}

#[test]
fn unavailable_sources_show_placeholders() {
    let status = |status, detail: Option<&str>| {
        Some(SourceStatus { status, detail: detail.map(str::to_string), ..Default::default() })
    };
    let mut app = opened();
    let snapshot = DeliverySnapshot {
        argo_status: status(Availability::NotInstalled, None),
        flux_status: status(Availability::Forbidden, Some("kustomizations is forbidden")),
        helm_status: status(Availability::Forbidden, Some("secrets is forbidden")),
        ..Default::default()
    };
    receive(&mut app, "*", snapshot);
    let gitops = text(&mut app, 80, 24);
    assert!(gitops.contains("Argo CD: not installed"), "{gitops}");
    assert!(gitops.contains("Flux: forbidden by RBAC"), "{gitops}");
    assert!(gitops.contains("Nothing found"), "{gitops}");
    press(&mut app, KeyCode::Tab);
    assert!(text(&mut app, 80, 24).contains("Helm: forbidden by RBAC. secrets is forbidden"));
}

#[test]
fn colors_follow_the_theme_and_no_color_strips_them() {
    let mut app = opened();
    app.themes.selected = app.themes.find("dracula").unwrap();
    let theme = app.themes.shown(false);
    assert!(draw(&mut app, 80, 24).content.iter().any(|c| c.fg == theme.critical));

    app.no_color = true;
    for open in [false, true] {
        if open {
            press(&mut app, KeyCode::Enter);
        }
        let buffer = draw(&mut app, 80, 24);
        assert!(buffer.content.iter().all(|c| c.fg == Color::Reset && c.bg == Color::Reset));
    }
}
