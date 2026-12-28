//! GitOps and Helm state (`D` from the dashboard).

use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, Paragraph, Row, Table, TableState, Wrap},
};

use crate::app::AppState;
use crate::data::delivery::{Availability, DeliverySnapshot, SourceStatus, severity_name};
use crate::data::models::{ALL_NAMESPACES, IncidentSeverity};
use crate::delivery_state::{DeliveryTab, Item, deploys_elsewhere, items, targets};
use crate::ui::{components, theme};

/// Below this width the revision and app version columns are dropped.
const WIDE: u16 = 110;

/// Rows kept under the pod list for the selected pod's diagnosis.
const DIAGNOSIS_ROWS: u16 = 6;

pub fn render(f: &mut Frame, area: Rect, app: &AppState) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Fill(1), Constraint::Length(1)])
        .split(area);
    render_header(f, chunks[0], app);
    match (&app.delivery.snapshot, app.delivery.opened()) {
        (None, _) => {
            let text = if app.delivery.loading { "  Reading delivery state..." } else { "" };
            f.render_widget(Paragraph::new(text), chunks[1]);
        }
        (Some(snapshot), Some(item)) => render_detail(f, chunks[1], app, snapshot, item),
        (Some(snapshot), None) => render_list(f, chunks[1], app, snapshot),
    }
    components::status_bar::render(f, chunks[2], app);
}

fn render_header(f: &mut Frame, area: Rect, app: &AppState) {
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let tab = |label: &str, active: bool| {
        if active {
            Span::styled(format!("[{label}]"), theme::selected_style())
        } else {
            Span::styled(format!(" {label} "), Style::default().fg(theme::active().muted))
        }
    };
    let scope = app.delivery.scope(&app.config.namespace);
    let scope = if scope == ALL_NAMESPACES { "all".to_string() } else { scope };
    let mut spans = vec![
        Span::styled(" Delivery  ", bold),
        tab("GitOps", app.delivery.tab == DeliveryTab::GitOps),
        tab("Helm", app.delivery.tab == DeliveryTab::Helm),
        Span::raw(format!("  ns:{scope}")),
    ];
    if app.delivery.loading {
        spans.push(Span::styled("  refreshing", Style::default().fg(theme::active().muted)));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn marker(severity: Option<IncidentSeverity>) -> Span<'static> {
    let (icon, color) = match severity {
        Some(severity) => (theme::severity_icon(severity), theme::severity_color(severity)),
        None => ("✓ ", theme::active().healthy),
    };
    Span::styled(icon, Style::default().fg(color).add_modifier(Modifier::BOLD))
}

/// Cluster text is untrusted: keep control characters off the terminal.
fn clean(text: &str) -> String {
    text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

/// What to say about a source that could not be read.
fn placeholder(name: &str, status: Option<&SourceStatus>) -> Option<Line<'static>> {
    let status = status?;
    let detail = clean(status.detail.as_deref().unwrap_or_default());
    let muted = Style::default().fg(theme::active().muted);
    match status.status {
        Availability::Available => None,
        Availability::NotInstalled => {
            Some(Line::styled(format!("  {name}: not installed (no CRDs in this cluster)"), muted))
        }
        Availability::Forbidden => Some(Line::styled(
            format!("  {name}: forbidden by RBAC. {detail}"),
            Style::default().fg(theme::active().warning),
        )),
        Availability::Error => Some(Line::styled(
            format!("  {name}: could not be read. {detail}"),
            Style::default().fg(theme::active().critical),
        )),
    }
}

/// The columns after the marker: kind, name, state, and two extras.
fn cells(item: Item<'_>) -> [String; 5] {
    let id = clean(&format!("{}/{}", item.namespace(), item.name()));
    match item {
        Item::Argo(app) => [
            "Argo app".to_string(),
            id,
            clean(&format!("{} / {}", app.sync, app.health)),
            clean(app.revision.as_deref().unwrap_or("-")),
            String::new(),
        ],
        Item::Flux(flux) => {
            let state = if flux.suspended {
                "Suspended".to_string()
            } else {
                match &flux.reason {
                    Some(reason) if flux.ready != "True" => reason.clone(),
                    _ => format!("Ready={}", flux.ready),
                }
            };
            [
                flux.kind.clone(),
                id,
                clean(&state),
                clean(flux.applied_revision.as_deref().unwrap_or("-")),
                String::new(),
            ]
        }
        Item::Helm(release) => [
            release.revision.to_string(),
            id,
            clean(&format!(
                "{}{}",
                release.status,
                if release.stuck_pending { " (stuck)" } else { "" }
            )),
            clean(&match release.chart.as_str() {
                "unknown" => "unknown".to_string(),
                chart => format!("{chart} {}", release.chart_version),
            }),
            clean(&release.app_version),
        ],
    }
}

fn render_list(f: &mut Frame, area: Rect, app: &AppState, snapshot: &DeliverySnapshot) {
    let tab = app.delivery.tab;
    let notes: Vec<Line> = match tab {
        DeliveryTab::GitOps => [
            placeholder("Argo CD", snapshot.argo_status.as_ref()),
            placeholder("Flux", snapshot.flux_status.as_ref()),
        ]
        .into_iter()
        .flatten()
        .collect(),
        DeliveryTab::Helm => {
            placeholder("Helm", snapshot.helm_status.as_ref()).into_iter().collect()
        }
    };
    let note_height = if notes.is_empty() {
        0
    } else {
        // Long RBAC messages wrap; give each note up to two rows.
        (notes.len() as u16 * 2).min(area.height / 3)
    };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(note_height), Constraint::Fill(1)])
        .split(area);
    f.render_widget(Paragraph::new(notes).wrap(Wrap { trim: false }), chunks[0]);

    let rows = items(snapshot, tab);
    let title = match tab {
        DeliveryTab::GitOps => format!(" Argo CD and Flux ({}) ", rows.len()),
        DeliveryTab::Helm => format!(" Helm releases ({}) ", rows.len()),
    };
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(theme::focused_border_style());
    if rows.is_empty() {
        let text = "  Nothing found in this scope.";
        f.render_widget(Paragraph::new(text).block(block), chunks[1]);
        return;
    }

    let wide = area.width >= WIDE;
    let helm = tab == DeliveryTab::Helm;
    let mut widths = vec![
        Constraint::Length(4),
        Constraint::Length(if helm { 4 } else { 14 }),
        Constraint::Fill(1),
        Constraint::Length(if helm { 22 } else { 21 }),
    ];
    let mut header = vec!["", if helm { "Rev" } else { "Kind" }, "Namespace/Name"];
    header.push(if helm { "Status" } else { "State" });
    if wide {
        widths.push(Constraint::Length(24));
        header.push(if helm { "Chart" } else { "Revision" });
        if helm {
            widths.push(Constraint::Length(14));
            header.push("App version");
        }
    }
    let columns = widths.len();
    let table_rows = rows.iter().enumerate().map(|(index, item)| {
        let selected = index == app.delivery.cursor;
        let gutter =
            Line::from(vec![Span::raw(if selected { ">" } else { " " }), marker(item.severity())]);
        let mut row = vec![Cell::from(gutter)];
        row.extend(cells(*item).into_iter().take(columns - 1).map(Cell::from));
        Row::new(row)
    });
    let table = Table::new(table_rows, widths)
        .header(Row::new(header).style(theme::header_style()))
        .row_highlight_style(theme::selected_style())
        .block(block);
    let mut state = TableState::default().with_selected(Some(app.delivery.cursor));
    f.render_stateful_widget(table, chunks[1], &mut state);
}

/// `label  value` rows about an item, then what is wrong with it.
fn detail_lines(
    app: &AppState,
    snapshot: &DeliverySnapshot,
    item: Item<'_>,
    pods: usize,
) -> Vec<Line<'static>> {
    let mut lines = vec![Line::from(vec![
        Span::raw(" "),
        marker(item.severity()),
        Span::raw(format!(" severity: {}", severity_name(item.severity()))),
    ])];
    let mut field = |label: &str, value: Option<&str>| {
        if let Some(value) = value.filter(|v| !v.is_empty()) {
            lines.push(Line::from(vec![
                Span::styled(format!("  {label:<12}"), Style::default().fg(theme::active().muted)),
                Span::raw(clean(value)),
            ]));
        }
    };
    match item {
        Item::Argo(a) => {
            field("Project", Some(&a.project));
            field("Sync", Some(&a.sync));
            field("Health", Some(&a.health));
            field("Source", a.repo.as_deref());
            field("Path", a.path.as_deref());
            field("Target", a.target_revision.as_deref());
            field("Revision", a.revision.as_deref());
            field("Destination", a.destination_namespace.as_deref());
            field("Operation", a.operation_phase.as_deref());
            field("Message", a.operation_message.as_deref());
            field("Last synced", a.last_synced_at.as_deref());
            if !a.resources.is_empty() {
                lines.push(Line::raw(""));
                lines.push(Line::styled("  Out of sync or unhealthy", theme::header_style()));
                for r in &a.resources {
                    lines.push(Line::raw(clean(&format!(
                        "  - {} {}/{}  {} {}  {}",
                        r.kind,
                        r.namespace,
                        r.name,
                        r.sync.as_deref().unwrap_or(""),
                        r.health.as_deref().unwrap_or(""),
                        r.message.as_deref().unwrap_or(""),
                    ))));
                }
            }
        }
        Item::Flux(i) => {
            field("Ready", Some(&i.ready));
            field("Reason", i.reason.as_deref());
            field("Message", i.message.as_deref());
            field("Source", i.source.as_deref());
            field("Applied", i.applied_revision.as_deref());
            field("Attempted", i.attempted_revision.as_deref());
            field("Suspended", i.suspended.then_some("yes"));
        }
        Item::Helm(r) => {
            field("Status", Some(&r.status));
            field("Revision", Some(&r.revision.to_string()));
            field("Stored", Some(&format!("{} revision(s)", r.history)));
            field("Chart", Some(&format!("{} {}", r.chart, r.chart_version)));
            field("App version", Some(&r.app_version));
            field("Modified", r.last_modified.as_deref());
            field("Stuck", r.stuck_pending.then_some("pending for over 10 minutes"));
        }
    }

    if pods == 0 {
        lines.push(Line::raw(""));
        let note = no_pods_note(app, snapshot, item);
        lines.push(Line::styled(note, Style::default().fg(theme::active().muted)));
    }
    lines
}

fn no_pods_note(app: &AppState, snapshot: &DeliverySnapshot, item: Item<'_>) -> String {
    if matches!(item, Item::Argo(a) if deploys_elsewhere(a)) {
        return "  Deploys to another cluster; its pods are not shown.".to_string();
    }
    let current = app.config.namespace.as_str();
    let elsewhere = targets(snapshot, item)
        .into_iter()
        .find(|t| current != ALL_NAMESPACES && t.namespace != current);
    match elsewhere {
        Some(target) => clean(&format!(
            "  Pods are in namespace {}: switch to it on the dashboard (n) to see them.",
            target.namespace
        )),
        None => "  No pods to diagnose for this item.".to_string(),
    }
}

fn render_detail(
    f: &mut Frame,
    area: Rect,
    app: &AppState,
    snapshot: &DeliverySnapshot,
    item: Item<'_>,
) {
    let pods = app.delivery_pod_findings();
    let title = clean(&format!(" {} {}/{} ", item.kind(), item.namespace(), item.name()));
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(theme::normal_border_style());
    let lines = detail_lines(app, snapshot, item, pods.len());
    // Rows after wrapping; word wrap can need one more than the character count.
    let width = usize::from(area.width.saturating_sub(2).max(1));
    let rows: usize = lines
        .iter()
        .map(|line| match line.width() {
            w if w <= width => 1,
            w => w.div_ceil(width) + 1,
        })
        .sum();
    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    // With pods, the text takes only what it needs and the pods get the rest,
    // at least half the screen's worth of a short list plus its diagnosis.
    let pod_min = if pods.is_empty() {
        0
    } else {
        (pods.len() as u16 + 3 + DIAGNOSIS_ROWS).min(area.height / 2)
    };
    let text_height = if pods.is_empty() {
        area.height
    } else {
        u16::try_from(rows + 2).unwrap_or(u16::MAX).min(area.height - pod_min)
    };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(text_height), Constraint::Fill(1)])
        .split(area);
    let max = rows.saturating_sub(usize::from(chunks[0].height.saturating_sub(2)));
    app.delivery.scroll_max.set(max);
    let scroll = app.delivery.scroll.min(max) as u16;
    let block = if max > 0 { block.title_bottom(" PgUp/PgDn scroll ") } else { block };
    f.render_widget(paragraph.block(block).scroll((scroll, 0)), chunks[0]);

    if pods.is_empty() {
        return;
    }
    let cursor = app.delivery.pod_cursor.min(pods.len() - 1);
    let rows = pods.iter().enumerate().map(|(index, (pod, finding))| {
        let gutter = Line::from(vec![
            Span::raw(if index == cursor { ">" } else { " " }),
            marker(finding.as_ref().map(|f| f.severity)),
        ]);
        let diagnosis = finding.as_ref().map_or(pod.phase.as_str(), |f| f.issue.as_str());
        Row::new(vec![
            Cell::from(gutter),
            Cell::from(clean(&pod.name)),
            Cell::from(clean(diagnosis)),
        ])
    });
    let block = Block::default()
        .title(format!(" {} ({}) ", theme::panel_title("Pods", true).trim(), pods.len()))
        .borders(Borders::ALL)
        .border_style(theme::focused_border_style());
    let inner = block.inner(chunks[1]);
    f.render_widget(block, chunks[1]);
    let parts = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(pods.len() as u16 + 1), Constraint::Fill(1)])
        .split(inner);
    // Leave the diagnosis its rows when the list is long.
    let table_height = parts[0].height.min(inner.height.saturating_sub(DIAGNOSIS_ROWS).max(2));
    let table_area = Rect { height: table_height, ..parts[0] };
    let diagnosis_area =
        Rect { y: inner.y + table_height, height: inner.height - table_height, ..inner };

    let name_width = pods.iter().map(|(pod, _)| pod.name.len()).max().unwrap_or(0) as u16;
    let widths = [
        Constraint::Length(4),
        Constraint::Length(name_width.clamp(8, inner.width / 2)),
        Constraint::Fill(1),
    ];
    let table = Table::new(rows, widths)
        .header(Row::new(["", "Pod", "Diagnosis"]).style(theme::header_style()))
        .row_highlight_style(theme::selected_style());
    let mut state = TableState::default().with_selected(Some(cursor));
    f.render_stateful_widget(table, table_area, &mut state);

    if let Some(finding) = &pods[cursor].1 {
        let lines = vec![
            Line::raw(""),
            Line::raw(clean(&format!(" {}", finding.issue))),
            Line::raw(clean(&format!(" Likely cause: {}", finding.likely_cause))),
            Line::styled(
                clean(&format!(" Next: {}", finding.next_command)),
                Style::default().fg(theme::active().muted),
            ),
        ];
        f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), diagnosis_area);
    }
}

#[cfg(test)]
mod tests;
