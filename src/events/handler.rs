use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::app::{AppState, AppView, LogInputMode, LogSource, Overlay, Panel, PodDetailSection};
use crate::data::models::{IncidentTarget, MAX_LOG_BUFFER_LINES, WorkloadKind};
use crate::events::{DataEvent, FetchCommand};

// Kubernetes namespace names are limited to 63 characters (RFC 1123)
const MAX_NAMESPACE_LEN: usize = 63;

pub enum AppCommand {
    Quit,
    Fetch(FetchCommand),
}

/// Context names such as EKS ARNs (`arn:aws:eks:...:cluster/foo`) contain
/// characters that are invalid in filenames or rejected by the export path check.
fn sanitize_filename(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' })
        .collect()
}

pub fn handle_key(app: &mut AppState, key: KeyEvent) -> Option<AppCommand> {
    if app.overlay == Overlay::Help {
        handle_help_key(app, key);
        return None;
    }
    if app.overlay == Overlay::ThemePicker {
        handle_theme_key(app, key);
        return None;
    }
    // `?` opens help from any view, unless the key is typed into an input.
    let typing = app.overlay != Overlay::None || app.log_input_mode != LogInputMode::None;
    if key.code == KeyCode::Char('?') && !typing {
        app.overlay = Overlay::Help;
        app.help_scroll = 0;
        return None;
    }
    if key.code == KeyCode::Char('C') && !typing {
        app.overlay = Overlay::ThemePicker;
        app.themes.cursor = app.themes.selected;
        return None;
    }
    let view = app.view.clone();
    match view {
        AppView::Dashboard => handle_dashboard_key(app, key),
        AppView::PodDetail { .. } => handle_pod_detail_key(app, key),
        AppView::NodeDetail { .. } => handle_node_detail_key(app, key),
        AppView::Timeline => handle_timeline_key(app, key),
        AppView::RightSizing => handle_rightsizing_key(app, key),
        AppView::Delivery => handle_delivery_key(app, key),
    }
}

fn handle_help_key(app: &mut AppState, key: KeyEvent) {
    match key.code {
        KeyCode::Char('?') | KeyCode::Char('q') | KeyCode::Esc => app.overlay = Overlay::None,
        KeyCode::Char('j') | KeyCode::Down => {
            app.help_scroll = (app.help_scroll + 1).min(app.help_scroll_max.get());
        }
        KeyCode::Char('k') | KeyCode::Up => app.help_scroll = app.help_scroll.saturating_sub(1),
        _ => {}
    }
}

/// Moving previews a theme; Enter keeps it for this session.
fn handle_theme_key(app: &mut AppState, key: KeyEvent) {
    match key.code {
        KeyCode::Enter => {
            app.themes.selected = app.themes.cursor;
            app.overlay = Overlay::None;
        }
        KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('C') => app.overlay = Overlay::None,
        KeyCode::Char('j') | KeyCode::Down => {
            app.themes.cursor = (app.themes.cursor + 1).min(app.themes.catalog.len() - 1);
        }
        KeyCode::Char('k') | KeyCode::Up => {
            app.themes.cursor = app.themes.cursor.saturating_sub(1);
        }
        _ => {}
    }
}

fn handle_dashboard_key(app: &mut AppState, key: KeyEvent) -> Option<AppCommand> {
    match app.overlay.clone() {
        Overlay::WorkloadPopup => {
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('w') => {
                    app.overlay = Overlay::None;
                    app.clear_incident_focus();
                }
                KeyCode::Char('j') | KeyCode::Down => {
                    let len = app.snapshot.as_ref().map(|s| s.workloads.len()).unwrap_or(0);
                    if app.workload_cursor + 1 < len {
                        app.workload_cursor += 1;
                    }
                }
                KeyCode::Char('k') | KeyCode::Up if app.workload_cursor > 0 => {
                    app.workload_cursor -= 1;
                }
                _ => {}
            }
            return None;
        }

        Overlay::NamespaceList => {
            match key.code {
                KeyCode::Esc => {
                    app.overlay = Overlay::None;
                    app.ns_list.clear();
                    app.is_loading_namespaces = false;
                    app.clear_incident_focus();
                }
                KeyCode::Enter => {
                    if let Some(namespace) = app.ns_list.get(app.ns_list_cursor) {
                        app.config.namespace = namespace.name.clone();
                        app.pod_cursor = 0;
                        app.node_cursor = 0;
                        app.workload_cursor = 0;
                        app.event_cursor = 0;
                        app.is_loading = true;
                        app.overlay = Overlay::None;
                        app.ns_list.clear();
                        app.clear_incident_focus();
                        return Some(AppCommand::Fetch(FetchCommand::RefreshAll {
                            namespace: app.config.namespace.clone(),
                        }));
                    }
                }
                KeyCode::Char('j') | KeyCode::Down => {
                    if app.ns_list_cursor + 1 < app.ns_list.len() {
                        app.ns_list_cursor += 1;
                    }
                }
                KeyCode::Char('k') | KeyCode::Up if app.ns_list_cursor > 0 => {
                    app.ns_list_cursor -= 1;
                }
                _ => {}
            }
            return None;
        }

        Overlay::NamespaceInput => {
            match key.code {
                KeyCode::Esc => {
                    app.overlay = Overlay::None;
                    app.ns_input.clear();
                    app.clear_incident_focus();
                }
                KeyCode::Enter => {
                    let ns = app.ns_input.trim().to_string();
                    if !ns.is_empty() {
                        app.config.namespace = ns;
                        app.pod_cursor = 0;
                        app.node_cursor = 0;
                        app.workload_cursor = 0;
                        app.event_cursor = 0;
                        app.is_loading = true;
                        app.clear_incident_focus();
                    }
                    app.overlay = Overlay::None;
                    app.ns_input.clear();
                    if app.is_loading {
                        return Some(AppCommand::Fetch(FetchCommand::RefreshAll {
                            namespace: app.config.namespace.clone(),
                        }));
                    }
                }
                KeyCode::Char(c) if app.ns_input.len() < MAX_NAMESPACE_LEN => {
                    app.ns_input.push(c);
                }
                KeyCode::Backspace => {
                    app.ns_input.pop();
                }
                _ => {}
            }
            return None;
        }

        Overlay::RefreshInput => {
            match key.code {
                KeyCode::Esc => {
                    app.overlay = Overlay::None;
                    app.refresh_input.clear();
                }
                KeyCode::Enter => {
                    let parsed = app
                        .refresh_input
                        .trim()
                        .parse::<u64>()
                        .ok()
                        .filter(|secs| *secs > 0)
                        .map(crate::config::clamp_refresh_secs);
                    app.overlay = Overlay::None;
                    app.refresh_input.clear();

                    if let Some(interval_secs) = parsed {
                        app.config.refresh_interval_secs = interval_secs;
                        app.is_loading = true;
                        return Some(AppCommand::Fetch(FetchCommand::UpdateRefreshInterval {
                            namespace: app.config.namespace.clone(),
                            interval_secs,
                        }));
                    }
                }
                KeyCode::Char(c) if c.is_ascii_digit() && app.refresh_input.len() < 6 => {
                    app.refresh_input.push(c);
                }
                KeyCode::Backspace => {
                    app.refresh_input.pop();
                }
                _ => {}
            }
            return None;
        }

        Overlay::ExportInput => {
            match key.code {
                KeyCode::Esc => {
                    app.overlay = Overlay::None;
                    app.export_input.clear();
                }
                KeyCode::Enter => {
                    let path = app.export_input.trim().to_string();
                    let namespace = app.config.namespace.clone();
                    let cluster_name = app.snapshot.as_ref().and_then(|s| s.context_name.clone());
                    app.overlay = Overlay::None;
                    app.export_input.clear();
                    if !path.is_empty() {
                        return Some(AppCommand::Fetch(FetchCommand::ExportPods {
                            cluster_name,
                            namespace,
                            path,
                        }));
                    }
                }
                KeyCode::Char(c) => {
                    app.export_input.push(c);
                }
                KeyCode::Backspace => {
                    app.export_input.pop();
                }
                _ => {}
            }
            return None;
        }

        Overlay::PodFilter => {
            match key.code {
                KeyCode::Esc | KeyCode::Enter => {
                    app.overlay = Overlay::None;
                    let count = app.filtered_pod_count();
                    app.pod_cursor = if count == 0 { 0 } else { app.pod_cursor.min(count - 1) };
                }
                KeyCode::Char(c) => {
                    app.pod_filter.push(c);
                    app.pod_cursor = 0;
                }
                KeyCode::Backspace => {
                    app.pod_filter.pop();
                    app.pod_cursor = 0;
                }
                _ => {}
            }
            return None;
        }

        // Help and the theme picker are handled in handle_key before views see the key.
        Overlay::None | Overlay::Help | Overlay::ThemePicker => {} // fall through to default key handling
    }

    match key.code {
        KeyCode::Char('q') | KeyCode::Char('Q') => return Some(AppCommand::Quit),
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            return Some(AppCommand::Quit);
        }
        KeyCode::Tab => {
            app.focused_panel = app.focused_panel.next();
        }
        KeyCode::Char('1') => {
            app.focused_panel = Panel::Nodes;
        }
        KeyCode::Char('2') => {
            app.focused_panel = Panel::Events;
        }
        KeyCode::Char('3') => {
            app.focused_panel = Panel::Pods;
        }
        KeyCode::Char('N') => {
            app.ns_input = app.config.namespace.clone();
            app.overlay = Overlay::NamespaceInput;
        }
        KeyCode::Char('n') => {
            app.overlay = Overlay::NamespaceList;
            app.ns_list_cursor = 0;
            app.ns_list.clear();
            app.is_loading_namespaces = true;
            return Some(AppCommand::Fetch(FetchCommand::FetchNamespaces));
        }
        KeyCode::Char('r') => {
            app.is_loading = true;
            return Some(AppCommand::Fetch(FetchCommand::RefreshAll {
                namespace: app.config.namespace.clone(),
            }));
        }
        KeyCode::Char('R') => {
            app.refresh_input = app.config.refresh_interval_secs.to_string();
            app.overlay = Overlay::RefreshInput;
        }
        KeyCode::Char('w') => {
            app.overlay = if app.overlay == Overlay::WorkloadPopup {
                Overlay::None
            } else {
                Overlay::WorkloadPopup
            };
        }
        KeyCode::Char('s') => {
            app.cycle_pod_sort_mode();
        }
        KeyCode::Char('E') => {
            let cluster_name = app.snapshot.as_ref().and_then(|s| s.context_name.clone());
            let ns = &app.config.namespace;
            let timestamp = jiff::ZonedDateTime::now().strftime("%Y%m%d-%H%M%S").to_string();
            let filename = match &cluster_name {
                Some(cluster) => format!("{}-{ns}-{timestamp}.csv", sanitize_filename(cluster)),
                None => format!("{ns}-{timestamp}.csv"),
            };
            app.export_input = filename;
            app.overlay = Overlay::ExportInput;
        }
        KeyCode::Char('t') => {
            app.enter_timeline_view();
        }
        KeyCode::Char('u') => {
            app.enter_rightsizing_view();
        }
        KeyCode::Char('D') => {
            app.view = AppView::Delivery;
            app.delivery.open = None;
            return watch_delivery(app);
        }
        KeyCode::Esc => {
            if app.incident_focus.is_some() {
                app.clear_incident_focus();
            } else if app.connection_issue.is_some() {
                // Allow quitting with Esc when there's a connection error
                return Some(AppCommand::Quit);
            }
        }
        KeyCode::Char('/') => {
            app.overlay = Overlay::PodFilter;
        }
        KeyCode::Char('j') | KeyCode::Down => match app.focused_panel {
            Panel::Nodes => {
                let len = app.snapshot.as_ref().map(|s| s.nodes.len()).unwrap_or(0);
                if app.node_cursor + 1 < len {
                    app.node_cursor += 1;
                }
            }
            Panel::Pods => {
                let count = app.filtered_pod_count();
                if app.pod_cursor + 1 < count {
                    app.pod_cursor += 1;
                }
            }
            Panel::Events => {
                let len = app.snapshot.as_ref().map(|s| s.incident_buckets.len()).unwrap_or(0);
                if app.event_cursor + 1 < len {
                    app.event_cursor += 1;
                }
            }
        },
        KeyCode::Char('k') | KeyCode::Up => match app.focused_panel {
            Panel::Nodes => {
                if app.node_cursor > 0 {
                    app.node_cursor -= 1;
                }
            }
            Panel::Pods => {
                if app.pod_cursor > 0 {
                    app.pod_cursor -= 1;
                }
            }
            Panel::Events => {
                if app.event_cursor > 0 {
                    app.event_cursor -= 1;
                }
            }
        },
        KeyCode::Enter => {
            if app.focused_panel == Panel::Pods {
                let pod_info = {
                    let pods = app.filtered_pods();
                    pods.get(app.pod_cursor).map(|p| (p.name.clone(), p.namespace.clone()))
                };
                if let Some((pod_name, ns)) = pod_info {
                    app.enter_pod_detail(pod_name.clone());
                    let stream_id = app.begin_log_stream();
                    return Some(AppCommand::Fetch(FetchCommand::StartLogStream {
                        stream_id,
                        pod: pod_name,
                        namespace: ns,
                        container: app.log_container.clone(),
                        previous: false,
                    }));
                }
            } else if app.focused_panel == Panel::Nodes {
                let node_info = app
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.nodes.get(app.node_cursor).map(|n| n.name.clone()));
                if let Some(node_name) = node_info {
                    app.view = AppView::NodeDetail { node_name };
                    app.detail_scroll = 0;
                }
            } else if app.focused_panel == Panel::Events {
                return handle_incident_enter(app);
            }
        }
        KeyCode::Char('T') if app.focused_panel == Panel::Events => {
            // Enter timeline view filtered to the selected incident
            if let Some(bucket) = app.selected_incident().cloned() {
                app.enter_timeline_for_incident(&bucket);
            }
        }
        _ => {}
    }

    None
}

fn handle_incident_enter(app: &mut AppState) -> Option<AppCommand> {
    let bucket = app.selected_incident()?.clone();
    let mut pod_names = std::collections::BTreeSet::new();
    let mut node_names = std::collections::BTreeSet::new();
    let mut workload_keys = std::collections::BTreeSet::new();

    for target in &bucket.targets {
        if let Some(pod_name) = target.pod_name() {
            pod_names.insert(pod_name.to_string());
        }
        if let Some(node_name) = target.node_name() {
            node_names.insert(node_name.to_string());
        }
        if let Some((kind, name)) = target.workload_key() {
            workload_keys.insert((kind.to_string(), name.to_string()));
        }
    }

    if pod_names.len() == 1 && node_names.is_empty() && workload_keys.is_empty() {
        if let Some(pod_name) = pod_names.iter().next().cloned() {
            let namespace = pod_namespace(app, &pod_name);
            app.enter_pod_detail(pod_name.clone());
            app.focused_panel = Panel::Pods;
            let stream_id = app.begin_log_stream();
            return Some(AppCommand::Fetch(FetchCommand::StartLogStream {
                stream_id,
                pod: pod_name,
                namespace,
                container: app.log_container.clone(),
                previous: false,
            }));
        }
    }

    if node_names.len() == 1 && pod_names.is_empty() && workload_keys.is_empty() {
        if let Some(node_name) = node_names.iter().next().cloned() {
            app.view = AppView::NodeDetail { node_name };
            app.detail_scroll = 0;
            return None;
        }
    }

    if workload_keys.len() == 1 && pod_names.is_empty() && node_names.is_empty() {
        if let Some((kind, name)) = workload_keys.iter().next().cloned() {
            if let Some(index) = resolve_workload_index(app, &kind, &name) {
                app.workload_cursor = index;
            }
            app.overlay = Overlay::WorkloadPopup;
            return None;
        }
    }

    // Failing cluster-scoped objects and custom resources are listed in the
    // workload popup; they have no pods to focus.
    let resource = bucket.targets.iter().find_map(IncidentTarget::resource_key);
    if let Some((kind, name, namespace)) = resource {
        if pod_names.is_empty() && node_names.is_empty() && workload_keys.is_empty() {
            if let Some(index) = resolve_resource_index(app, kind, name, namespace) {
                app.workload_cursor = index;
            }
            app.overlay = Overlay::WorkloadPopup;
            return None;
        }
    }

    if !pod_names.is_empty() || !workload_keys.is_empty() {
        app.apply_incident_focus(&bucket);
        app.focused_panel = Panel::Pods;
        return None;
    }

    if let Some(node_name) = node_names.iter().next().cloned() {
        app.view = AppView::NodeDetail { node_name };
        app.detail_scroll = 0;
    }

    None
}

fn pod_namespace(app: &AppState, pod_name: &str) -> String {
    app.snapshot
        .as_ref()
        .and_then(|snapshot| {
            snapshot.pods.iter().find(|pod| pod.name == pod_name).map(|pod| pod.namespace.clone())
        })
        .unwrap_or_else(|| app.config.namespace.clone())
}

fn resolve_workload_index(app: &AppState, kind: &str, name: &str) -> Option<usize> {
    let snapshot = app.snapshot.as_ref()?;
    snapshot.workloads.iter().position(|workload| {
        (workload.kind.as_str() == kind && workload.name == name)
            || workload
                .related_event_targets
                .iter()
                .any(|(target_kind, target_name)| target_kind == kind && target_name == name)
    })
}

fn resolve_resource_index(
    app: &AppState,
    kind: &str,
    name: &str,
    namespace: Option<&str>,
) -> Option<usize> {
    let snapshot = app.snapshot.as_ref()?;
    snapshot.workloads.iter().position(|workload| {
        workload.kind == WorkloadKind::Resource
            && workload.namespace == namespace.unwrap_or_default()
            && workload
                .related_event_targets
                .iter()
                .any(|(target_kind, target_name)| target_kind == kind && target_name == name)
    })
}

fn handle_pod_detail_key(app: &mut AppState, key: KeyEvent) -> Option<AppCommand> {
    match app.log_input_mode {
        LogInputMode::Search => {
            match key.code {
                KeyCode::Esc => {
                    app.log_search.clear();
                    app.log_input.clear();
                    app.log_input_mode = LogInputMode::None;
                    app.detail_scroll = 0;
                }
                KeyCode::Enter => {
                    app.log_input.clear();
                    app.log_input_mode = LogInputMode::None;
                    app.detail_scroll = 0;
                }
                KeyCode::Char(c) => {
                    app.log_search.push(c);
                    app.log_input = app.log_search.clone();
                    app.detail_scroll = 0;
                }
                KeyCode::Backspace => {
                    app.log_search.pop();
                    app.log_input = app.log_search.clone();
                    app.detail_scroll = 0;
                }
                _ => {}
            }
            return None;
        }
        LogInputMode::Export => {
            match key.code {
                KeyCode::Esc => {
                    app.log_input.clear();
                    app.log_input_mode = LogInputMode::None;
                }
                KeyCode::Enter => {
                    let path = app.log_input.trim().to_string();
                    app.log_input.clear();
                    app.log_input_mode = LogInputMode::None;
                    if !path.is_empty() {
                        return Some(AppCommand::Fetch(FetchCommand::ExportLogs {
                            path,
                            lines: app.log_buffer.iter().cloned().collect(),
                        }));
                    }
                }
                KeyCode::Char(c) => app.log_input.push(c),
                KeyCode::Backspace => {
                    app.log_input.pop();
                }
                _ => {}
            }
            return None;
        }
        LogInputMode::None => {}
    }

    match key.code {
        KeyCode::Esc | KeyCode::Char('q') => {
            app.view =
                if app.delivery.return_from_pod { AppView::Delivery } else { AppView::Dashboard };
            return Some(AppCommand::Fetch(FetchCommand::StopLogStream));
        }
        KeyCode::Tab => {
            app.pod_detail_section = app.pod_detail_section.next();
            app.detail_scroll = 0;
        }
        KeyCode::Char('j') | KeyCode::Down => {
            app.detail_scroll =
                app.detail_scroll.saturating_add(1).min(app.detail_scroll_max.get());
            if app.pod_detail_section == PodDetailSection::Logs {
                app.log_follow = false;
            }
        }
        KeyCode::Char('k') | KeyCode::Up => {
            app.detail_scroll = app.detail_scroll.saturating_sub(1);
            if app.pod_detail_section == PodDetailSection::Logs {
                app.log_follow = false;
            }
        }
        KeyCode::Char('f') => {
            if app.pod_detail_section == PodDetailSection::Logs
                && app.log_source == LogSource::Current
            {
                app.log_follow = !app.log_follow;
                if app.log_follow {
                    app.detail_scroll = app.log_buffer.len().saturating_sub(1);
                }
            }
        }
        KeyCode::Char('c') if app.pod_detail_section == PodDetailSection::Logs => {
            if app.cycle_log_container() {
                return start_log_stream_command(app);
            }
        }
        KeyCode::Char('p') if app.pod_detail_section == PodDetailSection::Logs => {
            app.toggle_log_source();
            return start_log_stream_command(app);
        }
        KeyCode::Char('/') if app.pod_detail_section == PodDetailSection::Logs => {
            app.log_input = app.log_search.clone();
            app.log_input_mode = LogInputMode::Search;
            app.log_follow = false;
        }
        KeyCode::Char('w') if app.pod_detail_section == PodDetailSection::Logs => {
            app.log_wrap = !app.log_wrap;
            app.detail_scroll = 0;
        }
        KeyCode::Char('t') if app.pod_detail_section == PodDetailSection::Logs => {
            app.log_timestamps = !app.log_timestamps;
        }
        KeyCode::Char('E') if app.pod_detail_section == PodDetailSection::Logs => {
            let pod_name =
                app.current_pod().map(|pod| pod.name.clone()).unwrap_or_else(|| "pod".to_string());
            let container = app.log_container.clone().unwrap_or_else(|| "all".to_string());
            let timestamp = jiff::ZonedDateTime::now().strftime("%Y%m%d-%H%M%S").to_string();
            app.log_input = format!("{pod_name}-{container}-{timestamp}.log");
            app.log_input_mode = LogInputMode::Export;
        }
        _ => {}
    }
    None
}

fn start_log_stream_command(app: &mut AppState) -> Option<AppCommand> {
    let pod = app.current_pod()?;
    let pod_name = pod.name.clone();
    let namespace = pod.namespace.clone();
    let stream_id = app.begin_log_stream();
    Some(AppCommand::Fetch(FetchCommand::StartLogStream {
        stream_id,
        pod: pod_name,
        namespace,
        container: app.log_container.clone(),
        previous: app.log_source == LogSource::Previous,
    }))
}

fn handle_node_detail_key(app: &mut AppState, key: KeyEvent) -> Option<AppCommand> {
    match key.code {
        KeyCode::Esc | KeyCode::Char('q') => {
            app.view = AppView::Dashboard;
        }
        KeyCode::Char('j') | KeyCode::Down => {
            app.detail_scroll = app.detail_scroll.saturating_add(1);
        }
        KeyCode::Char('k') | KeyCode::Up => {
            app.detail_scroll = app.detail_scroll.saturating_sub(1);
        }
        _ => {}
    }
    None
}

fn handle_rightsizing_key(app: &mut AppState, key: KeyEvent) -> Option<AppCommand> {
    match key.code {
        KeyCode::Char('q') | KeyCode::Esc => app.view = AppView::Dashboard,
        KeyCode::Char('j') | KeyCode::Down => {
            app.sizing_scroll = (app.sizing_scroll + 1).min(app.sizing_scroll_max.get());
        }
        KeyCode::Char('k') | KeyCode::Up => app.sizing_scroll = app.sizing_scroll.saturating_sub(1),
        KeyCode::Char('r') => {
            app.is_loading = true;
            return Some(AppCommand::Fetch(FetchCommand::RefreshAll {
                namespace: app.config.namespace.clone(),
            }));
        }
        _ => {}
    }
    None
}

/// Ask the fetcher for delivery state in the view's current scope.
fn watch_delivery(app: &mut AppState) -> Option<AppCommand> {
    let namespace = app.delivery.scope(&app.config.namespace);
    app.delivery.request(&namespace);
    Some(AppCommand::Fetch(FetchCommand::WatchDelivery { namespace }))
}

fn handle_delivery_key(app: &mut AppState, key: KeyEvent) -> Option<AppCommand> {
    match key.code {
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            return Some(AppCommand::Quit);
        }
        KeyCode::Esc | KeyCode::Char('q') => {
            if app.delivery.open.take().is_none() {
                app.view = AppView::Dashboard;
                return Some(AppCommand::Fetch(FetchCommand::StopDelivery));
            }
        }
        KeyCode::Char('r') => return watch_delivery(app),
        KeyCode::Char('a') if app.delivery.open.is_none() => {
            app.delivery.all_namespaces = !app.delivery.all_namespaces;
            return watch_delivery(app);
        }
        KeyCode::Tab if app.delivery.open.is_none() => app.delivery.switch_tab(),
        KeyCode::Char('j') | KeyCode::Down => {
            let pods = app.delivery_pods().len();
            app.delivery.down(pods);
        }
        KeyCode::Char('k') | KeyCode::Up => {
            let pods = app.delivery_pods().len();
            app.delivery.up(pods);
        }
        KeyCode::PageDown => app.delivery.page_down(),
        KeyCode::PageUp => app.delivery.page_up(),
        KeyCode::Enter => {
            if app.delivery.open.is_none() {
                app.delivery.open_selected();
                return None;
            }
            let pods = app.delivery_pods();
            let pod = pods.get(app.delivery.pod_cursor.min(pods.len().saturating_sub(1)))?;
            let (name, namespace) = (pod.name.clone(), pod.namespace.clone());
            app.enter_pod_detail(name.clone());
            app.delivery.return_from_pod = true;
            let stream_id = app.begin_log_stream();
            return Some(AppCommand::Fetch(FetchCommand::StartLogStream {
                stream_id,
                pod: name,
                namespace,
                container: app.log_container.clone(),
                previous: false,
            }));
        }
        _ => {}
    }
    None
}

fn handle_timeline_key(app: &mut AppState, key: KeyEvent) -> Option<AppCommand> {
    use crate::data::timeline::TimelineEntryKind;

    match key.code {
        KeyCode::Char('q') | KeyCode::Esc => {
            app.exit_timeline_view();
        }
        KeyCode::Char('j') | KeyCode::Down => {
            let entries_count = app.get_timeline_entries().len();
            if entries_count > 0 && app.timeline_cursor + 1 < entries_count {
                app.timeline_cursor += 1;
            }
        }
        KeyCode::Char('k') | KeyCode::Up => {
            if app.timeline_cursor > 0 {
                app.timeline_cursor -= 1;
            }
        }
        KeyCode::Char('s') => {
            app.timeline_newest_first = !app.timeline_newest_first;
            app.timeline_cursor = 0;
        }
        KeyCode::Char('f') => {
            // Cycle through kind filters
            app.timeline_kind_filter = match app.timeline_kind_filter {
                None => Some(TimelineEntryKind::Event),
                Some(TimelineEntryKind::Event) => Some(TimelineEntryKind::ContainerRestart),
                Some(TimelineEntryKind::ContainerRestart) => Some(TimelineEntryKind::OOMKilled),
                Some(TimelineEntryKind::OOMKilled) => Some(TimelineEntryKind::CrashLoop),
                Some(TimelineEntryKind::CrashLoop) => Some(TimelineEntryKind::NodeConditionChange),
                Some(TimelineEntryKind::NodeConditionChange) => {
                    Some(TimelineEntryKind::SchedulingFailure)
                }
                Some(TimelineEntryKind::SchedulingFailure) => {
                    Some(TimelineEntryKind::ImagePullFailure)
                }
                Some(TimelineEntryKind::ImagePullFailure) => Some(TimelineEntryKind::Rollout),
                Some(TimelineEntryKind::Rollout) => None,
            };
            app.timeline_cursor = 0;
        }
        KeyCode::Char('F') => {
            // Cycle through severity filters
            use crate::data::models::IncidentSeverity;
            app.timeline_severity_filter = match app.timeline_severity_filter {
                None => Some(IncidentSeverity::Critical),
                Some(IncidentSeverity::Critical) => Some(IncidentSeverity::Warning),
                Some(IncidentSeverity::Warning) => Some(IncidentSeverity::Elevated),
                Some(IncidentSeverity::Elevated) => None,
            };
            app.timeline_cursor = 0;
        }
        KeyCode::Char('c') => {
            // Clear all filters
            app.timeline_kind_filter = None;
            app.timeline_namespace_filter = None;
            app.timeline_severity_filter = None;
            app.timeline_cursor = 0;
        }
        _ => {}
    }
    None
}

pub fn handle_data_event(app: &mut AppState, event: DataEvent) {
    match event {
        DataEvent::Refreshed(snapshot) => {
            // Watch-driven snapshots reuse the last poll's metrics and errors;
            // only a poll adds a sparkline sample or re-raises the error.
            if snapshot.metrics_sampled {
                if let Some(msg) = snapshot.error.clone() {
                    app.status_message = Some((msg, std::time::Instant::now()));
                }
                app.update_pod_history(&snapshot.pods);
            }
            app.snapshot = Some(snapshot);
            let node_len = app.snapshot.as_ref().map(|s| s.nodes.len()).unwrap_or(0);
            if node_len == 0 {
                app.node_cursor = 0;
            } else {
                app.node_cursor = app.node_cursor.min(node_len - 1);
            }

            let workload_len = app.snapshot.as_ref().map(|s| s.workloads.len()).unwrap_or(0);
            if workload_len == 0 {
                app.workload_cursor = 0;
            } else {
                app.workload_cursor = app.workload_cursor.min(workload_len - 1);
            }

            let event_len = app.snapshot.as_ref().map(|s| s.incident_buckets.len()).unwrap_or(0);
            if event_len == 0 {
                app.event_cursor = 0;
            } else {
                app.event_cursor = app.event_cursor.min(event_len - 1);
            }

            let pod_count = app.filtered_pod_count();
            if pod_count == 0 {
                app.pod_cursor = 0;
            } else {
                app.pod_cursor = app.pod_cursor.min(pod_count - 1);
            }
            app.is_loading = false;
        }
        DataEvent::Delivery { namespace, snapshot } => {
            app.delivery.receive(&namespace, *snapshot);
        }
        DataEvent::ConnectionState(issue) => {
            app.connection_issue = issue;
            if app.connection_issue.is_some() {
                app.is_loading = false;
            }
        }
        DataEvent::LogLine { stream_id, line } if stream_id == app.log_stream_id => {
            app.log_buffer.push_back(line);
            while app.log_buffer.len() > MAX_LOG_BUFFER_LINES {
                app.log_buffer.pop_front();
            }
            if app.log_follow {
                app.detail_scroll = app.log_buffer.len().saturating_sub(1);
            }
        }
        DataEvent::LogLine { .. } => {}
        DataEvent::LogStreamError { stream_id, message } if stream_id == app.log_stream_id => {
            app.status_message = Some((message, std::time::Instant::now()));
        }
        DataEvent::LogStreamError { .. } => {}
        DataEvent::Error(msg) => {
            app.status_message = Some((msg, std::time::Instant::now()));
            app.is_loading = false;
            app.is_loading_namespaces = false;
        }
        DataEvent::Namespaces(namespaces) => {
            app.ns_list = namespaces;
            app.is_loading_namespaces = false;
            if app.overlay == Overlay::NamespaceList {
                let current_idx =
                    app.ns_list.iter().position(|namespace| namespace.name == app.config.namespace);
                if let Some(idx) = current_idx {
                    app.ns_list_cursor = idx;
                }
            }
        }
        DataEvent::ExportResult { message } => {
            app.status_message = Some((message, std::time::Instant::now()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{AppCommand, handle_data_event, handle_key};
    use crate::app::{
        AppState, AppView, LogInputMode, LogSource, Overlay, Panel, PodDetailSection, PodSortMode,
    };
    use crate::config::Config;
    use crate::data::models::{
        ClusterEvent, ClusterSnapshot, ConditionStatus, ContainerInfo, EventType, HealthScore,
        HealthStatus, IncidentBucket, IncidentSeverity, IncidentTarget, NamespaceSummary,
        NodeConditions, NodeMetric, PodInfo, WorkloadKind, WorkloadSummary,
    };
    use crate::events::{DataEvent, FetchCommand};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::time::Instant;

    fn press(app: &mut AppState, code: KeyCode) -> Option<AppCommand> {
        handle_key(app, KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn theme_picker_previews_applies_and_reverts() {
        let mut app = AppState::new(Config::default());
        app.view = AppView::Timeline;

        press(&mut app, KeyCode::Char('C'));
        assert_eq!(app.overlay, Overlay::ThemePicker);
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.themes.shown(true), app.themes.catalog[1].theme, "preview follows");
        assert_eq!(app.themes.selected, 0, "nothing applied yet");

        press(&mut app, KeyCode::Esc);
        assert_eq!(app.overlay, Overlay::None);
        assert_eq!(app.themes.shown(false), app.themes.catalog[0].theme, "reverted");
        assert_eq!(app.view, AppView::Timeline, "Esc closes the picker, not the view");

        press(&mut app, KeyCode::Char('C'));
        assert_eq!(app.themes.cursor, 0, "opens on the applied theme");
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Enter);
        assert_eq!((app.overlay.clone(), app.themes.selected), (Overlay::None, 1));
    }

    #[test]
    fn theme_key_is_text_inside_inputs() {
        let mut app = AppState::new(Config::default());
        app.overlay = Overlay::NamespaceInput;
        press(&mut app, KeyCode::Char('C'));
        assert_eq!(app.overlay, Overlay::NamespaceInput);
        assert_eq!(app.ns_input, "C");
    }

    #[test]
    fn question_mark_opens_help_from_any_view_and_closes_it() {
        for view in [
            AppView::Dashboard,
            AppView::PodDetail { pod_name: "api".to_string() },
            AppView::NodeDetail { node_name: "node-a".to_string() },
            AppView::Timeline,
            AppView::RightSizing,
        ] {
            let mut app = AppState::new(Config::default());
            app.view = view.clone();
            assert!(press(&mut app, KeyCode::Char('?')).is_none());
            assert_eq!(app.overlay, Overlay::Help, "{view:?}");

            // Keys go to the help screen, not the view underneath.
            assert!(press(&mut app, KeyCode::Char('q')).is_none(), "q closes help, not the app");
            assert_eq!(app.overlay, Overlay::None);
            assert_eq!(app.view, view);
        }
    }

    #[test]
    fn question_mark_is_typed_into_inputs() {
        let mut app = AppState::new(Config::default());
        app.overlay = Overlay::PodFilter;
        let _ = press(&mut app, KeyCode::Char('?'));
        assert_eq!(app.pod_filter, "?");
        assert_eq!(app.overlay, Overlay::PodFilter);

        let mut app = AppState::new(Config::default());
        app.view = AppView::PodDetail { pod_name: "api".to_string() };
        app.log_input_mode = LogInputMode::Search;
        let _ = press(&mut app, KeyCode::Char('?'));
        assert_eq!(app.log_input, "?");
        assert_eq!(app.overlay, Overlay::None);
    }

    #[test]
    fn help_scroll_stops_at_the_recorded_maximum() {
        let mut app = AppState::new(Config::default());
        let _ = press(&mut app, KeyCode::Char('?'));
        app.help_scroll_max.set(3);
        for _ in 0..10 {
            let _ = press(&mut app, KeyCode::Char('j'));
        }
        assert_eq!(app.help_scroll, 3);
        let _ = press(&mut app, KeyCode::Char('k'));
        assert_eq!(app.help_scroll, 2);
    }

    #[test]
    fn namespace_switch_keeps_existing_snapshot_visible_until_refresh() {
        let mut app = AppState::new(Config::default());
        app.snapshot = Some(snapshot_with_events());
        app.overlay = Overlay::NamespaceList;
        app.ns_list = vec![
            NamespaceSummary { name: "default".to_string(), pod_count: 3 },
            NamespaceSummary { name: "payments".to_string(), pod_count: 2 },
        ];
        app.ns_list_cursor = 1;

        let command = handle_key(&mut app, enter_key());

        assert!(matches!(
            command,
            Some(AppCommand::Fetch(FetchCommand::RefreshAll { namespace }))
            if namespace == "payments"
        ));
        assert!(app.snapshot.is_some());
        assert!(app.is_loading);
        assert_eq!(app.config.namespace, "payments");
    }

    #[test]
    fn namespace_picker_marks_namespace_request_as_loading() {
        let mut app = AppState::new(Config::default());

        let _ = handle_key(&mut app, KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));

        assert!(app.is_loading_namespaces);
    }

    #[test]
    fn namespace_picker_clears_stale_namespaces_when_loading() {
        let mut app = AppState::new(Config::default());
        app.ns_list = vec![NamespaceSummary { name: "stale".to_string(), pod_count: 1 }];

        let _ = handle_key(&mut app, KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));

        assert!(app.ns_list.is_empty());
    }

    #[test]
    fn namespace_data_event_clears_namespace_picker_loading_state() {
        let mut app = AppState::new(Config::default());
        app.is_loading_namespaces = true;

        handle_data_event(
            &mut app,
            DataEvent::Namespaces(vec![NamespaceSummary {
                name: "default".to_string(),
                pod_count: 3,
            }]),
        );

        assert!(!app.is_loading_namespaces);
    }

    #[test]
    fn refreshed_snapshot_error_is_promoted_to_status_message() {
        let mut app = AppState::new(Config::default());
        let mut snapshot = snapshot_with_events();
        snapshot.error = Some("Events: forbidden".to_string());

        handle_data_event(&mut app, DataEvent::Refreshed(snapshot));

        assert_eq!(
            app.status_message.as_ref().map(|(msg, _)| msg.as_str()),
            Some("Events: forbidden")
        );
    }

    #[test]
    fn watch_snapshots_do_not_add_history_samples() {
        let mut app = AppState::new(Config::default());
        let pod = pod("api-0", "default");
        let polled =
            snapshot_with_incident_targets(vec![], vec![pod.clone()], vec![], vec![], vec![]);
        let mut watched = polled.clone();
        watched.metrics_sampled = false;
        watched.error = Some("Pods: timed out".to_string());

        handle_data_event(&mut app, DataEvent::Refreshed(polled));
        handle_data_event(&mut app, DataEvent::Refreshed(watched));

        assert_eq!(app.get_pod_memory_history(&pod).map(Vec::len), Some(1));
        assert!(app.status_message.is_none());
        assert!(!app.snapshot.as_ref().unwrap().metrics_sampled);
    }

    #[test]
    fn enter_on_resource_incident_opens_popup_on_the_right_namespace() {
        use crate::data::checks::problem_workload;
        use crate::data::models::ResourceProblem;

        let problem = |namespace: &str| ResourceProblem {
            kind: "Certificate".to_string(),
            name: "tls".to_string(),
            namespace: Some(namespace.to_string()),
            reason: "CertificateNotReady".to_string(),
            severity: IncidentSeverity::Warning,
            message: String::new(),
        };
        let workloads = vec![problem_workload(&problem("a")), problem_workload(&problem("b"))];
        let mut app = AppState::new(Config::default());
        app.snapshot = Some(snapshot_with_incident_targets(
            vec![IncidentTarget::Resource {
                kind: "Certificate".to_string(),
                name: "tls".to_string(),
                namespace: Some("b".to_string()),
            }],
            vec![pod("tls-cleaner", "b")],
            vec![],
            workloads,
            vec![],
        ));
        app.focused_panel = Panel::Events;

        super::handle_incident_enter(&mut app);

        assert_eq!(app.overlay, Overlay::WorkloadPopup);
        assert_eq!(app.workload_cursor, 1);
        assert!(app.incident_focus.is_none());
    }

    #[test]
    fn stale_log_events_are_ignored_after_stream_switch() {
        let mut app = AppState::new(Config::default());
        let stale_stream_id = app.begin_log_stream();
        let active_stream_id = app.begin_log_stream();

        handle_data_event(
            &mut app,
            DataEvent::LogLine { stream_id: stale_stream_id, line: "old container".to_string() },
        );
        handle_data_event(
            &mut app,
            DataEvent::LogLine {
                stream_id: active_stream_id,
                line: "active container".to_string(),
            },
        );

        assert_eq!(
            app.log_buffer.iter().map(String::as_str).collect::<Vec<_>>(),
            vec!["active container"]
        );
    }

    #[test]
    fn w_toggles_workload_popup_on_dashboard() {
        let mut app = AppState::new(Config::default());

        let _ = handle_key(&mut app, KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE));
        assert!(matches!(app.overlay, Overlay::WorkloadPopup));

        let _ = handle_key(&mut app, KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE));
        assert!(matches!(app.overlay, Overlay::None));
    }

    #[test]
    fn s_cycles_pod_sort_mode_and_resets_cursor() {
        let mut app = AppState::new(Config::default());
        app.pod_cursor = 3;

        let _ = handle_key(&mut app, KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
        assert_eq!(app.pod_sort_mode, PodSortMode::Restarts);
        assert_eq!(app.pod_cursor, 0);

        let _ = handle_key(&mut app, KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
        assert_eq!(app.pod_sort_mode, PodSortMode::Cpu);
    }

    #[test]
    fn e_opens_export_prompt_with_cluster_and_namespace_in_default_name() {
        let mut app = AppState::new(Config {
            namespace: "payments".to_string(),
            cluster_name: None,
            resource_group: None,
            refresh_interval_secs: 60,
            node_pool_filter: None,
            ..Config::default()
        });
        let mut snapshot = snapshot_with_events();
        snapshot.context_name = Some("prod-cluster".to_string());
        app.snapshot = Some(snapshot);

        let _ = handle_key(&mut app, KeyEvent::new(KeyCode::Char('E'), KeyModifiers::NONE));

        assert!(matches!(app.overlay, Overlay::ExportInput));
        assert!(app.export_input.ends_with(".csv"));
        assert!(app.export_input.contains("prod-cluster"));
        assert!(app.export_input.contains("payments"));
    }

    #[test]
    fn export_prompt_enter_emits_export_command_with_custom_path() {
        let mut app = AppState::new(Config {
            namespace: "payments".to_string(),
            cluster_name: None,
            resource_group: None,
            refresh_interval_secs: 60,
            node_pool_filter: None,
            ..Config::default()
        });
        let mut snapshot = snapshot_with_events();
        snapshot.context_name = None;
        app.overlay = Overlay::ExportInput;
        app.export_input = "custom-export.csv".to_string();
        app.snapshot = Some(snapshot);

        let command = handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert!(matches!(app.overlay, Overlay::None));
        assert!(app.export_input.is_empty());
        assert!(matches!(
            command,
            Some(AppCommand::Fetch(FetchCommand::ExportPods {
                cluster_name: None,
                namespace,
                path,
            }))
            if namespace == "payments" && path == "custom-export.csv"
        ));
    }

    #[test]
    fn enter_on_selected_pod_incident_opens_pod_detail_and_logs() {
        let mut app = AppState::new(Config::default());
        app.focused_panel = Panel::Events;
        app.snapshot = Some(snapshot_with_incident_targets(
            vec![IncidentTarget::Pod { pod_name: "api-0".to_string() }],
            vec![pod("api-0", "default")],
            vec![],
            vec![],
            vec![],
        ));

        let command = handle_key(&mut app, enter_key());

        assert!(matches!(app.view, AppView::PodDetail { ref pod_name } if pod_name == "api-0"));
        assert!(matches!(
            command,
            Some(AppCommand::Fetch(FetchCommand::StartLogStream {
                stream_id,
                pod,
                namespace,
                container,
                previous,
            }))
            if stream_id == app.log_stream_id
                && pod == "api-0"
                && namespace == "default"
                && container.as_deref() == Some("app")
                && !previous
        ));
    }

    #[test]
    fn enter_on_selected_node_incident_opens_node_detail() {
        let mut app = AppState::new(Config::default());
        app.focused_panel = Panel::Events;
        app.snapshot = Some(snapshot_with_incident_targets(
            vec![IncidentTarget::Node { node_name: "node-a".to_string() }],
            vec![],
            vec![node("node-a", false)],
            vec![],
            vec![],
        ));

        let command = handle_key(&mut app, enter_key());

        assert!(matches!(app.view, AppView::NodeDetail { ref node_name } if node_name == "node-a"));
        assert!(command.is_none());
    }

    #[test]
    fn enter_on_selected_workload_incident_opens_matching_workload_popup() {
        let mut app = AppState::new(Config::default());
        app.focused_panel = Panel::Events;
        app.snapshot = Some(snapshot_with_incident_targets(
            vec![IncidentTarget::Workload {
                kind: "ReplicaSet".to_string(),
                name: "api-7f9c".to_string(),
            }],
            vec![],
            vec![],
            vec![workload(
                WorkloadKind::Deployment,
                "api",
                vec![
                    ("Deployment".to_string(), "api".to_string()),
                    ("ReplicaSet".to_string(), "api-7f9c".to_string()),
                ],
            )],
            vec![],
        ));

        let command = handle_key(&mut app, enter_key());

        assert!(matches!(app.overlay, Overlay::WorkloadPopup));
        assert_eq!(app.workload_cursor, 0);
        assert!(command.is_none());
    }

    #[test]
    fn pod_detail_tab_cycles_sections() {
        let mut app = AppState::new(Config::default());
        app.view = AppView::PodDetail { pod_name: "api".to_string() };
        app.snapshot = Some(snapshot_with_incident_targets(
            vec![],
            vec![pod("api", "default")],
            vec![],
            vec![],
            vec![],
        ));

        let _ = handle_key(&mut app, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.pod_detail_section, PodDetailSection::Events);

        let _ = handle_key(&mut app, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.pod_detail_section, PodDetailSection::Logs);

        let _ = handle_key(&mut app, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.pod_detail_section, PodDetailSection::Overview);
    }

    #[test]
    fn pod_detail_esc_returns_to_dashboard_and_stops_logs() {
        let mut app = AppState::new(Config::default());
        app.view = AppView::PodDetail { pod_name: "api".to_string() };
        let command = handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(app.view, AppView::Dashboard));
        assert!(matches!(command, Some(AppCommand::Fetch(FetchCommand::StopLogStream))));
    }

    #[test]
    fn pod_detail_j_k_scroll_and_disable_follow() {
        let mut app = AppState::new(Config::default());
        app.view = AppView::PodDetail { pod_name: "api".to_string() };
        app.pod_detail_section = PodDetailSection::Logs;
        app.log_buffer.push_back("line1".to_string());
        app.log_buffer.push_back("line2".to_string());
        app.log_follow = true;
        app.detail_scroll = 0;

        let _ = handle_key(&mut app, KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        assert_eq!(app.detail_scroll, 1);
        assert!(!app.log_follow);

        let _ = handle_key(&mut app, KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
        assert_eq!(app.detail_scroll, 0);
    }

    #[test]
    fn pod_detail_f_toggles_log_follow() {
        let mut app = AppState::new(Config::default());
        app.view = AppView::PodDetail { pod_name: "api".to_string() };
        app.log_buffer.push_back("a".to_string());
        app.log_buffer.push_back("b".to_string());
        app.detail_scroll = 0;
        app.log_follow = false;
        app.pod_detail_section = PodDetailSection::Logs;

        let _ = handle_key(&mut app, KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE));
        assert!(app.log_follow);
        assert_eq!(app.detail_scroll, 1);

        let _ = handle_key(&mut app, KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE));
        assert!(!app.log_follow);
    }

    #[test]
    fn pod_detail_p_requests_previous_logs_for_selected_container() {
        let mut app = AppState::new(Config::default());
        app.snapshot = Some(snapshot_with_incident_targets(
            vec![],
            vec![pod("api", "default")],
            vec![],
            vec![],
            vec![],
        ));
        app.enter_pod_detail("api".to_string());
        app.pod_detail_section = PodDetailSection::Logs;

        let command = handle_key(&mut app, KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE));

        assert_eq!(app.log_source, LogSource::Previous);
        assert!(matches!(
            command,
            Some(AppCommand::Fetch(FetchCommand::StartLogStream {
                pod,
                container,
                previous: true,
                ..
            })) if pod == "api" && container.as_deref() == Some("app")
        ));
    }

    #[test]
    fn pod_detail_search_filters_live_as_query_is_typed() {
        let mut app = AppState::new(Config::default());
        app.view = AppView::PodDetail { pod_name: "api".to_string() };
        app.pod_detail_section = PodDetailSection::Logs;
        app.log_buffer.push_back("INFO ready".to_string());
        app.log_buffer.push_back("ERROR failed".to_string());

        let _ = handle_key(&mut app, KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        for character in "error".chars() {
            let _ =
                handle_key(&mut app, KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE));
        }

        assert_eq!(app.log_input_mode, LogInputMode::Search);
        assert_eq!(app.filtered_log_lines(), vec!["ERROR failed"]);
    }

    #[test]
    fn pod_detail_log_export_emits_buffer_snapshot() {
        let mut app = AppState::new(Config::default());
        app.view = AppView::PodDetail { pod_name: "api".to_string() };
        app.pod_detail_section = PodDetailSection::Logs;
        app.log_buffer.push_back("first".to_string());
        app.log_buffer.push_back("second".to_string());
        app.log_input_mode = LogInputMode::Export;
        app.log_input = "api.log".to_string();

        let command = handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert!(matches!(
            command,
            Some(AppCommand::Fetch(FetchCommand::ExportLogs { path, lines }))
                if path == "api.log" && lines == vec!["first", "second"]
        ));
    }

    #[test]
    fn node_detail_esc_returns_to_dashboard() {
        let mut app = AppState::new(Config::default());
        app.view = AppView::NodeDetail { node_name: "node-a".to_string() };
        let _ = handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(app.view, AppView::Dashboard));
    }

    #[test]
    fn pod_filter_overlay_typing_and_backspace() {
        let mut app = AppState::new(Config::default());
        app.overlay = Overlay::PodFilter;

        let _ = handle_key(&mut app, KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        assert_eq!(app.pod_filter, "a");
        assert_eq!(app.pod_cursor, 0);

        let _ = handle_key(&mut app, KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE));
        assert_eq!(app.pod_filter, "ab");

        let _ = handle_key(&mut app, KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(app.pod_filter, "a");
        assert_eq!(app.pod_cursor, 0);
    }

    #[test]
    fn esc_with_connection_issue_quits() {
        let mut app = AppState::new(Config::default());
        app.connection_issue = Some(crate::data::models::ConnectionIssue {
            kind: crate::data::models::ConnectionIssueKind::NoContext,
            namespace: None,
            detail: "no context".to_string(),
        });

        let command = handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(command, Some(AppCommand::Quit)));
    }

    fn enter_key() -> KeyEvent {
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)
    }

    fn snapshot_with_events() -> ClusterSnapshot {
        snapshot_with_incident_targets(
            vec![IncidentTarget::Pod { pod_name: "api-0".to_string() }],
            vec![],
            vec![],
            vec![],
            vec![ClusterEvent {
                namespace: "default".to_string(),
                kind: "Pod".to_string(),
                name: "api-0".to_string(),
                reason: "Started".to_string(),
                message: "Container started".to_string(),
                event_type: EventType::Normal,
                count: 1,
                timestamp: "2026-03-09T10:00:00Z".to_string(),
            }],
        )
    }

    fn snapshot_with_incident_targets(
        incident_targets: Vec<IncidentTarget>,
        pods: Vec<PodInfo>,
        nodes: Vec<NodeMetric>,
        workloads: Vec<WorkloadSummary>,
        events: Vec<ClusterEvent>,
    ) -> ClusterSnapshot {
        ClusterSnapshot {
            nodes,
            workloads,
            pods,
            events,
            incident_buckets: vec![IncidentBucket {
                reason: "CrashLoopBackOff".to_string(),
                severity: IncidentSeverity::Critical,
                occurrences: 1,
                targets: incident_targets,
                affected_resources: vec!["Pod/api-0".to_string()],
                latest_timestamp: "2026-03-09T10:00:00Z".to_string(),
                sample_message: Some("Container started".to_string()),
            }],
            health: HealthScore {
                score: 100,
                grade: 'A',
                critical_nodes: 0,
                critical_pods: 0,
                total_restarts: 0,
            },
            fetched_at: Instant::now(),
            error: None,
            context_name: Some("test".to_string()),
            coverage: Default::default(),
            resource_problems: vec![],
            metrics_sampled: true,
        }
    }

    fn pod(name: &str, namespace: &str) -> PodInfo {
        PodInfo {
            uid: format!("{namespace}-{name}-uid"),
            name: name.to_string(),
            namespace: namespace.to_string(),
            phase: "Running".to_string(),
            restarts: 0,
            age: "1m".to_string(),
            cpu_millicores: 0,
            cpu_request_millicores: 0,
            cpu_limit_millicores: 0,
            memory_mb: 0,
            memory_request_mb: 0,
            memory_limit_mb: 0,
            memory_request_pct: 0,
            memory_pct: 0,
            cpu_request_pct: 0,
            cpu_pct: 0,
            status: HealthStatus::Healthy,
            ready_containers: 1,
            total_containers: 1,
            is_ready: true,
            crash_looping: false,
            oom_killed: false,
            init_containers: vec![],
            sidecar_containers: vec![],
            owner: None,
            metrics_available: true,
            running_limits: Default::default(),
            node_name: None,
            status_reason: None,
            containers: vec![ContainerInfo {
                name: "app".to_string(),
                ready: true,
                restart_count: 0,
                state: "Running".to_string(),
                last_termination_reason: None,
                last_exit_code: None,
                memory_limit_mb: 0,
                started: true,
            }],
        }
    }

    fn node(name: &str, ready: bool) -> NodeMetric {
        NodeMetric {
            name: name.to_string(),
            cpu_millicores: 0,
            memory_mb: 0,
            memory_total_mb: 0,
            memory_pct: 0,
            cpu_pct: 0,
            status: HealthStatus::Healthy,
            cpu_capacity: 0,
            memory_capacity_mb: 0,
            unhealthy_conditions: 0,
            ready,
            conditions: NodeConditions {
                ready: if ready { ConditionStatus::True } else { ConditionStatus::False },
                memory_pressure: ConditionStatus::False,
                disk_pressure: ConditionStatus::False,
                pid_pressure: ConditionStatus::False,
                network_unavailable: ConditionStatus::False,
            },
            cordoned: false,
            draining: false,
            node_info: None,
        }
    }

    fn workload(
        kind: WorkloadKind,
        name: &str,
        related_event_targets: Vec<(String, String)>,
    ) -> WorkloadSummary {
        WorkloadSummary {
            kind,
            name: name.to_string(),
            namespace: "default".to_string(),
            summary: "ready 1/1  avail 1".to_string(),
            details: vec![("Rollout".to_string(), "steady".to_string())],
            status: HealthStatus::Healthy,
            recent_events: vec![],
            related_event_targets,
        }
    }
}
