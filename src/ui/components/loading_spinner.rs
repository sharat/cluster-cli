use ratatui::{style::Style, text::Span};

use crate::ui::theme;

const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Returns a four-glyph Braille spinner in the theme's spinner gradient.
pub fn spans(frame: usize) -> Vec<Span<'static>> {
    theme::active()
        .spinner
        .into_iter()
        .enumerate()
        .map(|(offset, color)| {
            let glyph = FRAMES[(frame + offset) % FRAMES.len()];
            Span::styled(glyph, Style::default().fg(color))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_returns_a_four_glyph_gradient() {
        assert_eq!(spans(0).len(), 4);
    }
}
