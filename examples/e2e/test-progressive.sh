#!/usr/bin/env bash
# Runs real Argo Rollouts, Flagger, Argo CD and Flux controllers in a throwaway
# kind cluster, drives them through good and bad changes, and checks the change
# correlation and progressive delivery parsers against what they produce.
#
# Usage: examples/e2e/test-progressive.sh [output dir]
#   SKIP_INSTALL=1  reuse controllers and baseline that are already running
#   SKIP_TRIGGER=1  reuse changes that were already made
#
# Needs kubectl, helm and cargo, and network access to GitHub.
set -euo pipefail

# The script installs controllers and breaks workloads, so it only ever runs on
# a kind cluster served from this machine.
context=$(kubectl config current-context)
server=$(kubectl config view --minify -o jsonpath='{.clusters[0].cluster.server}')
if [[ $context != kind-* || $server != https://127.0.0.1:* ]]; then
  echo "Refusing to run: '$context' ($server) is not a local kind cluster." >&2
  exit 1
fi

OUT=${1:-$(mktemp -d)}
mkdir -p "$OUT"
OUT=$(cd "$OUT" && pwd)
cd "$(dirname "$0")"

ROLLOUTS=v1.11.0
ARGOCD=v3.6.7
FLUX=v2.10.2
FLAGGER=v1.45.0
OLD=registry.k8s.io/pause:3.9
NEW=registry.k8s.io/pause:3.10

step() { echo "== $* ($((SECONDS))s)"; }

# wait_for <namespace> <object or selector> <jsonpath> <expected glob> [timeout seconds]
wait_for() {
  local value="" deadline=$((SECONDS + ${5:-120}))
  while ((SECONDS < deadline)); do
    # shellcheck disable=SC2086 # $2 may be "pods -l app=x"
    value=$(kubectl get -n "$1" $2 -o jsonpath="$3" 2>/dev/null || true)
    # shellcheck disable=SC2053 # $4 is a pattern
    [[ $value == $4 ]] && { echo "ok: $1/$2 $4"; return; }
    sleep 1
  done
  echo "FAILED: $1/$2 $3 is '$value', expected '$4'"
  # shellcheck disable=SC2086
  kubectl get -n "$1" $2 -o yaml | tail -60
  return 1
}

# Waits for every background job, so one failure does not hide the others.
join() {
  local failed=0 pid
  for pid in $(jobs -p); do wait "$pid" || failed=1; done
  return $failed
}

set_image() { # <namespace> <object> <image>
  kubectl patch -n "$1" "$2" --type json \
    -p "[{\"op\":\"replace\",\"path\":\"/spec/template/spec/containers/0/image\",\"value\":\"$3\"}]" >/dev/null
}

install() {
  step "Install controllers"
  for ns in argo-rollouts argocd progressive changes flagger-demo gitops-flux helm-demo; do
    kubectl create namespace "$ns" --dry-run=client -o yaml | kubectl apply -f - >/dev/null
  done
  kubectl apply --server-side -n argo-rollouts -f "https://github.com/argoproj/argo-rollouts/releases/download/$ROLLOUTS/install.yaml" >/dev/null &
  kubectl apply --server-side -n argocd -f "https://raw.githubusercontent.com/argoproj/argo-cd/$ARGOCD/manifests/core-install.yaml" >/dev/null &
  kubectl apply --server-side -f "https://github.com/fluxcd/flux2/releases/download/$FLUX/install.yaml" >/dev/null &
  kubectl apply --server-side -k "https://github.com/fluxcd/flagger//kustomize/kubernetes?ref=$FLAGGER" >/dev/null &
  join
  # Not needed here.
  kubectl scale -n flux-system deploy image-automation-controller image-reflector-controller \
    notification-controller source-watcher --replicas=0 >/dev/null
  for ns in argo-rollouts argocd flux-system flagger-system; do
    kubectl wait deploy --all -n "$ns" --for=condition=Available --timeout=240s >/dev/null &
  done
  join
}

baseline() {
  step "Baseline"
  kubectl apply -f progressive/ >/dev/null
  helm upgrade --install demo charts/demo -n helm-demo --set image=$OLD --wait --timeout 120s >/dev/null &
  for r in canary-paused canary-done canary-analysis canary-degraded bluegreen-paused canary-ref canary-rollback; do
    wait_for progressive "rollout/$r" '{.status.phase}' Healthy &
  done
  for c in bg-succeeds bg-fails; do
    wait_for flagger-demo "canary/$c" '{.status.phase}' Initialized &
  done
  kubectl wait deploy --all -n changes --for=condition=Available --timeout=120s >/dev/null &
  wait_for argocd application/podinfo-argo '{.status.operationState.phase}' Succeeded &
  for o in kustomization/podinfo-flux helmrelease/podinfo-hr; do
    wait_for flux-system "$o" '{.status.conditions[?(@.type=="Ready")].status}' True 180 &
  done
  join
}

trigger() {
  step "Trigger changes"
  for r in canary-paused canary-done canary-analysis bluegreen-paused canary-rollback; do
    set_image progressive "rollout/$r" $NEW
  done
  set_image progressive rollout/canary-degraded registry.k8s.io/pause:does-not-exist
  set_image progressive deploy/ref-target $NEW

  for w in deploy/image deploy/rollback sts/sts-image ds/ds-image; do set_image changes "$w" $NEW; done
  # busybox exits at once without a terminal, which ends in CrashLoopBackOff.
  set_image changes deploy/crash busybox:1.37
  kubectl patch -n changes deploy/config --type merge \
    -p '{"spec":{"template":{"metadata":{"annotations":{"checksum/config":"2"}}}}}' >/dev/null
  kubectl rollout restart -n changes deploy/restart >/dev/null
  kubectl scale -n changes deploy/scale --replicas=3 >/dev/null

  set_image flagger-demo deploy/bg-succeeds $NEW
  set_image flagger-demo deploy/bg-fails registry.k8s.io/pause:does-not-exist

  kubectl patch -n argocd application/podinfo-argo --type merge \
    -p '{"spec":{"source":{"targetRevision":"6.8.0"}}}' >/dev/null
  kubectl patch -n flux-system gitrepository/podinfo --type merge -p '{"spec":{"ref":{"tag":"6.8.0"}}}' >/dev/null
  kubectl patch -n flux-system helmrelease/podinfo-hr --type merge \
    -p '{"spec":{"chart":{"spec":{"version":"6.8.0"}}}}' >/dev/null
  helm upgrade demo charts/demo -n helm-demo --set image=$NEW --wait --timeout 60s >/dev/null &

  # Seen only while the analysis is running.
  (
    wait_for flagger-demo canary/bg-succeeds '{.status.phase}' Progressing 60
    kubectl get canaries.flagger.app -n flagger-demo -o json >"$OUT/canaries-progressing.json"
  ) &
  (
    kubectl rollout status -n changes deploy/rollback --timeout=60s >/dev/null
    sleep 2
    kubectl rollout undo -n changes deploy/rollback >/dev/null
    kubectl rollout status -n changes deploy/rollback --timeout=60s >/dev/null
  ) &
  (
    wait_for progressive rollout/canary-rollback '{.status.phase}/{.status.currentStepIndex}/{.metadata.annotations.rollout\.argoproj\.io/revision}' Healthy/2/2
    set_image progressive rollout/canary-rollback $OLD
    wait_for progressive rollout/canary-rollback '{.status.phase}/{.metadata.annotations.rollout\.argoproj\.io/revision}' Healthy/3
  ) &
  wait_for progressive rollout/canary-paused '{.status.phase}/{.status.currentStepIndex}' Paused/1 &
  wait_for progressive rollout/canary-done '{.status.phase}/{.metadata.annotations.rollout\.argoproj\.io/revision}' Healthy/2 &
  wait_for progressive rollout/canary-analysis '{.status.phase}/{.status.abort}' Degraded/true &
  wait_for progressive rollout/canary-degraded '{.status.phase}' Degraded &
  wait_for progressive rollout/bluegreen-paused '{.status.phase}' Paused &
  wait_for progressive rollout/canary-ref '{.status.phase}/{.metadata.annotations.rollout\.argoproj\.io/revision}' Healthy/2 &
  wait_for changes 'pods -l app=crash' '{.items[*].status.containerStatuses[*].state.waiting.reason}' '*CrashLoopBackOff*' &
  for w in deploy/image deploy/config deploy/restart deploy/scale sts/sts-image ds/ds-image; do
    kubectl rollout status -n changes "$w" --timeout=120s >/dev/null &
  done
  wait_for flagger-demo canary/bg-succeeds '{.status.phase}' Succeeded 180 &
  wait_for flagger-demo canary/bg-fails '{.status.phase}' Failed 180 &
  wait_for argocd application/podinfo-argo '{.status.history[1].source.targetRevision}/{.status.operationState.phase}' 6.8.0/Succeeded 180 &
  wait_for flux-system kustomization/podinfo-flux '{.status.lastAppliedRevision}' '6.8.0@*' 180 &
  wait_for flux-system helmrelease/podinfo-hr '{.status.history[0].chartVersion}/{.status.history[0].status}' 6.8.0/deployed 180 &
  join
}

capture() {
  step "Capture"
  get() { kubectl get "$2" -n "$1" -o json >"$OUT/$3.json"; }
  get progressive rollouts.argoproj.io rollouts &
  get progressive analysisruns.argoproj.io analysisruns &
  get progressive replicasets rollout-replicasets &
  get progressive events rollout-events &
  get changes replicasets,controllerrevisions revisions &
  get changes events events &
  get changes pods pods &
  get flagger-demo canaries.flagger.app canaries &
  get argocd applications.argoproj.io applications &
  get flux-system kustomizations.kustomize.toolkit.fluxcd.io,helmreleases.helm.toolkit.fluxcd.io flux &
  get gitops-argo deployments argo-owned &
  get gitops-flux deployments flux-owned &
  get helm-demo deployments helm-owned &
  join
  echo "Saved to $OUT"
}

if [[ -z ${SKIP_INSTALL:-} ]]; then install; baseline; fi
if [[ -z ${SKIP_TRIGGER:-} ]]; then trigger; fi
capture

step "Check the parsers against the captured objects"
CLUSTER_E2E_DIR=$OUT cargo test -p cluster-core --test live_progressive -- --ignored
step "Passed"
