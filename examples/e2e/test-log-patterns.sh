#!/usr/bin/env bash
# Checks `cluster logs --since-deploy` against rollouts that stall with old and
# new pods side by side (Deployment, StatefulSet and DaemonSet), the largest
# --tail, and the klog lines of the Kubernetes control plane.
#
# Usage: CLUSTER=./target/release/cluster examples/e2e/test-log-patterns.sh [output dir]
#
# Needs kubectl and jq. Creates the namespace log-patterns-e2e and leaves it in place.
set -euo pipefail

# The script breaks workloads, so it only ever runs on a kind cluster served
# from this machine.
context=$(kubectl config current-context)
server=$(kubectl config view --minify -o jsonpath='{.clusters[0].cluster.server}')
if [[ $context != kind-* || $server != https://127.0.0.1:* ]]; then
  echo "Refusing to run: '$context' ($server) is not a local kind cluster." >&2
  exit 1
fi

CLUSTER=$(realpath "${CLUSTER:-./target/release/cluster}")
OUT=${1:-$(mktemp -d)}
mkdir -p "$OUT"
OUT=$(realpath "$OUT")
cd "$(dirname "$0")"
XDG_CONFIG_HOME=$(mktemp -d)
export XDG_CONFIG_HOME

NS=log-patterns-e2e
WORKLOADS=(deploy/api sts/db ds/agent)

check() { # <description> <file> <jq filter>
  if jq -e "$3" "$2" >/dev/null; then
    echo "ok: $1"
  else
    echo "FAILED: $1"
    jq . "$2"
    return 1
  fi
}

# Waits for every background job, so one failure does not hide the others.
join() {
  local failed=0 pid
  for pid in $(jobs -p); do wait "$pid" || failed=1; done
  return $failed
}

echo "== Baseline"
kubectl apply -f log-patterns/workloads.yaml >/dev/null
kubectl set env -n $NS "${WORKLOADS[@]}" VERSION=v1 >/dev/null
for workload in "${WORKLOADS[@]}"; do
  kubectl rollout status -n $NS "$workload" --timeout=120s >/dev/null &
done
kubectl wait -n $NS --for=condition=Ready pod/bulk --timeout=120s >/dev/null &
join
sleep 5 # lines from before the rollout

echo "== Rollout that never becomes ready"
# A version of its own per run: a reused revision keeps its first creation time.
kubectl set env -n $NS "${WORKLOADS[@]}" VERSION="broken-$(date +%s)" >/dev/null

since_deploy() { # <kind/name>
  local file="$OUT/${1#*/}.json" deadline=$((SECONDS + 60))
  # Until the new pod has logged its error at least twice.
  while ((SECONDS < deadline)); do
    "$CLUSTER" logs --workload "$1" -n $NS --since-deploy --tail 1000 --json >"$file"
    jq -e '.data.patterns | any(.level == "error" and .count > 1)' "$file" >/dev/null && break
    sleep 1
  done
  check "$1: old lines are the baseline" "$file" \
    '.data.new_since.source == "deploy" and .data.new_since.baseline_lines > 0 and .data.notes == null'
  check "$1: only the error is new, on the new pod only, and ranked first" "$file" \
    '[.data.patterns[] | select(.new)] as $new | ($new | length) == 1
      and $new[0] == .data.patterns[0] and ($new[0].pods | length) == 1
      and $new[0].template == "ERROR cannot open ledger shard <*>: permission denied"'
  check "$1: recurring lines of old and new pods are merged and not new" "$file" \
    '[.data.patterns[] | select(.new | not)] | length == 2 and all((.pods | length) > 1)'
}
for workload in "${WORKLOADS[@]}"; do since_deploy "$workload" & done

(
  "$CLUSTER" logs bulk -n $NS --patterns --tail 10000 --json >"$OUT/bulk.json"
  check "the largest --tail is read in full" "$OUT/bulk.json" \
    '.data.total_lines == 10000 and .data.total_patterns == 1'
) &

(
  pod=$(kubectl get pods -n kube-system -l component=kube-controller-manager -o jsonpath='{.items[0].metadata.name}')
  "$CLUSTER" logs "$pod" -n kube-system --patterns --tail 10000 --top 1000 --json >"$OUT/klog.json"
  check "klog messages stay readable and their date is masked" "$OUT/klog.json" \
    '(.data.patterns | any(.template | test("^I<\\*> .*\\.go:<\\*>\\] Caches are synced")))
      and (.data.patterns | all(.template | test("^[EWIF][0-9]{4} ") | not))'
) &

(
  echo '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"log_patterns","arguments":{"workload":"deploy/api","namespace":"'$NS'","tail":10000,"since_deploy":true}}}' |
    "$CLUSTER" mcp >"$OUT/mcp.json"
  check "the MCP tool reads the same rollout" "$OUT/mcp.json" \
    '.result.content[0].text | fromjson | .data.new_since.baseline_lines > 0'
) &
join
echo "== All log pattern checks passed ($((SECONDS))s)"
