use clap::{Parser, Subcommand};
use std::time::Duration;

use crate::config::ConfigOverrides;
use crate::data::verify::{FailOn, WorkloadRef, parse_duration};
use crate::log_insights::PatternArgs;

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Parser)]
#[command(name = "cluster")]
#[command(about = "A fast, interactive terminal UI for monitoring Kubernetes cluster health")]
#[command(version = VERSION)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,

    #[command(flatten)]
    pub config: ConfigOverrides,

    /// Upgrade cluster-cli in place using the method it was installed with
    #[arg(long, global = true)]
    pub upgrade: bool,

    /// Check whether a newer release is available, without installing it
    #[arg(long, global = true)]
    pub check_update: bool,

    /// Draw the interface without colors (also enabled by the NO_COLOR environment variable)
    #[arg(long, global = true)]
    pub no_color: bool,

    /// Show version, detected install method, and config directory
    #[arg(long, global = true)]
    pub info: bool,

    /// Record the installer used by this binary
    #[arg(
        long,
        hide = true,
        value_name = "METHOD",
        value_parser = ["curl", "homebrew", "cargo"],
        global = true
    )]
    pub record_install_method: Option<String>,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Get cluster health status with optional JSON output
    Status {
        /// Output as JSON
        #[arg(long)]
        json: bool,

        /// Include detailed findings (with --json)
        #[arg(long)]
        verbose: bool,

        #[command(flatten)]
        kubectl_opts: KubectlOptions,
    },

    /// List cluster incidents
    Incidents {
        /// Output as JSON
        #[arg(long)]
        json: bool,

        /// Include all incidents instead of top 10
        #[arg(long)]
        verbose: bool,

        #[command(flatten)]
        kubectl_opts: KubectlOptions,
    },

    /// List pods in the cluster
    Pods {
        /// Output as JSON
        #[arg(long)]
        json: bool,

        /// Include container details (with --json)
        #[arg(long)]
        verbose: bool,

        #[command(flatten)]
        kubectl_opts: KubectlOptions,
    },

    /// List nodes in the cluster
    Nodes {
        /// Output as JSON
        #[arg(long)]
        json: bool,

        /// Include node conditions (with --json)
        #[arg(long)]
        verbose: bool,

        #[command(flatten)]
        kubectl_opts: KubectlOptions,
    },

    /// Stream logs from a pod
    Logs {
        /// Pod name
        #[arg(required_unless_present = "workload", conflicts_with = "workload")]
        pod: Option<String>,

        /// Container name (if pod has multiple containers)
        #[arg(short, long)]
        container: Option<String>,

        /// Number of lines to show from the end
        #[arg(long, default_value = "100")]
        tail: usize,

        /// Follow log output
        #[arg(short, long)]
        follow: bool,

        /// Include timestamps
        #[arg(long)]
        timestamps: bool,

        #[command(flatten)]
        patterns: PatternArgs,

        #[command(flatten)]
        kubectl_opts: KubectlOptions,
    },

    /// Start an MCP server over stdio
    Mcp,

    /// Show Argo CD, Flux and Helm delivery state (all namespaces unless -n is given)
    Delivery {
        /// Output as JSON
        #[arg(long)]
        json: bool,

        /// Include messages and unhealthy resources in the text output
        #[arg(long)]
        verbose: bool,

        /// Only query one source
        #[arg(long, value_enum)]
        source: Option<crate::delivery::Source>,

        #[command(flatten)]
        kubectl_opts: KubectlOptions,
    },

    /// Verify that a rollout is healthy, for CI/CD pipelines
    #[command(after_help = "Exit codes:\n  \
        0  healthy\n  \
        1  rollout failed or regressed\n  \
        2  timed out still progressing (or paused / not verifiable)\n  \
        3  usage or kubectl error")]
    Verify {
        /// Workload as <kind>/<name>: deploy|deployment, sts|statefulset, ds|daemonset
        #[arg(value_name = "KIND/NAME")]
        workload: WorkloadRef,

        /// How long the rollout may take to complete (e.g. 90s, 5m)
        #[arg(long, default_value = "5m", value_parser = parse_duration)]
        timeout: Duration,

        /// How long to watch the new pods after the rollout completes
        #[arg(long, default_value = "60s", value_parser = parse_duration)]
        settle: Duration,

        /// Least severe finding that fails the verification
        #[arg(long, value_enum, default_value_t)]
        fail_on: FailOn,

        /// Print the result as JSON (progress goes to stderr)
        #[arg(long)]
        json: bool,

        #[command(flatten)]
        kubectl_opts: KubectlOptions,
    },

    /// Compare each workload's requests with its usage and suggest requests
    Rightsizing {
        /// Output as JSON
        #[arg(long)]
        json: bool,

        /// Prometheus lookback, e.g. 12h or 7d (default: [prometheus].window, then 7d)
        #[arg(long)]
        window: Option<String>,

        /// Prometheus usage percentile, above 0 and at most 1 (default: 0.95)
        #[arg(long)]
        percentile: Option<f64>,

        /// Prometheus base URL; overrides CLUSTER_PROMETHEUS_URL and [prometheus].url
        #[arg(long, value_name = "URL")]
        prometheus_url: Option<String>,

        #[command(flatten)]
        kubectl_opts: KubectlOptions,
    },

    /// Estimate costs: priced right-sizing, idle resources and chargeback
    Cost(crate::cost_cmd::CostArgs),

    /// List and import color themes
    Theme {
        #[command(subcommand)]
        action: ThemeCommand,
    },
}

#[derive(Subcommand)]
pub enum ThemeCommand {
    /// List built-in and custom themes
    List,

    /// Convert a Ghostty theme or iTerm2 .itermcolors file into a custom theme
    Import {
        /// Theme file to convert
        file: std::path::PathBuf,

        /// Name for the new theme (defaults to the file name)
        #[arg(long)]
        name: Option<String>,

        /// Replace an existing custom theme with the same name
        #[arg(long)]
        force: bool,
    },
}

#[derive(Parser, Clone, Default)]
pub struct KubectlOptions {
    /// Kubernetes context to use
    #[arg(long)]
    pub context: Option<String>,

    /// Kubernetes namespace (defaults to context namespace or "default")
    #[arg(short = 'n', long)]
    pub namespace: Option<String>,
}

/// Whether colors are disabled: `--no-color`, or `NO_COLOR` set to any
/// non-empty value (https://no-color.org).
pub fn colors_disabled(flag: bool, no_color_env: Option<&std::ffi::OsStr>) -> bool {
    flag || no_color_env.is_some_and(|value| !value.is_empty())
}

/// Whether these process arguments invoke `verify`, so that usage errors can
/// exit with its error code: clap's default (2) means "timed out" there.
pub fn is_verify_invocation(args: impl IntoIterator<Item = std::ffi::OsString>) -> bool {
    use clap::CommandFactory;
    let command = Cli::command();
    args.into_iter()
        .skip(1)
        .find_map(|arg| {
            let arg = arg.to_str()?;
            command.find_subcommand(arg).map(|sub| sub.get_name() == "verify")
        })
        .unwrap_or(false)
}

impl Cli {
    #[allow(dead_code)]
    pub fn is_terminal_command(&self) -> bool {
        self.upgrade
            || self.check_update
            || self.info
            || self.record_install_method.is_some()
            || self.command.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_are_disabled_by_flag_or_non_empty_no_color() {
        use std::ffi::OsStr;
        assert!(!colors_disabled(false, None));
        assert!(!colors_disabled(false, Some(OsStr::new(""))), "an empty NO_COLOR is ignored");
        assert!(colors_disabled(false, Some(OsStr::new("1"))));
        assert!(colors_disabled(true, None));
        assert!(Cli::try_parse_from(["cluster", "--no-color"]).unwrap().no_color);
    }

    #[test]
    fn cli_definition_is_valid() {
        // Catches conflicting flags, such as two arguments claiming `-n`.
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }

    #[test]
    fn logs_takes_namespace_from_n_and_tail_from_long_flag() {
        let cli =
            Cli::try_parse_from(["cluster", "logs", "api", "-n", "prod", "--tail", "20"]).unwrap();
        let Some(Commands::Logs { tail, kubectl_opts, .. }) = cli.command else {
            panic!("expected the logs command");
        };
        assert_eq!(tail, 20);
        assert_eq!(kubectl_opts.namespace.as_deref(), Some("prod"));
    }

    #[test]
    fn rightsizing_takes_prometheus_flags() {
        let cli = Cli::try_parse_from([
            "cluster",
            "rightsizing",
            "--json",
            "-n",
            "prod",
            "--window",
            "12h",
            "--percentile",
            "0.99",
            "--prometheus-url",
            "http://localhost:9090",
        ])
        .unwrap();
        let Some(Commands::Rightsizing { json, window, percentile, prometheus_url, kubectl_opts }) =
            cli.command
        else {
            panic!("expected the rightsizing command");
        };
        assert!(json);
        assert_eq!(window.as_deref(), Some("12h"));
        assert_eq!(percentile, Some(0.99));
        assert_eq!(prometheus_url.as_deref(), Some("http://localhost:9090"));
        assert_eq!(kubectl_opts.namespace.as_deref(), Some("prod"));
    }

    #[test]
    fn verify_cli_parsing() {
        let cli = Cli::try_parse_from(["cluster", "status", "--json"]).unwrap();
        assert!(matches!(cli.command, Some(Commands::Status { json: true, .. })));
    }

    fn parse_verify(args: &[&str]) -> Result<Commands, clap::Error> {
        let argv = ["cluster", "verify"].iter().chain(args);
        Cli::try_parse_from(argv).map(|cli| cli.command.expect("a subcommand"))
    }

    #[test]
    fn verify_accepts_every_kind_and_alias() {
        use crate::data::verify::TargetKind;
        for (input, kind) in [
            ("deploy/api", TargetKind::Deployment),
            ("deployment/api", TargetKind::Deployment),
            ("sts/api", TargetKind::StatefulSet),
            ("StatefulSet/api", TargetKind::StatefulSet),
            ("ds/api", TargetKind::DaemonSet),
            ("daemonset/api", TargetKind::DaemonSet),
        ] {
            let Commands::Verify { workload, .. } = parse_verify(&[input]).unwrap() else {
                panic!("expected verify");
            };
            assert_eq!(workload, WorkloadRef { kind, name: "api".to_string() }, "{input}");
        }
        for input in ["api", "pod/api", "deploy/", "deploy/-n", "deploy/a b", "deploy/API"] {
            assert!(parse_verify(&[input]).is_err(), "{input} should be rejected");
        }
    }

    #[test]
    fn verify_reads_durations_namespace_and_defaults() {
        let command = parse_verify(&[
            "deploy/api",
            "-n",
            "prod",
            "--context",
            "ci",
            "--timeout",
            "5m",
            "--settle",
            "90s",
            "--fail-on",
            "warning",
            "--json",
        ])
        .unwrap();
        let Commands::Verify { timeout, settle, fail_on, json, kubectl_opts, .. } = command else {
            panic!("expected verify");
        };
        assert_eq!(timeout, Duration::from_secs(300));
        assert_eq!(settle, Duration::from_secs(90));
        assert_eq!(fail_on, FailOn::Warning);
        assert!(json);
        assert_eq!(kubectl_opts.namespace.as_deref(), Some("prod"));
        assert_eq!(kubectl_opts.context.as_deref(), Some("ci"));

        let Commands::Verify { timeout, settle, fail_on, .. } = parse_verify(&["sts/db"]).unwrap()
        else {
            panic!("expected verify");
        };
        assert_eq!((timeout.as_secs(), settle.as_secs()), (300, 60));
        assert_eq!(fail_on, FailOn::Critical);
        assert!(parse_verify(&["sts/db", "--timeout", "soon"]).is_err());
    }

    #[test]
    fn usage_errors_are_attributed_to_verify_only_when_it_is_the_subcommand() {
        let args = |line: &str| line.split(' ').map(Into::into).collect::<Vec<_>>();
        assert!(is_verify_invocation(args("cluster verify pod/x")));
        assert!(is_verify_invocation(args("cluster -n prod verify")));
        assert!(!is_verify_invocation(args("cluster logs verify")));
        assert!(!is_verify_invocation(args("cluster --bogus")));
    }

    #[test]
    fn hidden_record_install_method_accepts_supported_source() {
        let cli = Cli::try_parse_from(["cluster", "--record-install-method", "curl"])
            .expect("curl should be accepted");

        assert_eq!(cli.record_install_method.as_deref(), Some("curl"));
    }

    #[test]
    fn hidden_record_install_method_rejects_unknown_source() {
        assert!(Cli::try_parse_from(["cluster", "--record-install-method", "apt"]).is_err());
    }
}
