//! Optional Prometheus usage data for right-sizing.
//!
//! cluster-cli only ever sends plain HTTP GETs to a Prometheus-compatible API
//! (`/api/v1/query`, `/api/v1/query_range` and `/api/v1/status/buildinfo`)
//! at a URL the user configured. It never sends kubeconfig credentials there
//! and never tunnels through the Kubernetes API server. The query builders and
//! response parsers are pure so they can be tested without a network.

use std::collections::{BTreeMap, HashSet};
use std::error::Error as _;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use reqwest::{StatusCode, Url};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::data::models::{ALL_NAMESPACES, PodOwner};

/// Environment variable that overrides `[prometheus].url`.
pub const URL_ENV: &str = "CLUSTER_PROMETHEUS_URL";
pub const DEFAULT_WINDOW: &str = "7d";
pub const DEFAULT_PERCENTILE: f64 = 0.95;
pub const DEFAULT_TIMEOUT_SECS: u64 = 10;

/// Range of the `rate()` over the CPU counter.
const RATE_RANGE: &str = "5m";
/// Subquery resolution bounds, in seconds.
const MIN_STEP_SECS: u64 = 15;
const MAX_STEP_SECS: u64 = 300;

/// The `[prometheus]` table of the config file.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct PrometheusConfig {
    /// Base URL of the Prometheus API. Unset means Prometheus is not used.
    pub url: Option<String>,
    /// Name of the environment variable holding a bearer token. The token
    /// itself is never read from the config file.
    pub token_env: Option<String>,
    /// PEM bundle of extra CA certificates to trust.
    pub ca_file: Option<PathBuf>,
    /// Timeout of each HTTP request.
    pub timeout_secs: u64,
    /// How far back to look, as a Prometheus duration.
    pub window: String,
    /// Percentile of usage that requests are compared with (0 to 1).
    pub percentile: f64,
    /// Allow `http://` to a host other than the local machine.
    pub allow_insecure_http: bool,
    /// Label names, for setups that relabel cAdvisor metrics.
    pub job_labels: JobLabels,
}

impl Default for PrometheusConfig {
    fn default() -> Self {
        Self {
            url: None,
            token_env: None,
            ca_file: None,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            window: DEFAULT_WINDOW.to_string(),
            percentile: DEFAULT_PERCENTILE,
            allow_insecure_http: false,
            job_labels: JobLabels::default(),
        }
    }
}

/// `[prometheus.job_labels]`: which labels identify a container, and
/// optionally which scrape job to read.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct JobLabels {
    pub namespace: String,
    pub pod: String,
    pub container: String,
    /// When set, only series with `job="<value>"` are read.
    pub job: Option<String>,
}

impl Default for JobLabels {
    fn default() -> Self {
        Self {
            namespace: "namespace".to_string(),
            pod: "pod".to_string(),
            container: "container".to_string(),
            job: None,
        }
    }
}

/// Values given on the command line or by an MCP call.
#[derive(Debug, Clone, Copy, Default)]
pub struct Overrides<'a> {
    pub url: Option<&'a str>,
    pub window: Option<&'a str>,
    pub percentile: Option<f64>,
}

/// A validated Prometheus duration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    text: String,
    secs: u64,
}

impl Window {
    pub fn parse(text: &str) -> Result<Self> {
        let invalid = || anyhow!("invalid window {text:?}: use a duration such as 30m, 12h or 7d");
        let mut rest = text;
        let mut millis: u64 = 0;
        while !rest.is_empty() {
            let digits = rest.find(|c: char| !c.is_ascii_digit()).ok_or_else(invalid)?;
            let value: u64 = rest[..digits].parse().map_err(|_| invalid())?;
            rest = &rest[digits..];
            let (unit, scale) = [
                ("ms", 1),
                ("s", 1_000),
                ("m", 60_000),
                ("h", 3_600_000),
                ("d", 86_400_000),
                ("w", 604_800_000),
                ("y", 31_536_000_000),
            ]
            .into_iter()
            .find(|(unit, _)| rest.starts_with(unit))
            .ok_or_else(invalid)?;
            rest = &rest[unit.len()..];
            millis = value
                .checked_mul(scale)
                .and_then(|part| millis.checked_add(part))
                .ok_or_else(invalid)?;
        }
        if millis < 60_000 {
            bail!("invalid window {text:?}: it must be at least 1m");
        }
        Ok(Self { text: text.to_string(), secs: millis / 1000 })
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Subquery resolution: 5m, or finer for windows too short to hold a
    /// useful number of 5m steps.
    fn step(&self) -> String {
        let secs = (self.secs / 10).clamp(MIN_STEP_SECS, MAX_STEP_SECS);
        if secs % 60 == 0 { format!("{}m", secs / 60) } else { format!("{secs}s") }
    }
}

/// Everything needed to query Prometheus, already validated.
#[derive(Debug, Clone)]
pub struct Settings {
    pub url: Url,
    pub token_env: Option<String>,
    pub ca_file: Option<PathBuf>,
    pub timeout: Duration,
    pub window: Window,
    pub percentile: f64,
    pub labels: JobLabels,
}

/// Merge the config file, `CLUSTER_PROMETHEUS_URL` (`env_url`) and the
/// command line. Returns None when no URL is configured anywhere.
///
/// Precedence for the URL: command line, then environment, then config file.
/// For window and percentile: command line, then config file.
pub fn resolve(
    config: &PrometheusConfig,
    overrides: Overrides<'_>,
    env_url: Option<&str>,
) -> Result<Option<Settings>> {
    let window = Window::parse(overrides.window.unwrap_or(&config.window))?;
    let percentile = overrides.percentile.unwrap_or(config.percentile);
    if !(percentile > 0.0 && percentile <= 1.0) {
        bail!("invalid percentile {percentile}: use a value above 0 and at most 1, e.g. 0.95");
    }

    let url = [overrides.url, env_url, config.url.as_deref()]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|url| !url.is_empty());
    let Some(url) = url else { return Ok(None) };
    let url = validate_url(url, config.allow_insecure_http)?;

    let labels = config.job_labels.clone();
    for name in [&labels.namespace, &labels.pod, &labels.container] {
        let valid = name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !valid {
            bail!("invalid Prometheus label name {name:?} in [prometheus.job_labels]");
        }
    }

    Ok(Some(Settings {
        url,
        token_env: config.token_env.clone().filter(|name| !name.is_empty()),
        ca_file: config.ca_file.clone(),
        timeout: Duration::from_secs(config.timeout_secs.clamp(1, 300)),
        window,
        percentile,
        labels,
    }))
}

fn is_loopback(url: &Url) -> bool {
    matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

/// Require https except towards the local machine, unless explicitly allowed.
/// Errors never repeat the URL, which may carry a password.
pub fn validate_url(raw: &str, allow_insecure_http: bool) -> Result<Url> {
    let url = Url::parse(raw).map_err(|err| anyhow!("invalid Prometheus URL: {err}"))?;
    if !url.username().is_empty() || url.password().is_some() {
        bail!("invalid Prometheus URL: credentials in the URL are not supported, use token_env");
    }
    if url.query().is_some() || url.fragment().is_some() {
        bail!("invalid Prometheus URL: it must not contain a query or fragment");
    }
    match url.scheme() {
        "https" => Ok(url),
        "http" if allow_insecure_http || is_loopback(&url) => Ok(url),
        "http" => bail!(
            "refusing plain http to a remote Prometheus: use https, or set \
             allow_insecure_http = true in [prometheus]"
        ),
        other => bail!("invalid Prometheus URL: unsupported scheme {other:?}"),
    }
}

/// A bearer token that cannot be printed by accident.
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Read the token named by `token_env` through `lookup`.
    pub fn from_env(name: &str, lookup: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let value = lookup(name).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        value.map(Self).ok_or_else(|| {
            anyhow!("environment variable {name} (token_env) is not set or is empty")
        })
    }

    /// Remove the token from text that came from elsewhere.
    fn scrub(&self, text: &str) -> String {
        text.replace(&self.0, "<redacted>")
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// The instant queries behind one right-sizing run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Queries {
    pub cpu_percentile: String,
    pub cpu_max: String,
    pub memory_percentile: String,
    pub memory_max: String,
}

fn quote(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n"))
}

/// Build the PromQL for per-container usage in `namespace`.
///
/// The inner `max by` joins the series a container leaves behind each time it
/// restarts, and drops duplicates when two jobs scrape the same kubelet.
pub fn build_queries(
    labels: &JobLabels,
    namespace: &str,
    window: &Window,
    percentile: f64,
) -> Queries {
    let JobLabels { namespace: ns_label, pod, container, job } = labels;
    let mut matchers = Vec::new();
    if namespace != ALL_NAMESPACES {
        matchers.push(format!("{ns_label}={}", quote(namespace)));
    }
    matchers.push(format!("{container}!=\"\""));
    matchers.push(format!("{container}!=\"POD\""));
    if let Some(job) = job {
        matchers.push(format!("job={}", quote(job)));
    }
    let selector = matchers.join(",");
    let by = format!("max by ({ns_label}, {pod}, {container})");
    let range = format!("[{}:{}]", window.as_str(), window.step());

    let cpu = format!("{by} (rate(container_cpu_usage_seconds_total{{{selector}}}[{RATE_RANGE}]))");
    let memory = format!("container_memory_working_set_bytes{{{selector}}}");
    Queries {
        cpu_percentile: format!("quantile_over_time({percentile}, {cpu}{range})"),
        cpu_max: format!("max_over_time({cpu}{range})"),
        memory_percentile: format!("quantile_over_time({percentile}, {by} ({memory}){range})"),
        // Raw samples, so a short spike between subquery steps still counts.
        memory_max: format!("{by} (max_over_time({memory}[{}]))", window.as_str()),
    }
}

/// One series of a `vector` or `matrix` result, finite values only.
#[derive(Debug, Clone, PartialEq)]
pub struct Series {
    pub labels: BTreeMap<String, String>,
    pub values: Vec<f64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct QueryData {
    pub series: Vec<Series>,
    /// Warnings such as a partial response from a federated backend.
    pub warnings: Vec<String>,
}

/// Parse the body of `/api/v1/query` or `/api/v1/query_range`. NaN and
/// infinite samples are dropped, as are series left without any sample.
pub fn parse_response(body: &str) -> Result<QueryData> {
    let json: Value = serde_json::from_str(body).context("response is not JSON")?;
    let text = |value: Option<&Value>| value.and_then(Value::as_str).unwrap_or("").to_string();
    if json.get("status").and_then(Value::as_str) != Some("success") {
        bail!("query failed: {} {}", text(json.get("errorType")), text(json.get("error")));
    }
    let data = json.get("data").context("response has no data")?;
    let result_type = text(data.get("resultType"));
    if result_type != "vector" && result_type != "matrix" {
        bail!("unsupported result type {result_type:?}");
    }
    let result = data.get("result").and_then(Value::as_array).context("response has no result")?;

    let sample =
        |pair: &Value| pair.get(1)?.as_str()?.parse::<f64>().ok().filter(|value| value.is_finite());
    let series = result
        .iter()
        .filter_map(|entry| {
            let values: Vec<f64> = match entry.get("values").and_then(Value::as_array) {
                Some(pairs) => pairs.iter().filter_map(sample).collect(),
                None => entry.get("value").and_then(sample).into_iter().collect(),
            };
            if values.is_empty() {
                return None;
            }
            let labels = entry
                .get("metric")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_string())))
                .collect();
            Some(Series { labels, values })
        })
        .collect();
    let warnings = json
        .get("warnings")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|w| w.as_str().map(str::to_string))
        .collect();
    Ok(QueryData { series, warnings })
}

/// Usage of one pod (its containers added up) over the window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PodUsage {
    pub cpu_millicores: u64,
    pub memory_mb: u64,
    pub max_cpu_millicores: u64,
    pub max_memory_mb: u64,
}

/// (namespace, pod name)
pub type PodKey = (String, String);

/// Raw results of the four queries.
#[derive(Debug, Clone, Default)]
pub struct UsageData {
    pub cpu_percentile: Vec<Series>,
    pub cpu_max: Vec<Series>,
    pub memory_percentile: Vec<Series>,
    pub memory_max: Vec<Series>,
}

/// Add containers up into pods. A pod counts only when both CPU and memory
/// were measured, so a gap is not read as zero usage.
pub fn pod_usage(data: &UsageData, labels: &JobLabels) -> BTreeMap<PodKey, PodUsage> {
    let sum = |series: &[Series]| {
        let mut pods: BTreeMap<PodKey, f64> = BTreeMap::new();
        for entry in series {
            let (Some(namespace), Some(pod), Some(value)) = (
                entry.labels.get(&labels.namespace),
                entry.labels.get(&labels.pod),
                entry.values.iter().copied().reduce(f64::max),
            ) else {
                continue;
            };
            *pods.entry((namespace.clone(), pod.clone())).or_default() += value.max(0.0);
        }
        pods
    };
    let millicores = |cores: f64| (cores * 1000.0).ceil() as u64;
    let megabytes = |bytes: f64| (bytes / 1_048_576.0).ceil() as u64;

    let (cpu_max, memory_max) = (sum(&data.cpu_max), sum(&data.memory_max));
    let memory = sum(&data.memory_percentile);
    sum(&data.cpu_percentile)
        .into_iter()
        .filter_map(|(key, cpu)| {
            let memory = *memory.get(&key)?;
            let usage = PodUsage {
                cpu_millicores: millicores(cpu),
                memory_mb: megabytes(memory),
                max_cpu_millicores: millicores(cpu_max.get(&key).map_or(cpu, |m| m.max(cpu))),
                max_memory_mb: megabytes(memory_max.get(&key).map_or(memory, |m| m.max(memory))),
            };
            Some((key, usage))
        })
        .collect()
}

/// Whether `pod` is named like a pod of `owner`. Kubernetes builds the random
/// parts from an alphabet without vowels, which keeps `web` from claiming the
/// pods of `web-api`.
fn named_like(pod: &str, owner: &PodOwner) -> bool {
    let Some(rest) = pod.strip_prefix(&owner.name).and_then(|r| r.strip_prefix('-')) else {
        return false;
    };
    let random = |part: &str, min: usize, max: usize| {
        (min..=max).contains(&part.len())
            && part.chars().all(|c| "bcdfghjklmnpqrstvwxz2456789".contains(c))
    };
    match owner.kind.as_str() {
        "Deployment" => rest
            .split_once('-')
            .is_some_and(|(hash, suffix)| random(hash, 5, 10) && random(suffix, 5, 5)),
        "DaemonSet" => random(rest, 5, 5),
        // StatefulSet pods keep their names; other kinds are not predictable.
        _ => false,
    }
}

/// The highest usage among pods that this workload has since replaced, so a
/// fresh rollout does not erase what is known about the workload.
pub fn predecessor_usage(
    usage: &BTreeMap<PodKey, PodUsage>,
    namespace: &str,
    owner: &PodOwner,
    current: &HashSet<PodKey>,
) -> Option<PodUsage> {
    usage
        .iter()
        .filter(|(key, _)| key.0 == namespace && !current.contains(*key))
        .filter(|(key, _)| named_like(&key.1, owner))
        .map(|(_, usage)| *usage)
        .reduce(merge_max)
}

/// The larger of two usages, field by field.
pub fn merge_max(a: PodUsage, b: PodUsage) -> PodUsage {
    PodUsage {
        cpu_millicores: a.cpu_millicores.max(b.cpu_millicores),
        memory_mb: a.memory_mb.max(b.memory_mb),
        max_cpu_millicores: a.max_cpu_millicores.max(b.max_cpu_millicores),
        max_memory_mb: a.max_memory_mb.max(b.max_memory_mb),
    }
}

/// A GET-only client for the three endpoints cluster-cli uses.
#[derive(Debug, Clone)]
pub struct Client {
    http: reqwest::Client,
    base: Url,
    token: Option<Secret>,
}

impl Client {
    pub fn new(settings: &Settings, token: Option<Secret>) -> Result<Self> {
        // Redirects could move the token to another host or scheme.
        let mut builder = reqwest::Client::builder()
            .user_agent("cluster-cli")
            .timeout(settings.timeout)
            .redirect(reqwest::redirect::Policy::none());
        if is_loopback(&settings.url) {
            builder = builder.no_proxy();
        }
        if let Some(path) = &settings.ca_file {
            let pem = std::fs::read(path)
                .with_context(|| format!("cannot read ca_file {}", path.display()))?;
            let certificates = reqwest::Certificate::from_pem_bundle(&pem)
                .with_context(|| format!("invalid ca_file {}", path.display()))?;
            if certificates.is_empty() {
                bail!("ca_file {} holds no certificate", path.display());
            }
            builder = builder.tls_certs_merge(certificates);
        }
        let http = builder.build().context("cannot create the HTTP client")?;
        Ok(Self { http, base: settings.url.clone(), token })
    }

    /// The URL of an API path below the configured base, which may itself
    /// have a path prefix.
    fn endpoint(&self, path: &str) -> Url {
        let mut url = self.base.clone();
        let prefix = url.path().trim_end_matches('/').to_string();
        url.set_path(&format!("{prefix}{path}"));
        url
    }

    async fn get(&self, url: Url) -> Result<(StatusCode, String)> {
        let mut request = self.http.get(url);
        if let Some(token) = &self.token {
            // `bearer_auth` marks the header as sensitive.
            request = request.bearer_auth(&token.0);
        }
        let describe = |err: reqwest::Error| {
            let err = err.without_url();
            let mut message = err.to_string();
            let mut source = err.source();
            while let Some(cause) = source {
                message = format!("{message}: {cause}");
                source = cause.source();
            }
            anyhow!(self.scrub(&message))
        };
        let response = request.send().await.map_err(describe)?;
        let status = response.status();
        let body = response.text().await.map_err(describe)?;
        Ok((status, body))
    }

    fn scrub(&self, text: &str) -> String {
        self.token.as_ref().map_or_else(|| text.to_string(), |token| token.scrub(text))
    }

    /// Check that the server answers and accepts the credentials. A 404 is
    /// tolerated: some compatible backends have no buildinfo endpoint.
    pub async fn detect(&self) -> Result<()> {
        let (status, _) = self.get(self.endpoint("/api/v1/status/buildinfo")).await?;
        if status.is_success() || status == StatusCode::NOT_FOUND {
            Ok(())
        } else {
            bail!("buildinfo request returned HTTP {status}")
        }
    }

    /// Run an instant query.
    pub async fn query(&self, promql: &str) -> Result<QueryData> {
        let mut url = self.endpoint("/api/v1/query");
        url.query_pairs_mut().append_pair("query", promql);
        let (status, body) = self.get(url).await?;
        // Prometheus explains 400/422/503 in the body; prefer that.
        match parse_response(&body) {
            Ok(data) if status.is_success() => Ok(data),
            Err(err) if body.trim_start().starts_with('{') => {
                Err(anyhow!(self.scrub(&format!("HTTP {status}: {err:#}"))))
            }
            _ => bail!("query returned HTTP {status}"),
        }
    }
}

#[cfg(test)]
#[path = "tests/prometheus_tests.rs"]
mod tests;
