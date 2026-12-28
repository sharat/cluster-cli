#!/usr/bin/env bash
# End-to-end test of `cluster delivery` against a throwaway kind cluster.
# Needs kubectl, helm and jq. It installs CRDs and releases: never point it at
# a cluster you care about.
#
# Usage: examples/e2e/test-delivery.sh ./target/release/cluster
set -euo pipefail

CLUSTER=$(realpath "${1:?usage: test-delivery.sh <path to cluster binary>}")
cd "$(dirname "$0")"

ARGO_CRD=https://raw.githubusercontent.com/argoproj/argo-cd/v2.13.3/manifests/crds/application-crd.yaml
FLUX_CRDS=(
  https://github.com/fluxcd/source-controller/releases/download/v1.4.1/source-controller.crds.yaml
  https://github.com/fluxcd/kustomize-controller/releases/download/v1.4.0/kustomize-controller.crds.yaml
  https://github.com/fluxcd/helm-controller/releases/download/v1.1.0/helm-controller.crds.yaml
)

# assert <json> <jq filter that must be true>
assert() {
  if ! jq -e "$2" >/dev/null <<<"$1"; then
    echo "FAILED: $2"
    jq . <<<"$1"
    exit 1
  fi
  echo "ok: $2"
}

echo "== Without the CRDs =="
out=$("$CLUSTER" delivery --json)
assert "$out" '.data.sources.argo.status == "not_installed"'
assert "$out" '.data.sources.flux.status == "not_installed"'
assert "$out" '.data.sources.helm.status == "available"'
text=$("$CLUSTER" delivery)
grep -q "Argo CD: not_installed" <<<"$text"
grep -q "Flux: not_installed" <<<"$text"

echo "== Helm releases =="
helm install demo charts/demo --wait --timeout 120s
# A bad image makes this upgrade time out, leaving a failed revision.
if helm upgrade demo charts/demo --set image=nginx:does-not-exist --wait --timeout 20s; then
  echo "FAILED: the upgrade was expected to fail"
  exit 1
fi
kubectl create namespace cm
HELM_DRIVER=configmap helm install demo-cm charts/demo -n cm --wait --timeout 120s

echo "== Argo CD and Flux resources =="
kubectl create namespace argocd
kubectl create namespace flux-system
kubectl apply -f "$ARGO_CRD"
for crd in "${FLUX_CRDS[@]}"; do kubectl apply --server-side -f "$crd"; done
kubectl wait --for=condition=Established --timeout=60s \
  crd/applications.argoproj.io crd/kustomizations.kustomize.toolkit.fluxcd.io
kubectl apply -f delivery-resources.yaml

# The Argo CD CRD has no status subresource; the Flux CRDs do.
kubectl patch application healthy-web -n argocd --type merge \
  -p '{"status":{"sync":{"status":"Synced"},"health":{"status":"Healthy"}}}'
kubectl patch application broken-api -n argocd --type merge \
  -p '{"status":{"sync":{"status":"OutOfSync"},"health":{"status":"Degraded"},"resources":[{"kind":"Deployment","namespace":"default","name":"demo","status":"OutOfSync","health":{"status":"Degraded","message":"image pull failed"}}]}}'
kubectl patch kustomization infra -n flux-system --subresource=status --type merge \
  -p '{"status":{"conditions":[{"type":"Ready","status":"False","reason":"BuildFailed","message":"kustomize build failed","lastTransitionTime":"2026-01-01T00:00:00Z"}]}}'

echo "== Full report =="
out=$("$CLUSTER" delivery --json)
"$CLUSTER" delivery --verbose
assert "$out" '.data.helm[] | select(.name == "demo") | .severity == "critical" and .status == "failed" and .revision == 2 and .history == 2'
assert "$out" '.data.helm[] | select(.name == "demo") | .chart == "demo" and .chart_version == "0.1.0" and .app_version == "1.0.0"'
assert "$out" '.data.helm[] | select(.name == "demo-cm") | .severity == "healthy" and .namespace == "cm"'
assert "$out" '.data.argo[] | select(.name == "broken-api") | .severity == "critical"'
assert "$out" '.data.argo[] | select(.name == "healthy-web") | .severity == "healthy"'
assert "$out" '.data.flux[] | select(.name == "infra") | .severity == "critical" and .reason == "BuildFailed"'
assert "$out" '[.data | .. | objects | has("data")] | any | not'
if grep -q helm-payload-marker <<<"$out"; then
  echo "FAILED: release payload leaked into the output"
  exit 1
fi

echo "== MCP tool =="
mcp=$(echo '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_deliveries","arguments":{"source":"argo","unhealthy_only":true}}}' |
  "$CLUSTER" mcp)
assert "$mcp" '.result.content[0].text | fromjson | .data.argo | map(.name) == ["broken-api"]'

echo "== RBAC: the view role cannot read Secrets or these custom resources =="
kubectl create serviceaccount viewer
kubectl create clusterrolebinding delivery-viewer --clusterrole=view --serviceaccount=default:viewer
admin=$(kubectl config current-context)
server_cluster=$(kubectl config view --minify -o jsonpath='{.clusters[0].name}')
kubectl config set-credentials viewer --token="$(kubectl create token viewer)" >/dev/null
kubectl config set-context viewer --cluster="$server_cluster" --user=viewer >/dev/null
kubectl config use-context viewer
out=$("$CLUSTER" delivery --json -n default)
kubectl config use-context "$admin"
assert "$out" '.data.sources.argo.status == "forbidden"'
assert "$out" '.data.sources.helm.status == "forbidden"'

echo "Delivery end-to-end test passed"
