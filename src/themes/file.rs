//! Custom theme files: `<config dir>/themes/*.toml`. The schema is documented
//! in `docs/configuration.md`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use ratatui::style::Color;
use serde::{Deserialize, Serialize};

use super::{Appearance, NamedTheme, Source, contrast, contrast::Rgb};
use crate::config::Config;
use crate::ui::theme::Theme;

pub fn themes_dir() -> PathBuf {
    Config::dir_path().join("themes")
}

/// Contents of a theme file. Only `background` and `foreground` are required;
/// other roles are derived from them.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ThemeSpec {
    pub name: Option<String>,
    /// `dark` or `light`; inferred from the background when absent.
    pub appearance: Option<String>,
    pub background: Option<String>,
    pub foreground: Option<String>,
    pub muted: Option<String>,
    pub accent: Option<String>,
    pub highlight: Option<String>,
    pub border: Option<String>,
    pub focused_border: Option<String>,
    pub selection_fg: Option<String>,
    pub selection_bg: Option<String>,
    pub header: Option<String>,
    pub critical: Option<String>,
    pub warning: Option<String>,
    pub elevated: Option<String>,
    pub healthy: Option<String>,
    pub grade_good: Option<String>,
    pub grade_fair: Option<String>,
    pub grade_poor: Option<String>,
    pub log_error: Option<String>,
    pub log_warn: Option<String>,
    /// Usage gradient, low to high.
    pub heat: Option<[String; 5]>,
    /// Health score gradient, poor to good.
    pub health: Option<[String; 5]>,
    pub spinner: Option<[String; 4]>,
}

/// Parse `#rrggbb` (the `#` is optional).
pub fn parse_hex(value: &str) -> Result<Rgb> {
    let hex = value.trim().trim_start_matches('#');
    if hex.len() != 6 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("{value:?} is not a #rrggbb color");
    }
    let channel = |at: usize| u8::from_str_radix(&hex[at..at + 2], 16);
    Ok((channel(0)?, channel(2)?, channel(4)?))
}

pub fn to_hex((r, g, b): Rgb) -> String {
    format!("#{r:02x}{g:02x}{b:02x}")
}

/// A theme's colors before they become ratatui styles.
#[derive(Debug, Clone, Copy)]
pub struct Roles {
    pub background: Rgb,
    pub foreground: Rgb,
    pub muted: Rgb,
    pub accent: Rgb,
    pub highlight: Rgb,
    pub border: Rgb,
    pub focused_border: Rgb,
    pub selection_fg: Rgb,
    pub selection_bg: Rgb,
    pub header: Rgb,
    pub critical: Rgb,
    pub warning: Rgb,
    pub elevated: Rgb,
    pub healthy: Rgb,
    pub grade_good: Rgb,
    pub grade_fair: Rgb,
    pub grade_poor: Rgb,
    pub log_error: Rgb,
    pub log_warn: Rgb,
    pub heat: [Rgb; 5],
    pub health: [Rgb; 5],
    pub spinner: [Rgb; 4],
}

impl Roles {
    /// Resolve a spec, deriving the roles it leaves out.
    pub fn from_spec(spec: &ThemeSpec) -> Result<Self> {
        let required = |value: &Option<String>, key: &str| {
            parse_hex(value.as_deref().with_context(|| format!("`{key}` is required"))?)
        };
        let background = required(&spec.background, "background")?;
        let foreground = required(&spec.foreground, "foreground")?;
        let or = |value: &Option<String>, fallback: Rgb| -> Result<Rgb> {
            value.as_deref().map_or(Ok(fallback), parse_hex)
        };

        let muted = or(&spec.muted, foreground)?;
        let accent = or(&spec.accent, foreground)?;
        let critical = or(&spec.critical, foreground)?;
        let warning = or(&spec.warning, foreground)?;
        let elevated = or(&spec.elevated, foreground)?;
        let healthy = or(&spec.healthy, foreground)?;
        let highlight = or(&spec.highlight, accent)?;

        fn gradient<const N: usize>(
            value: &Option<[String; N]>,
            fallback: [Rgb; N],
        ) -> Result<[Rgb; N]> {
            let Some(stops) = value else { return Ok(fallback) };
            let mut colors = fallback;
            for (color, stop) in colors.iter_mut().zip(stops) {
                *color = parse_hex(stop)?;
            }
            Ok(colors)
        }

        Ok(Self {
            background,
            foreground,
            muted,
            accent,
            highlight,
            border: or(&spec.border, muted)?,
            focused_border: or(&spec.focused_border, accent)?,
            selection_fg: or(&spec.selection_fg, background)?,
            selection_bg: or(&spec.selection_bg, foreground)?,
            header: or(&spec.header, accent)?,
            critical,
            warning,
            elevated,
            healthy,
            grade_good: or(&spec.grade_good, healthy)?,
            grade_fair: or(&spec.grade_fair, warning)?,
            grade_poor: or(&spec.grade_poor, critical)?,
            log_error: or(&spec.log_error, critical)?,
            log_warn: or(&spec.log_warn, warning)?,
            heat: gradient(&spec.heat, [elevated, healthy, warning, warning, critical])?,
            health: gradient(&spec.health, [critical, warning, warning, healthy, healthy])?,
            spinner: gradient(&spec.spinner, [elevated, accent, accent, highlight])?,
        })
    }

    /// Replace colors that would be hard to read, returning a note for each.
    pub fn enforce_contrast(&mut self) -> Vec<String> {
        let mut notes = Vec::new();
        let background = self.background;
        if contrast::ratio(self.foreground, background) < contrast::TEXT {
            let replacement = contrast::black_or_white(background);
            notes.push(format!(
                "foreground {} is hard to read on {}; using {}",
                to_hex(self.foreground),
                to_hex(background),
                to_hex(replacement)
            ));
            self.foreground = replacement;
        }
        let foreground = self.foreground;

        let mut fix = |role: &str, color: &mut Rgb| {
            if contrast::ratio(*color, background) < contrast::STATUS {
                notes.push(format!(
                    "{role} {} is too close to the background; using the foreground",
                    to_hex(*color)
                ));
                *color = foreground;
            }
        };
        fix("muted", &mut self.muted);
        fix("accent", &mut self.accent);
        fix("highlight", &mut self.highlight);
        fix("focused_border", &mut self.focused_border);
        fix("header", &mut self.header);
        fix("critical", &mut self.critical);
        fix("warning", &mut self.warning);
        fix("elevated", &mut self.elevated);
        fix("healthy", &mut self.healthy);
        fix("grade_good", &mut self.grade_good);
        fix("grade_fair", &mut self.grade_fair);
        fix("grade_poor", &mut self.grade_poor);
        fix("log_error", &mut self.log_error);
        fix("log_warn", &mut self.log_warn);
        self.heat.iter_mut().for_each(|color| fix("heat", color));
        self.health.iter_mut().for_each(|color| fix("health", color));
        self.spinner.iter_mut().for_each(|color| fix("spinner", color));

        if contrast::ratio(self.selection_fg, self.selection_bg) < contrast::TEXT
            || contrast::ratio(self.selection_bg, background) < contrast::STATUS
        {
            notes.push(format!(
                "selection {} on {} would not stand out; using reversed foreground and background",
                to_hex(self.selection_fg),
                to_hex(self.selection_bg)
            ));
            self.selection_fg = background;
            self.selection_bg = foreground;
        }
        notes
    }

    pub fn theme(&self) -> Theme {
        let color = |(r, g, b): Rgb| Color::Rgb(r, g, b);
        Theme {
            background: color(self.background),
            foreground: color(self.foreground),
            muted: color(self.muted),
            accent: color(self.accent),
            highlight: color(self.highlight),
            border: color(self.border),
            focused_border: color(self.focused_border),
            selection_fg: color(self.selection_fg),
            selection_bg: color(self.selection_bg),
            header: color(self.header),
            critical: color(self.critical),
            warning: color(self.warning),
            elevated: color(self.elevated),
            healthy: color(self.healthy),
            grade_good: color(self.grade_good),
            grade_fair: color(self.grade_fair),
            grade_poor: color(self.grade_poor),
            log_error: color(self.log_error),
            log_warn: color(self.log_warn),
            heat: self.heat.map(color),
            health: self.health.map(color),
            spinner: self.spinner.map(color),
        }
    }

    /// A spec with every role written out.
    pub fn to_spec(self, name: &str) -> ThemeSpec {
        let some = |color| Some(to_hex(color));
        ThemeSpec {
            name: Some(name.to_string()),
            appearance: Some(appearance_of(self.background).to_string()),
            background: some(self.background),
            foreground: some(self.foreground),
            muted: some(self.muted),
            accent: some(self.accent),
            highlight: some(self.highlight),
            border: some(self.border),
            focused_border: some(self.focused_border),
            selection_fg: some(self.selection_fg),
            selection_bg: some(self.selection_bg),
            header: some(self.header),
            critical: some(self.critical),
            warning: some(self.warning),
            elevated: some(self.elevated),
            healthy: some(self.healthy),
            grade_good: some(self.grade_good),
            grade_fair: some(self.grade_fair),
            grade_poor: some(self.grade_poor),
            log_error: some(self.log_error),
            log_warn: some(self.log_warn),
            heat: Some(self.heat.map(to_hex)),
            health: Some(self.health.map(to_hex)),
            spinner: Some(self.spinner.map(to_hex)),
        }
    }
}

pub fn appearance_of(background: Rgb) -> Appearance {
    // Dark when white text reads better on it than black text.
    if contrast::black_or_white(background) == (255, 255, 255) {
        Appearance::Dark
    } else {
        Appearance::Light
    }
}

/// Theme names are used as file names and on the command line.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "-_".contains(c))
}

fn load_file(path: &Path) -> Result<(NamedTheme, Vec<String>)> {
    let spec: ThemeSpec = toml::from_str(&std::fs::read_to_string(path)?)?;
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
    let name = spec.name.clone().unwrap_or_else(|| stem.to_string()).to_lowercase();
    if !valid_name(&name) {
        bail!("theme name {name:?} may only use a-z, 0-9, - and _");
    }
    let mut roles = Roles::from_spec(&spec)?;
    let notes = roles.enforce_contrast();
    let appearance = match spec.appearance.as_deref() {
        None => appearance_of(roles.background),
        Some("dark") => Appearance::Dark,
        Some("light") => Appearance::Light,
        Some(other) => bail!("appearance must be \"dark\" or \"light\", not {other:?}"),
    };
    let entry = NamedTheme {
        name,
        appearance: Some(appearance),
        source: Source::Custom,
        theme: roles.theme(),
    };
    Ok((entry, notes))
}

/// Load every `*.toml` file in `dir`, sorted by file name. A missing directory
/// is not an error. Built-in names cannot be replaced.
pub fn load_dir(dir: &Path) -> (Vec<NamedTheme>, Vec<String>) {
    let mut themes: Vec<NamedTheme> = Vec::new();
    let mut warnings = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (themes, warnings);
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "toml"))
        .collect();
    paths.sort();
    let builtin = super::builtin::themes();
    for path in paths {
        match load_file(&path) {
            Ok((entry, notes)) => {
                let taken = entry.name == super::AUTO
                    || builtin.iter().chain(&themes).any(|t| t.name == entry.name);
                if taken {
                    warnings.push(format!(
                        "skipping {}: the name {:?} is already taken",
                        path.display(),
                        entry.name
                    ));
                    continue;
                }
                warnings.extend(notes.iter().map(|note| format!("{}: {note}", path.display())));
                themes.push(entry);
            }
            Err(err) => warnings.push(format!("skipping {}: {err:#}", path.display())),
        }
    }
    (themes, warnings)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("cluster-cli-themes-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn minimal_files_load_and_bad_ones_are_reported() {
        let dir = temp_dir("load");
        std::fs::write(dir.join("mine.toml"), "background = \"#000000\"\nforeground = \"#ffffff\"")
            .unwrap();
        std::fs::write(dir.join("nord.toml"), "background = \"#000000\"\nforeground = \"#ffffff\"")
            .unwrap();
        std::fs::write(dir.join("broken.toml"), "background = \"red\"").unwrap();
        std::fs::write(dir.join("notes.txt"), "ignored").unwrap();

        let (themes, warnings) = load_dir(&dir);
        std::fs::remove_dir_all(&dir).unwrap();

        assert_eq!(themes.len(), 1);
        assert_eq!(themes[0].name, "mine");
        assert_eq!(themes[0].appearance, Some(Appearance::Dark));
        assert_eq!(themes[0].theme.critical, Color::Rgb(255, 255, 255));
        assert_eq!(warnings.len(), 2, "{warnings:?}");
    }

    #[test]
    fn unreadable_colors_are_replaced() {
        let spec = ThemeSpec {
            background: Some("#ffffff".into()),
            foreground: Some("#eeeeee".into()),
            warning: Some("#ffff00".into()),
            selection_bg: Some("#f0f0f0".into()),
            ..ThemeSpec::default()
        };
        let mut roles = Roles::from_spec(&spec).unwrap();
        let notes = roles.enforce_contrast();

        assert_eq!(roles.foreground, (0, 0, 0));
        assert_eq!(roles.warning, (0, 0, 0));
        assert_eq!((roles.selection_fg, roles.selection_bg), ((255, 255, 255), (0, 0, 0)));
        assert!(!notes.is_empty());
        assert!(roles.enforce_contrast().is_empty(), "the result must pass");
    }

    #[test]
    fn hex_colors_are_validated() {
        assert_eq!(parse_hex("#0a0B0c").unwrap(), (10, 11, 12));
        assert_eq!(parse_hex("ffffff").unwrap(), (255, 255, 255));
        for bad in ["#fff", "#gggggg", "", "#+1+1+1"] {
            assert!(parse_hex(bad).is_err(), "{bad}");
        }
    }
}
