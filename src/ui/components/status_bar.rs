use ratatui::{Frame, layout::Rect, style::Style, text::Line, widgets::Paragraph};

use crate::app::{AppState, AppView, LogInputMode};
use crate::ui::components::loading_spinner;
use crate::ui::theme;

pub fn render(f: &mut Frame, area: Rect, app: &AppState) {
    let dashboard_help = "[?] Help  [C] Theme  [1] Nodes  [2] Incidents  [3] Pods  [Tab] Panel  [j/k] Nav  [Enter] Drill  [w] Workload  [t] Timeline  [u] Sizing  [D] Delivery  [T] Inc→Timeline  [/] Filter  [s] Sort  [E] Export  [n/N] Namespace  [r] Refresh  [R] Rate  [q] Quit";
    let detail_help = "[?] Help  [C] Theme  [Tab] Section  [j/k] Scroll  [c] Container  [p] Previous  [/] Search  [w] Wrap  [t] Time  [E] Export  [f] Follow  [Esc/q] Back";
    let node_help = "[?] Help  [C] Theme  [j/k] Scroll  [Esc/q] Back";

    // Check if status message is still fresh (< 5s)
    let fresh_error = app.status_message.as_ref().filter(|(_, t)| t.elapsed().as_secs() < 5);

    let (line, style) = match app.log_input_mode {
        LogInputMode::Search => (
            Line::from(format!(" / Search logs: {}█ ", app.log_search)),
            Style::default().fg(theme::active().accent),
        ),
        LogInputMode::Export => (
            Line::from(format!(" Export logs: {}█ ", app.log_input)),
            Style::default().fg(theme::active().accent),
        ),
        LogInputMode::None => {
            if let Some((msg, _)) = fresh_error {
                (Line::from(format!(" ⚠  {msg} ")), Style::default().fg(theme::active().warning))
            } else if app.is_loading {
                let mut spans = loading_spinner::spans(app.loading_animation_frame);
                spans.push(" Loading...".into());
                (Line::from(spans), Style::default())
            } else {
                let timeline_help = "[?] Help  [C] Theme  [j/k] Nav  [s] Sort  [f] Filter Kind  [F] Filter Severity  [c] Clear  [q/Esc] Back";
                let help = match &app.view {
                    AppView::Dashboard => dashboard_help,
                    AppView::PodDetail { .. } => detail_help,
                    AppView::NodeDetail { .. } => node_help,
                    AppView::Timeline => timeline_help,
                    AppView::Delivery if app.delivery.open.is_some() => {
                        "[?] Help  [C] Theme  [j/k] Select  [Enter] Pod  [r] Refresh  [Esc/q] Back"
                    }
                    AppView::Delivery => {
                        "[?] Help  [C] Theme  [Tab] GitOps/Helm  [j/k] Nav  [Enter] Open  [a] Scope  [r] Refresh  [Esc/q] Back"
                    }
                    AppView::RightSizing => {
                        "[?] Help  [C] Theme  [j/k] Scroll  [r] Refresh  [Esc/q] Back"
                    }
                };
                (Line::from(format!(" {help} ")), Style::default())
            }
        }
    };

    f.render_widget(Paragraph::new(line).style(style), area);
}
