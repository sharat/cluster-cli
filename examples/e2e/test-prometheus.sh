#!/usr/bin/env bash
# E2E test of `cluster rightsizing` against a real Prometheus in the current
# (disposable) cluster. Expects the workloads in examples/e2e/manifests/.
#
# Usage: examples/e2e/test-prometheus.sh ./target/release/cluster
set -euo pipefail

BINARY="${1:-./target/release/cluster}"
HERE="$(cd "$(dirname "$0")" && pwd)"
URL=http://127.0.0.1:9090
LOG=$(mktemp)
OUT=$(mktemp)
unset CLUSTER_PROMETHEUS_URL

kubectl apply -f "$HERE/prometheus.yaml"
kubectl rollout status -n monitoring deployment/prometheus --timeout=240s
kubectl wait --for=condition=available --timeout=120s deployment/busy-worker

kubectl port-forward -n monitoring deployment/prometheus 9090:9090 >"$LOG" 2>&1 &
FORWARD=$!
trap 'kill "$FORWARD" 2>/dev/null || true; rm -f "$LOG" "$OUT"' EXIT

echo "==> Waiting for cAdvisor data about busy-worker"
USED=0
for _ in $(seq 1 48); do
  if "$BINARY" rightsizing --json -n default --window 5m --prometheus-url "$URL" >"$OUT"; then
    USED=$(jq -r 'select(.data.usage_source.kind == "prometheus")
      | [.data.workloads[] | select(.name == "busy-worker") | .usage.cpu_millicores // 0][0] // 0' "$OUT")
    USED=${USED:-0}
    [ "$USED" -gt 0 ] && break
  fi
  sleep 5
done

echo "==> With Prometheus"
jq . "$OUT"
jq -e '.data.usage_source.kind == "prometheus" and .data.usage_source.window == "5m"
  and .data.usage_source.percentile == 0.95 and .data.usage_source.fallback_reason == null' "$OUT"
jq -e '[.data.workloads[] | select(.name == "busy-worker")][0]
  | .usage.cpu_millicores > 0 and .usage.memory_mb > 0 and .max_usage.cpu_millicores > 0' "$OUT"
"$BINARY" rightsizing -n default --window 5m --prometheus-url "$URL"

echo "==> Without a URL"
"$BINARY" rightsizing --json -n default >"$OUT"
jq -e '.data.usage_source.kind == "kubectl_top"
  and .data.usage_source.fallback_reason == "no Prometheus URL configured"' "$OUT"

echo "==> With an unreachable URL"
"$BINARY" rightsizing --json -n default --prometheus-url http://127.0.0.1:1 >"$OUT"
jq -e '.data.usage_source.kind == "kubectl_top"
  and (.data.usage_source.fallback_reason | startswith("Prometheus unavailable:"))' "$OUT"

echo "==> Prometheus E2E passed"
