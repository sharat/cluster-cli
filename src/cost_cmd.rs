//! `cluster cost`: collect the data, query OpenCost when configured, and print
//! the report. The pricing and waste rules live in `cluster_core::data::cost`.

use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Result, bail};
use clap::Args;

use crate::cli::KubectlOptions;
use crate::config::Config;
use crate::data::collector;
use crate::data::cost::{
    CostReport, GroupBy, OpenCostData, Pricing, ReportOptions, build_report, fetch_inputs,
    format_money, parse_opencost, write_chargeback_csv,
};
use crate::data::models::ALL_NAMESPACES;
use crate::json_output::JsonOutput;

const OPENCOST_TIMEOUT: Duration = Duration::from_secs(10);
const TOP_WORKLOADS: usize = 10;

#[derive(Args, Clone, Default)]
pub struct CostArgs {
    /// Output as JSON
    #[arg(long)]
    pub json: bool,

    /// Report on all namespaces
    #[arg(short = 'A', long, conflicts_with = "namespace")]
    pub all_namespaces: bool,

    /// Group chargeback by `namespace` or `label=<key>`
    #[arg(long, value_name = "GROUP", value_parser = GroupBy::parse)]
    pub by: Option<GroupBy>,

    /// Also look for idle and wasted resources
    #[arg(long)]
    pub waste: bool,

    /// Write the chargeback rows to a new CSV file in the current directory
    #[arg(long, value_name = "FILE")]
    pub csv: Option<PathBuf>,

    /// Price of one CPU core for one hour
    #[arg(long, value_name = "PRICE")]
    pub cpu_price: Option<f64>,

    /// Price of one GiB of memory for one hour
    #[arg(long, value_name = "PRICE")]
    pub memory_price: Option<f64>,

    #[command(flatten)]
    pub kubectl_opts: KubectlOptions,
}

/// Collect and price the cluster data for `args`.
pub async fn collect_report(config: &Config, args: &CostArgs) -> Result<CostReport> {
    match args.kubectl_opts.context.clone() {
        Some(context) => {
            collector::with_context(context.clone(), collect(config, args, Some(context))).await
        }
        None => {
            let context = collector::fetch_current_context().await.ok();
            collect(config, args, context).await
        }
    }
}

async fn collect(config: &Config, args: &CostArgs, context: Option<String>) -> Result<CostReport> {
    let cost = config.cost.clone().unwrap_or_default();
    let pricing = Pricing::resolve(&cost, args.cpu_price, args.memory_price)?;
    let scope = if args.all_namespaces {
        ALL_NAMESPACES.to_string()
    } else {
        args.kubectl_opts
            .namespace
            .clone()
            .or_else(|| Some(config.namespace.clone()).filter(|ns| !ns.is_empty()))
            .unwrap_or_else(|| "default".to_string())
    };

    let url = cost.opencost_url.as_deref().filter(|url| !url.trim().is_empty());
    let opencost = async {
        match url {
            Some(url) => Some(
                fetch_opencost(url, cost.opencost_allow_insecure)
                    .await
                    .map_err(|err| format!("{err:#}")),
            ),
            None => None,
        }
    };
    let (inputs, opencost) =
        tokio::join!(fetch_inputs(&scope, args.waste, pricing.has_pool_prices()), opencost);

    let options = ReportOptions {
        scope: &scope,
        context,
        by: args.by.clone().unwrap_or_default(),
        include_waste: args.waste,
        now: jiff::Timestamp::now(),
    };
    Ok(build_report(&inputs?, &pricing, opencost, options))
}

/// Accept https anywhere and plain http only to this machine, unless the config
/// opts out. URLs carrying credentials are refused.
fn opencost_base(url: &str, allow_insecure: bool) -> Result<reqwest::Url> {
    let parsed =
        reqwest::Url::parse(url.trim()).map_err(|err| anyhow::anyhow!("invalid URL: {err}"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("opencost_url must not contain credentials");
    }
    match parsed.scheme() {
        "https" => {}
        "http" if allow_insecure || is_loopback(&parsed) => {}
        "http" => bail!(
            "opencost_url uses plain http to a remote host; use https or set \
             opencost_allow_insecure = true"
        ),
        other => bail!("opencost_url must be http or https, not {other}"),
    }
    Ok(parsed)
}

fn is_loopback(url: &reqwest::Url) -> bool {
    let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']);
    host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// GET the namespace and controller allocations. The client sends no
/// credentials and follows no redirects.
async fn fetch_opencost(url: &str, allow_insecure: bool) -> Result<OpenCostData> {
    let base = opencost_base(url, allow_insecure)?;
    let mut builder = reqwest::Client::builder()
        .timeout(OPENCOST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none());
    if is_loopback(&base) {
        // A proxy would resolve "localhost" to itself.
        builder = builder.no_proxy();
    }
    let client = builder.build()?;
    let get = |aggregate: &'static str| {
        let mut url = base.clone();
        url.set_path(&format!("{}/allocation/compute", base.path().trim_end_matches('/')));
        url.set_query(Some(&format!("window=7d&aggregate={aggregate}")));
        let request = client.get(url);
        async move {
            let response = request.send().await.map_err(reqwest::Error::without_url)?;
            let status = response.status();
            if !status.is_success() {
                bail!("OpenCost returned HTTP {status}");
            }
            Ok(response.text().await.map_err(reqwest::Error::without_url)?)
        }
    };
    let (namespaces, controllers) = tokio::try_join!(get("namespace"), get("controller"))?;
    parse_opencost(&namespaces, &controllers)
}

pub async fn handle_cost(args: &CostArgs, config: &Config) -> Result<()> {
    let report = collect_report(config, args).await?;

    if let Some(path) = &args.csv {
        let path = path.to_string_lossy();
        let rows = write_chargeback_csv(&report, &path).map_err(anyhow::Error::msg)?;
        // stderr keeps `--json` output parseable.
        eprintln!("Wrote {rows} chargeback rows to {path}");
    }

    if args.json {
        println!("{}", serde_json::to_string_pretty(&JsonOutput::new(report))?);
    } else {
        print!("{}", render(&report, args.by.is_some()));
    }
    Ok(())
}

fn render(report: &CostReport, show_chargeback: bool) -> String {
    let money = |amount: f64| format_money(&report.currency, amount);
    let scope = if report.scope == ALL_NAMESPACES { "all namespaces" } else { &report.scope };
    let totals = &report.totals;
    let mut out = format!("Cluster Cost (estimate, per month)\n{}\n", "=".repeat(34));
    if let Some(context) = &report.context {
        out.push_str(&format!("Context:     {context}\n"));
    }
    out.push_str(&format!("Scope:       {scope}\n"));
    out.push_str(&format!(
        "Prices:      {} per core-hour {}, per GiB-hour {} [{}]\n\n",
        report.currency,
        report.pricing.cpu_core_hour,
        report.pricing.memory_gib_hour,
        report.pricing.source.label(),
    ));
    for (name, amount, source) in [
        ("Allocated:  ", totals.allocated_monthly, totals.allocated_source),
        ("Used:       ", totals.used_monthly, totals.used_source),
        ("Reclaimable:", totals.reclaimable_monthly, totals.reclaimable_source),
    ] {
        out.push_str(&format!("{name} {} [{}]\n", money(amount), source.label()));
    }

    let reclaimable: Vec<_> =
        report.workloads.iter().filter(|w| w.reclaimable_monthly > 0.0).collect();
    out.push_str("\nTop workloads by reclaimable cost\n");
    if reclaimable.is_empty() {
        out.push_str("  none\n");
    }
    for workload in reclaimable.iter().take(TOP_WORKLOADS) {
        out.push_str(&format!(
            "  {:<48} {:>14} of {} allocated [{}]\n",
            format!("{}/{}/{}", workload.namespace, workload.kind, workload.name),
            money(workload.reclaimable_monthly),
            money(workload.allocated_monthly),
            workload.allocated_source.label(),
        ));
    }

    if show_chargeback {
        out.push_str(&format!(
            "\nChargeback by {} (used and reclaimable: {})\n",
            report.chargeback.by,
            report.pricing.source.label()
        ));
        for row in &report.chargeback.rows {
            out.push_str(&format!(
                "  {:<32} allocated {} [{}], used {}, reclaimable {}\n",
                row.key,
                money(row.allocated_monthly),
                row.allocated_source.label(),
                money(row.used_monthly),
                money(row.reclaimable_monthly),
            ));
        }
    }

    if let Some(waste) = &report.waste {
        out.push_str(&format!("\nIdle and wasted resources ({})\n", waste.len()));
        for finding in waste {
            let target = match &finding.namespace {
                Some(namespace) => format!("{namespace}/{}", finding.name),
                None => finding.name.clone(),
            };
            let cost = finding
                .monthly_cost
                .map(|c| format!(" (~{}/month at your configured price)", money(c)))
                .unwrap_or_default();
            out.push_str(&format!(
                "  [{}] {} {target}: {}{cost}\n      {}\n",
                finding.severity, finding.kind, finding.detail, finding.command
            ));
        }
    }

    if !report.notes.is_empty() {
        out.push_str("\nNotes\n");
        for note in &report.notes {
            out.push_str(&format!("  - {note}\n"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    use clap::Parser;
    use serde_json::{Value, json};

    use super::*;
    use crate::cli::{Cli, Commands};
    use crate::data::cost::{CostInputs, PriceSource};

    fn parse(args: &[&str]) -> CostArgs {
        match Cli::try_parse_from(args).expect("valid command line").command {
            Some(Commands::Cost(args)) => args,
            _ => panic!("expected the cost command"),
        }
    }

    #[test]
    fn cost_cli_parsing() {
        let args = parse(&[
            "cluster",
            "cost",
            "--json",
            "-A",
            "--waste",
            "--by",
            "label=team",
            "--csv",
            "out.csv",
            "--cpu-price",
            "0.05",
            "--memory-price",
            "0.006",
        ]);
        assert!(args.json && args.all_namespaces && args.waste);
        assert_eq!(args.by, Some(GroupBy::Label("team".to_string())));
        assert_eq!(args.csv, Some(PathBuf::from("out.csv")));
        assert_eq!((args.cpu_price, args.memory_price), (Some(0.05), Some(0.006)));
        let scoped = parse(&["cluster", "cost", "-n", "prod"]);
        assert_eq!(scoped.kubectl_opts.namespace.as_deref(), Some("prod"));

        for bad in [
            &["cluster", "cost", "-A", "-n", "prod"][..],
            &["cluster", "cost", "--by", "node"],
            &["cluster", "status", "--cpu-price", "1"],
        ] {
            assert!(Cli::try_parse_from(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn opencost_url_must_be_https_or_local_http() {
        for good in [
            "https://opencost.example.com",
            "http://localhost:9003",
            "http://127.0.0.1:9003/",
            "http://[::1]:9003",
        ] {
            assert!(opencost_base(good, false).is_ok(), "{good}");
        }
        for bad in [
            "http://opencost.example.com",
            "http://localhost.example.com",
            "file:///etc/passwd",
            "https://user:secret@opencost.example.com",
            "not a url",
        ] {
            assert!(opencost_base(bad, false).is_err(), "{bad}");
        }
        assert!(opencost_base("http://opencost.svc:9003", true).is_ok());
    }

    /// Answer the two allocation requests with `body` and return their request
    /// lines.
    fn serve(body: &'static str) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/model", listener.local_addr().expect("address"));
        let server = std::thread::spawn(move || {
            (0..2)
                .map(|_| {
                    let (mut stream, _) = listener.accept().expect("accept");
                    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                    let mut head = Vec::new();
                    let mut line = String::new();
                    while reader.read_line(&mut line).expect("read") > 2 {
                        head.push(line.trim().to_string());
                        line.clear();
                    }
                    let headers = head.join("\n").to_ascii_lowercase();
                    assert!(!headers.contains("authorization:"));
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .expect("write");
                    head[0].clone()
                })
                .collect()
        });
        (url, server)
    }

    #[tokio::test]
    async fn opencost_is_read_with_two_gets_and_no_credentials() {
        let (url, server) =
            serve(r#"{"code":200,"data":[{"shop":{"minutes":10080,"totalCost":7}}]}"#);
        let data = fetch_opencost(&url, false).await.expect("fetch");
        assert!(data.namespaces.contains_key("shop"));
        let mut requests = server.join().expect("server");
        requests.sort();
        assert_eq!(
            requests,
            [
                "GET /model/allocation/compute?window=7d&aggregate=controller HTTP/1.1",
                "GET /model/allocation/compute?window=7d&aggregate=namespace HTTP/1.1",
            ]
        );
    }

    #[tokio::test]
    async fn an_unreachable_opencost_is_an_error() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let closed = format!("http://{}", listener.local_addr().expect("address"));
        drop(listener);
        assert!(fetch_opencost(&closed, false).await.is_err());
    }

    fn sample_report() -> CostReport {
        let inputs = CostInputs {
            pods: vec![json!({
                "metadata": {"name": "api", "namespace": "shop"},
                "spec": {"containers": [{"name": "a", "resources":
                    {"requests": {"cpu": "1", "memory": "1Gi"}}}]},
                "status": {"phase": "Running"}
            })],
            top_output: "api 0m 0Mi\n".to_string(),
            pvcs: Some(vec![json!({
                "metadata": {"name": "orphan", "namespace": "shop"},
                "status": {"phase": "Bound", "capacity": {"storage": "1Gi"}}
            })]),
            ..CostInputs::default()
        };
        let pricing = Pricing::resolve(&Default::default(), None, None).expect("pricing");
        let options = ReportOptions {
            scope: "shop",
            context: Some("kind".to_string()),
            by: GroupBy::Namespace,
            include_waste: true,
            now: jiff::Timestamp::now(),
        };
        build_report(&inputs, &pricing, None, options)
    }

    fn keys(value: &Value) -> Vec<&str> {
        let mut keys: Vec<_> =
            value.as_object().expect("object").keys().map(String::as_str).collect();
        keys.sort_unstable();
        keys
    }

    #[test]
    fn json_output_has_the_documented_shape() {
        let report = sample_report();
        assert_eq!(report.pricing.source, PriceSource::ExampleDefaults);
        let json = serde_json::to_value(JsonOutput::new(report)).expect("serialize");
        assert_eq!(keys(&json), ["data", "version"]);
        let data = &json["data"];
        assert_eq!(
            keys(data),
            [
                "chargeback",
                "context",
                "currency",
                "hours_per_month",
                "notes",
                "pricing",
                "scope",
                "totals",
                "waste",
                "workloads"
            ]
        );
        assert_eq!(
            keys(&data["totals"]),
            [
                "allocated_monthly",
                "allocated_source",
                "reclaimable_monthly",
                "reclaimable_source",
                "used_monthly",
                "used_source"
            ]
        );
        assert_eq!(
            keys(&data["workloads"][0]),
            [
                "allocated_monthly",
                "allocated_source",
                "kind",
                "measured_pods",
                "name",
                "namespace",
                "pods",
                "reclaimable_cpu_millicores",
                "reclaimable_memory_mb",
                "reclaimable_monthly",
                "suggested_cpu_millicores",
                "suggested_memory_mb",
                "used_monthly",
                "verdict"
            ]
        );
        assert_eq!(
            keys(&data["chargeback"]["rows"][0]),
            [
                "allocated_monthly",
                "allocated_source",
                "key",
                "pods",
                "reclaimable_monthly",
                "used_monthly"
            ]
        );
        assert_eq!(
            keys(&data["waste"][0]),
            ["command", "detail", "kind", "name", "namespace", "rule", "severity"]
        );
    }

    #[test]
    fn human_output_names_the_pricing_source_next_to_every_total() {
        let text = render(&sample_report(), true);
        for label in ["Allocated:", "Used:", "Reclaimable:"] {
            let line = text.lines().find(|l| l.starts_with(label)).expect(label);
            assert!(line.ends_with("[price model (example defaults)]"), "{line}");
        }
        assert!(text.contains("Chargeback by namespace"));
        assert!(text.contains("kubectl get pvc orphan -n shop -o yaml"));
    }
}
