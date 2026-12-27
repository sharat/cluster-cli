#![allow(dead_code)]

use std::cell::Cell;

use ratatui::{
    buffer::Buffer,
    style::{Color, Modifier, Style},
    text::{Line, Span},
};

use crate::data::models::{
    GRADE_B_THRESHOLD, GRADE_C_THRESHOLD, HealthStatus, IncidentSeverity, RESOURCE_PRESSURE_PCT,
};

// Every color in the interface comes from the active `Theme`. The default
// `terminal` theme uses the terminal's named colors and default foreground, so
// the user's terminal theme keeps it readable on light and dark backgrounds.
// Color only adds emphasis to information that is also written as text or a
// symbol.

/// The colors of one theme, by role.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Theme {
    /// `Color::Reset` leaves the terminal's own background.
    pub background: Color,
    pub foreground: Color,
    pub muted: Color,
    pub accent: Color,
    /// Secondary accent: cluster name, "no requests" verdicts, event counts.
    pub highlight: Color,
    pub border: Color,
    pub focused_border: Color,
    /// With `Color::Reset` as the background, selections use reverse video.
    pub selection_fg: Color,
    pub selection_bg: Color,
    pub header: Color,
    pub critical: Color,
    pub warning: Color,
    pub elevated: Color,
    pub healthy: Color,
    pub grade_good: Color,
    pub grade_fair: Color,
    pub grade_poor: Color,
    pub log_error: Color,
    pub log_warn: Color,
    /// Resource usage, low to high.
    pub heat: [Color; 5],
    /// Health score bar, poor to good.
    pub health: [Color; 5],
    pub spinner: [Color; 4],
}

impl Theme {
    pub const fn terminal() -> Self {
        Self {
            background: Color::Reset,
            foreground: Color::Reset,
            muted: Color::DarkGray,
            accent: Color::Cyan,
            highlight: Color::Magenta,
            border: Color::DarkGray,
            focused_border: Color::Cyan,
            selection_fg: Color::Reset,
            selection_bg: Color::Reset,
            header: Color::Reset,
            critical: Color::Red,
            warning: Color::Yellow,
            elevated: Color::Cyan,
            healthy: Color::Green,
            grade_good: Color::Green,
            grade_fair: Color::Yellow,
            grade_poor: Color::Red,
            log_error: Color::Red,
            log_warn: Color::Yellow,
            heat: [
                Color::Rgb(61, 214, 208),
                Color::Rgb(115, 226, 122),
                Color::Rgb(244, 208, 63),
                Color::Rgb(255, 159, 67),
                Color::Rgb(255, 99, 72),
            ],
            health: [
                Color::Rgb(220, 38, 38),
                Color::Rgb(249, 115, 22),
                Color::Rgb(234, 179, 8),
                Color::Rgb(132, 204, 22),
                Color::Rgb(22, 163, 74),
            ],
            spinner: [
                Color::Rgb(94, 234, 212),
                Color::Rgb(56, 189, 248),
                Color::Rgb(129, 140, 248),
                Color::Rgb(192, 132, 252),
            ],
        }
    }
}

thread_local! {
    static ACTIVE: Cell<Theme> = const { Cell::new(Theme::terminal()) };
}

/// Set the theme used by the style functions for the frame being drawn.
pub fn set_active(theme: Theme) {
    ACTIVE.set(theme);
}

pub fn active() -> Theme {
    ACTIVE.get()
}

/// Fill the cells a frame left in the terminal's default colors, so an RGB
/// theme never depends on the terminal's own background. Does nothing for the
/// `terminal` theme.
pub fn paint_background(buffer: &mut Buffer) {
    let theme = active();
    if theme.background == Color::Reset {
        return;
    }
    for cell in buffer.content.iter_mut() {
        if cell.bg == Color::Reset {
            cell.set_bg(theme.background);
        }
        if cell.fg == Color::Reset {
            cell.set_fg(theme.foreground);
        }
    }
}

pub fn status_style(status: &HealthStatus) -> Style {
    match status {
        HealthStatus::Critical => {
            Style::default().fg(active().critical).add_modifier(Modifier::BOLD)
        }
        HealthStatus::Warning => Style::default().fg(active().warning),
        HealthStatus::Elevated => Style::default().fg(active().elevated),
        HealthStatus::Healthy => Style::default().fg(active().healthy),
    }
}

/// Single-width status markers, matching the incident queue's severity marks
/// so the meaning does not depend on color.
pub fn status_icon(status: &HealthStatus) -> &'static str {
    match status {
        HealthStatus::Critical => "!!",
        HealthStatus::Warning => "! ",
        HealthStatus::Elevated => "~ ",
        HealthStatus::Healthy => "✓ ",
    }
}

pub fn severity_color(severity: IncidentSeverity) -> Color {
    match severity {
        IncidentSeverity::Critical => active().critical,
        IncidentSeverity::Warning => active().warning,
        IncidentSeverity::Elevated => active().elevated,
    }
}

pub fn severity_icon(severity: IncidentSeverity) -> &'static str {
    match severity {
        IncidentSeverity::Critical => "!!",
        IncidentSeverity::Warning => "! ",
        IncidentSeverity::Elevated => "~ ",
    }
}

pub fn grade_style(grade: char) -> Style {
    let theme = active();
    match grade {
        'A' => Style::default().fg(theme.grade_good).add_modifier(Modifier::BOLD),
        'B' => Style::default().fg(theme.grade_good),
        'C' => Style::default().fg(theme.grade_fair),
        'D' => Style::default().fg(theme.grade_poor),
        _ => Style::default().fg(theme.grade_poor).add_modifier(Modifier::BOLD),
    }
}

/// Remove every color from a rendered frame for no-color mode. Cells drawn
/// with a background color (highlights) become reverse video, so selections
/// stay visible.
pub fn strip_colors(buffer: &mut Buffer) {
    for cell in buffer.content.iter_mut() {
        if cell.bg != Color::Reset {
            cell.modifier.insert(Modifier::REVERSED);
        }
        cell.set_fg(Color::Reset);
        cell.set_bg(Color::Reset);
    }
}

/// Panel title with a text marker on the focused panel, so focus does not
/// rely on the border color alone.
pub fn panel_title(title: &str, focused: bool) -> String {
    if focused { format!(" ▶ {title} ") } else { format!(" {title} ") }
}

pub fn score_bar_color(score: u8) -> Color {
    health_color(score)
}

pub fn focused_border_style() -> Style {
    Style::default().fg(active().focused_border)
}

pub fn normal_border_style() -> Style {
    Style::default().fg(active().border)
}

pub fn header_style() -> Style {
    let style = Style::default().add_modifier(Modifier::BOLD);
    match active().header {
        Color::Reset => style,
        color => style.fg(color),
    }
}

/// The selected row: one uniform highlight over any colored cells. The
/// `terminal` theme uses reverse video of the default colors, which stays
/// visible with any terminal theme and without color.
pub fn selected_style() -> Style {
    let theme = active();
    let style = Style::default().fg(theme.selection_fg).bg(theme.selection_bg);
    if theme.selection_bg == Color::Reset {
        style.add_modifier(Modifier::REVERSED | Modifier::BOLD)
    } else {
        style
    }
}

/// Color a resource-usage cell by raw percentage (used in pod table CPU/Mem columns)
pub fn pct_style(pct: u8) -> Style {
    let theme = active();
    if pct >= RESOURCE_PRESSURE_PCT {
        Style::default().fg(theme.critical).add_modifier(Modifier::BOLD)
    } else if pct >= GRADE_B_THRESHOLD {
        Style::default().fg(theme.warning)
    } else if pct >= GRADE_C_THRESHOLD {
        Style::default().fg(theme.elevated)
    } else {
        Style::default().fg(theme.healthy)
    }
}

pub fn heat_color(pct: u8) -> Color {
    let heat = active().heat;
    match pct {
        0..=30 => heat[0],
        31..=55 => heat[1],
        56..=70 => heat[2],
        71..=84 => heat[3],
        _ => heat[4],
    }
}

/// Score colour, banded by the same thresholds as the letter grade so the bar
/// always matches `grade_style`.
pub fn health_color(score: u8) -> Color {
    let theme = active();
    if score >= GRADE_B_THRESHOLD {
        theme.grade_good
    } else if score >= GRADE_C_THRESHOLD {
        theme.grade_fair
    } else {
        theme.grade_poor
    }
}

/// The color at `step` of `total_steps` along an evenly spaced ramp.
fn ramp_color(ramp: [Color; 5], step: usize, total_steps: usize) -> Color {
    let scaled = step as f32 / (total_steps.max(2) - 1) as f32 * (ramp.len() - 1) as f32;
    let segment = (scaled.floor() as usize).min(ramp.len() - 2);
    let local = scaled - segment as f32;
    let (Color::Rgb(r1, g1, b1), Color::Rgb(r2, g2, b2)) = (ramp[segment], ramp[segment + 1])
    else {
        return ramp[segment];
    };
    let mix = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * local).round() as u8;
    Color::Rgb(mix(r1, r2), mix(g1, g2), mix(b1, b2))
}

pub fn utilization_gradient_color(step: usize, total_steps: usize) -> Color {
    let heat = active().heat;
    if total_steps <= 1 {
        return heat[0];
    }
    ramp_color(heat, step, total_steps)
}

pub fn health_gradient_color(step: usize, total_steps: usize) -> Color {
    if total_steps <= 1 {
        return health_color(100);
    }
    ramp_color(active().health, step, total_steps)
}

pub fn muted_style() -> Style {
    Style::default().fg(active().muted)
}

pub fn gradient_bar(pct: u8, width: usize) -> Line<'static> {
    // Use saturating multiplication to prevent overflow
    let filled = ((pct as usize).saturating_mul(width) / 100).min(width);
    let mut spans = Vec::with_capacity(width + 2);
    spans.push(Span::styled("[", muted_style()));

    for idx in 0..width {
        let span = if idx < filled {
            Span::styled("█", Style::default().fg(utilization_gradient_color(idx, width)))
        } else {
            Span::styled("░", muted_style())
        };
        spans.push(span);
    }

    spans.push(Span::styled("]", muted_style()));
    Line::from(spans)
}

pub fn health_bar(score: u8, width: usize) -> Line<'static> {
    let filled = ((score as usize).saturating_mul(width) / 100).min(width);
    let mut spans = Vec::with_capacity(width + 2);
    spans.push(Span::styled("[", muted_style()));

    for idx in 0..width {
        let span = if idx < filled {
            Span::styled("█", Style::default().fg(health_gradient_color(idx, width)))
        } else {
            Span::styled("░", muted_style())
        };
        spans.push(span);
    }

    spans.push(Span::styled("]", muted_style()));
    Line::from(spans)
}

pub fn sparkline(history: Option<&Vec<u8>>, width: usize) -> Line<'static> {
    let Some(samples) = history else {
        return placeholder_sparkline(width);
    };

    if samples.is_empty() {
        return placeholder_sparkline(width);
    }

    let glyphs = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let start = samples.len().saturating_sub(width);
    let visible = &samples[start..];
    let mut spans = Vec::with_capacity(width);

    // Pre-calculate padding needed for O(n) instead of O(n²)
    let padding_needed = width.saturating_sub(visible.len());
    for _ in 0..padding_needed {
        spans.push(Span::styled("·", muted_style()));
    }

    for &pct in visible {
        let glyph_index = ((pct as usize * (glyphs.len() - 1)) / 100).min(glyphs.len() - 1);
        spans.push(Span::styled(
            glyphs[glyph_index].to_string(),
            Style::default().fg(heat_color(pct)),
        ));
    }

    Line::from(spans)
}

fn placeholder_sparkline(width: usize) -> Line<'static> {
    Line::from(vec![Span::styled("·".repeat(width), muted_style())])
}

pub fn log_level_style(line: &str) -> Style {
    let line_upper = line.to_uppercase();
    if line_upper.contains("ERROR")
        || line_upper.contains("FATAL")
        || line_upper.contains("CRITICAL")
    {
        Style::default().fg(active().log_error)
    } else if line_upper.contains("WARN") {
        Style::default().fg(active().log_warn)
    } else {
        Style::default()
    }
}

#[cfg(test)]
mod tests {
    use ratatui::{buffer::Buffer, layout::Rect};

    use super::*;

    #[test]
    fn strip_colors_keeps_highlights_as_reverse_video() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 2, 1));
        buffer[(0, 0)].set_symbol("a").set_fg(Color::Red);
        buffer[(1, 0)].set_symbol("b").set_fg(Color::Green).set_bg(Color::DarkGray);

        strip_colors(&mut buffer);

        for x in 0..2 {
            assert_eq!((buffer[(x, 0)].fg, buffer[(x, 0)].bg), (Color::Reset, Color::Reset));
        }
        assert!(!buffer[(0, 0)].modifier.contains(Modifier::REVERSED));
        assert!(buffer[(1, 0)].modifier.contains(Modifier::REVERSED));
        assert_eq!(buffer[(1, 0)].symbol(), "b");
    }

    #[test]
    fn selection_is_one_uniform_highlight_over_colored_cells() {
        let cell = Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD);
        let selected = cell.patch(selected_style());
        assert_eq!((selected.fg, selected.bg), (Some(Color::Reset), Some(Color::Reset)));
        assert!(selected.add_modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn focused_panels_are_marked_in_text() {
        assert_eq!(panel_title("Pods (3)", true), " ▶ Pods (3) ");
        assert_eq!(panel_title("Pods (3)", false), " Pods (3) ");
    }

    #[test]
    fn status_icons_are_single_width_and_distinct() {
        let icons = [
            HealthStatus::Critical,
            HealthStatus::Warning,
            HealthStatus::Elevated,
            HealthStatus::Healthy,
        ]
        .map(|status| status_icon(&status));
        assert!(icons.iter().all(|icon| Span::raw(*icon).width() == 2), "{icons:?}");
        assert!(!icons.iter().any(|icon| icon.contains('⚡')), "⚡ marks timeline precursors");
    }
}
