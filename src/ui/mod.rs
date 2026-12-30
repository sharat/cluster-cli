pub mod components;
pub mod format;
pub mod theme;
pub mod views;

use ratatui::Frame;

use crate::app::{AppState, AppView};

pub fn render(f: &mut Frame, app: &mut AppState) {
    let picking = app.overlay == crate::app::Overlay::ThemePicker;
    // No-color mode wins over any theme.
    theme::set_active(if app.no_color {
        theme::Theme::terminal()
    } else {
        app.themes.shown(picking)
    });
    let area = f.area();
    // Clone view to avoid borrowing app while passing it to render functions
    let view = app.view.clone();
    match view {
        AppView::Dashboard => views::dashboard::render(f, area, app),
        AppView::PodDetail { .. } => views::pod_detail::render(f, area, app),
        AppView::NodeDetail { .. } => views::node_detail::render(f, area, app),
        AppView::Timeline => views::timeline::render(f, area, app),
        AppView::RightSizing => views::rightsizing::render(f, area, app),
        AppView::Delivery => views::delivery::render(f, area, app),
    }
    if app.overlay == crate::app::Overlay::Help {
        components::help::render(f, area, app);
    }
    if picking {
        components::theme_picker::render(f, area, app);
    }
    theme::paint_background(f.buffer_mut());
    if app.no_color {
        theme::strip_colors(f.buffer_mut());
    }
}

#[cfg(test)]
mod tests {
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer, style::Color};

    use super::{render, theme};
    use crate::app::AppState;
    use crate::config::Config;

    fn frame(app: &mut AppState) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal.draw(|f| render(f, app)).unwrap();
        terminal.backend().buffer().clone()
    }

    fn app_with_theme(name: &str) -> AppState {
        let mut app = AppState::new(Config::default());
        app.themes.selected = app.themes.find(name).unwrap();
        app
    }

    #[test]
    fn themed_frames_paint_every_cell() {
        let mut app = app_with_theme("catppuccin-latte");
        let buffer = frame(&mut app);

        let theme = app.themes.shown(false);
        assert!(buffer.content.iter().all(|c| c.bg != Color::Reset && c.fg != Color::Reset));
        assert!(buffer.content.iter().any(|c| c.bg == theme.background));
    }

    #[test]
    fn terminal_theme_leaves_the_background_alone() {
        let buffer = frame(&mut app_with_theme("terminal"));
        assert!(buffer.content.iter().all(|c| c.bg == Color::Reset));
        theme::set_active(theme::Theme::terminal());
    }

    #[test]
    fn no_color_wins_over_the_theme() {
        let mut app = app_with_theme("dracula");
        app.no_color = true;
        let buffer = frame(&mut app);
        assert!(buffer.content.iter().all(|c| c.fg == Color::Reset && c.bg == Color::Reset));
        let mut plain = app_with_theme("terminal");
        plain.no_color = true;
        // Styles only: the header clock can tick between the two frames.
        let styles = |b: &Buffer| b.content.iter().map(|c| c.style()).collect::<Vec<_>>();
        assert_eq!(styles(&buffer), styles(&frame(&mut plain)));
    }
}
