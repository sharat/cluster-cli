# Configuration

Configure cluster-cli with a config file or command-line arguments.

## Configuration File

cluster-cli looks for a configuration file at:

- **Linux**: `~/.config/cluster-cli/config.toml`
- **macOS**: `~/Library/Application Support/cluster-cli/config.toml`
- **Windows**: `%APPDATA%\cluster-cli\config.toml`

`cluster --info` prints the config directory for your platform.

### Example Configuration

```toml
# Kubernetes namespace to monitor
namespace = "production"

# Azure resource group (optional; accepted but not currently displayed)
resource_group = "prod-rg"

# Cluster name (optional; shown in the header instead of the kubectl context name)
cluster_name = "prod-us-east-1"

# Refresh interval in seconds (1-86400)
refresh_interval_secs = 60

# Node pool filter (AKS, EKS, GKE, Karpenter, Cluster API, kOps)
node_pool_filter = "nodepool1"

# Color theme: "terminal", "auto", or a name from `cluster theme list`
theme = "auto"
theme_dark = "tokyo-night"
theme_light = "catppuccin-latte"
```

### Configuration Options

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `namespace` | string | `""` | Kubernetes namespace to monitor |
| `resource_group` | string | unset | Azure resource group (accepted, not currently displayed) |
| `cluster_name` | string | unset | Cluster name shown in the header (falls back to the kubectl context name) |
| `refresh_interval_secs` | integer | `60` | Refresh interval (1-86400 seconds) |
| `node_pool_filter` | string | unset | Node pool label filter (TUI only) |
| `theme` | string | `"terminal"` | Color theme name, or `"auto"` |
| `theme_dark` | string | `"tokyo-night"` | Theme `auto` uses on a dark background |
| `theme_light` | string | `"catppuccin-latte"` | Theme `auto` uses on a light background |

### Cost Estimates

The optional `[cost]` table configures `cluster cost` and the `get_costs` MCP tool. Put it after the top-level keys.

```toml
[cost]
currency = "USD"             # a label; prices are not converted
cpu_core_hour = 0.031611     # example on-demand default, not your bill
memory_gib_hour = 0.004237   # example on-demand default, not your bill
storage_gib_month = 0.08     # optional: prices idle PVCs and PVs
load_balancer_month = 18.0   # optional: prices idle LoadBalancers
# opencost_url = "https://opencost.example.com"
# opencost_allow_insecure = false

# Optional overrides by node-pool name (same labels as node pool filtering)
[cost.node_pools.spot]
cpu_core_hour = 0.0095
memory_gib_hour = 0.0013
```

Leave the two base prices out to use the example defaults; reports then say `price model (example defaults)`. A pool override falls back to the base price for whatever it does not set. Negative prices are rejected.

#### OpenCost

With `opencost_url` set, `cluster cost` requests `<url>/allocation/compute?window=7d&aggregate=namespace` and `aggregate=controller` (10s timeout, redirects not followed) and uses the totals for **allocated** cost, scaled from the hours covered to a month. Used and reclaimable cost still come from the price model. On any error, or if OpenCost knows nothing about the scope, the price model is used and the report says why.

The URL must be `https`, or `http` to localhost (for example after `kubectl port-forward`, which you run yourself); `opencost_allow_insecure = true` permits plain http elsewhere. No kubeconfig or cluster credentials are sent, and URLs containing a username or password are refused. The URL is not tied to the kubectl context, so make sure it serves the cluster you are reading. OpenCost does not report a currency; the configured one is shown.

### Prometheus

Right-sizing can read usage from a Prometheus-compatible API instead of a `kubectl top` sample. It is used by [`cluster rightsizing`](headless.md#cluster-rightsizing) and the [`get_rightsizing`](mcp.md#get_rightsizing) MCP tool; the TUI still uses the peak seen this session.

```toml
[prometheus]
url = "https://prometheus.example.com"   # required to enable
token_env = "PROM_TOKEN"                 # NAME of the variable holding a bearer token
# ca_file = "/etc/ssl/private-ca.pem"
timeout_secs = 10
window = "7d"
percentile = 0.95
# allow_insecure_http = false

# Only for setups that relabel the cAdvisor metrics
# [prometheus.job_labels]
# namespace = "namespace"
# pod = "pod"
# container = "container"
# job = "kubelet"                        # read only this scrape job
```

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `url` | string | unset | Base URL, may include a path prefix |
| `token_env` | string | unset | Environment variable holding a bearer token. If set but the variable is empty, Prometheus is not queried |
| `ca_file` | path | unset | PEM bundle of extra CA certificates |
| `timeout_secs` | integer | `10` | Timeout of each request (1-300) |
| `window` | string | `"7d"` | Lookback, a Prometheus duration of at least `1m` |
| `percentile` | float | `0.95` | Above 0 and at most 1 |
| `allow_insecure_http` | boolean | `false` | Permit `http://` to a host other than this machine |
| `job_labels` | table | cAdvisor names | Label names, and optionally a `job` filter |

The URL comes from `--prometheus-url`, then `CLUSTER_PROMETHEUS_URL`, then `[prometheus].url`. `--window` and `--percentile` override the config file. The MCP tool takes no URL argument, so a client cannot redirect your token.

An invalid URL, window, percentile or label name is an error. A server that cannot be used (unreachable, rejects the token, has no cAdvisor samples) makes right-sizing fall back to `kubectl top` and say why.

#### Security

- Only HTTP GETs to `/api/v1/query`, `/api/v1/query_range` and `/api/v1/status/buildinfo` under the configured URL. Redirects are not followed.
- `https` is required unless the host is `localhost`, `127.0.0.1` or `::1`, or `allow_insecure_http = true`. With that option a token travels in clear text.
- The token is read from the environment, never from the config file, and is redacted from errors. Credentials in the URL are rejected.
- kubeconfig credentials are never sent to Prometheus, and cluster-cli does not reach Prometheus through the Kubernetes API server (`kubectl --raw` stays blocked).
- Prometheus is not limited by your Kubernetes RBAC: what it returns depends on its own access control.
- Standard proxy variables (`HTTPS_PROXY`, `NO_PROXY`) apply to remote hosts; loopback requests are never proxied.

#### Reaching an in-cluster Prometheus

Expose it yourself, outside cluster-cli, through an authenticated TLS ingress or a port-forward. Service names and ports depend on how it was installed:

```bash
kubectl port-forward -n monitoring svc/prometheus-server 9090:80
# in another terminal
cluster rightsizing -n production --prometheus-url http://127.0.0.1:9090
```

#### What it needs

The cAdvisor metrics `container_cpu_usage_seconds_total` and `container_memory_working_set_bytes`, labelled by namespace, pod and container, scraped at least every 2.5 minutes. Long windows over large namespaces can exceed the server's query limits or `timeout_secs`; narrow the window or raise the timeout.

### Namespace Resolution

The TUI picks the namespace in this order:
1. Command-line `--namespace` flag
2. Config file `namespace` setting
3. Current kubectl context namespace
4. `"default"` namespace

The TUI shows a connection error with guidance only when kubectl is missing or no context is configured; other failures to read the context namespace fall back to `"default"`.

Headless subcommands and the MCP server skip step 3: they use the `-n`/`namespace` argument, then the config file, then `"default"`.

### Refresh Interval Clamping

Refresh intervals are automatically clamped to safe ranges:
- **Minimum**: 1 second
- **Maximum**: 86400 seconds (24 hours)

Values outside this range are adjusted to the nearest bound.

## Log Trace Links

`cluster logs --patterns` and the `log_patterns` MCP tool can link trace IDs found in logs to your tracing UI:

```toml
[logs]
trace_url_template = "https://traces.example.com/trace/{trace_id}"
```

The template must contain `{trace_id}`, which is replaced by the URL-encoded trace ID; otherwise it is ignored and the report says so in `notes`. There is no default. `[logs]` is a TOML table, so put it after the top-level settings. cluster-cli only builds the link and never requests it.

## Command-Line Arguments

Command-line arguments override config file settings.

### TUI Mode

```bash
cluster [OPTIONS]
```

#### Options

| Flag | Short | Type | Description |
|------|-------|------|-------------|
| `--namespace` | `-n` | `<NAMESPACE>` | Kubernetes namespace to monitor |
| `--resource-group` | `-g` | `<RESOURCE_GROUP>` | Azure resource group (not currently displayed) |
| `--cluster` | `-c` | `<CLUSTER>` | Cluster name shown in the header |
| `--refresh` | `-r` | `<SECONDS>` | Refresh interval [default: 60] |
| `--frequency` | | `<SECONDS>` | Alias for `--refresh` |
| `--node-pool-filter` | | `<FILTER>` | Node pool name to filter |
| `--theme` | | `<NAME>` | Color theme, or `auto` |
| `--no-color` | | flag | Draw the interface without colors |
| `--check-update` | | flag | Check for newer release |
| `--upgrade` | | flag | Upgrade to latest release |
| `--info` | | flag | Show version and install info |
| `--help` | `-h` | flag | Print help |
| `--version` | `-V` | flag | Print version |

### Headless Mode

See [Headless Mode](headless.md) for JSON API subcommands.

## Themes

`--theme` overrides the config file. `NO_COLOR` and `--no-color` override both. See the [UI guide](ui.md#themes) for the built-in themes and the in-app picker (`C`).

```bash
cluster --theme dracula
cluster --theme auto
cluster theme list        # built-in and custom themes, with dark/light
```

### Auto Mode

With `theme = "auto"`, cluster-cli decides once at startup whether the background is dark or light:

1. It asks the terminal for its background color (OSC 11), waiting at most 500 ms.
2. If there is no answer, it reads the `COLORFGBG` environment variable.
3. Otherwise it assumes dark.

It then uses `theme_dark` or `theme_light`. Changing the terminal's appearance while cluster-cli is running has no effect until you restart it.

### Custom Theme Files

Put `*.toml` files in the `themes` folder of the config directory (for example `~/.config/cluster-cli/themes/mine.toml`). Only `background` and `foreground` are required:

```toml
name = "mine"             # optional, defaults to the file name; a-z 0-9 - _
appearance = "dark"       # optional: "dark" or "light"

background = "#101014"
foreground = "#e6e6e6"

muted = "#8a8a96"         # secondary text
accent = "#7aa2f7"        # keys, headings, information
highlight = "#bb9af7"     # cluster name, secondary accent
border = "#44445a"
focused_border = "#7aa2f7"
header = "#7aa2f7"        # table headers
selection_fg = "#101014"
selection_bg = "#7aa2f7"
critical = "#f7768e"
warning = "#e0af68"
elevated = "#7dcfff"
healthy = "#9ece6a"
grade_good = "#9ece6a"    # health grades A and B
grade_fair = "#e0af68"    # grade C
grade_poor = "#f7768e"    # grades D and F
log_error = "#f7768e"
log_warn = "#e0af68"
heat = ["#7dcfff", "#9ece6a", "#e0af68", "#ff9e64", "#f7768e"]    # usage, low to high
health = ["#f7768e", "#ff9e64", "#e0af68", "#9ece6a", "#9ece6a"]  # score bar, poor to good
spinner = ["#7dcfff", "#7aa2f7", "#7aa2f7", "#bb9af7"]
```

Unknown keys are rejected. A custom theme cannot take the name of a built-in one. Colors that would be hard to read (text below 4.5:1, other roles below 3:1 against the background) are replaced with a readable color, with a warning at startup and in `cluster theme list`.

### Importing Ghostty and iTerm2 Schemes

```bash
cluster theme import ~/Downloads/Some\ Scheme.itermcolors
cluster theme import /path/to/ghostty/themes/SomeTheme --name some-theme
cluster theme import scheme.itermcolors --force   # replace an earlier import
```

The command converts the file into `themes/<name>.toml` in the config directory. It only writes that file and never contacts the cluster.

- **Ghostty** theme files: `background`, `foreground`, `palette = N=#rrggbb` (0-15), `selection-background`, `selection-foreground`. Colors must be hexadecimal.
- **iTerm2** `.itermcolors` in XML format: `Background Color`, `Foreground Color`, `Ansi 0..15 Color`, `Selection Color`, `Selected Text Color`. Convert binary property lists with `plutil -convert xml1` first.

ANSI red, yellow, cyan and green become critical, warning, elevated and healthy; blue becomes the accent, magenta the highlight, and bright black the muted color. A status color that is too close to the background falls back to its bright variant, then to the foreground. A selection color that would not stand out is replaced with reversed foreground and background. Every change is printed as a warning.

## Node Pool Filtering

Filter nodes by node pool labels for multi-pool clusters.

### Supported Label Patterns

cluster-cli automatically detects labels from these managed Kubernetes services:

| Service | Label Pattern |
|---------|---------------|
| **AKS** | `kubernetes.azure.com/agentpool=<name>` or `agentpool=<name>` |
| **EKS** | `eks.amazonaws.com/nodegroup=<name>` |
| **GKE** | `cloud.google.com/gke-nodepool=<name>` |
| **Karpenter** | `karpenter.sh/nodepool=<name>` or `karpenter.sh/provisioner-name=<name>` |
| **Cluster API** | `cluster.x-k8s.io/deployment-name=<name>` |
| **kOps** | `kops.k8s.io/instancegroup=<name>` |
| **Generic** | `nodepool=<name>` |

The match is case-insensitive.

### Usage

```bash
# Filter to specific AKS pool
cluster --node-pool-filter nodepool1

# Filter to specific EKS nodegroup
cluster --node-pool-filter prod-workers

# With config file (Linux path)
echo 'node_pool_filter = "nodepool1"' >> ~/.config/cluster-cli/config.toml
```

Only nodes matching the specified pool are shown in the dashboard and included in health calculations. The filter applies to the TUI; headless subcommands and the MCP server report all nodes.

## Environment Variables

### Logging

The TUI reads the `RUST_LOG` environment variable for log level control. Logging is off unless it is set:

```bash
# Enable debug logs (stderr)
RUST_LOG=debug cluster 2>cluster.log

# Enable trace logs
RUST_LOG=trace cluster 2>cluster.log

# Filter by module (the binary crate is named `cluster`)
RUST_LOG=cluster::data=debug cluster 2>cluster.log
```

**Important**: Logs go to stderr. Since stderr shares the terminal with the TUI, redirect it to a file.

### NO_COLOR

Set [`NO_COLOR`](https://no-color.org) to any non-empty value to draw the interface without colors, the same as `--no-color`. Highlights are drawn in reverse video, and every status keeps its text marker (`!!`, `!`, `~`, `✓`).

```bash
NO_COLOR=1 cluster
```

### Prometheus

`CLUSTER_PROMETHEUS_URL` sets the [Prometheus](#prometheus) URL for right-sizing, overriding the config file. The variable named by `[prometheus].token_env` is read for the bearer token.

### COLORFGBG

Read only with `theme = "auto"`, when the terminal does not report its background color.

### Other Settings

Apart from these and the standard proxy variables used for HTTP requests, cluster-cli relies on:
- kubectl configuration (via `~/.kube/config` or `KUBECONFIG`)
- Its own config file
- Command-line arguments

### kubectl and kuberc

Every kubectl process cluster-cli starts runs with `KUBECTL_KUBERC=false`, so default flags or aliases in your kuberc file cannot change the output cluster-cli parses. Older kubectl versions ignore the variable. Your own kubectl sessions are unaffected.

## kubectl Context

cluster-cli uses your current kubectl context. To switch contexts:

```bash
# List contexts
kubectl config get-contexts

# Switch context
kubectl config use-context <context-name>

# Verify current context
kubectl config current-context
```

cluster-cli does not provide built-in context switching. Use kubectl to manage contexts.

## Upgrade Management

### Installation Method Detection

cluster-cli looks at the running binary, following symlinks. The first match wins:

| Method | Detected when |
|--------|---------------|
| **homebrew** | The binary is inside a Homebrew `Cellar` |
| **cargo** | Cargo's install record (`.crates.toml`) lists cluster-cli for this binary |
| **curl** | `install.sh` recorded itself in the config directory |
| **cargo** | The binary is in `$CARGO_HOME/bin` or `~/.cargo/bin` |
| **curl** | The binary is in `~/.local/bin` or `/usr/local/bin` |
| **unknown** | Anything else, such as a manual download |

### Checking for Updates

```bash
cluster --check-update
```

Queries the GitHub releases API. If a newer release exists, it prints the current and latest versions with the upgrade command for your install method; otherwise it reports that the current version is up to date.

### Upgrading

```bash
cluster --upgrade
```

Upgrades through the same channel the binary was installed with:

- **curl**: Runs the installer built into the binary and replaces that binary in its current directory. Uses `sudo` if the directory is not writable. A renamed binary is left unchanged
- **homebrew**: Runs `brew upgrade cluster-cli`, and reports an error if the formula does not provide the new release yet
- **cargo**: Runs `cargo install --git https://github.com/sharat/cluster-cli --tag <latest> --locked cluster-cli` (with `--root` for custom roots). This compiles from source
- **unknown**: Changes nothing and prints where to download the new release

The installer downloads the release from github.com and verifies its SHA-256 checksum. It refuses to overwrite a binary managed by Homebrew or Cargo.

### Installation Info

```bash
cluster --info
```

Shows:
- Version number
- Installation method
- Binary path (symlinks resolved)
- What `--upgrade` will run
- Config directory location

## Partial Configuration Files

cluster-cli tolerates partial or malformed configuration files:
- Missing fields use defaults
- Unknown fields are ignored
- If the file fails to parse (bad TOML syntax or a wrong value type), cluster-cli prints `warning: ignoring invalid config <path>: <error>` to stderr and starts with defaults for every field

This allows incremental configuration and prevents lockout due to typos.

## Configuration Priority

From highest to lowest priority:

1. **Command-line flags** (highest)
2. **Config file settings**
3. **kubectl context** (namespace only)
4. **Built-in defaults** (lowest)

For example, if you set `namespace = "staging"` in the config file but run `cluster -n production`, the production namespace is used.

## Security Considerations

### No Credentials Stored

cluster-cli does not store, transmit, or log:
- kubectl credentials
- API tokens
- Certificates
- Cloud provider credentials

It relies entirely on kubectl's existing configuration.

### Secret data is never read

To list Helm releases, `cluster delivery` asks kubectl for the plain table of Helm's Secrets (`kubectl get secrets -l owner=helm -L status,modifiedAt,createdAt`). The API server answers a table request with the printed columns and object metadata only, so release payloads are never sent, decoded or stored.

The kubectl whitelist enforces this: any `get` of Secrets that asks for `json`, `yaml`, `jsonpath`, a template, sorting (which makes kubectl fetch whole objects), or custom columns other than names, namespaces, creation time and labels is rejected before kubectl runs. This also applies to `crd_checks`: listing `secrets` there is refused.

### Read-Only Operation

All kubectl commands are whitelisted to read-only operations:
- `get` (nodes, pods, events, namespaces, workloads)
- `top` (metrics)
- `logs` (container logs)
- `config current-context` and `config view` (context queries)

Mutation verbs are blocked at runtime, as are flags that could redirect requests or swap credentials (`--raw`, `--kubeconfig`, `--server`/`-s`, `--token`, `--as`, `--as-group`, `--as-uid`).

### Config File Permissions

Recommended permissions for the config file:

```bash
# Linux path; see Configuration File above for macOS and Windows
chmod 600 ~/.config/cluster-cli/config.toml
```

Although the config file contains no secrets, restricting permissions follows the principle of least privilege.

## Examples

### Multi-Cluster Setup

For multiple clusters, create shell aliases:

```bash
# ~/.bashrc or ~/.zshrc
alias cluster-dev='kubectl config use-context dev-cluster && cluster -n development'
alias cluster-staging='kubectl config use-context staging-cluster && cluster -n staging'
alias cluster-prod='kubectl config use-context prod-cluster && cluster -n production -c prod-us-east-1'
```

### Team Shared Configuration

For team standardization, commit a sample config to your repository:

```toml
# .cluster-cli.toml (example config)
namespace = "default"
refresh_interval_secs = 120
cluster_name = "shared-dev-cluster"
```

Team members copy it:
```bash
cp .cluster-cli.toml ~/.config/cluster-cli/config.toml
```

### CI/CD Integration

Use command-line flags in CI pipelines:

```bash
# Check production cluster health
cluster status --json -n production > health.json

# Export pod list for analysis
cluster pods --json -n production --verbose > pods.json
```

See [Headless Mode](headless.md) for complete JSON API documentation.

## Troubleshooting

### Config File Not Found

If the config file doesn't exist, cluster-cli silently uses defaults.

### Config Parse Errors

If the config file has syntax errors or a value of the wrong type, cluster-cli prints a warning to stderr and starts with defaults for all fields:

```
warning: ignoring invalid config /home/me/.config/cluster-cli/config.toml: <parse error>
```

The TUI's alternate screen can hide this line; run a headless command such as `cluster status` to see it.

### Config Not Applied

Verify the config file location:

```bash
# Show the config directory for your platform
cluster --info

# Linux
cat ~/.config/cluster-cli/config.toml
```

Command-line flags override config file settings. Ensure you're not passing conflicting flags.

## Next Steps

- [User Interface Guide](ui.md) - Navigate the TUI
- [Headless Mode](headless.md) - Automate with JSON API
- [Quick Start](quick-start.md) - Common workflows
