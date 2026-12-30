//! Theme picker (`C`): moving the cursor previews a theme on the whole screen.

use ratatui::{
    Frame,
    layout::Rect,
    style::Style,
    text::Line,
    widgets::{Block, Borders, Clear, List, ListItem, ListState},
};

use crate::app::AppState;
use crate::themes::Source;
use crate::ui::theme;

const WIDTH: u16 = 40;

pub fn render(f: &mut Frame, area: Rect, app: &AppState) {
    let themes = &app.themes;
    let width = area.width.min(WIDTH);
    let height = (themes.catalog.len() as u16 + 2).min(area.height);
    // Kept to the right so the previewed screen stays visible.
    let popup =
        Rect::new(area.right().saturating_sub(width), area.y + 1, width, height).intersection(area);
    f.render_widget(Clear, popup);

    let footer =
        if app.no_color { " Colors are off (NO_COLOR) " } else { " [Enter] apply  [Esc] revert " };
    let block = Block::default()
        .title(" Theme ")
        .title_bottom(Line::from(footer))
        .borders(Borders::ALL)
        .border_style(theme::focused_border_style());

    let items: Vec<ListItem> = themes
        .catalog
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let current = if index == themes.selected { "●" } else { " " };
            let appearance = entry.appearance.map_or_else(String::new, |a| a.to_string());
            let custom = if entry.source == Source::Custom { "*" } else { " " };
            ListItem::new(format!("{current} {:<22.22}{custom}{appearance:>6}", entry.name))
                .style(Style::default())
        })
        .collect();
    let list = List::new(items)
        .block(block)
        .highlight_style(theme::selected_style())
        .highlight_symbol("> ");
    let mut state = ListState::default().with_selected(Some(themes.cursor));
    f.render_stateful_widget(list, popup, &mut state);
}
