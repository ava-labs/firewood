#!/usr/bin/env bash
# Drives Firewood's crash-recovery tests under Chaos Mesh on a kind cluster,
# locally and in .github/workflows/chaos-mesh.yaml. Run `./chaos/run.sh help`
# for usage.
set -euo pipefail

CHAOS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(dirname "$CHAOS_DIR")"
SCENARIO_DIR="$CHAOS_DIR/k8s/scenarios"

CLUSTER="${CLUSTER:-firewood-chaos}"
CHAOS_MESH_VERSION="${CHAOS_MESH_VERSION:-2.8.9}"
NS=firewood-chaos
CONTEXT="kind-$CLUSTER"

export IMAGE="${IMAGE:-firewood-chaos:dev}"
export SEED="${SEED:-$RANDOM}"
export BATCHES="${BATCHES:-100000}"
export MEMORY_LIMIT="${MEMORY_LIMIT:-256Mi}"
TIMEOUT_SECS="${TIMEOUT_SECS:-1800}"
RESULTS_DIR="${RESULTS_DIR:-$CHAOS_DIR/results}"

usage() {
    cat <<EOF
Usage: ./chaos/run.sh <command> [args]

Runs Firewood's crash-recovery workload in a kind cluster while Chaos Mesh
injects the faults a scenario describes. Run from the repository root.

Commands:
  up                  Create the kind cluster and install Chaos Mesh.
                      Reuse a healthy cluster and matching release.
  build [--no-load]   Build the workload image and load it into the cluster.
                      Rerun after changing Firewood or the workload.
                      --no-load only builds, for when there is no cluster.
  load [archive]      Load the image into the cluster, or load a
                      \`docker save\` archive instead.
  list                Print the scenario names (chaos/k8s/scenarios/*.yaml).
  run <scenario>...   Run the named scenarios, one after another.
  all                 Run every scenario.
  diagnostics         Save runner and cluster diagnostics under RESULTS_DIR.
  down                Delete the cluster.
  help                Print this help.

Environment:
  SEED                Batch sequence seed (default: random). The same seed
                      repeats the same operations, but not the same crash
                      points.
  BATCHES             Batches the workload commits before it finishes
                      (default: 100000, about 2 minutes without faults).
  MEMORY_LIMIT        Workload container memory limit (default: 256Mi).
  TIMEOUT_SECS        Seconds to wait for a scenario's result before failing
                      it (default: 1800).
  RESULTS_DIR         Where results go (default: chaos/results).
  CLUSTER             kind cluster name (default: firewood-chaos).
  IMAGE               Workload image tag (default: firewood-chaos:dev).
  CHAOS_MESH_VERSION  Chaos Mesh chart version (default: 2.8.9).

Results:
  Each scenario prints a summary and a PASS or FAIL line, and writes
  \$RESULTS_DIR/<scenario>-seed<seed>/events.log: every start, recovery,
  check, and exit across all restarts. evidence.jsonl and kubernetes.txt
  capture injections and pod state. Failures also save data.tar.gz (the
  database and commit log) and Chaos Mesh controller and daemon logs.

  A scenario passes when the workload commits every batch, no recovery check
  fails, and a successful injection matches a container termination.
  Only io-fault permits database EIO.

Exit status:
  0 if every scenario passed; 1 if any failed or on a usage error.

Examples:
  ./chaos/run.sh up && ./chaos/run.sh build
  ./chaos/run.sh run container-kill
  SEED=42 BATCHES=200000 ./chaos/run.sh all
EOF
}

kc() { kubectl --context "$CONTEXT" "$@"; }

ensure_mesh() {
    local -a flags=(--kube-context "$CONTEXT" --namespace chaos-mesh)
    local chart matches values="$CHAOS_DIR/mesh-values.json"

    # A failed Helm query must not trigger an upgrade.
    chart=$(helm list "${flags[@]}" --filter '^chaos-mesh$' -o json |
        jq -r '.[] | select(.status == "deployed") | .chart')
    if [[ "$chart" == "chaos-mesh-$CHAOS_MESH_VERSION" ]]; then
        matches=$(helm get values chaos-mesh "${flags[@]}" -o json |
            jq --slurpfile desired "$values" '. == $desired[0]')
        if [[ "$matches" == true ]]; then
            echo "Reusing Chaos Mesh $CHAOS_MESH_VERSION on $CONTEXT"
            return
        fi
    fi

    helm repo add chaos-mesh https://charts.chaos-mesh.org >/dev/null
    helm repo update chaos-mesh >/dev/null
    helm upgrade --install chaos-mesh chaos-mesh/chaos-mesh \
        "${flags[@]}" --create-namespace \
        --version "$CHAOS_MESH_VERSION" --reset-values --values "$values" \
        --wait --timeout 10m
}

up() {
    local clusters
    clusters=$(kind get clusters)
    if ! grep -Fxq -- "$CLUSTER" <<<"$clusters"; then
        kind create cluster --name "$CLUSTER" --config "$CHAOS_DIR/kind.yaml" --wait 120s
    fi
    if ! kc --request-timeout=10s get --raw=/readyz >/dev/null; then
        echo "Kubernetes API at $CONTEXT is unavailable. Check the cluster and kubeconfig before retrying." >&2
        return 1
    fi
    kc wait --for=condition=Ready nodes --all --timeout=120s

    ensure_mesh
    kc -n chaos-mesh rollout status deployment/chaos-controller-manager --timeout=120s
    kc -n chaos-mesh rollout status daemonset/chaos-daemon --timeout=120s
}

# CI can fail before run_scenario installs its trap, even before the API
# server starts. Keep each source independent of the others.
diagnostics() {
    local dir="$RESULTS_DIR/infrastructure"
    mkdir -p "$dir"
    {
        date -u
        uname -a
        df -h
        docker system df
        docker ps -a
        kind get clusters
    } >"$dir/runner.txt" 2>&1 || true
    {
        kc --request-timeout=10s describe nodes
        kc --request-timeout=10s get pods -A -o wide
        kc --request-timeout=10s get events -A --sort-by=.lastTimestamp
    } >"$dir/kubernetes.txt" 2>&1 || true
    docker logs --tail=2000 "$CLUSTER-control-plane" >"$dir/control-plane.log" 2>&1 || true
    kind export logs --name "$CLUSTER" "$dir/kind" >"$dir/kind-export.log" 2>&1 || true
    echo "Infrastructure diagnostics saved to $dir"
}

build() {
    [[ "${1:---no-load}" == --no-load ]] || { echo "build: unknown option '$1'" >&2; exit 1; }
    docker buildx build --load -f "$CHAOS_DIR/Dockerfile" -t "$IMAGE" "$REPO_DIR"
    [[ "${1:-}" == --no-load ]] || load
}

load() {
    if (($#)); then
        kind load image-archive --name "$CLUSTER" "$1"
    else
        kind load docker-image --name "$CLUSTER" "$IMAGE"
    fi
}

list() {
    for f in "$SCENARIO_DIR"/*.yaml; do basename "$f" .yaml; done
}

reset() {
    kc delete namespace "$NS" --ignore-not-found --wait
    kc create namespace "$NS"
}

# Prints the final outcome recorded by entrypoint.sh, or nothing yet.
result() {
    kc -n "$NS" exec firewood-workload-0 -c workload -- cat /data/meta/result 2>/dev/null || true
}

# Starts a pod that mounts the data volume and idles, so files can be copied
# out with `inspect` whatever state the workload is in.
start_inspector() {
    kc -n "$NS" run inspector --image="$IMAGE" --image-pull-policy=Never \
        --restart=Never --quiet --overrides='{
          "spec": {
            "containers": [{
              "name": "inspector",
              "image": "'"$IMAGE"'",
              "imagePullPolicy": "Never",
              "command": ["sleep", "infinity"],
              "volumeMounts": [{"name": "data", "mountPath": "/data"}]
            }],
            "volumes": [{"name": "data", "persistentVolumeClaim": {"claimName": "firewood-data"}}]
          }
        }' >/dev/null
    kc -n "$NS" wait pod/inspector --for=condition=Ready --timeout=120s >/dev/null
}

# Runs a command in the inspector pod once the workload's lock is free; see
# entrypoint.sh.
inspect() {
    kc -n "$NS" exec inspector -- flock -w 120 /data/meta/lock "$@"
}

# Capture both halves of the evidence before another restart or history
# pruning replaces them. The final snapshot also preserves failed injections.
snapshot() {
    kc -n "$NS" get pods,podchaos,stresschaos,iochaos -o json |
        jq -c '.items[] | {kind, uid: .metadata.uid, action: .spec.action,
                           duration: .spec.duration, status}' >>"$out/evidence.jsonl"
}

cluster_state() {
    {
        kc -n "$NS" get all,pvc,schedules.chaos-mesh.org,podchaos,stresschaos,iochaos -o wide
        kc -n "$NS" describe pods
        kc -n "$NS" get events --sort-by=.lastTimestamp
    } >"$out/kubernetes.txt" 2>&1
}

stop_workload() {
    kc -n "$NS" delete schedules.chaos-mesh.org --all --wait --timeout=120s >/dev/null
    kc -n "$NS" scale statefulset/firewood-workload --replicas=0 >/dev/null
    kc -n "$NS" wait pod/firewood-workload-0 --for=delete --timeout=120s >/dev/null
}

# Runs in the scenario subshell, including on setup and inspection failures.
on_exit() {
    local status=$? component
    ((status != 0)) || return 0
    set +e
    echo "FAIL $name ($status), collecting diagnostics in $out" >&2
    if [[ ! -s "$out/kubernetes.txt" ]]; then
        cluster_state
    fi
    for component in controller-manager chaos-daemon; do
        kc -n chaos-mesh logs -l app.kubernetes.io/component="$component" \
            --all-containers --prefix --tail=2000 >"$out/chaos-mesh-$component.log" 2>&1
    done
    if [[ "$started" == yes ]]; then
        if [[ "$stopped" == no ]]; then
            stop_workload
        fi
        if [[ "$inspector" == no ]]; then
            start_inspector
        fi
        if [[ ! -s "$out/events.log" ]]; then
            inspect cat /data/meta/events.log >"$out/events.log"
        fi
        inspect tar czf - -C /data . >"$out/data.tar.gz" || echo "Could not archive /data" >&2
    fi
    exit "$status"
}

run_scenario() {
    name="$1"
    out="$RESULTS_DIR/$name-seed$SEED"
    started=no stopped=no inspector=no
    local start outcome
    echo "=== $name: seed=$SEED batches=$BATCHES memory=$MEMORY_LIMIT ==="
    rm -rf "$out"
    mkdir -p "$out"
    trap on_exit EXIT

    reset
    envsubst <"$CHAOS_DIR/k8s/workload.yaml" | kc apply -f - >/dev/null
    started=yes
    kc -n "$NS" rollout status statefulset/firewood-workload --timeout=120s >/dev/null
    kc apply -f "$SCENARIO_DIR/$name.yaml" >/dev/null

    start=$SECONDS
    while :; do
        outcome="$(result)"
        snapshot
        [[ -n "$outcome" ]] && break
        if ((SECONDS - start > TIMEOUT_SECS)); then
            outcome=TIMEOUT
            break
        fi
        sleep 5
    done
    cluster_state
    stop_workload
    stopped=yes
    start_inspector
    inspector=yes
    inspect cat /data/meta/events.log >"$out/events.log"
    summarize "$name" "$outcome" "$out/events.log"
}

# Prints a scenario's summary and returns whether it passed.
summarize() {
    local name="$1" outcome="$2" events="$3"
    local starts errors watermark reason=""
    starts=$(grep -c ' START ' "$events" || true)
    errors=$(grep -c ' EIO ' "$events" || true)
    watermark=$(grep ' CHECK ' "$events" | tail -n1 | sed -n 's/.* high_watermark=\([0-9]*\).*/\1/p' || true)

    if [[ "$outcome" != COMPLETE ]]; then
        reason="the workload did not complete"
    elif ((starts < 2)); then
        reason="no workload restart"
    else
        reason=$(jq -ser --arg scenario "$name" --rawfile events "$events" \
            -f "$CHAOS_DIR/verdict.jq" "$(dirname "$events")/evidence.jsonl") || return 1
    fi

    echo "--- $name: result=$outcome starts=$starts errors=$errors"
    echo "    exits:     $(grep -o 'EXIT code=[0-9]*' "$events" | sort | uniq -c | tr -s ' \n' ' ' || true)"
    echo "    watermark: ${watermark:-n/a}"
    echo "    events:    $events"
    grep -E 'VIOLATION| EIO ' "$events" | head -n5 | sed 's/^/    /' || true
    local verdict=PASS
    [[ -z "$reason" ]] || verdict=FAIL
    echo "$verdict $name${reason:+: $reason}"

    if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
        if [[ ! -s "$GITHUB_STEP_SUMMARY" ]]; then
            printf '%s\n' \
                "| Scenario | Verdict | Result | Seed | Starts | Errors | High watermark |" \
                "| --- | --- | --- | --- | --- | --- | --- |" >>"$GITHUB_STEP_SUMMARY"
        fi
        echo "| $name | $verdict${reason:+: $reason} | $outcome | $SEED | $starts | $errors | ${watermark:-n/a} |" \
            >>"$GITHUB_STEP_SUMMARY"
    fi
    [[ -z "$reason" ]]
}

# Runs each scenario and returns non-zero if any failed. A scenario runs in a
# subshell that is not part of a condition, because bash ignores `set -e`
# inside a command whose status is tested, such as `run_scenario || ...`.
run_all() {
    local name status failed=0
    [[ "$SEED" =~ ^[0-9]+$ ]] || { echo "SEED must be an unsigned integer" >&2; return 1; }
    for name in "$@"; do
        [[ "$name" =~ ^[a-z0-9-]+$ && -f "$SCENARIO_DIR/$name.yaml" ]] || {
            echo "unknown scenario '$name'; see \`$0 list\`" >&2
            return 1
        }
    done
    for name in "$@"; do
        set +e
        (
            set -e
            run_scenario "$name"
        )
        status=$?
        set -e
        ((status == 0)) || failed=1
    done
    return "$failed"
}

# The verdict tests source the same summary function as the driver.
[[ "${BASH_SOURCE[0]}" == "$0" ]] || return 0

cmd="${1:-}"
shift || true
case "$cmd" in
    up) up ;;
    diagnostics) diagnostics ;;
    load) load "$@" ;;
    build) build "$@" ;;
    list) list ;;
    down) kind delete cluster --name "$CLUSTER" ;;
    run)
        (($#)) || { echo "run: name at least one scenario; see \`$0 list\`" >&2; exit 1; }
        run_all "$@"
        ;;
    all) mapfile -t scenarios < <(list) && run_all "${scenarios[@]}" ;;
    help | -h | --help) usage ;;
    "") usage >&2; exit 1 ;;
    *) echo "unknown command '$cmd'; see \`$0 help\`" >&2; exit 1 ;;
esac
