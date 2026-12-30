//! Built-in themes. `terminal` is the default and uses the terminal's own
//! colors; the others are mapped from permissively licensed palettes, credited
//! in `THEMES.md`. A few accents on light backgrounds are darkened from the
//! original palette so they stay readable.

use ratatui::style::Color;

use super::{Appearance, NamedTheme, Source, contrast};
use crate::ui::theme::Theme;

struct Palette {
    name: &'static str,
    appearance: Appearance,
    background: u32,
    foreground: u32,
    muted: u32,
    accent: u32,
    red: u32,
    orange: u32,
    yellow: u32,
    cyan: u32,
    green: u32,
    magenta: u32,
}

macro_rules! palettes {
    ($($name:literal $appearance:ident $bg:literal $fg:literal $muted:literal $accent:literal
       $red:literal $orange:literal $yellow:literal $cyan:literal $green:literal $magenta:literal;)*) => {
        const PALETTES: &[Palette] = &[$(Palette {
            name: $name,
            appearance: Appearance::$appearance,
            background: $bg,
            foreground: $fg,
            muted: $muted,
            accent: $accent,
            red: $red,
            orange: $orange,
            yellow: $yellow,
            cyan: $cyan,
            green: $green,
            magenta: $magenta,
        }),*];
    };
}

// name, appearance, background, foreground, muted, accent,
// red, orange, yellow, cyan, green, magenta
palettes! {
    "dracula" Dark 0x282a36 0xf8f8f2 0x6272a4 0xbd93f9
        0xff5555 0xffb86c 0xf1fa8c 0x8be9fd 0x50fa7b 0xff79c6;
    "nord" Dark 0x2e3440 0xd8dee9 0x81a1c1 0x88c0d0
        0xbf616a 0xd08770 0xebcb8b 0x88c0d0 0xa3be8c 0xb48ead;
    "catppuccin-mocha" Dark 0x1e1e2e 0xcdd6f4 0x7f849c 0x89b4fa
        0xf38ba8 0xfab387 0xf9e2af 0x94e2d5 0xa6e3a1 0xcba6f7;
    "catppuccin-latte" Light 0xeff1f5 0x4c4f69 0x7c7f93 0x1e66f5
        0xd20f39 0xea5c0a 0xc07a19 0x179299 0x3f9d2a 0x8839ef;
    "tokyo-night" Dark 0x1a1b26 0xc0caf5 0x5e678f 0x7aa2f7
        0xf7768e 0xff9e64 0xe0af68 0x7dcfff 0x9ece6a 0xbb9af7;
    "gruvbox-dark" Dark 0x282828 0xebdbb2 0x928374 0x83a598
        0xfb4934 0xfe8019 0xfabd2f 0x8ec07c 0xb8bb26 0xd3869b;
    "gruvbox-light" Light 0xfbf1c7 0x3c3836 0x7c6f64 0x076678
        0x9d0006 0xaf3a03 0xb57614 0x427b58 0x79740e 0x8f3f71;
    "solarized-dark" Dark 0x002b36 0x839496 0x657b83 0x268bd2
        0xdc322f 0xcb4b16 0xb58900 0x2aa198 0x859900 0xd33682;
    "solarized-light" Light 0xfdf6e3 0x586e75 0x657b83 0x268bd2
        0xdc322f 0xcb4b16 0xb18600 0x299c93 0x829600 0xd33682;
    "one-dark" Dark 0x282c34 0xabb2bf 0x7f848e 0x61afef
        0xe06c75 0xd19a66 0xe5c07b 0x56b6c2 0x98c379 0xc678dd;
    "rose-pine" Dark 0x191724 0xe0def4 0x908caa 0xc4a7e7
        0xeb6f92 0xebbcba 0xf6c177 0x9ccfd8 0x31748f 0xc4a7e7;
    "rose-pine-dawn" Light 0xfaf4ed 0x575279 0x797593 0x907aa9
        0xb4637a 0xc47673 0xbe7f2a 0x56949f 0x286983 0x907aa9;
}

fn rgb(hex: u32) -> contrast::Rgb {
    ((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

fn color(hex: u32) -> Color {
    let (r, g, b) = rgb(hex);
    Color::Rgb(r, g, b)
}

fn theme(p: &Palette) -> Theme {
    // Selected rows are filled with the accent. Text on it is the background
    // color when that reads well enough, otherwise black or white.
    let selection_text = if contrast::ratio(rgb(p.background), rgb(p.accent)) >= contrast::TEXT {
        color(p.background)
    } else {
        let (r, g, b) = contrast::black_or_white(rgb(p.accent));
        Color::Rgb(r, g, b)
    };
    Theme {
        background: color(p.background),
        foreground: color(p.foreground),
        muted: color(p.muted),
        accent: color(p.accent),
        highlight: color(p.magenta),
        border: color(p.muted),
        focused_border: color(p.accent),
        selection_fg: selection_text,
        selection_bg: color(p.accent),
        header: color(p.accent),
        critical: color(p.red),
        warning: color(p.yellow),
        elevated: color(p.cyan),
        healthy: color(p.green),
        grade_good: color(p.green),
        grade_fair: color(p.yellow),
        grade_poor: color(p.red),
        log_error: color(p.red),
        log_warn: color(p.yellow),
        heat: [p.cyan, p.green, p.yellow, p.orange, p.red].map(color),
        health: [p.red, p.orange, p.yellow, p.green, p.green].map(color),
        spinner: [p.cyan, p.accent, p.accent, p.magenta].map(color),
    }
}

/// Every built-in theme, `terminal` first.
pub fn themes() -> Vec<NamedTheme> {
    let terminal = NamedTheme {
        name: super::TERMINAL.to_string(),
        appearance: None,
        source: Source::Builtin,
        theme: Theme::terminal(),
    };
    std::iter::once(terminal)
        .chain(PALETTES.iter().map(|palette| NamedTheme {
            name: palette.name.to_string(),
            appearance: Some(palette.appearance),
            source: Source::Builtin,
            theme: theme(palette),
        }))
        .collect()
}
