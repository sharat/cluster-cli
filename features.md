# cluster-cli Feature Inventory

This document is the single feature reference for `cluster-cli` as implemented in the current codebase.

## Product Summary

`cluster-cli` is a read-only terminal UI for monitoring Kubernetes cluster health using `kubectl`. It renders a live dashboard, supports drill-down views for pods and nodes, and surfaces health, resource, rollout, and incident signals without mutating cluster state.

## Core Dashboard

### Main layout

The dashboard includes:

- A header with app name, active cluster/context label, namespace, local time, and refresh status
- A health and namespace resource summary strip
- A node panel
- An incident queue panel
- A pod table
- A status/help bar

### Background refresh

- Data refresh runs continuously in the background
- Refreshes are aligned to clock boundaries instead of drifting over time
- Manual refresh is supported with `r`
- Refresh interval can be changed at runtime with `R`
- Between refreshes, `kubectl get --watch` streams for pods, nodes, and events patch the last-known state, and a new snapshot is published after a 500 ms quiet period
- Watches restart with backoff when the API server closes them; the next refresh heals anything missed
- Watches are pinned to the polled context with `--context` and restarted when the context or namespace changes; watch updates older than the last list (by `resourceVersion`) are discarded, and a kind whose list failed is not patched until it lists again
- A watch the user is not allowed to run (e.g. nodes for namespace-scoped users) stops instead of retrying
- Usage figures, workloads, and health checks update on the refresh interval; sparklines take one sample per refresh
- `--no-watch` or `watch = false` turns streaming off

### Read-only operation

The app only allows read-only `kubectl` commands:

- `kubectl get ...` (including `get --watch`)
- `kubectl top ...`
- `kubectl logs ...`
- `kubectl config current-context`
- `kubectl config view`

The app does not apply, patch, delete, or persist cluster changes.

With a Prometheus URL configured, right-sizing also sends HTTP GETs to that server's query and buildinfo endpoints (https, or plain http to the local machine only unless allowed). No kubeconfig credentials are sent there.

## Cluster and Context

### Namespace handling

- Uses the configured namespace when provided
- Falls back to the current kubectl context namespace when unset
- Falls back to `default` if no namespace is available from context
- Supports interactive namespace selection from a fetched namespace list, including each namespace's total pod count
- Supports direct manual namespace entry
- Preserves the current snapshot on namespace switch until refreshed data arrives

### Cluster identification

- Shows the configured cluster name when supplied
- Otherwise shows the active kubectl context name from the current kubeconfig context

### Error surfacing

- Fetch errors are promoted to short-lived status messages in the footer
- If the app cannot establish a usable `kubectl` connection on startup, it shows a blocking connection-required empty state instead of a blank dashboard
- The blocking state is used for missing `kubectl`, missing kubeconfig context, or an unavailable configured namespace
- Previous events are retained when an event refresh fails, avoiding an empty incident view during transient failures

## Health and Resource Summary

### Cluster health score

The dashboard renders:

- A 0-100 health score
- A letter grade
- Critical node count
- Critical pod count
- Total restart count
- A colorized health bar

### Namespace resource summary

The summary strip aggregates pod-level resource data for the active namespace:

- CPU usage, request total, and limit total
- Memory usage, request total, and limit total
- Percentage of usage versus requests and limits
- Pod count

## Node Features

### Node list

The dashboard node panel shows:

- Node name
- CPU percentage
- Memory percentage
- A compact memory usage bar
- A health icon derived from node severity

### Node pool filtering

- `--node-pool-filter <NAME>` limits collected nodes to the named provider pool
- Recognized Node labels cover AKS agent pools, EKS node groups, GKE node pools, Karpenter node pools and provisioners, Cluster API's `cluster.x-k8s.io/deployment-name`, and kOps instance groups
- Matching is case-insensitive and the active pool appears in the dashboard header
- Nodes without a recognized matching pool label are excluded when the filter is active

### Node detail popup

Pressing `Enter` on a selected node opens a popup with:

- CPU usage and allocatable CPU
- Memory usage and allocatable memory
- Overall node health status
- Explicit Kubernetes condition states
- Scheduling state
- Kernel version
- OS image
- Container runtime version
- Kubelet version
- Architecture
- Operating system

### Node conditions and scheduling

Node detail explicitly shows:

- `Ready`
- `MemoryPressure`
- `DiskPressure`
- `PIDPressure`
- `NetworkUnavailable`

Each condition is rendered with a derived state label and the raw Kubernetes boolean or unknown value.

Scheduling is shown as:

- `Schedulable` when the node is available for scheduling
- `Cordoned` when the node is unschedulable

The UI labels the unschedulable case as `cordoned/draining` because this code path does not distinguish a plain cordon from an active drain operation.

## Incident and Event Features

### Incident queue

The dashboard shows a ranked incident queue built from nodes, pods, warning events, and cluster-wide and custom resource checks rather than rendering raw events directly.

### Cluster-wide and custom resource checks

- APIServices with `Available=False` → `APIServiceUnavailable` (critical)
- PersistentVolumes in phase `Failed` → `PersistentVolumeFailed`
- Namespaces terminating for over 10 minutes → `NamespaceStuckTerminating`, with the controller's blocking conditions as the message
- Warning events containing `failed calling webhook` → `WebhookFailure` (critical)
- Custom resources listed in `crd_checks` → `<Kind>NotReady`/`Unavailable`/`Unhealthy`/`NotSynced` when that condition is `False`, or `<Kind>Degraded`/`Missing` from Argo CD health
- Cluster-scoped checks run every 5 minutes regardless of the selected namespace and are skipped when RBAC forbids them; custom resource conditions must have been `False` for over 5 minutes; a `crd_checks` entry that cannot be listed is reported in the status bar
- Failing objects are listed in the workload popup as `Res` rows and lower the health score (up to 15 points)

Each incident bucket includes:

- Severity
- Occurrence count
- Number of affected resources
- A normalized reason
- A compact target hint or sample message

### Incident drill-down

Pressing `Enter` on an incident opens the best matching resource when one can be resolved:

- A pod opens pod detail and starts pod log streaming
- A node opens node detail
- A workload opens the workload popup focused on that workload
- Multi-resource incidents fall back to pod-focused navigation so the operator can continue investigation from the most relevant table

### Incident severity levels

Incident buckets are classified into:

- `Critical`
- `Warning`
- `Elevated`

### Event ingestion

The app fetches Kubernetes events for the active namespace and uses them to:

- Populate the incident queue
- Enrich health scoring
- Power pod event timelines
- Infer probe failures in pod detail
- Attach recent events to workload summaries

## Delivery Features

Available in the TUI (`D` from the dashboard), through `cluster delivery` and the `list_deliveries` MCP tool.

- TUI view: GitOps and Helm tabs sorted by severity, drill-down to unhealthy resources and their pods with diagnosis, all-namespaces or current-namespace scope (`a`), refreshed on the refresh interval while open

- Argo CD Applications: sync and health status, revision, source, last operation, and the resources that are out of sync or unhealthy
- Flux Kustomizations, HelmReleases and Git, OCI and Helm repositories: Ready condition, applied and attempted revisions, suspension
- Helm releases: latest status and revision, stored revision count, chart and app version from workload labels, failed and stuck pending releases
- Severity per item, and `not_installed` or `forbidden` per source instead of errors
- Helm Secret data is never read; the kubectl whitelist rejects output formats that would include it

## Pod Features

### Pod table

The dashboard pod table shows:

- Pod phase/status
- Pod name
- CPU `usage / request / limit`
- Memory `usage / request / limit`
- A pressure bar derived from current request-or-limit saturation
- Restart count
- Age

Pod resource math is based on summed container requests and limits across the pod, not just the first container.

### Pod prioritization

The pod list can be re-ordered interactively with `s`.

Available sort modes:

- Default snapshot order
- Restart count
- CPU pressure
- Memory pressure
- Not-ready pods first
- Latest matching incident activity first

Sorting happens in the UI layer after filtering, and selection resets to the top when the sort mode changes.

### Pod filtering

- Filter pods by name with `/`
- Filter is applied live as the user types
- Cursor resets when the filter changes
- Filter can be dismissed with `Esc` or `Enter`

### CSV export

- Press `E` from the dashboard to export the current pod list to CSV
- The app prompts for a filename and suggests a timestamped name by default
- The export uses the active namespace and current cluster/context label when available

### Cost estimates (headless and MCP)

- `cluster cost` / `get_costs` report monthly allocated, used and reclaimable cost, each labelled with its source: example default prices, configured prices, or OpenCost
- Chargeback by namespace or label, with an `unallocated` bucket, and CSV export
- Idle and waste finder: unmounted PVCs, idle PVs, LoadBalancers without ready endpoints, workloads scaled to 0, idle namespaces, and old finished Jobs and pods

### Pod detail view

Pressing `Enter` on a selected pod opens a dedicated detail screen with three sections:

- Overview
- Events
- Logs

### Pod overview

The overview section includes:

- Pod phase
- Node placement
- Age
- Restart count
- CPU usage versus requests and limits
- CPU history sparkline
- Memory usage versus requests and limits
- Memory history sparkline
- Per-container status rows

### Per-container diagnostics

Container rows include:

- Container name
- Ready or not-ready status
- Current state
- Restart count
- Last termination reason
- Last exit code
- Inferred readiness probe failure count
- Inferred liveness probe failure count

### Pod event timeline

The events section shows pod-related events with:

- Timestamp
- Reason
- Message
- Warning highlighting

### Live log streaming

When a pod detail view is opened, the app starts a timestamped live `kubectl logs -f` stream for the first regular container. Multi-container pods can be inspected one container at a time without leaving the detail view.

The log viewer supports:

- Cycling regular containers
- Toggling between the current live stream and the selected container's previous logs
- Case-insensitive search across the in-memory buffer
- Showing or hiding Kubernetes-provided timestamps
- Optional long-line wrapping
- Exporting the buffered log lines to a new plain-text file
- Follow mode for current logs
- Manual scroll
- Log-level-aware coloring
- A rolling in-memory buffer capped at 1000 lines

### Log patterns (headless and MCP)

`cluster logs --patterns` and the `log_patterns` MCP tool summarize the logs of a pod or a whole Deployment, StatefulSet or DaemonSet:

- Group lines into templates by masking timestamps, IDs, addresses, numbers, durations and pod-name hashes
- Count, first and last seen, level, examples and per-pod counts for each pattern
- Mark patterns new since a time, a duration or the latest rollout, when older lines exist to compare with
- Extract W3C and OpenTelemetry trace IDs and link them through `[logs] trace_url_template`

## Workload Features

### Workload summaries

The data layer fetches workload summaries for:

- Deployments
- StatefulSets
- DaemonSets
- Jobs
- CronJobs
- HorizontalPodAutoscalers
- PodDisruptionBudgets
- Services
- Ingresses
- PersistentVolumeClaims

These summaries include resource-specific rollout, completion, scheduling, scaling, disruption, network, and storage state and are attached to the in-memory snapshot.

### Workload popup

Workloads are accessed from the dashboard through a popup opened with `w`, rather than a dedicated home-page panel.

The popup includes:

- A navigable workload list
- Resource-specific compact summaries instead of replica counts for resources that do not own replicas
- Desired versus ready replicas and unavailable pod tracking for controllers
- Rollout status summaries for steady state, in-progress rollouts, scale-to-zero, and rollout deadline failures
- Job completion and failure state, CronJob schedules, HPA replica targets, and PDB disruption allowances
- Service ports and addresses, Ingress hosts and addresses, and PVC binding/capacity state
- Recent rollout-related events attached to each workload summary

Deployment event correlation includes ReplicaSet-owned rollout events when they are the most recent signal.

## Visualization

### Usage bars

The UI includes compact gradient bars for:

- Node CPU and memory usage
- Pod CPU and memory usage
- Health score

### Sparklines

Historical pod CPU and memory usage are rendered as compact sparklines in the pod detail overview using recent samples retained in memory.

### Color semantics

The interface uses consistent color cues for:

- Health severity
- Resource pressure
- Incident severity
- Warning events
- Focused and selected panels

With the default `terminal` theme, colors are the terminal's named colors, and body text uses its default foreground, so light and dark terminal themes both stay readable.

### Themes

- Built-in themes: `terminal` (default), `dracula`, `nord`, `catppuccin-mocha`, `catppuccin-latte`, `tokyo-night`, `gruvbox-dark`, `gruvbox-light`, `solarized-dark`, `solarized-light`, `one-dark`, `rose-pine`, `rose-pine-dawn` (credits in `THEMES.md`)
- Themes other than `terminal` paint their own background and are tested against WCAG contrast minimums
- `theme` in the config file or `--theme` selects one; `auto` picks `theme_dark` or `theme_light` from the terminal background (OSC 11, then `COLORFGBG`, then dark)
- `C` opens a picker with live preview from any view; `Enter` applies for the session, `Esc` reverts
- Custom themes are TOML files in the config directory's `themes` folder
- `cluster theme list` and `cluster theme import <file>` (Ghostty theme files and XML `.itermcolors`)

### Accessibility

- Every status also has a text marker: `!!` critical, `!` warning, `~` elevated, `✓` healthy
- The focused panel title starts with `▶`; the selected row has `>` and a filled highlight (reverse video in the `terminal` theme)
- `--no-color` or `NO_COLOR` draws the interface without colors, overriding any theme
- `?` opens a help screen with every key and marker, from any view
- Screen-reader users can use the headless commands (`cluster status`, `pods`, `nodes`, `incidents`), which print plain text

## Keyboard and Interaction

### Dashboard navigation

- `Tab` cycles focused panel
- `1` focuses Nodes
- `2` focuses Incident Queue
- `3` focuses Pods
- `j` / `Down` moves selection down
- `k` / `Up` moves selection up
- `Enter` drills into the selected pod or node, or opens the best matching incident target
- `w` toggles the workload popup
- `?` opens the help screen from any view (`j`/`k` scroll, `?`/`Esc`/`q` close)
- `D` opens the delivery view (`Tab` switches GitOps/Helm, `Enter` drills in, `a` changes scope, `Esc` returns)
- `u` opens the right-sizing view (requests vs. peak usage per workload, with suggested requests; `j`/`k` scroll, `r` refreshes, `Esc` returns)
- `s` cycles pod sort modes
- `E` opens CSV export
- `q` or `Ctrl+C` quits

### Namespace controls

- `n` opens namespace selector with pod totals
- `N` opens manual namespace input
- `Enter` applies the selected or entered namespace
- `Esc` cancels namespace overlays

### Refresh controls

- `r` triggers a manual refresh
- `R` opens refresh interval input

### Connection recovery

- If the app starts in the blocking connection-required state, fix the `kubectl` setup and press `r`
- For missing kubeconfig context, select a context with `kubectl config use-context ...`
- For a missing or wrong namespace, use `n` or `N` inside the app and then retry

### Pod detail controls

- `Tab` cycles Overview, Events, and Logs
- `j` / `k` scroll within the detail screen
- `f` toggles log follow mode
- `c` cycles containers while Logs is focused
- `p` toggles current and previous logs for the selected container
- `/` opens live log search
- `w` toggles long-line wrapping
- `t` shows or hides log timestamps
- `E` exports the buffered logs
- `Esc` or `q` returns to the dashboard

### Node detail controls

- `j` / `k` scroll the detail popup
- `Esc` or `q` returns to the dashboard

### Workload popup controls

- `j` / `k` and arrow keys move through workloads
- `w`, `Esc`, or `q` closes the popup

## Data Collection

### Kubernetes objects collected

The current implementation collects:

- Nodes
- Pods
- Events
- Namespaces
- Current context name
- Workload summaries
- ReplicaSets and ControllerRevisions (for `cluster verify`)
- APIServices, PersistentVolumes, and Namespaces (for cluster-wide checks)
- Custom resources listed in `crd_checks`
- For `cluster delivery`: Argo CD Applications, Flux resources, Helm storage Secrets and ConfigMaps (names and labels only), and Deployments, StatefulSets and DaemonSets

It also derives additional signals from pod and node payloads, such as:

- Node condition summaries
- Incident buckets
- Namespace resource totals
- Probe failure counters inferred from events

## Headless Right-sizing

- `cluster rightsizing [--json]` and the `get_rightsizing` MCP tool compare workload requests with usage and suggest requests
- Usage is a percentile over a window from Prometheus when configured (`[prometheus]`, `--prometheus-url`, `CLUSTER_PROMETHEUS_URL`), with the window maximum alongside
- Falls back to one `kubectl top` sample, stating why
- Replaced pods of a Deployment or DaemonSet count towards it, matched by name

## Deploy Verification

- `cluster verify <kind>/<name>` checks a Deployment, StatefulSet or DaemonSet rollout for CI/CD pipelines, using only `kubectl get`
- Waits for the rollout to complete, then watches the new pods for `--settle` (default `60s`)
- Fails on crash loops, OOM kills, image pull and configuration errors, rising restarts, unready pods, an exceeded progress deadline, and new Warning events at or above `--fail-on`
- Reports the revision and image change, replica counts, and per-finding likely causes with next commands; `--json` for machines
- Exit codes: `0` healthy, `1` failed, `2` timed out, paused or not verifiable, `3` usage or kubectl error
- Also available as the MCP `verify_rollout` tool

## Runtime Behavior

### Terminal behavior

- Runs in the alternate screen
- Restores terminal state on panic
- Uses a visible wait cursor while initially connecting to the cluster

### Logging

- Application logs go to stderr when enabled with `RUST_LOG`
- No runtime log files are created by the app

