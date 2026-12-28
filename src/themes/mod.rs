//! Theme catalog and selection: built-in themes, custom theme files, imports
//! and dark/light auto-detection.

pub mod builtin;
pub mod contrast;
pub mod detect;
pub mod file;
pub mod import;

use std::fmt;

use crate::config::Config;
use crate::ui::theme::Theme;

/// The default theme: the terminal's own colors.
pub const TERMINAL: &str = "terminal";
/// Not a theme: pick `theme_dark` or `theme_light` from the terminal background.
pub const AUTO: &str = "auto";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Appearance {
    Dark,
    Light,
}

impl fmt::Display for Appearance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(match self {
            Appearance::Dark => "dark",
            Appearance::Light => "light",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Builtin,
    Custom,
}

#[derive(Debug, Clone)]
pub struct NamedTheme {
    pub name: String,
    /// `None` for `terminal`, which follows the terminal.
    pub appearance: Option<Appearance>,
    pub source: Source,
    pub theme: Theme,
}

/// The themes available to this session and which one is in use.
#[derive(Debug, Clone)]
pub struct ThemeState {
    pub catalog: Vec<NamedTheme>,
    /// Index of the applied theme.
    pub selected: usize,
    /// Highlighted row in the picker, previewed while it is open.
    pub cursor: usize,
}

impl Default for ThemeState {
    fn default() -> Self {
        Self { catalog: builtin::themes(), selected: 0, cursor: 0 }
    }
}

impl ThemeState {
    pub fn new(catalog: Vec<NamedTheme>) -> Self {
        Self { catalog, selected: 0, cursor: 0 }
    }

    pub fn find(&self, name: &str) -> Option<usize> {
        self.catalog.iter().position(|entry| entry.name.eq_ignore_ascii_case(name))
    }

    /// The theme to draw with: the previewed one while the picker is open.
    pub fn shown(&self, picking: bool) -> Theme {
        let index = if picking { self.cursor } else { self.selected };
        self.catalog.get(index).map_or_else(Theme::terminal, |entry| entry.theme)
    }
}

/// The built-in themes plus the custom ones in the themes directory, with a
/// warning for each file that could not be used as written.
pub fn load_catalog() -> (Vec<NamedTheme>, Vec<String>) {
    let mut catalog = builtin::themes();
    let (custom, warnings) = file::load_dir(&file::themes_dir());
    catalog.extend(custom);
    (catalog, warnings)
}

/// The theme name the configuration asks for. `detect` is only called for
/// `auto`.
pub fn wanted_name(config: &Config, detect: impl FnOnce() -> Appearance) -> &str {
    if !config.theme.eq_ignore_ascii_case(AUTO) {
        return &config.theme;
    }
    match detect() {
        Appearance::Dark => &config.theme_dark,
        Appearance::Light => &config.theme_light,
    }
}

#[cfg(test)]
mod tests {
    use ratatui::style::Color;

    use super::contrast::{self, Rgb};
    use super::*;

    fn rgb(color: Color) -> Rgb {
        match color {
            Color::Rgb(r, g, b) => (r, g, b),
            other => panic!("RGB themes must only use RGB colors, found {other:?}"),
        }
    }

    #[test]
    fn built_in_themes_meet_the_contrast_minimums() {
        for entry in builtin::themes() {
            if entry.name == TERMINAL {
                continue;
            }
            let t = entry.theme;
            let bg = rgb(t.background);
            let check = |role: &str, fg: Color, on: Rgb, minimum: f64| {
                let ratio = contrast::ratio(rgb(fg), on);
                assert!(ratio >= minimum, "{} {role}: {ratio:.2} is below {minimum}", entry.name);
                ratio
            };

            let text = check("text", t.foreground, bg, contrast::TEXT);
            let mut lowest = f64::MAX;
            let roles = [
                ("muted", t.muted),
                ("accent", t.accent),
                ("highlight", t.highlight),
                ("focused border", t.focused_border),
                ("header", t.header),
                ("critical", t.critical),
                ("warning", t.warning),
                ("elevated", t.elevated),
                ("healthy", t.healthy),
                ("grade good", t.grade_good),
                ("grade fair", t.grade_fair),
                ("grade poor", t.grade_poor),
                ("log error", t.log_error),
                ("log warn", t.log_warn),
            ];
            for (role, color) in roles {
                lowest = lowest.min(check(role, color, bg, contrast::STATUS));
            }
            for color in t.heat.into_iter().chain(t.health) {
                lowest = lowest.min(check("gradient", color, bg, contrast::STATUS));
            }
            let selected =
                check("selection text", t.selection_fg, rgb(t.selection_bg), contrast::TEXT);
            let highlight = check("selection fill", t.selection_bg, bg, contrast::STATUS);
            println!(
                "{:<18} text {text:5.2}  lowest status {lowest:5.2}  selection text {selected:5.2}  selection fill {highlight:5.2}",
                entry.name
            );
        }
    }

    #[test]
    fn catalog_has_terminal_first_and_unique_names() {
        let themes = builtin::themes();
        assert_eq!(themes[0].name, TERMINAL);
        assert_eq!(themes[0].theme, Theme::terminal());
        let names: std::collections::BTreeSet<_> = themes.iter().map(|t| &t.name).collect();
        assert_eq!(names.len(), themes.len());
        assert!(themes.iter().any(|t| t.appearance == Some(Appearance::Light)));
    }

    #[test]
    fn lookup_ignores_case_and_reports_unknown_names() {
        let state = ThemeState::default();
        assert_eq!(state.find("Tokyo-Night"), state.find("tokyo-night"));
        assert!(state.find("tokyo-night").is_some());
        assert_eq!(state.find("no-such-theme"), None);
    }

    #[test]
    fn default_config_uses_the_terminal_theme_without_detecting() {
        let config = Config::default();
        assert_eq!(wanted_name(&config, || panic!("must not query the terminal")), TERMINAL);
    }

    #[test]
    fn auto_picks_the_dark_or_light_theme() {
        let config = Config { theme: "auto".into(), ..Config::default() };
        assert_eq!(wanted_name(&config, || Appearance::Dark), "tokyo-night");
        assert_eq!(wanted_name(&config, || Appearance::Light), "catppuccin-latte");
    }
}
