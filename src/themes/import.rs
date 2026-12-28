//! `cluster theme import`: convert a Ghostty theme file or an iTerm2
//! `.itermcolors` preset into a theme file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::contrast::{self, Rgb};
use super::file::{Roles, parse_hex, valid_name};

/// The terminal colors an imported scheme provides.
#[derive(Debug, Default)]
struct Scheme {
    background: Option<Rgb>,
    foreground: Option<Rgb>,
    selection_background: Option<Rgb>,
    selection_foreground: Option<Rgb>,
    palette: BTreeMap<u8, Rgb>,
}

fn parse_ghostty(text: &str) -> Result<Scheme> {
    let mut scheme = Scheme::default();
    for (number, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim().trim_matches('"'));
        let color =
            |value: &str| parse_hex(value).with_context(|| format!("line {}: {key}", number + 1));
        match key {
            "background" => scheme.background = Some(color(value)?),
            "foreground" => scheme.foreground = Some(color(value)?),
            "selection-background" => scheme.selection_background = Some(color(value)?),
            "selection-foreground" => scheme.selection_foreground = Some(color(value)?),
            "palette" => {
                let (index, value) = value.split_once('=').with_context(|| {
                    format!("line {}: expected palette = N=#rrggbb", number + 1)
                })?;
                // Only the 16 ANSI colors are used.
                if let Ok(index @ 0..16) = index.trim().parse::<u8>() {
                    scheme.palette.insert(index, color(value.trim())?);
                }
            }
            _ => {}
        }
    }
    Ok(scheme)
}

/// Color entries of an XML property list: color name -> component -> value.
type PlistColors<'a> = BTreeMap<&'a str, BTreeMap<&'a str, f64>>;

/// Read the part of the XML property list format that `.itermcolors` uses: a
/// dictionary of dictionaries holding numbers. Other values are skipped.
fn plist_colors(text: &str) -> Result<PlistColors<'_>> {
    let mut colors = PlistColors::new();
    let (mut depth, mut dicts) = (0usize, 0usize);
    let (mut key, mut entry) = ("", "");
    let mut rest = text;
    while let Some(start) = rest.find('<') {
        rest = &rest[start + 1..];
        if let Some(comment) = rest.strip_prefix("!--") {
            let end = comment.find("-->").context("unterminated comment")?;
            rest = &comment[end + 3..];
            continue;
        }
        let end = rest.find('>').context("unterminated tag")?;
        let tag = rest[..end].trim();
        rest = &rest[end + 1..];
        match tag {
            "dict" => {
                depth += 1;
                dicts += 1;
                if depth == 2 {
                    entry = key;
                    colors.entry(entry).or_default();
                }
            }
            "/dict" => depth = depth.checked_sub(1).context("unexpected </dict>")?,
            "key" | "real" | "integer" => {
                let end = rest.find("</").with_context(|| format!("unterminated <{tag}>"))?;
                let value = rest[..end].trim();
                rest = &rest[end..];
                if tag == "key" {
                    key = value;
                } else if depth == 2 {
                    let number = value.parse().with_context(|| format!("{entry}: {value:?}"))?;
                    colors.entry(entry).or_default().insert(key, number);
                }
            }
            _ => {}
        }
    }
    if dicts == 0 || depth != 0 {
        bail!("not a complete XML property list");
    }
    Ok(colors)
}

fn parse_iterm(text: &str) -> Result<Scheme> {
    let colors = plist_colors(text)?;
    let color = |name: &str| -> Result<Option<Rgb>> {
        let Some(entry) = colors.get(name) else { return Ok(None) };
        let component = |part: &str| -> Result<u8> {
            let key = format!("{part} Component");
            let value =
                entry.get(key.as_str()).with_context(|| format!("{name}: missing {key}"))?;
            Ok((value.clamp(0.0, 1.0) * 255.0).round() as u8)
        };
        Ok(Some((component("Red")?, component("Green")?, component("Blue")?)))
    };

    let mut scheme = Scheme {
        background: color("Background Color")?,
        foreground: color("Foreground Color")?,
        selection_background: color("Selection Color")?,
        selection_foreground: color("Selected Text Color")?,
        palette: BTreeMap::new(),
    };
    for index in 0..16 {
        if let Some(value) = color(&format!("Ansi {index} Color"))? {
            scheme.palette.insert(index, value);
        }
    }
    Ok(scheme)
}

fn parse(path: &Path, data: &[u8]) -> Result<Scheme> {
    if data.starts_with(b"bplist") {
        bail!("binary property lists are not supported; convert with `plutil -convert xml1`");
    }
    let text = std::str::from_utf8(data).context("not a text theme file")?;
    let plist = text.trim_start().starts_with('<')
        || path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("itermcolors"));
    if plist { parse_iterm(text) } else { parse_ghostty(text) }
}

/// Map the ANSI palette onto theme roles.
fn roles(scheme: &Scheme) -> Result<(Roles, Vec<String>)> {
    let background = scheme.background.context("the scheme has no background color")?;
    let foreground = scheme.foreground.context("the scheme has no foreground color")?;
    let mut notes = Vec::new();

    // The normal color, or its bright variant if only that one is readable.
    let mut ansi = |index: u8, role: &str| -> Rgb {
        let normal = scheme.palette.get(&index).copied();
        let bright = scheme.palette.get(&(index + 8)).copied();
        let readable = |c: &Rgb| contrast::ratio(*c, background) >= contrast::STATUS;
        if let Some(color) = normal.filter(readable) {
            color
        } else if let Some(color) = bright.filter(readable) {
            notes.push(format!("{role}: using bright palette color {}", index + 8));
            color
        } else {
            notes.push(format!(
                "{role}: palette color {index} is missing or too close to the background; using the foreground"
            ));
            foreground
        }
    };
    let critical = ansi(1, "critical");
    let healthy = ansi(2, "healthy");
    let warning = ansi(3, "warning");
    let accent = ansi(4, "accent");
    let highlight = ansi(5, "highlight");
    let elevated = ansi(6, "elevated");

    let muted = scheme
        .palette
        .get(&8)
        .copied()
        .filter(|c| contrast::ratio(*c, background) >= contrast::STATUS)
        .unwrap_or(foreground);
    let orange = |a: u8, b: u8| ((u16::from(a) + u16::from(b)) / 2) as u8;
    let orange = (
        orange(critical.0, warning.0),
        orange(critical.1, warning.1),
        orange(critical.2, warning.2),
    );

    let mut roles = Roles {
        background,
        foreground,
        muted,
        accent,
        highlight,
        border: muted,
        focused_border: accent,
        selection_fg: scheme.selection_foreground.unwrap_or(foreground),
        selection_bg: scheme.selection_background.unwrap_or(foreground),
        header: accent,
        critical,
        warning,
        elevated,
        healthy,
        grade_good: healthy,
        grade_fair: warning,
        grade_poor: critical,
        log_error: critical,
        log_warn: warning,
        heat: [elevated, healthy, warning, orange, critical],
        health: [critical, orange, warning, healthy, healthy],
        spinner: [elevated, accent, accent, highlight],
    };
    if scheme.selection_background.is_none() {
        roles.selection_fg = background;
    }
    notes.extend(roles.enforce_contrast());
    Ok((roles, notes))
}

/// A theme name derived from a file name, e.g. `Tokyo Night.itermcolors` ->
/// `tokyo-night`.
fn name_from_path(path: &Path) -> String {
    let stem = if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("itermcolors")) {
        path.file_stem()
    } else {
        // Ghostty theme files have no extension, and may contain dots.
        path.file_name()
    };
    let words: String = stem
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { ' ' })
        .collect();
    words.split_whitespace().collect::<Vec<_>>().join("-")
}

#[derive(Debug)]
pub struct Imported {
    pub name: String,
    pub path: PathBuf,
    /// Colors that were changed to keep the theme readable.
    pub notes: Vec<String>,
}

/// Convert `source` and write `<dir>/<name>.toml`.
pub fn import(source: &Path, name: Option<&str>, force: bool, dir: &Path) -> Result<Imported> {
    let data =
        std::fs::read(source).with_context(|| format!("cannot read {}", source.display()))?;
    let name = name.map_or_else(|| name_from_path(source), str::to_string);
    if !valid_name(&name) {
        bail!("theme name {name:?} may only use a-z, 0-9, - and _; choose one with --name");
    }
    if name == super::AUTO || super::builtin::themes().iter().any(|t| t.name == name) {
        bail!("{name:?} is a built-in name; choose another with --name");
    }
    let scheme = parse(source, &data).with_context(|| format!("in {}", source.display()))?;
    let (roles, notes) = roles(&scheme)?;

    let path = dir.join(format!("{name}.toml"));
    if path.exists() && !force {
        bail!("{} already exists; use --force to replace it", path.display());
    }
    std::fs::create_dir_all(dir)?;
    std::fs::write(&path, toml::to_string(&roles.to_spec(&name))?)?;
    Ok(Imported { name, path, notes })
}

#[cfg(test)]
mod tests {
    use super::*;

    const GHOSTTY: &str = "\
# a fixture written for this test
background = #101010
foreground = e0e0e0
selection-background = #3060c0
selection-foreground = #ffffff
cursor-color = #ff0000
palette = 0=#000000
palette = 1=#ff6060
palette = 2=#60d060
palette = 3=#e0c040
palette = 4=#201080
palette = 12=#80a0ff
palette = 5=#d080d0
palette = 6=#60c0c0
palette = 8=#808080
palette = 200=#123456
";

    fn iterm_color(key: &str, r: f64, g: f64, b: f64) -> String {
        format!(
            "<key>{key}</key><dict><key>Red Component</key><real>{r}</real>\
             <key>Green Component</key><real>{g}</real>\
             <key>Blue Component</key><real>{b}</real></dict>"
        )
    }

    fn iterm_fixture() -> String {
        let colors = [
            iterm_color("Background Color", 1.0, 1.0, 1.0),
            iterm_color("Foreground Color", 0.1, 0.1, 0.1),
            iterm_color("Ansi 1 Color", 0.7, 0.0, 0.0),
            iterm_color("Ansi 3 Color", 1.0, 1.0, 0.0),
        ]
        .concat();
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <plist version=\"1.0\"><dict>{colors}</dict></plist>"
        )
    }

    #[test]
    fn ghostty_files_are_parsed() {
        let scheme = parse(Path::new("Fixture"), GHOSTTY.as_bytes()).unwrap();
        assert_eq!(scheme.background, Some((16, 16, 16)));
        assert_eq!(scheme.foreground, Some((224, 224, 224)));
        assert_eq!(scheme.selection_background, Some((48, 96, 192)));
        assert_eq!(scheme.palette.len(), 9, "indices above 15 are ignored");

        let (roles, notes) = roles(&scheme).unwrap();
        assert_eq!(roles.critical, (255, 96, 96));
        assert_eq!(roles.selection_bg, (48, 96, 192));
        assert_eq!(roles.accent, (128, 160, 255), "unreadable blue falls back to bright blue");
        assert_eq!(notes.len(), 1, "{notes:?}");
    }

    #[test]
    fn iterm_presets_are_parsed_and_low_contrast_is_adjusted() {
        let scheme = parse(Path::new("x.itermcolors"), iterm_fixture().as_bytes()).unwrap();
        assert_eq!(scheme.background, Some((255, 255, 255)));
        assert_eq!(scheme.palette[&1], (179, 0, 0));

        let (mut roles, notes) = roles(&scheme).unwrap();
        assert_eq!(roles.critical, (179, 0, 0));
        assert_eq!(roles.warning, roles.foreground, "yellow on white is unreadable");
        assert!(notes.iter().any(|n| n.starts_with("warning")), "{notes:?}");
        assert!(roles.enforce_contrast().is_empty());
    }

    #[test]
    fn invalid_input_is_an_error() {
        assert!(parse(Path::new("t"), b"background = blue").is_err());
        assert!(parse(Path::new("t.itermcolors"), b"<plist><dict>").is_err());
        assert!(parse(Path::new("t.itermcolors"), b"bplist00").is_err());
        assert!(roles(&Scheme::default()).is_err());
    }

    #[test]
    fn import_writes_a_loadable_theme_and_does_not_overwrite() {
        let dir =
            std::env::temp_dir().join(format!("cluster-cli-themes-import-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("My Scheme");
        std::fs::write(&source, GHOSTTY).unwrap();
        let themes = dir.join("themes");

        let imported = import(&source, None, false, &themes).unwrap();
        assert_eq!(imported.name, "my-scheme");
        let (loaded, warnings) = super::super::file::load_dir(&themes);
        assert_eq!(loaded.len(), 1);
        assert!(warnings.is_empty(), "{warnings:?}");

        assert!(import(&source, None, false, &themes).is_err());
        assert!(import(&source, None, true, &themes).is_ok());
        assert!(import(&source, Some("nord"), false, &themes).is_err());
        assert!(import(&source, Some("../escape"), false, &themes).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
