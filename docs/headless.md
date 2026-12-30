# Headless Mode

Use cluster-cli in scripts, CI/CD pipelines, and automation with stable JSON output.

## Overview

cluster-cli provides a headless JSON API for programmatic access to cluster health, incidents, pods, nodes, and logs, and [verifies rollouts](#cluster-verify). All data commands support `--json` for machine-readable output with versioned schemas.

## JSON Schema

All JSON responses follow this structure:

```json
{
  "version": "1.0.0",
  "data": { ... }
}
```

The `version` field indicates the JSON schema version. Breaking changes increment the major version.

**Current Version**: `1.0.0`

Schema definitions: `src/json_output.rs`

## Commands

### cluster status

Get overall cluster health with score, grade, and critical resource counts.

```bash
cluster status --json
```

#### Output Structure

```json
{
  "version": "1.0.0",
  "data": {
    "score": 85,
    "grade": "B",
    "critical_nodes": 0,
    "critical_pods": 2,
    "total_restarts": 5,
    "context": "prod-cluster",
    "namespace": "production"
  }
}
```

`findings` is omitted unless `--verbose` is set.

#### With Verbose Flag

```bash
cluster status --json --verbose
```

Includes a findings array: critical node and pod counts, a restart finding when total restarts exceed 10, and the top 5 incidents:

```json
{
  "version": "1.0.0",
  "data": {
    "score": 75,
    "grade": "C",
    "critical_nodes": 1,
    "critical_pods": 3,
    "total_restarts": 12,
    "context": "prod-cluster",
    "namespace": "production",
    "findings": [
      {
        "category": "nodes",
        "severity": "critical",
        "message": "1 critical node(s) detected"
      },
      {
        "category": "pods",
        "severity": "critical",
        "message": "3 critical pod(s) detected"
      },
      {
        "category": "restarts",
        "severity": "warning",
        "message": "12 total pod restarts"
      },
      {
        "category": "incident",
        "severity": "critical",
        "message": "CrashLoopBackOff: 3 occurrence(s) affecting 1 resource(s)"
      }
    ]
  }
}
```

### cluster incidents

List cluster incidents ranked by severity.

```bash
cluster incidents --json
```

#### Output Structure

Returns top 10 incidents by default:

```json
{
  "version": "1.0.0",
  "data": [
    {
      "reason": "CrashLoopBackOff",
      "severity": "critical",
      "occurrences": 5,
      "affected_resources": ["Pod/api-6d4f9-x2k"],
      "targets": [
        {
          "kind": "Pod",
          "name": "api-6d4f9-x2k"
        }
      ],
      "latest_timestamp": "2026-10-14T06:30:00Z",
      "sample_message": "Back-off restarting failed container"
    },
    {
      "reason": "FailedScheduling",
      "severity": "warning",
      "occurrences": 3,
      "affected_resources": ["Pod/worker-0"],
      "targets": [
        {
          "kind": "Pod",
          "name": "worker-0"
        }
      ],
      "latest_timestamp": "2026-10-14T06:25:00Z",
      "sample_message": "0/3 nodes are available: insufficient memory"
    }
  ]
}
```

`severity` is `critical`, `warning`, or `elevated`. A target's `kind` is `Pod`, `Node`, `Container`, or a workload kind such as `Deployment`; `container` appears only on `Container` targets (whose `name` is the pod name), and `sample_message` only when one exists. `latest_timestamp` is an empty string for incidents derived from pod or node status rather than events.

#### With Verbose Flag

```bash
cluster incidents --json --verbose
```

Returns all incidents (no 10-item limit).

### cluster pods

List all pods with status and resource usage.

```bash
cluster pods --json
```

#### Output Structure

```json
{
  "version": "1.0.0",
  "data": [
    {
      "name": "api-6d4f9-x2k",
      "namespace": "production",
      "phase": "Running",
      "restarts": 2,
      "age": "3h",
      "node": "node-1",
      "cpu_millicores": 150,
      "memory_mb": 512,
      "cpu_pct": 30,
      "memory_pct": 50,
      "status": "healthy",
      "is_ready": true,
      "crash_looping": false,
      "oom_killed": false
    }
  ]
}
```

- `cpu_millicores` and `memory_mb` are current usage from `kubectl top` (0 without metrics-server).
- `cpu_pct` and `memory_pct` are usage as a percentage of the pod's effective CPU and memory limits, or 0 when no limit is set. Effective limits include native sidecars and init containers the way Kubernetes computes them.
- `restarts`, `is_ready`, `crash_looping`, and `oom_killed` include native sidecars (init containers with `restartPolicy: Always`); `crash_looping` is also set when a regular init container is in CrashLoopBackOff.
- `status` is `healthy`, `elevated`, `warning`, or `critical`. `age` is a single unit (`45s`, `12m`, `3h`, `2d`).

#### With Verbose Flag

```bash
cluster pods --json --verbose
```

Includes per-container details for app containers and native sidecars (regular init containers are not listed):

```json
{
  "version": "1.0.0",
  "data": [
    {
      "name": "api-6d4f9-x2k",
      "namespace": "production",
      "phase": "Running",
      "restarts": 2,
      "age": "3h",
      "node": "node-1",
      "cpu_millicores": 150,
      "memory_mb": 512,
      "cpu_pct": 30,
      "memory_pct": 50,
      "status": "healthy",
      "is_ready": true,
      "crash_looping": false,
      "oom_killed": false,
      "containers": [
        {
          "name": "app",
          "ready": true,
          "restart_count": 2,
          "state": "Running",
          "last_termination_reason": "OOMKilled",
          "last_exit_code": 137
        },
        {
          "name": "log-shipper",
          "ready": true,
          "restart_count": 0,
          "state": "Running"
        }
      ]
    }
  ]
}
```

`state` is `Running`, `Waiting (<reason>)`, `Terminated (<reason>)`, or `Unknown`. `last_termination_reason` and `last_exit_code` come from the container's last termination (or its current one if it is terminated) and are omitted when there is none.

### cluster nodes

List all nodes with metrics and conditions.

```bash
cluster nodes --json
```

#### Output Structure

```json
{
  "version": "1.0.0",
  "data": [
    {
      "name": "node-1",
      "ready": true,
      "cpu_millicores": 3400,
      "cpu_capacity": 4000,
      "cpu_pct": 85,
      "memory_mb": 13500,
      "memory_capacity_mb": 16000,
      "memory_pct": 84,
      "status": "warning",
      "unhealthy_conditions": 0,
      "cordoned": false,
      "draining": false,
      "node_info": {
        "kernel_version": "5.15.0-1051-gcp",
        "os_image": "Ubuntu 22.04.3 LTS",
        "container_runtime": "containerd://1.7.2",
        "kubelet_version": "v1.28.3-gke.1286000",
        "architecture": "amd64",
        "operating_system": "linux"
      }
    }
  ]
}
```

- `cpu_capacity` is allocatable CPU in millicores; `cpu_pct` and `memory_pct` are usage relative to allocatable CPU and memory. `memory_capacity_mb` is the node's total memory capacity.
- `status` is `critical` when the node is NotReady or has an unhealthy condition, otherwise it follows memory usage (`elevated` from 60%, `warning` from 75%, `critical` from 85%).
- `node_info` is omitted when the node reports no system info. `draining` is currently always `false`.
- Headless commands ignore `node_pool_filter` and report every node.

#### With Verbose Flag

```bash
cluster nodes --json --verbose
```

Adds the node conditions:

```json
{
  "version": "1.0.0",
  "data": [
    {
      "name": "node-1",
      "ready": true,
      "cpu_millicores": 3400,
      "cpu_capacity": 4000,
      "cpu_pct": 85,
      "memory_mb": 13500,
      "memory_capacity_mb": 16000,
      "memory_pct": 84,
      "status": "warning",
      "unhealthy_conditions": 0,
      "cordoned": false,
      "draining": false,
      "node_info": {
        "kernel_version": "5.15.0-1051-gcp",
        "os_image": "Ubuntu 22.04.3 LTS",
        "container_runtime": "containerd://1.7.2",
        "kubelet_version": "v1.28.3-gke.1286000",
        "architecture": "amd64",
        "operating_system": "linux"
      },
      "conditions": {
        "ready": "True",
        "memory_pressure": "False",
        "disk_pressure": "False",
        "pid_pressure": "False",
        "network_unavailable": "False"
      }
    }
  ]
}
```

### cluster logs

Stream logs from a pod container.

```bash
cluster logs <pod-name> [OPTIONS]
```

#### Options

| Flag | Short | Type | Description |
|------|-------|------|-------------|
| `--container` | `-c` | `<NAME>` | Container name (required for multi-container pods) |
| `--tail` | | `<LINES>` | Number of lines to show [default: 100] |
| `--follow` | `-f` | flag | Follow log output (live streaming) |
| `--timestamps` | | flag | Include Kubernetes timestamps |
| `--namespace` | `-n` | `<NAMESPACE>` | Kubernetes namespace (defaults to the config file namespace) |
| `--context` | | `<CONTEXT>` | kubectl context (passed to `kubectl logs`) |

#### Examples

```bash
# Get last 100 lines
cluster logs api-6d4f9-x2k --namespace production

# Get last 500 lines from specific container
cluster logs api-6d4f9-x2k -c app --tail 500

# Follow logs with timestamps
cluster logs api-6d4f9-x2k --follow --timestamps

# Native sidecar container in a multi-container pod
cluster logs worker-0 -c log-shipper --tail 200
```

`cluster logs` runs `kubectl logs` directly and streams its output. Output is plain text (not JSON):
```
2026-10-14T06:30:15.123Z Starting application...
2026-10-14T06:30:16.456Z Connected to database
2026-10-14T06:30:17.789Z Listening on port 8080
```

### Log patterns

`--patterns` summarizes logs instead of printing them: lines that differ only in variables (timestamps, IDs, addresses, numbers, durations, pod-name hashes) are grouped into one template with `<*>` placeholders.

```bash
# One pod
cluster logs api-6d4f9-x2k --patterns --tail 1000

# All pods of a workload (implies --patterns)
cluster logs --workload deploy/api -n production --tail 1000

# What is new in the last 15 minutes, or since the latest rollout?
cluster logs --workload deploy/api --new-since 15m
cluster logs --workload deploy/api --since-deploy --top 10 --json
```

| Flag | Value | Description |
|------|-------|-------------|
| `--patterns` | flag | Summarize as patterns |
| `--workload` | `deploy/<name>`, `sts/<name>`, `ds/<name>` | Read the workload's pods (at most 10, newest first) instead of one pod |
| `--new-since` | RFC3339 time or duration (`90s`, `15m`, `2h`, `1d`, `1h30m`) | Mark patterns first seen after that time |
| `--since-deploy` | flag | Use the creation time of the workload's latest ReplicaSet (or ControllerRevision) as the cutoff |
| `--top` | `<N>` | Patterns to show [default: 20] |
| `--json` | flag | JSON output |

`--tail` applies to each pod (1 to 10000 in this mode). Up to 4 MiB is read per pod, and names must be plain lowercase Kubernetes names; a pod over the limit is reported in `pods[].error` (lower `--tail`). `-c`, `-n` and `--context` work as for streaming. `--follow` cannot be combined with these flags. Without `-c`, `kubectl` picks a pod's default container.

Patterns are ranked with new errors first, then by line count weighted by level (error, warn, info, debug).

**New since a cutoff.** A pattern is new when its first fetched line is after the cutoff. This needs older lines to compare with: if none of the fetched lines is older than the cutoff (`new_since.baseline_lines` is 0), nothing is marked new and `notes` says so. That is usual after a rollout has replaced every pod, because `kubectl logs` cannot read deleted pods. A quiet pattern that last appeared before the `--tail` window also looks new, so raise `--tail` if in doubt. After a rollback Kubernetes reuses an old ReplicaSet, so `--since-deploy` then uses that ReplicaSet's original creation time.

**Trace IDs.** 32-hex trace IDs are picked up from W3C `traceparent` values and `trace_id` / `traceId` / `trace-id` keys (JSON, logfmt, OpenTelemetry). Set [`[logs] trace_url_template`](configuration.md#log-trace-links) to turn them into links.

```json
{
  "version": "1.0.0",
  "data": {
    "namespace": "production",
    "total_lines": 2000,
    "total_patterns": 12,
    "pods_total": 2,
    "pods": [{ "name": "api-6d4f9-x2k", "lines": 1000 }],
    "new_since": {
      "cutoff": "2026-10-14T06:00:00Z",
      "source": "deploy",
      "baseline_lines": 340
    },
    "patterns": [
      {
        "template": "ERROR payment <*> failed: upstream timeout after <*>",
        "level": "error",
        "count": 42,
        "first_seen": "2026-10-14T06:02:11.512Z",
        "last_seen": "2026-10-14T06:29:58.001Z",
        "new": true,
        "pods": { "api-6d4f9-x2k": 42 },
        "trace_ids": ["4bf92f3577b34da6a3ce929d0e0e4736"],
        "trace_url": "https://traces.example.com/trace/4bf92f3577b34da6a3ce929d0e0e4736",
        "examples": [{ "pod": "api-6d4f9-x2k", "line": "ERROR payment 17 failed: upstream timeout after 30s" }]
      }
    ]
  }
}
```

`level` is `error`, `warn`, `info`, `debug` or `unknown`. `examples` holds the first and latest matching line, cut at 300 characters, each with its own `trace_id` and `trace_url` when it has one. `first_seen` and `last_seen` come from Kubernetes timestamps. `notes` and empty fields are omitted.

### cluster delivery

Show Argo CD Applications, Flux resources and Helm releases, read with `kubectl get` only.

```bash
cluster delivery                        # all namespaces, plain text
cluster delivery --verbose              # with messages and unhealthy resources
cluster delivery --json                 # machine-readable
cluster delivery --source helm -n shop  # one source, one namespace
```

| Option | Meaning |
|--------|---------|
| `--json` | JSON output. It always includes every field. |
| `--verbose` | More detail in the text output |
| `--source argo\|flux\|helm` | Query one source |
| `-n`, `--namespace` | Limit to one namespace. The default is **all namespaces**, not the config file `namespace`, because GitOps objects usually live in their own namespaces. |
| `--context` | kubectl context to query (honored by this command) |

Text markers: `!!` critical, `!` warning, `~` elevated, `✓` healthy.

#### Output Structure

```json
{
  "version": "1.0.0",
  "data": {
    "context": "prod-cluster",
    "namespace": "all",
    "summary": { "critical": 1, "warning": 0, "elevated": 0, "healthy": 0 },
    "sources": {
      "argo": { "status": "not_installed", "unavailable": { "applications.argoproj.io": "not_installed" } },
      "flux": { "status": "available" },
      "helm": { "status": "available" }
    },
    "argo": [],
    "flux": [],
    "helm": [
      {
        "namespace": "shop", "name": "web", "revision": 4, "status": "failed", "history": 4,
        "last_modified": "2026-12-01T10:00:00Z",
        "chart": "web", "chart_version": "1.2.3", "app_version": "unknown",
        "failed": true, "stuck_pending": false, "severity": "critical"
      }
    ]
  }
}
```

**`sources.<name>`** (only queried sources are present): `status` is `available`, `not_installed` (no CRD), `forbidden` (RBAC) or `error`. `unavailable` lists the resource types that could not be read and why, and `detail` gives the kubectl message. A missing CRD or an RBAC denial is not a failure: the exit code is 0. The command fails only when every queried source returns `error`, for example when the cluster is unreachable.

**`severity`** is `critical`, `warning`, `elevated` or `healthy`:

| Severity | Argo CD | Flux | Helm (latest revision) |
|----------|---------|------|------------------------|
| critical | health `Degraded`, or last operation `Failed`/`Error` | `Ready=False` | `failed` |
| warning | `OutOfSync`, `Progressing`, `Missing` | progressing | `pending-*`, `uninstalling` |
| elevated | `Suspended`, `Unknown` | suspended, or `Ready` unknown | any other status except `deployed` |

**`argo[]`**: `namespace`, `name`, `project`, `destination_server`, `destination_namespace`, `sync`, `health`, `revision` (short SHA), `repo` (credentials removed), `path`, `target_revision`, `operation_phase`, `operation_message`, `last_synced_at`, `reconciled_at`, `resources[]` (`kind`, `namespace`, `name`, `sync`, `health`, `message`; only those out of sync or not healthy), `severity`. For multi-source applications the first source is shown. ApplicationSets are not listed.

**`flux[]`**: `kind` (`Kustomization`, `HelmRelease`, `GitRepository`, `OCIRepository`, `HelmRepository`), `namespace`, `name`, `ready`, `reason`, `message`, `applied_revision`, `attempted_revision`, `suspended`, `source`, `severity`.

**`helm[]`**: the fields above. `history` counts stored revisions. `stuck_pending` means `pending-*` for more than 10 minutes. `chart`, `chart_version` and `app_version` come from the `helm.sh/chart` and `app.kubernetes.io/version` labels of the release's Deployments, StatefulSets and DaemonSets as they are now; they are `unknown` when the labels are missing or disagree (umbrella charts).

#### Helm and Secrets

Secret data is never read. See [Secret data is never read](configuration.md#secret-data-is-never-read). Listing Helm releases still needs the RBAC `list` permission on `secrets`; without it the Helm source reports `forbidden` (the built-in `view` role does not grant it). Releases stored with `HELM_DRIVER=configmap` are listed too.

### cluster verify

Gate a pipeline on a rollout (needs a release newer than 0.4.0). Run it right after `kubectl apply`, `helm upgrade` or an Argo sync: it waits for the workload to roll out, watches the new pods, and answers with its exit code.

```bash
cluster verify <KIND/NAME> [-n <NAMESPACE>] [--context <CONTEXT>] [--timeout 5m] [--settle 60s] [--fail-on critical|warning] [--json]
```

`verify` is read-only: it polls with `kubectl get` every 3 seconds and never runs `rollout`, `wait`, `describe` or a mutating command.

| Argument / flag | Default | Description |
|------|---------|-------------|
| `<KIND/NAME>` | required | `deploy` or `deployment`, `sts` or `statefulset`, `ds` or `daemonset`, then the name, e.g. `deploy/api` |
| `-n`, `--namespace` | see below | Namespace of the workload |
| `--context` | current | kubectl context |
| `--timeout` | `5m` | How long the rollout may take to complete (`90s`, `5m`, `1h30m`, or seconds; at most `24h`) |
| `--settle` | `60s` | How long to watch the new pods after completion. It runs after `--timeout`, so a run can last up to the sum of both |
| `--fail-on` | `critical` | Least severe finding that fails the run: `critical` or `warning` |
| `--json` | off | Print the result as JSON |

The namespace comes from `-n`, then the config file `namespace`, then the kubectl context's namespace (where `kubectl apply` puts objects), then `default`.

Progress goes to stderr, one line per poll (rewritten in place on a terminal), and the verdict to stdout.

#### Exit codes

| Code | Verdict | Meaning |
|------|---------|---------|
| `0` | `healthy` | Rolled out and stayed healthy for the settle window |
| `1` | `failed` | The rollout failed or regressed |
| `2` | `timeout` | Still progressing when `--timeout` passed, paused, or not verifiable automatically |
| `3` | none | Usage error, kubectl error (including a missing workload or missing RBAC permission), or invalid configuration. Nothing is printed to stdout |

#### What "healthy" means

**1. The rollout completes.** Nothing is judged until the controller has observed the latest spec (`status.observedGeneration >= metadata.generation`).

| Kind | Complete when | Reported without waiting |
|------|---------------|--------------------------|
| Deployment | updated and available replicas equal the desired count, and no pod of an old ReplicaSet remains (terminating pods count) | `ProgressDeadlineExceeded` (exit 1); paused (exit 2) |
| StatefulSet | `updateRevision` equals `currentRevision` and ready replicas equal the desired count | a `partition` or `OnDelete` strategy that leaves pods on the old revision (exit 2) |
| DaemonSet | updated and available nodes equal the desired count | `OnDelete` with pods on the old revision (exit 2) |

**2. The new pods stay healthy.** Only pods of the new revision are checked, so broken pods being replaced don't fail the run. These fail it at once (exit 1), during the rollout or the settle window: `CrashLoopBackOff`, `OOMKilled`, `ImagePullBackOff`, `ErrImagePull`, `InvalidImageName` and `CreateContainerConfigError`. In the settle window, a rise in a new pod's restart count (native sidecars included) also fails at once, and a pod that is not ready when the window ends fails the run. A spec change, including a scale, restarts the window.

**3. No regression against the starting state.** The first poll records restart counts and Warning events. Warning events about the new pods, the new ReplicaSet or the workload that appear or recur afterwards are reported and rated as in the incident queue:

- **critical**: crash loop back-off, image pull failures, OOM kills, node not ready, unreachable admission webhook. These fail the run by default, even if the pod recovered.
- **warning**: `FailedScheduling`, `FailedMount`, `FailedAttachVolume`, `Unhealthy` (failed probes), `Evicted`. These fail only with `--fail-on warning`, as do restarts that happened while the rollout was still in progress. Readiness probes often fail while a healthy pod starts, so `warning` is strict.
- Other reasons are listed in `new_warning_events` and never fail the run.

#### JSON output

```bash
cluster verify deploy/api -n production --json
```

```json
{
  "version": "1.0.0",
  "data": {
    "workload": "deployment/api",
    "namespace": "production",
    "verdict": "failed",
    "exit_code": 1,
    "summary": "New pods are failing: CrashLoopBackOff",
    "revision": { "from": 6, "to": 7 },
    "images": { "from": ["api:1.4.0"], "to": ["api:1.5.0"] },
    "replicas": { "desired": 3, "updated": 1, "ready": 3, "available": 3 },
    "duration_secs": 7,
    "findings": [
      {
        "severity": "critical",
        "pod": "api-64b44569-hc9z9",
        "container": "app",
        "reason": "CrashLoopBackOff",
        "cause": "The application exited with an error (exit 1); check its logs",
        "next_command": "kubectl logs api-64b44569-hc9z9 -n production --previous"
      }
    ],
    "new_warning_events": []
  }
}
```

- `verdict` is `healthy`, `failed` or `timeout`; `summary` says why in one sentence.
- `revision` holds the previous and the verified revision numbers (`null` when there is none). `images` lists their app containers and native sidecars.
- `findings[].severity` is `critical`, `warning` or `elevated`; `pod` and `container` are omitted when a finding is about the workload itself. `next_command` is read-only and carries `--context` when you passed one.
- `new_warning_events[]` entries have `severity`, `kind`, `name`, `reason`, `message`, `count` and `timestamp`.

#### Permissions

`get` (and `list`) on the workload, `pods`, `events`, and `replicasets` (Deployments) or `controllerrevisions` (StatefulSets and DaemonSets), all in one namespace.

#### GitHub Actions

```yaml
- name: Deploy
  run: helm upgrade --install api ./chart -n production

- name: Verify the rollout
  run: cluster verify deploy/api -n production --timeout 5m --settle 60s
```

Install `cluster` earlier in the job as shown under [CI/CD Integration](#cicd-integration). The step fails on any non-zero exit code.

#### GitLab CI

The Linux release binary needs a recent glibc, so use an `ubuntu:24.04` image. `KUBECONFIG` is expected to come from a CI/CD variable of type "File".

```yaml
deploy:
  image: ubuntu:24.04
  before_script:
    - apt-get update && apt-get install -y curl ca-certificates
    - curl -fsSLo /usr/local/bin/kubectl "https://dl.k8s.io/release/$(curl -fsSL https://dl.k8s.io/release/stable.txt)/bin/linux/amd64/kubectl"
    - chmod +x /usr/local/bin/kubectl
    - curl -fsSL https://raw.githubusercontent.com/sharat/cluster-cli/main/install.sh | bash
    - export PATH="$HOME/.local/bin:$PATH"
  script:
    - kubectl apply -n production -f k8s/
    - cluster verify deploy/api -n production --json | tee verify.json
  artifacts:
    when: always
    paths:
      - verify.json
```

GitLab runs scripts with `pipefail`, so the job still fails when `verify` does.

#### Argo CD PostSync hook

The Job fails the sync when the rollout is unhealthy. In a pod, kubectl uses the service account, so pass `-n` explicitly and grant it the permissions above.

```yaml
apiVersion: batch/v1
kind: Job
metadata:
  name: verify-api
  namespace: production
  annotations:
    argocd.argoproj.io/hook: PostSync
    argocd.argoproj.io/hook-delete-policy: BeforeHookCreation
spec:
  backoffLimit: 0
  template:
    spec:
      serviceAccountName: cluster-cli-verify
      restartPolicy: Never
      containers:
        - name: verify
          image: ubuntu:24.04
          command: ["bash", "-ec"]
          args:
            - |
              apt-get update && apt-get install -y curl ca-certificates
              curl -fsSLo /usr/local/bin/kubectl "https://dl.k8s.io/release/$(curl -fsSL https://dl.k8s.io/release/stable.txt)/bin/linux/amd64/kubectl"
              chmod +x /usr/local/bin/kubectl
              curl -fsSL https://raw.githubusercontent.com/sharat/cluster-cli/main/install.sh | bash
              "$HOME/.local/bin/cluster" verify deploy/api -n production
```

For regular use, bake `kubectl` and `cluster` into your own image instead of downloading them on every sync.

### cluster rightsizing

Compare each workload's CPU and memory requests with its usage and suggest requests.

```bash
cluster rightsizing [--json] [-n NAMESPACE] [--window 7d] [--percentile 0.95] [--prometheus-url URL]
```

With [Prometheus configured](configuration.md#prometheus), usage is the chosen percentile over the window. A pod's figure is the sum of its containers' percentiles, and a Deployment or DaemonSet pod also counts the highest figure among replaced pods of the same workload in that window (matched by pod name), so a fresh rollout does not erase history.

Without it, or when it cannot be used, usage is **one current `kubectl top` sample** (a headless run has no session to take a peak over), and `fallback_reason` says why.

```json
{
  "version": "1.0.0",
  "data": {
    "namespace": "production",
    "usage_source": {
      "kind": "prometheus",
      "window": "7d",
      "percentile": 0.95,
      "fallback_reason": null
    },
    "summary": {
      "requests": {"cpu_millicores": 1000, "memory_mb": 1024},
      "usage": {"cpu_millicores": 120, "memory_mb": 640},
      "reclaimable": {"cpu_millicores": 840, "memory_mb": 0},
      "workloads_flagged": 1
    },
    "workloads": [
      {
        "kind": "Deployment",
        "name": "api",
        "namespace": "production",
        "pods": 2,
        "measured_pods": 2,
        "verdict": "over_provisioned",
        "requests": {"cpu_millicores": 1000, "memory_mb": 1024},
        "usage": {"cpu_millicores": 120, "memory_mb": 640},
        "max_usage": {"cpu_millicores": 310, "memory_mb": 700},
        "suggestion": {"cpu_millicores": 80, "memory_mb": null},
        "at_limit": {"cpu": false, "memory": false}
      }
    ],
    "notes": []
  }
}
```

- `kind` is `prometheus` or `kubectl_top`; `window` and `percentile` are null for `kubectl_top`.
- `requests`, `usage` and `max_usage` are totals over the measured pods; `suggestion` is per pod, and null where the request can stay.
- `usage` is null when nothing was measured. `max_usage` is also null for `kubectl_top`. Verdicts and suggestions use `usage`, not `max_usage`: check the maximum before lowering a memory request on a spiky workload.
- `verdict` is `under_provisioned`, `over_provisioned`, `no_requests`, `no_metrics` or `ok`.
- `at_limit` marks a suggestion capped at the pods' limit: raise the limit too.
- `notes` carries warnings, such as partial data from a federated backend or a metrics-server error.

`--context` is honored by this command.

### cluster cost

Estimate what requests cost per month, what usage accounts for, what right-sizing could reclaim, and which resources sit idle. These are estimates from a price model or OpenCost, not your bill.

```bash
cluster cost                                  # current namespace
cluster cost -A --waste                       # all namespaces, with idle resources
cluster cost -A --by label=team --csv costs.csv
cluster cost --json --cpu-price 0.04 --memory-price 0.005
```

| Option | Description |
|---|---|
| `-n <ns>` / `-A` | One namespace (default) or all |
| `--by namespace` / `--by label=<key>` | Chargeback grouping; pods without the label go to `unallocated`. The table is printed when `--by` is given |
| `--waste` | Also look for idle and wasted resources |
| `--csv <file>` | Write chargeback rows to a new file. Plain filename in the current directory, created owner-only on Unix; existing files are not overwritten |
| `--cpu-price` / `--memory-price` | Price per core-hour and per GiB-hour. Replaces configured base and node-pool prices |
| `--context <name>` | kubectl context to read (honored by `cost`) |
| `--json` | JSON output |

#### How costs are computed

- A month is 730 hours.
- **Allocated**: requests of running pods (and scheduled pending ones) × price.
- **Used**: usage from one `kubectl top` sample × price. Pods without metrics are left out and noted.
- **Reclaimable**: what [right-sizing](ui.md) would free × price. Because the sample is a single point in time, check a workload's peaks before lowering requests.
- Every total names its source: `price model (example defaults)`, `price model (configured)`, or `OpenCost`. The defaults (USD 0.031611 per core-hour, 0.004237 per GiB-hour) are example on-demand prices. Set your own in [`[cost]`](configuration.md#cost-estimates).

#### Waste rules (`--waste`)

| Rule | Flags | Severity |
|---|---|---|
| `unmounted-pvc` | Bound PersistentVolumeClaim that no pod references | warning |
| `idle-pv` | PersistentVolume `Released` (warning) or `Available` (elevated) | warning / elevated |
| `idle-load-balancer` | LoadBalancer Service with no ready endpoint in its EndpointSlices | warning |
| `scaled-to-zero` | Deployment or StatefulSet with 0 replicas | elevated |
| `idle-namespace` | Every running pod measured at 5m CPU or less and little memory, while the namespace requests at least 100m CPU or 256Mi | warning |
| `lingering-job` | Job that finished or failed more than 7 days ago | elevated |
| `lingering-pod` | Succeeded or Failed pod more than 7 days old | elevated |

Each finding carries a read-only `kubectl` command to inspect it. `monthly_cost` appears only when `storage_gib_month` or `load_balancer_month` is configured, and is not added to the reclaimable total. A kind that cannot be listed (RBAC) is skipped and noted.

#### Output Structure

```json
{
  "version": "1.0.0",
  "data": {
    "context": "prod-cluster",
    "scope": "shop",
    "currency": "USD",
    "hours_per_month": 730.0,
    "pricing": {
      "source": "price model (example defaults)",
      "cpu_core_hour": 0.031611,
      "memory_gib_hour": 0.004237,
      "node_pool_overrides": []
    },
    "totals": {
      "allocated_monthly": 5.0,
      "allocated_source": "price model (example defaults)",
      "used_monthly": 0.0,
      "used_source": "price model (example defaults)",
      "reclaimable_monthly": 4.72,
      "reclaimable_source": "price model (example defaults)"
    },
    "workloads": [
      {
        "namespace": "shop",
        "kind": "Deployment",
        "name": "idle-api",
        "pods": 1,
        "measured_pods": 1,
        "verdict": "over",
        "allocated_monthly": 5.0,
        "allocated_source": "price model (example defaults)",
        "used_monthly": 0.0,
        "reclaimable_monthly": 4.72,
        "reclaimable_cpu_millicores": 190,
        "reclaimable_memory_mb": 112,
        "suggested_cpu_millicores": 10,
        "suggested_memory_mb": 16
      }
    ],
    "chargeback": {
      "by": "namespace",
      "rows": [
        {
          "key": "shop",
          "pods": 1,
          "allocated_monthly": 5.0,
          "allocated_source": "price model (example defaults)",
          "used_monthly": 0.0,
          "reclaimable_monthly": 4.72
        }
      ]
    },
    "waste": [
      {
        "rule": "unmounted-pvc",
        "severity": "warning",
        "kind": "PersistentVolumeClaim",
        "namespace": "shop",
        "name": "unused-data",
        "detail": "Bound (1Gi) but no pod uses it",
        "command": "kubectl get pvc unused-data -n shop -o yaml"
      }
    ],
    "notes": ["usage is a single `kubectl top` sample, not a peak over time; check before lowering requests"]
  }
}
```

`waste` is present only with `--waste`; `namespace` is omitted for cluster-scoped findings.

## kubectl Context Options

All headless commands accept kubectl context and namespace flags:

```bash
# Use specific context (accepted, but ignored by status/incidents/pods/nodes)
cluster status --json --context prod-cluster

# Use specific namespace
cluster status --json -n production

# Both together
cluster pods --json --context dev-cluster -n development
```

The namespace comes from `-n`/`--namespace`, then the config file `namespace`, then `"default"`. Unlike the TUI, these commands do not read the namespace from the kubectl context ([`cluster verify`](#cluster-verify) does).

**Note**: `--context` is passed to kubectl by `cluster logs`, `cluster rightsizing`, `cluster cost`, and `cluster verify`. `status`, `incidents`, `pods`, and `nodes` accept it but always use the current kubectl context. Set your kubectl context before running them:

```bash
kubectl config use-context <context-name>
cluster status --json
```

## Scripting Examples

### Health Check Script

```bash
#!/bin/bash
# Check if cluster health is acceptable (Grade B or better)

HEALTH=$(cluster status --json -n production | jq -r '.data.score')

if [ "$HEALTH" -ge 75 ]; then
  echo "✓ Cluster health: $HEALTH (OK)"
  exit 0
else
  echo "✗ Cluster health: $HEALTH (CRITICAL)"
  exit 1
fi
```

### Incident Report

```bash
#!/bin/bash
# Generate incident report

cluster incidents --json --verbose -n production \
  | jq -r '.data[] | "\(.severity | ascii_upcase): \(.reason) (\(.occurrences)x) - \(.affected_resources | join(", "))"'
```

Output:
```
CRITICAL: CrashLoopBackOff (5x) - Pod/api-6d4f9-x2k
WARNING: FailedScheduling (3x) - Pod/worker-0
ELEVATED: FailedCreate (2x) - ReplicaSet/api-6d4f9
```

### Export All Pod Data

```bash
#!/bin/bash
# Export detailed pod information

cluster pods --json --verbose -n production \
  | jq -r '.data[] | [.name, .phase, .restarts, .cpu_millicores, .memory_mb, .is_ready] | @csv' \
  > pods-$(date +%Y%m%d).csv
```

### Find CrashLooping Pods

```bash
#!/bin/bash
# List all crash-looping pods

cluster pods --json -n production \
  | jq -r '.data[] | select(.crash_looping == true) | .name'
```

### Monitor Memory Usage

```bash
#!/bin/bash
# Alert if any pod exceeds 90% memory

cluster pods --json -n production \
  | jq -r '.data[] | select(.memory_pct > 90) | "\(.name): \(.memory_pct)%"'
```

## CI/CD Integration

### GitHub Actions

```yaml
name: Cluster Health Check
on:
  schedule:
    - cron: '0 */6 * * *'  # Every 6 hours
  workflow_dispatch:

jobs:
  health-check:
    runs-on: ubuntu-latest
    steps:
      - name: Install cluster-cli
        run: |
          curl -fsSL https://raw.githubusercontent.com/sharat/cluster-cli/main/install.sh | bash
          echo "$HOME/.local/bin" >> $GITHUB_PATH

      - name: Configure kubectl
        uses: azure/k8s-set-context@v3
        with:
          kubeconfig: ${{ secrets.KUBECONFIG }}

      - name: Check cluster health
        run: |
          cluster status --json -n production > health.json
          SCORE=$(jq -r '.data.score' health.json)
          if [ "$SCORE" -lt 70 ]; then
            echo "::error::Cluster health critical: $SCORE"
            exit 1
          fi

      - name: Upload health report
        uses: actions/upload-artifact@v4
        with:
          name: health-report
          path: health.json
```

### GitLab CI

```yaml
cluster-health-check:
  image: bitnami/kubectl:latest
  before_script:
    - curl -fsSL https://raw.githubusercontent.com/sharat/cluster-cli/main/install.sh | bash
    - export PATH="$HOME/.local/bin:$PATH"
  script:
    - cluster status --json -n production | tee health.json
    - |
      SCORE=$(jq -r '.data.score' health.json)
      if [ "$SCORE" -lt 70 ]; then
        echo "Cluster health critical: $SCORE"
        exit 1
      fi
  artifacts:
    paths:
      - health.json
    expire_in: 7 days
  only:
    - schedules
```

## Timeout Handling

Each kubectl command has a 30-second timeout, and the snapshot fetch for `status`, `incidents`, `pods`, and `nodes` has a 30-second overall timeout. If a command exceeds this:
- The command is terminated
- An error is returned
- Retry with `kubectl` manually to diagnose network/API issues

kubectl runs with `KUBECTL_KUBERC=false`, so kuberc defaults cannot change the output cluster-cli parses.

## Error Handling

`cluster verify` has [its own exit codes](#exit-codes). The other headless commands return:
- **Exit code 0**: Success
- **Exit code 1**: Error (parse failures, kubectl errors, timeouts)

Check stderr for error messages:
```bash
cluster status --json 2>errors.log
```

## Performance Considerations

### Fetching Concurrency

All data (nodes, pods, events) is fetched concurrently with a 30-second overall timeout. Every command fetches the same snapshot (all nodes, plus pods and the 50 most recent events in one namespace, Warnings kept first). For large clusters:
- Use namespace filtering: `-n <namespace>`
- Cache results and re-query periodically

### JSON Parsing

Use streaming JSON parsers for large datasets:
```bash
cluster pods --json --verbose | jq -c '.data[]' | while read pod; do
  # Process each pod individually
  echo "$pod" | jq -r '.name'
done
```

## Schema Versioning

The JSON schema version is included in every response. When upgrading cluster-cli, check for schema changes:

```bash
VERSION=$(cluster status --json | jq -r '.version')
if [ "$VERSION" != "1.0.0" ]; then
  echo "Warning: Unexpected schema version $VERSION"
fi
```

**Breaking changes** increment the major version (e.g., `1.0.0` → `2.0.0`).  
**Additive changes** increment the minor version (e.g., `1.0.0` → `1.1.0`).

## Next Steps

- [MCP Server](mcp.md) - Connect to AI agents for natural language queries
- [Configuration](configuration.md) - Set default namespaces and clusters
- [Health & Incidents](health.md) - Understanding the health scoring algorithm
