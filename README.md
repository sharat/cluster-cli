# cluster-cli

![cluster-cli logo](images/logo.png)

[![CI](https://github.com/sharat/cluster-cli/workflows/CI/badge.svg)](https://github.com/sharat/cluster-cli/actions)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)
[![Documentation](https://img.shields.io/badge/docs-online-blue.svg)](https://sharat.github.io/cluster-cli/)

A fast, interactive terminal UI for monitoring Kubernetes cluster health in real-time. Works with any Kubernetes cluster (AKS, EKS, GKE, on-premises, etc.).

**[📖 Full Documentation](https://sharat.github.io/cluster-cli/)** | [Installation Guide](https://github.com/sharat/cluster-cli/blob/main/docs/installation.md) | [Quick Start](https://github.com/sharat/cluster-cli/blob/main/docs/quick-start.md)

## Features

For the current detailed feature inventory, see [features.md](features.md).

- **Real-time Dashboard**: Monitor nodes, incidents, and pods in a unified TUI interface
- **Node Monitoring**: View CPU/memory usage, conditions, and health status for all nodes
- **Node Pool Filtering**: Limit node monitoring to AKS, EKS, GKE, Karpenter, Cluster API, or kOps pool labels present on Nodes with `--node-pool-filter`
- **Node Details**: Deep-dive into node specifications including:
  - Hardware specs (CPU capacity, memory capacity)
  - System information (kernel version, OS image, container runtime, kubelet version)
  - Real-time resource usage with visual indicators
- **Pod Insights**: Track pod status, resource consumption, restarts, and age
- **Workload Popup**: Inspect controllers, batch workloads, autoscaling, disruption budgets, networking, and storage with `w`
- **Pod History**: Visual CPU and memory sparklines in pod detail view
- **Right-sizing**: Compare each workload's CPU and memory requests with its actual usage, flag over- and under-provisioned workloads, and suggest requests (`u` from the dashboard, or `cluster rightsizing` headlessly, optionally over a Prometheus window)
- **Cost Estimates**: `cluster cost` prices requests, usage and right-sizing savings, finds idle resources, and charges cost back by namespace or label, using your prices, OpenCost, or clearly labelled example defaults
- **Memory Usage Bars**: Horizontal bar graphs with percentage and absolute values
- **Incident Queue**: Monitor ranked warning and failure signals built from nodes, pods, events, and cluster-wide checks
- **Live Updates**: Pod, node, and event changes stream in between refreshes via read-only `kubectl get --watch`
- **Delivery Visibility**: `cluster delivery` reports Argo CD Applications, Flux resources and Helm releases with sync, health and failure state, without reading Secret data
- **Cluster-Wide Checks**: Flags unavailable APIServices (which break `kubectl top` and HPAs), failed PersistentVolumes, namespaces stuck terminating, and unreachable admission webhooks
- **Custom Resource Checks**: Opt-in health checks for custom resources such as cert-manager Certificates, Flux Kustomizations, and Argo CD Applications
- **Incident Drill-Down**: Press `Enter` on an incident to jump to the related pod, node, or workload when possible
- **Pod Details**: Deep-dive into individual pods with:
  - Overview (metadata, resource limits/requests)
  - Per-container status, restarts, last termination reason, and exit code
  - Readiness/liveness probe failure counts when they can be inferred from pod events
  - Event timeline
  - Multi-container live and previous log viewing with search, timestamps, wrapping, and export
- **Pod Prioritization**: Cycle pod sort modes with `s` to surface restarts, CPU pressure, memory pressure, readiness, or latest incident activity first
- **CSV Export**: Export the current pod list to CSV with `E`
- **Health Scoring**: Aggregate cluster health score weighted by pod readiness and phase, failed scheduling, node conditions, crash loops, OOM kills, warning volume, rollout failures, and failing cluster-wide or custom resources
- **Namespace Management**: Interactive namespace selector with color-coded current namespace and pod totals
- **Built-in Updates**: Check for and install new releases with `--check-update` and `--upgrade`
- **Cluster Identification**: Connected cluster name highlighted in header
- **Deploy Verification**: `cluster verify deploy/api` gates a CI/CD pipeline on a rollout being healthy
- **Read-Only by Design**: Only read-only `kubectl` commands are allowed; the TUI does not persist local state
- **Filtering**: Search pods by name and switch namespaces interactively
- **Themes**: Built-in dark and light themes, an `auto` mode that follows the terminal background, a live-preview picker (`C`), and Ghostty/iTerm2 color scheme import ([palette credits](THEMES.md))
- **Configurable**: Adjust refresh rates, namespaces, node pool filters, and themes

## Screenshot

![cluster-cli screenshot](images/screenshot.png)

## Prerequisites

- Rust 1.85+ (for building from source)
- `kubectl` configured with cluster access (any Kubernetes cluster)
- Terminal with truecolor support (recommended)

## Installation

### Quick Install (Recommended)

Install the latest release directly using curl (installs to `~/.local/bin`, no sudo required):

```bash
curl -fsSL https://raw.githubusercontent.com/sharat/cluster-cli/main/install.sh | bash
```

The installer records `curl` as the installation method, including for custom
install directories, so `cluster --upgrade` can use the same method later.

Or install to a custom directory:

```bash
curl -fsSL https://raw.githubusercontent.com/sharat/cluster-cli/main/install.sh | INSTALL_DIR=$HOME/.local/bin bash
```

### Build from Source

```bash
git clone https://github.com/sharat/cluster-cli.git
cd cluster-cli
cargo build --release
```

The binary will be available at `target/release/cluster`.

## Usage

### Basic Usage

```bash
cluster
```

Launches the TUI with the configured namespace. If no namespace is configured, it falls back to the current `kubectl` context namespace, then to `default`.

If `kubectl` is missing, the context is unavailable, or the configured namespace cannot be loaded on startup, the app shows a blocking connection-required state with retry guidance instead of rendering an empty dashboard.

### Command Line Options

```bash
cluster [OPTIONS]

Options:
  -n, --namespace <NAMESPACE>              Kubernetes namespace to monitor
  -g, --resource-group <RESOURCE_GROUP>    Resource group (optional, for reference)
  -c, --cluster <CLUSTER>                  Cluster name (optional, for display)
  -r, --refresh <REFRESH>                  Refresh interval in seconds [default: 60] [aliases: --frequency]
      --node-pool-filter <NODE_POOL_FILTER>
                                            Node pool name filter (e.g. "nodepool1")
      --no-watch                              Disable live kubectl --watch updates; only poll on the refresh interval
      --check-update                          Check for a newer release without installing it
      --upgrade                               Upgrade using the detected install method
      --theme <NAME>                          Color theme, or "auto"
      --no-color                              Draw without colors (also set by NO_COLOR)
      --info                                  Show version, install method, and config directory
  -h, --help                               Print help
```

### Examples

```bash
# Monitor specific namespace
cluster -n my-namespace

# Monitor with custom refresh interval (60 seconds)
cluster --refresh 60

# Same option, alternate name
cluster --frequency 120

# Filter specific node pool
cluster --node-pool-filter nodepool1

# Set cluster name for reference
cluster -n my-namespace -c my-cluster --refresh 300

# Check whether a newer release is available
cluster --check-update

# Show version and installation details
cluster --info

# Pick a theme, list themes, or import a Ghostty/iTerm2 color scheme
cluster --theme auto
cluster theme list
cluster theme import MyScheme.itermcolors

# Works with any Kubernetes cluster (AKS, EKS, GKE, minikube, etc.)
# Just ensure kubectl is configured with the correct context
```

### Trying it Out

Don't have a Kubernetes cluster with workloads yet? You can try `cluster-cli` with example applications from the [Kubernetes Examples repository](https://github.com/kubernetes/examples). Deploy any example (like the guestbook or nginx apps) to your cluster, then run `cluster-cli` to see the dashboard in action.

## AI Agents & Scripts (JSON API & MCP Server)

cluster-cli can be used programmatically by AI agents and scripts through stable JSON output and an MCP (Model Context Protocol) server.

### JSON Commands

All data-fetching subcommands support `--json` for machine-readable output:

```bash
# Get cluster health with score, grade, and critical resource counts
cluster status --json
cluster status --json --verbose  # Include detailed findings

# List incidents ranked by severity
cluster incidents --json
cluster incidents --json --verbose  # All incidents (not just top 10)

# List pods with status and resource usage
cluster pods --json
cluster pods --json --verbose  # Include container details

# List nodes with metrics and conditions
cluster nodes --json
cluster nodes --json --verbose  # Include full condition details

# Estimate monthly cost, savings and idle resources (estimates, not your bill)
cluster cost --waste
cluster cost -A --by label=team --json

# GitOps and Helm delivery state (Argo CD, Flux, Helm releases)
cluster delivery --json

# Stream logs from a pod
cluster logs <pod-name> --tail 100
cluster logs <pod-name> -c <container> --follow

# Summarize logs as patterns, across a workload, and flag what is new
cluster logs <pod-name> --patterns
cluster logs --workload deploy/<name> --since-deploy --json

# Requests vs. usage, with suggested requests
cluster rightsizing --json
cluster rightsizing --prometheus-url http://127.0.0.1:9090 --window 7d  # p95 from Prometheus
```

### Deploy Verification (CI/CD gate)

Run it right after `kubectl apply`, `helm upgrade` or an Argo sync. It waits for the rollout, watches the new pods, and reports the likely cause of any failure:

```bash
cluster verify deploy/api -n production --timeout 5m --settle 60s
cluster verify sts/db --fail-on warning --json
```

Exit codes: `0` healthy, `1` failed or regressed, `2` timed out (or paused / not verifiable), `3` usage or kubectl error. See [Headless Mode](docs/headless.md#cluster-verify) for the health rules, JSON schema, and GitHub Actions, GitLab CI and Argo CD examples.

All JSON responses include a `version` field with the schema version (`1.0.0`). The schema is documented in `src/json_output.rs`.

### MCP Server

cluster-cli includes a built-in [Model Context Protocol](https://modelcontextprotocol.io) server for AI agents like Claude Desktop and Cursor:

```bash
cluster mcp
```

The server exposes read-only tools over stdio:

- **get_cluster_health** - Health score, grade, findings
- **list_incidents** - Ranked incidents by severity
- **list_pods** - Pod list with status and resources
- **describe_pod** - Detailed pod information
- **explain_pod** - Likely causes for pod issues, each with a suggested next `kubectl` command
- **get_logs** - Fetch pod logs
- **log_patterns** - Summarize pod or workload logs as patterns, with new-since marking and trace IDs
- **get_costs** - Estimated cost, savings, chargeback and idle resources
- **list_nodes** - Node metrics and conditions
- **list_contexts** - Available kubectl contexts
- **get_rightsizing** - Requests vs. usage per workload, with suggested requests
- **verify_rollout** - Whether a rollout is healthy (waits at most 120s, then settles for at most 30s)

#### Cursor Configuration

Add to `.cursor/mcp_config.json`:

```json
{
  "mcpServers": {
    "cluster-cli": {
      "command": "cluster",
      "args": ["mcp"]
    }
  }
}
```

#### Claude Desktop Configuration

Add to `~/Library/Application Support/Claude/claude_desktop_config.json` (macOS) or `%APPDATA%\Claude\claude_desktop_config.json` (Windows):

```json
{
  "mcpServers": {
    "cluster-cli": {
      "command": "/path/to/cluster",
      "args": ["mcp"]
    }
  }
}
```

**Note:** The MCP server uses the current kubectl context. Switch contexts with `kubectl config use-context` before starting the AI agent, or configure separate MCP servers for different clusters.

### E2E Testing

See [`examples/e2e/`](examples/e2e/) for end-to-end tests with a kind cluster and sample workloads (healthy, crash-looping, OOMKilled, ImagePullBackOff, Pending).

## Configuration

### Configuration File

The application looks for a config file at:

- Linux/macOS: `~/.config/cluster-cli/config.toml`
- Windows: `%APPDATA%\cluster-cli\config.toml`

Example `config.toml`:

```toml
namespace = "default"
resource_group = "my-resource-group"
cluster_name = "my-cluster"
refresh_interval_secs = 60
node_pool_filter = "nodepool1"
# Stream pod, node, and event changes between refreshes (default: true)
watch = true
# Custom resources (plural.group) whose health feeds the incident queue
crd_checks = [
  "certificates.cert-manager.io",
  "kustomizations.kustomize.toolkit.fluxcd.io",
  "applications.argoproj.io",
]

# Optional: link trace IDs found by `cluster logs --patterns`
[logs]
trace_url_template = "https://traces.example.com/trace/{trace_id}"
```

Command-line arguments override config file settings.

### Live updates and refresh

Every refresh interval the app lists everything and runs `kubectl top` for usage. Between refreshes, three long-lived `kubectl get --watch` streams (pods, nodes, events) push changes as they happen, so a crash loop shows up within a second. Workloads, usage figures, and health checks update on the refresh interval. The desktop app polls only, to keep the process count low across a fleet.

### Health checks

Built in, cluster-wide, regardless of the selected namespace, run every 5 minutes (skipped quietly if RBAC forbids them):

| Check | Incident | Severity |
|---|---|---|
| APIService `Available=False` | `APIServiceUnavailable` | Critical |
| PersistentVolume phase `Failed` | `PersistentVolumeFailed` | Warning |
| Namespace terminating for over 10 minutes | `NamespaceStuckTerminating` | Warning |
| Events reporting `failed calling webhook` | `WebhookFailure` | Critical |

Each resource in `crd_checks` is listed in the current namespace. An object is flagged as `<Kind>NotReady`, `<Kind>Unavailable`, `<Kind>Unhealthy`, or `<Kind>NotSynced` when that condition has been `False` for over 5 minutes (so objects still being set up are not flagged), or as `<Kind>Degraded`/`<Kind>Missing` from Argo CD's `.status.health`. Failing objects appear in the workload popup (`w`), and `Enter` on their incident jumps there.

## Keyboard Shortcuts

### Navigation

| Key | Action |
|-----|--------|
| `q` / `Ctrl+C` | Quit |
| `1` / `2` / `3` | Focus Nodes / Incidents / Pods panel |
| `Tab` | Cycle between panels (Nodes → Incidents → Pods) |
| `↑` / `k` | Move up |
| `↓` / `j` | Move down |
| `Enter` | View selected item details (Pods or Nodes), or drill into the selected incident |
| `w` | Toggle workload popup |
| `u` | Open the right-sizing view |
| `D` | Open the delivery view (Argo CD, Flux, Helm); `Tab` switches GitOps/Helm, `Enter` drills in |
| `?` | Help: every key and marker (any view) |
| `s` | Cycle pod sort mode |
| `E` | Export pods to CSV |

### Pod Detail View

| Key | Action |
|-----|--------|
| `Tab` | Cycle sections (Overview → Events → Logs) |
| `f` | Toggle log follow mode |
| `c` | Cycle containers when Logs is focused |
| `p` | Toggle current and previous container logs |
| `/` | Search buffered logs |
| `w` | Toggle long-line wrapping |
| `t` | Show or hide Kubernetes timestamps |
| `E` | Export the buffered logs to a new file |
| `Esc` / `q` | Return to dashboard |

### Node Detail View

| Key | Action |
|-----|--------|
| `↑` / `k` | Scroll up |
| `↓` / `j` | Scroll down |
| `Esc` / `q` | Return to dashboard |

### Workload Popup

| Key | Action |
|-----|--------|
| `w` | Open or close popup |
| `↑` / `k` | Move up |
| `↓` / `j` | Move down |
| `Esc` / `q` | Close popup |

### Pod Filtering

| Key | Action |
|-----|--------|
| `/` | Open pod name filter |
| `Esc` / `Enter` | Close filter input |

### Pod Sorting

| Key | Action |
|-----|--------|
| `s` | Cycle pod sort modes: default, restarts, CPU, memory, not-ready, latest incident |

### Incident Drill-Down

| Key | Action |
|-----|--------|
| `Enter` | Open the best matching pod, node, or workload for the selected incident |

### Namespace Switching

| Key | Action |
|-----|--------|
| `n` | Load and open the namespace selector; a Braille loading animation is shown while names and pod totals are fetched |
| `N` | Open namespace input (manual entry) |
| `Enter` | Apply new namespace (when selector/input active) |
| `Esc` | Cancel namespace selection |

### Refresh

| Key | Action |
|-----|--------|
| `r` | Manual refresh |
| `R` | Set refresh interval |

### Export

| Key | Action |
|-----|--------|
| `E` | Export the current pod list to CSV using a suggested filename |

## Project Structure

```
cluster-cli/                     # Cargo workspace; the root package is the TUI
├── src/                         # `cluster` TUI (ratatui)
│   ├── main.rs                  # Entry point, event loop
│   ├── app.rs                   # Application state management
│   ├── events/handler.rs        # Input/keyboard handling
│   └── ui/                      # Theme, components, dashboard and detail views
├── crates/
│   ├── cluster-core/            # Shared, UI-agnostic core
│   │   └── src/
│   │       ├── config.rs        # Configuration handling
│   │       ├── events.rs        # AppEvent / DataEvent / FetchCommand
│   │       └── data/            # kubectl collector, fetcher, health, incidents, models
│   └── cluster-desktop/         # Experimental GPUI desktop app
└── Cargo.toml                   # Workspace + TUI manifest
```

## Desktop App (experimental)

`cluster-desktop` is a GPU-accelerated companion to the TUI, built with
[GPUI](https://www.gpui.rs/). It watches every context in your kubeconfig at
once through the same read-only core, and shows a fleet overview, per-cluster
detail and a namespace picker.

```bash
just desktop        # or: cargo run -p cluster-desktop --release
just desktop-dev    # debug build, faster to rebuild
```

Keys: `1`–`9` open a cluster, `n` the namespace picker (including "All
namespaces"), Ctrl/⌘-K the cluster switcher, `r` refreshes, `m` mutes
notifications, `p` toggles a pod's previous logs, Esc goes back.

Built for fleets of any size: pods and nodes tables are virtualized, at most
48 kubectl processes run at once across all clusters, notifications are
limited to one per cluster every 10 minutes unless things get worse, and
partial data (no metrics-server, or RBAC that forbids listing nodes) is
labelled rather than shown as zeros. Launched from Finder/Dock, it picks up
your login shell's PATH so `kubectl` and cloud auth plugins resolve.

It is not part of the default build or the release binaries. Build
requirements:

- **macOS:** Xcode Command Line Tools (`xcode-select --install`).
- **Linux:** Vulkan plus the X11/Wayland development headers (e.g.
  `libxkbcommon`, `libwayland`, `libxcb`, `fontconfig`, `vulkan-loader`).

## Data Visualization

### Right-sizing

Press `u` on the dashboard to compare what each workload requests with what it uses:
- Running pods are grouped by their workload (Deployment, StatefulSet, DaemonSet, Job, or the bare pod)
- Usage is the peak seen during the session (from `kubectl top`), so one quiet sample does not understate a busy workload
- Verdicts: **under** (using more than requested), **over** (using under 30% of a request of at least 50m CPU or 64Mi memory), **no requests**, **no metrics**, or **ok**
- Suggested per-pod requests are current usage plus 30% headroom, and the summary shows the CPU and memory that following them would free
- A suggestion never exceeds the container limits; one capped at the limit is marked `*`, since usage pinned at a limit means the limit needs raising too
- Needs metrics-server in the cluster; without it the view explains that usage is unavailable
- `cluster rightsizing` and the MCP tool can instead use p95 over a window from [Prometheus](docs/configuration.md#prometheus), falling back to `kubectl top` with the reason

### Pod Diagnosis

Pod detail includes a **Diagnosis** panel that explains why a pod is unhealthy:
- Each finding shows a severity label, the issue, its likely cause, and the next read-only `kubectl` command to run
- Covers crash loops (with exit-code hints), OOM kills, image pull and config errors, scheduling failures, volume mount failures, evictions, failing probes, node problems, and resources near their limits
- Shows "No problems detected" for a healthy pod
- Native sidecars (init containers with `restartPolicy: Always`) are diagnosed like app containers, listed under Containers with a `sidecar` tag, and selectable in the log viewer with `c`
- Uses only data already in the snapshot; no extra `kubectl` calls are made
- The MCP `explain_pod` tool returns the same findings

### Pod History Sparklines

Pod detail displays historical CPU and memory sparklines:
- Last 20 samples displayed (oldest → newest)
- Built from recent refresh history retained in memory
- Useful for quick pressure trend inspection without leaving the TUI

### Memory Usage Bars

Pod and node resource usage are shown with compact horizontal bars:
- Gradient bar plus percentage
- Pod rows show `usage / request / limit`
- The pressure bar reflects the higher of request saturation or limit saturation

### Health Score

Single-line health bar showing:
- Cluster health score (0-100) with grade (A-F)
- Number of critical nodes and pods
- Total restarts count
- Weighted by readiness, scheduling failures, node conditions, crash loops, OOM kills, warning volume, rollout failures, and failing cluster-wide or custom resources
- Scaled to cluster size: penalties depend on the *share* of pods and nodes affected, so a few failures in a 3,000-pod cluster don't grade it F, while a single failure still costs points
- Completed Job/CronJob pods and evicted pods are ignored
- Color-coded based on severity

### Workload Popup

Popup workload view includes:
- Deployments, StatefulSets, DaemonSets, Jobs, and CronJobs
- HorizontalPodAutoscalers and PodDisruptionBudgets
- Services, Ingresses, and PersistentVolumeClaims
- Resource-specific readiness, rollout, schedule, scaling, network, and storage status
- Recent workload-related events

### Namespace Selection

Interactive list showing:
- Current namespace highlighted in **magenta** with `●` indicator
- Selected item in **yellow** (bold)
- Other namespaces in gray
- Total pod count beside every namespace, including empty namespaces
- Sorted alphabetically for easy navigation

### Updating

Use `cluster --check-update` to check the latest GitHub release, or `cluster --upgrade` to install it through the channel you installed with: Homebrew, Cargo (built from the GitHub release tag), or the curl installer built into the binary. A binary of unknown origin is left unchanged and you get download instructions. See [Upgrade Management](docs/configuration.md#upgrade-management).

## Architecture

The application follows an async architecture using Tokio:

1. **Main Thread**: Handles terminal rendering and user input
2. **Fetcher Task**: Background task that executes kubectl commands
3. **Event Channels**: Unbounded channels for communication between tasks

Data flows:
- User input → Event handler → State updates → UI render
- Periodic refresh → kubectl list/top commands → store replaced → snapshot
- `kubectl get --watch` streams → store patched → debounced snapshot

## Logging

Logs are emitted to stderr only when enabled with `RUST_LOG`. Because stderr shares the terminal with the TUI, redirect it when logging (e.g. `RUST_LOG=debug cluster 2>cluster.log`). The app does not create log files or write local runtime state.

## Development

### Getting Started

Clone the repository and set up the development environment:

```bash
git clone https://github.com/sharat/cluster-cli.git
cd cluster-cli

# Set up git hooks (optional but recommended)
./setup-hooks.sh
```

**Note**: Git hooks are not automatically installed when cloning (Git security feature). Run `./setup-hooks.sh` to enable pre-commit checks for formatting and linting.

### Build

```bash
cargo build
```

### Run

```bash
cargo run
```

### Run with Logs

```bash
RUST_LOG=debug cargo run
```

### Check Code

```bash
cargo clippy
cargo fmt --check
```

## Dependencies

- **ratatui**: Terminal UI framework
- **crossterm**: Terminal manipulation
- **tokio**: Async runtime
- **serde/serde_json**: JSON parsing
- **clap**: CLI argument parsing
- **anyhow**: Error handling
- **tracing**: Logging framework

## Troubleshooting

### "kubectl: command not found"

Ensure `kubectl` is installed and in your PATH.

If the app is showing the blocking connection-required state, install `kubectl`, verify it is on your `PATH`, and press `r` to retry.

### No Active Context or Namespace

If the app starts without a usable kubeconfig context or namespace, connect to a cluster first and retry:
- `kubectl config current-context`
- `kubectl config use-context <context>`
- `kubectl config view --minify --output 'jsonpath={..namespace}'`
- Press `n` to choose a namespace, `N` to enter one manually, or `r` to retry after fixing the context

### Permission Errors

Verify your kubeconfig has appropriate RBAC permissions:
- `kubectl get nodes`
- `kubectl get pods -n <namespace>`
- `kubectl top nodes`
- `kubectl top pods -n <namespace>`
- `kubectl get namespaces`
- `kubectl get nodes -o json`
- `kubectl get pods -n <namespace> -o json`
- `kubectl get events -n <namespace>`

### No Data Appears

1. Check your current context: `kubectl config current-context`
2. Check your current namespace: `kubectl config view --minify --output 'jsonpath={..namespace}'`
3. Verify pods exist: `kubectl get pods -n <namespace>`
4. Verify nodes exist: `kubectl get nodes`
5. Re-run with `RUST_LOG=debug cargo run` to inspect stderr diagnostics

If the dashboard is blocked by connection/setup errors, fix the underlying `kubectl` issue first and then press `r` to retry from inside the app.

## Kubernetes Compatibility

cluster is designed to work with any Kubernetes cluster:
- **Cloud Providers**: AKS (Azure), EKS (AWS), GKE (GCP), OKE (Oracle), etc.
- **On-premises**: Any self-managed Kubernetes cluster
- **Local Development**: minikube, kind, k3s, microk8s, etc.

The only requirement is a properly configured `kubectl` context with appropriate permissions.

## Disclaimer

**This software is provided "as is", without warranty of any kind.**  
Use at your own risk. This tool may contain bugs or inaccuracies. Always verify critical information using official Kubernetes tools (`kubectl`, dashboard, etc.). The authors are not responsible for any issues arising from the use of this software.

## License

This project is licensed under the MIT License - see the [LICENSE](LICENSE) file for details.

## Contributing

Contributions are welcome! Please feel free to submit a Pull Request. For major changes, please open an issue first to discuss what you would like to change.
