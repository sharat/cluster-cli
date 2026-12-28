//! Whether the terminal has a dark or a light background, for `theme = "auto"`.

use std::time::Duration;

use terminal_colorsaurus::{QueryOptions, ThemeMode, theme_mode};

use super::Appearance;

/// Upper bound on waiting for an OSC 11 reply. Terminals without support are
/// usually recognized much sooner.
const QUERY_TIMEOUT: Duration = Duration::from_millis(500);

/// Ask the terminal (OSC 11), then `COLORFGBG`, then assume dark.
///
/// Must run before the TUI starts reading input, or the reply would be read as
/// key presses.
pub fn appearance() -> Appearance {
    resolve(query_terminal, std::env::var("COLORFGBG").ok().as_deref())
}

fn query_terminal() -> Option<Appearance> {
    let mut options = QueryOptions::default();
    options.timeout = QUERY_TIMEOUT;
    theme_mode(options).ok().map(|mode| match mode {
        ThemeMode::Dark => Appearance::Dark,
        ThemeMode::Light => Appearance::Light,
    })
}

fn resolve(query: impl FnOnce() -> Option<Appearance>, colorfgbg: Option<&str>) -> Appearance {
    query().or_else(|| colorfgbg.and_then(from_colorfgbg)).unwrap_or(Appearance::Dark)
}

/// `COLORFGBG` is `fg;bg` or `fg;other;bg`, with ANSI color numbers.
fn from_colorfgbg(value: &str) -> Option<Appearance> {
    let (_, background) = value.rsplit_once(';')?;
    match background.parse::<u8>().ok()? {
        0..=6 | 8 => Some(Appearance::Dark),
        7 | 9..=15 => Some(Appearance::Light),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_reply_wins_over_colorfgbg() {
        assert_eq!(resolve(|| Some(Appearance::Light), Some("15;0")), Appearance::Light);
    }

    #[test]
    fn colorfgbg_is_used_when_the_terminal_does_not_answer() {
        assert_eq!(resolve(|| None, Some("0;15")), Appearance::Light);
        assert_eq!(resolve(|| None, Some("15;default;0")), Appearance::Dark);
    }

    #[test]
    fn dark_is_assumed_without_any_information() {
        assert_eq!(resolve(|| None, None), Appearance::Dark);
        assert_eq!(resolve(|| None, Some("15;default")), Appearance::Dark);
        assert_eq!(resolve(|| None, Some("nonsense")), Appearance::Dark);
    }
}
