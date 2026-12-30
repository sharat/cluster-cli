//! Log pattern mining and trace ID detection. Pure: no I/O.
//!
//! # Algorithm (a small, Drain-like miner)
//!
//! 1. Strip the RFC3339 prefix that `kubectl logs --timestamps` adds (it gives
//!    `first_seen`/`last_seen`) and any ANSI color codes.
//! 2. Detect the level (JSON, logfmt, klog and plain-word formats).
//! 3. Turn the line into a list of *masked tokens*. Variable parts become
//!    `<*>`: timestamps, UUIDs, hex IDs of 8+ characters, IPv4/IPv6 and ports,
//!    durations, sizes, numbers, quoted strings, numbers inside file paths and
//!    identifiers, and Kubernetes pod-name hashes. JSON lines are flattened to
//!    `level=.. msg=.. key=<*>` so that the message stays readable; quoted
//!    `msg`/`error` values, klog messages and HTTP request lines are kept and
//!    masked inside.
//! 4. Group: clusters are bucketed by level, token count and the first two
//!    tokens. A line joins a cluster when at least 80% of the informative
//!    tokens (those that are not a bare placeholder or `key=<*>`) are equal;
//!    positions that differ become `<*>` in the cluster's template.
//!
//! # "New since" a cutoff
//!
//! A pattern is new when its first timestamp is after the cutoff. That only
//! means something if the fetched logs also reach back before the cutoff, so
//! when no line predates it nothing is marked new and the report says so.

use std::collections::{BTreeMap, HashMap};

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::data::timestamp::parse_rfc3339;

const WILD: &str = "<*>";
const MAX_LINE_CHARS: usize = 2000;
const MAX_TOKENS: usize = 80;
const MAX_TRACE_IDS: usize = 3;
pub const MAX_EXAMPLE_CHARS: usize = 300;
const SIMILARITY: f64 = 0.8;

/// The `[logs]` table of `config.toml`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct LogsConfig {
    /// Link to a tracing UI; `{trace_id}` is replaced by the trace ID.
    pub trace_url_template: Option<String>,
}

/// A validated `trace_url_template`.
#[derive(Debug, Clone)]
pub struct TraceLinker(String);

impl TraceLinker {
    pub fn new(template: &str) -> Result<Self, String> {
        if !template.contains("{trace_id}") {
            return Err("[logs] trace_url_template must contain {trace_id}".to_string());
        }
        Ok(Self(template.to_string()))
    }

    pub fn url(&self, trace_id: &str) -> String {
        self.0.replace("{trace_id}", &percent_encode(trace_id))
    }
}

fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
    Unknown,
}

impl LogLevel {
    fn weight(self) -> u64 {
        match self {
            Self::Error => 20,
            Self::Warn => 10,
            Self::Info | Self::Unknown => 2,
            Self::Debug => 1,
        }
    }

    fn from_word(word: &str) -> Option<Self> {
        match word.to_ascii_lowercase().as_str() {
            "error" | "err" | "eror" | "fatal" | "panic" | "critical" | "crit" | "severe"
            | "alert" | "emerg" | "dpanic" => Some(Self::Error),
            "warn" | "warning" => Some(Self::Warn),
            "info" | "notice" | "information" => Some(Self::Info),
            "debug" | "trace" | "dbg" => Some(Self::Debug),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Error => "ERROR",
            Self::Warn => "WARN",
            Self::Info => "INFO",
            Self::Debug => "DEBUG",
            Self::Unknown => "-",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogExample {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pod: Option<String>,
    pub line: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogPattern {
    pub template: String,
    pub level: LogLevel,
    pub count: u64,
    pub first_seen: Option<Timestamp>,
    pub last_seen: Option<Timestamp>,
    /// First seen after the "new since" cutoff.
    pub new: bool,
    /// Lines per pod.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub pods: BTreeMap<String, u64>,
    /// Up to three distinct trace IDs, most recent last.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub trace_ids: Vec<String>,
    /// Link for the most recent of `trace_ids`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_url: Option<String>,
    pub examples: Vec<LogExample>,
}

struct Cluster {
    tokens: Vec<String>,
    pattern: LogPattern,
}

/// Feed lines with [`Miner::add`], then call [`Miner::finish`].
#[derive(Default)]
pub struct Miner {
    clusters: Vec<Cluster>,
    buckets: HashMap<(LogLevel, usize, String, String), Vec<usize>>,
    exact: HashMap<(LogLevel, String), usize>,
    lines: u64,
    timestamps: Vec<Timestamp>,
}

/// Mined patterns, ranked, with the totals needed to report on them.
#[derive(Debug, Clone)]
pub struct Mined {
    pub total_lines: u64,
    pub patterns: Vec<LogPattern>,
    /// Timestamped lines at or before the cutoff (0 without a cutoff).
    pub baseline_lines: u64,
}

impl Miner {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, pod: Option<&str>, raw: &str) {
        let (timestamp, rest) = split_timestamp(raw);
        let line = clean(rest);
        if line.trim().is_empty() {
            return;
        }
        self.lines += 1;
        if let Some(ts) = timestamp {
            self.timestamps.push(ts);
        }

        let json = parse_json(&line);
        let level = detect_level(&line, json.as_ref());
        let mut tokens = match &json {
            Some(object) => json_tokens(object, level),
            None => text_tokens(&line),
        };
        tokens.truncate(MAX_TOKENS);
        if tokens.is_empty() {
            tokens.push(WILD.to_string());
        }
        let index = self.cluster_for(level, tokens);
        let trace_id = extract_trace_id(&line);

        let pattern = &mut self.clusters[index].pattern;
        pattern.count += 1;
        if let Some(ts) = timestamp {
            pattern.first_seen = Some(pattern.first_seen.map_or(ts, |seen| seen.min(ts)));
            pattern.last_seen = Some(pattern.last_seen.map_or(ts, |seen| seen.max(ts)));
        }
        if let Some(pod) = pod {
            *pattern.pods.entry(pod.to_string()).or_insert(0) += 1;
        }
        if let Some(id) = &trace_id {
            pattern.trace_ids.retain(|known| known != id);
            pattern.trace_ids.push(id.clone());
            if pattern.trace_ids.len() > MAX_TRACE_IDS {
                pattern.trace_ids.remove(0);
            }
        }
        // Keep the first line and the latest one.
        let example = || LogExample {
            pod: pod.map(str::to_string),
            line: truncate(&line, MAX_EXAMPLE_CHARS),
            trace_id: trace_id.clone(),
            trace_url: None,
        };
        if pattern.examples.len() < 2 {
            pattern.examples.push(example());
        } else {
            pattern.examples[1] = example();
        }
    }

    fn cluster_for(&mut self, level: LogLevel, tokens: Vec<String>) -> usize {
        let exact_key = (level, tokens.join(" "));
        if let Some(&index) = self.exact.get(&exact_key) {
            return index;
        }
        let head = |i: usize| match tokens.get(i) {
            Some(t) if !t.contains(WILD) => t.clone(),
            Some(_) => WILD.to_string(),
            None => String::new(),
        };
        let bucket = self.buckets.entry((level, tokens.len(), head(0), head(1))).or_default();
        let found = bucket
            .iter()
            .copied()
            .map(|i| (i, similarity(&self.clusters[i].tokens, &tokens)))
            .filter(|(_, score)| *score >= SIMILARITY)
            .max_by(|a, b| a.1.total_cmp(&b.1).then(b.0.cmp(&a.0)));
        let index = match found {
            Some((index, _)) => {
                for (mine, new) in self.clusters[index].tokens.iter_mut().zip(&tokens) {
                    if mine != new {
                        *mine = merge_token(mine, new);
                    }
                }
                index
            }
            None => {
                let index = self.clusters.len();
                bucket.push(index);
                self.clusters.push(Cluster {
                    tokens,
                    pattern: LogPattern {
                        template: String::new(),
                        level,
                        count: 0,
                        first_seen: None,
                        last_seen: None,
                        new: false,
                        pods: BTreeMap::new(),
                        trace_ids: Vec::new(),
                        trace_url: None,
                        examples: Vec::new(),
                    },
                });
                index
            }
        };
        self.exact.insert(exact_key, index);
        index
    }

    /// Mark new patterns, attach trace links and rank: new errors first, then
    /// by count weighted by level.
    pub fn finish(self, cutoff: Option<Timestamp>, linker: Option<&TraceLinker>) -> Mined {
        let baseline_lines = cutoff
            .map(|cutoff| self.timestamps.iter().filter(|ts| **ts <= cutoff).count() as u64)
            .unwrap_or(0);
        let mut patterns: Vec<LogPattern> = self
            .clusters
            .into_iter()
            .map(|cluster| {
                let mut pattern = cluster.pattern;
                pattern.template = cluster.tokens.join(" ");
                pattern.new = baseline_lines > 0
                    && matches!((pattern.first_seen, cutoff), (Some(seen), Some(c)) if seen > c);
                if let Some(linker) = linker {
                    pattern.trace_url = pattern.trace_ids.last().map(|id| linker.url(id));
                    for example in &mut pattern.examples {
                        example.trace_url = example.trace_id.as_deref().map(|id| linker.url(id));
                    }
                }
                pattern
            })
            .collect();
        // Stable sort: ties keep the order in which patterns appeared.
        patterns.sort_by_key(|p| {
            let new_error = p.new && p.level == LogLevel::Error;
            std::cmp::Reverse((new_error, p.count * p.level.weight()))
        });
        Mined { total_lines: self.lines, patterns, baseline_lines }
    }
}

fn informative(token: &str) -> bool {
    token != WILD && !token.ends_with("=<*>") && !token.starts_with("level=")
}

fn similarity(a: &[String], b: &[String]) -> f64 {
    let (mut total, mut equal) = (0u32, 0u32);
    for (x, y) in a.iter().zip(b) {
        if informative(x) || informative(y) {
            total += 1;
            equal += u32::from(x == y);
        }
    }
    if total == 0 {
        return if a == b { 1.0 } else { 0.0 };
    }
    f64::from(equal) / f64::from(total)
}

/// Keep a shared `key=` prefix when two values differ.
fn merge_token(a: &str, b: &str) -> String {
    match (a.split_once('='), b.split_once('=')) {
        (Some((ka, _)), Some((kb, _))) if ka == kb => format!("{ka}={WILD}"),
        _ => WILD.to_string(),
    }
}

/// Split off the RFC3339 timestamp added by `kubectl logs --timestamps`.
pub fn split_timestamp(line: &str) -> (Option<Timestamp>, &str) {
    let (first, rest) = line.split_once(' ').unwrap_or((line, ""));
    match parse_rfc3339(first) {
        Some(ts) => (Some(ts), rest),
        None => (None, line),
    }
}

/// Drop ANSI escape sequences and control characters; bound the length.
fn clean(line: &str) -> String {
    let mut out = String::with_capacity(line.len().min(MAX_LINE_CHARS));
    let mut chars = line.chars().peekable();
    let mut kept = 0;
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.next_if_eq(&'[').is_some() {
                for c in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&c) {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(if c.is_control() { ' ' } else { c });
        kept += 1;
        if kept == MAX_LINE_CHARS {
            break;
        }
    }
    out
}

fn truncate(line: &str, max: usize) -> String {
    match line.char_indices().nth(max) {
        // The ellipsis takes the place of the last character kept.
        Some(_) => line.chars().take(max - 1).chain(['…']).collect(),
        None => line.to_string(),
    }
}

/// Parse a "new since" cutoff: an RFC3339 time, or a duration before `now`
/// such as `90s`, `15m`, `2h`, `1d` or `1h30m`.
pub fn parse_since(value: &str, now: Timestamp) -> Result<Timestamp, String> {
    if let Some(time) = parse_rfc3339(value) {
        return Ok(time);
    }
    let invalid = || format!("invalid time '{value}': use RFC3339 or a duration such as 15m or 2h");
    let mut rest = value;
    let mut seconds: i64 = 0;
    while !rest.is_empty() {
        let digits = rest.find(|c: char| !c.is_ascii_digit()).ok_or_else(invalid)?;
        let number: i64 = rest[..digits].parse().map_err(|_| invalid())?;
        let unit = match rest.as_bytes()[digits] {
            b's' => 1,
            b'm' => 60,
            b'h' => 3600,
            b'd' => 86_400,
            _ => return Err(invalid()),
        };
        seconds =
            number.checked_mul(unit).and_then(|s| seconds.checked_add(s)).ok_or_else(invalid)?;
        rest = &rest[digits + 1..];
    }
    if value.is_empty() {
        return Err(invalid());
    }
    now.checked_sub(SignedDuration::from_secs(seconds)).map_err(|_| invalid())
}

// ---- levels ---------------------------------------------------------------

fn parse_json(line: &str) -> Option<serde_json::Map<String, Value>> {
    let line = line.trim();
    if !line.starts_with('{') {
        return None;
    }
    serde_json::from_str(line).ok()
}

pub fn level_of(line: &str) -> LogLevel {
    let line = clean(split_timestamp(line).1);
    detect_level(&line, parse_json(&line).as_ref())
}

fn detect_level(line: &str, json: Option<&serde_json::Map<String, Value>>) -> LogLevel {
    if let Some(object) = json {
        let value = ["level", "severity", "lvl", "log.level", "levelname"]
            .iter()
            .find_map(|key| object.get(*key));
        return match value {
            Some(Value::String(s)) => LogLevel::from_word(s).unwrap_or(LogLevel::Unknown),
            // pino / bunyan numeric levels
            Some(Value::Number(n)) => match n.as_u64() {
                Some(50..) => LogLevel::Error,
                Some(40..) => LogLevel::Warn,
                Some(30..) => LogLevel::Info,
                Some(10..) => LogLevel::Debug,
                _ => LogLevel::Unknown,
            },
            _ => LogLevel::Unknown,
        };
    }

    // logfmt
    for word in line.split_whitespace() {
        if let Some((key, value)) = word.split_once('=') {
            if matches!(key, "level" | "lvl" | "severity") {
                if let Some(level) = LogLevel::from_word(value.trim_matches('"')) {
                    return level;
                }
            }
        }
    }

    if let Some(level) = klog_level(line) {
        return level;
    }

    // A level word near the start: upper case ("ERROR"), bracketed
    // ("[error]") or followed by a colon ("error:").
    for word in line.split_whitespace().take(5) {
        let core = word.trim_matches(|c: char| !c.is_ascii_alphabetic());
        let marked = core.chars().all(|c| c.is_ascii_uppercase())
            || word.starts_with('[')
            || word.ends_with(':');
        if marked {
            if let Some(level) = LogLevel::from_word(core) {
                return level;
            }
        }
    }

    let first = line.split_whitespace().next().unwrap_or("");
    let exception = first.trim_end_matches(':');
    if line.starts_with("Exception in thread")
        || line.starts_with("Traceback (most recent call last)")
        || line.starts_with("Caused by:")
        || (line.starts_with("thread '") && line.contains("panicked at"))
        || (exception.contains('.')
            && (exception.ends_with("Exception") || exception.ends_with("Error")))
    {
        return LogLevel::Error;
    }
    LogLevel::Unknown
}

/// The level of a klog line, `I0102 15:04:05.000000 1 file.go:9] "message"`,
/// or `None` if the line does not start with that header.
fn klog_level(line: &str) -> Option<LogLevel> {
    let bytes = line.as_bytes();
    let digits = |from, to| bytes.get(from..to).is_some_and(|b| b.iter().all(u8::is_ascii_digit));
    if !(digits(1, 5) && bytes.get(5) == Some(&b' ') && digits(6, 8) && bytes.get(8) == Some(&b':'))
    {
        return None;
    }
    match bytes[0] {
        b'E' | b'F' => Some(LogLevel::Error),
        b'W' => Some(LogLevel::Warn),
        b'I' => Some(LogLevel::Info),
        _ => None,
    }
}

// ---- masking --------------------------------------------------------------

/// The masked template tokens of a single line (without a timestamp prefix).
pub fn mask_line(line: &str) -> String {
    let line = clean(line);
    match parse_json(&line) {
        Some(object) => json_tokens(&object, detect_level(&line, Some(&object))),
        None => text_tokens(&line),
    }
    .join(" ")
}

const MESSAGE_KEYS: &[&str] = &["msg", "message", "@message", "log", "event"];
const TEXT_KEYS: &[&str] =
    &["error", "err", "exception", "logger", "component", "caller", "target"];
const TIME_KEYS: &[&str] = &["time", "ts", "timestamp", "@timestamp", "datetime", "date"];
const LEVEL_KEYS: &[&str] = &["level", "severity", "lvl", "log.level", "levelname"];

fn json_tokens(object: &serde_json::Map<String, Value>, level: LogLevel) -> Vec<String> {
    let mut tokens = Vec::new();
    if level != LogLevel::Unknown {
        tokens.push(format!("level={}", level.label().to_ascii_lowercase()));
    }
    let text = |tokens: &mut Vec<String>, key: &str, value: &str| {
        let mut words = text_tokens(value).into_iter();
        tokens.push(format!("{key}={}", words.next().unwrap_or_default()));
        tokens.extend(words);
    };
    let message = MESSAGE_KEYS
        .iter()
        .find_map(|k| object.get(*k)?.as_str())
        // Rust `tracing` JSON nests the message under `fields`.
        .or_else(|| object.get("fields")?.get("message")?.as_str());
    if let Some(message) = message {
        text(&mut tokens, "msg", message);
    }
    let mut keys: Vec<&String> = object.keys().collect();
    keys.sort();
    for key in keys {
        let name = key.as_str();
        if LEVEL_KEYS.contains(&name)
            || TIME_KEYS.contains(&name)
            || (message.is_some() && (MESSAGE_KEYS.contains(&name) || name == "fields"))
        {
            continue;
        }
        match object[name].as_str() {
            Some(value) if TEXT_KEYS.contains(&name) => text(&mut tokens, name, value),
            _ => tokens.push(format!("{name}={WILD}")),
        }
    }
    tokens
}

fn text_tokens(line: &str) -> Vec<String> {
    let klog = klog_level(line).is_some();
    let mut tokens: Vec<String> =
        mask_quotes(line, klog).split_whitespace().take(MAX_TOKENS).map(mask_word).collect();
    if klog {
        // The header holds the date; left in, every pattern would be new at midnight.
        tokens[0].replace_range(1.., WILD);
    }
    tokens
}

/// Replace quoted strings with `<*>`, except messages, errors and HTTP
/// request lines, whose words stay (and are masked one by one).
fn mask_quotes(line: &str, klog: bool) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(start) = rest.find(['"', '\'']) {
        let quote = rest.as_bytes()[start] as char;
        let before = &rest[..start];
        // An apostrophe inside a word ("can't") does not open a string.
        let opens = quote == '"' || before.chars().next_back().is_none_or(|c| !c.is_alphanumeric());
        let body = &rest[start + 1..];
        let end = opens.then(|| closing_quote(body, quote)).flatten();
        let Some(end) = end else {
            out.push_str(&rest[..=start]);
            rest = body;
            continue;
        };
        let inner = &body[..end];
        // klog writes its message as the first quoted string after `file.go:9] `.
        let klog_message = klog && out.is_empty() && before.ends_with("] ");
        out.push_str(before);
        let kept = klog_message
            || ["msg=", "message=", "error=", "err="].iter().any(|k| before.ends_with(k))
            || ["GET ", "POST ", "PUT ", "DELETE ", "PATCH ", "HEAD ", "OPTIONS "]
                .iter()
                .any(|m| inner.starts_with(m));
        if kept {
            out.push_str(inner);
        } else {
            out.push_str(WILD);
        }
        rest = &body[end + 1..];
    }
    out.push_str(rest);
    out
}

fn closing_quote(body: &str, quote: char) -> Option<usize> {
    let mut escaped = false;
    let mut chars = body.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == quote
            && (quote == '"' || chars.peek().is_none_or(|(_, next)| !next.is_alphanumeric()))
        {
            return Some(i);
        }
    }
    None
}

fn mask_word(word: &str) -> String {
    // Most words are plain text: nothing to mask without a digit, a
    // separator a pod hash or IPv6 address needs, or a very long hex run.
    if word == WILD
        || (word.len() < 16 && !word.bytes().any(|b| b.is_ascii_digit() || b == b':' || b == b'-'))
    {
        return word.to_string();
    }
    let start = word.find(|c: char| !"([{<\"'#".contains(c)).unwrap_or(word.len());
    let (prefix, rest) = word.split_at(start);
    let end =
        rest.trim_end_matches([')', ']', '}', '>', '"', '\'', ',', ';', ':', '.', '!', '?']).len();
    let (core, suffix) = rest.split_at(end);
    format!("{prefix}{}{suffix}", mask_core(core, 0))
}

fn mask_core(core: &str, depth: u8) -> String {
    if core.is_empty() {
        return String::new();
    }
    if is_variable(core) {
        return WILD.to_string();
    }
    if depth > 3 {
        return core.to_string();
    }
    // Break compound words apart, loosest separator first.
    for separators in [
        &['=', '&', '?', ',', ';', '|', '(', ')', '[', ']', '{', '}', '"'][..],
        &['/'],
        &[':'],
        &['@', '#'],
    ] {
        if core.contains(separators) {
            return core
                .split_inclusive(separators)
                .map(|piece| {
                    let body = piece.trim_end_matches(separators);
                    let separator = &piece[body.len()..];
                    format!("{}{separator}", mask_core(body, depth + 1))
                })
                .collect();
        }
    }
    let core = mask_pod_hash(core);
    core.split_inclusive(['-', '_', '.'])
        .map(|piece| {
            let body = piece.trim_end_matches(['-', '_', '.']);
            let separator = &piece[body.len()..];
            let body = if is_variable(body) { WILD } else { body };
            format!("{body}{separator}")
        })
        .collect()
}

/// `api-7d9f8b6c5-x2kqp` -> `api-<*>`. Kubernetes random suffixes use an
/// alphabet without vowels, which keeps words like `read-timeout` intact.
fn mask_pod_hash(word: &str) -> String {
    let mut name = word;
    while let Some((head, tail)) = name.rsplit_once('-') {
        let random = (5..=10).contains(&tail.len())
            && tail.bytes().all(|b| b"bcdfghjklmnpqrstvwxz2456789".contains(&b));
        if !random || head.is_empty() {
            break;
        }
        name = head;
    }
    if name.len() == word.len() { word.to_string() } else { format!("{name}-{WILD}") }
}

fn is_variable(s: &str) -> bool {
    if s.is_empty() || !s.bytes().any(|b| b.is_ascii_hexdigit() || b == b':') {
        return false;
    }
    let digits = s.bytes().filter(u8::is_ascii_digit).count();
    let hex = s.bytes().all(|b| b.is_ascii_hexdigit());
    // Hex IDs. Short all-letter words such as "deadbeef" need a digit.
    if hex && s.len() >= 8 && (digits > 0 || s.len() >= 16) {
        return true;
    }
    if is_uuid(s) || is_ipv6(s) || traceparent_at(s.as_bytes(), 0).is_some_and(|_| s.len() == 55) {
        return true;
    }
    if digits == 0 {
        return false;
    }
    if let Some(number) = s.strip_prefix("0x") {
        return !number.is_empty() && number.bytes().all(|b| b.is_ascii_hexdigit());
    }
    // Numbers, IPv4 (with port or prefix length), dates and times.
    let numeric = s.bytes().all(|b| b.is_ascii_digit() || b".:-+/,TZ_".contains(&b));
    if numeric && s.starts_with(|c: char| c.is_ascii_digit() || c == '-' || c == '+') {
        return true;
    }
    // nginx/apache time: 10/Oct/2000:13:55:36
    if s.len() >= 20 && s.as_bytes()[2] == b'/' && s.as_bytes().get(6) == Some(&b'/') {
        return true;
    }
    if is_quantity(s) {
        return true;
    }
    // Opaque mixed IDs such as request IDs.
    s.len() >= 10 && digits >= 3 && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Durations (`12ms`, `3.4s`, `1h2m3s`), sizes (`512Mi`) and percentages.
fn is_quantity(s: &str) -> bool {
    const UNITS: &[&str] = &[
        "ns", "us", "µs", "ms", "s", "m", "h", "d", "B", "KB", "MB", "GB", "TB", "KiB", "MiB",
        "GiB", "TiB", "Ki", "Mi", "Gi", "Ti", "k", "K", "M", "G", "x", "%",
    ];
    let mut rest = s.strip_prefix('-').unwrap_or(s);
    let mut parts = 0;
    while !rest.is_empty() {
        let number = rest.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(rest.len());
        if number == 0 {
            return false;
        }
        rest = &rest[number..];
        let unit = rest.find(|c: char| c.is_ascii_digit()).unwrap_or(rest.len());
        if !UNITS.contains(&&rest[..unit]) {
            return false;
        }
        rest = &rest[unit..];
        parts += 1;
    }
    parts > 0
}

fn is_uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// IPv6 addresses, also bracketed with a port (the `[` is already stripped).
fn is_ipv6(s: &str) -> bool {
    let address = s.split_once("]:").map_or(s, |(address, _)| address);
    let address = address.split_once(['%', '/']).map_or(address, |(address, _)| address);
    address.parse::<std::net::Ipv6Addr>().is_ok()
}

// ---- trace IDs ------------------------------------------------------------

fn hex_run(bytes: &[u8], at: usize, len: usize) -> bool {
    bytes.get(at..at + len).is_some_and(|run| run.iter().all(u8::is_ascii_hexdigit))
}

/// The trace ID of a W3C `traceparent` starting at `at`.
fn traceparent_at(bytes: &[u8], at: usize) -> Option<&[u8]> {
    let dash = |i: usize| bytes.get(at + i) == Some(&b'-');
    (hex_run(bytes, at, 2)
        && dash(2)
        && hex_run(bytes, at + 3, 32)
        && dash(35)
        && hex_run(bytes, at + 36, 16)
        && dash(52)
        && hex_run(bytes, at + 53, 2))
    .then(|| &bytes[at + 3..at + 35])
}

fn valid_trace_id(id: &[u8]) -> Option<String> {
    id.iter().any(|b| *b != b'0').then(|| String::from_utf8_lossy(id).to_ascii_lowercase())
}

/// Find a 32-hex trace ID: a `trace_id` / `traceId` / `trace-id` key (JSON,
/// logfmt, OpenTelemetry) or a W3C `traceparent` value.
pub fn extract_trace_id(line: &str) -> Option<String> {
    let bytes = line.as_bytes();
    let skip = |mut i: usize, set: &[u8]| {
        while bytes.get(i).is_some_and(|b| set.contains(b)) {
            i += 1;
        }
        i
    };
    let word_at = |i: usize, word: &[u8]| {
        bytes.get(i..i + word.len()).is_some_and(|run| run.eq_ignore_ascii_case(word))
    };
    for at in (0..bytes.len()).filter(|&at| word_at(at, b"trace")) {
        let mut i = at + 5;
        if matches!(bytes.get(i), Some(b'_' | b'-' | b'.')) {
            i += 1;
        }
        if !word_at(i, b"id") {
            continue;
        }
        // Closing quote of the key, `=` or `:`, opening quote of the value.
        i = skip(i + 2, b"\"'\\ ");
        if !matches!(bytes.get(i), Some(b'=' | b':')) {
            continue;
        }
        i = skip(i + 1, b"\"'\\ ");
        if hex_run(bytes, i, 32) && !bytes.get(i + 32).is_some_and(u8::is_ascii_alphanumeric) {
            if let Some(id) = valid_trace_id(&bytes[i..i + 32]) {
                return Some(id);
            }
        }
    }
    (0..bytes.len().saturating_sub(54)).find_map(|at| {
        let boundary = |i: usize| !bytes.get(i).is_some_and(u8::is_ascii_alphanumeric);
        if (at > 0 && !boundary(at - 1)) || !boundary(at + 55) {
            return None;
        }
        traceparent_at(bytes, at).and_then(valid_trace_id)
    })
}

#[cfg(test)]
#[path = "tests/log_patterns_tests.rs"]
mod tests;
