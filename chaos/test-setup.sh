#!/usr/bin/env bash
# Run up with the driver's normal errexit behavior. Calling it in a shell
# conditional would mask failed queries and could allow an unwanted upgrade.
set -euo pipefail
cd "$(dirname "$0")"

kind() { echo firewood-chaos; }
kubectl() { [[ "$*" != *readyz* || "$mode" != offline ]]; }
helm() {
    case "$1" in
        list)
            case "$mode" in
                list-error) return 42 ;;
                absent) echo '[]' ;;
                old-chart) echo '[{"status":"deployed","chart":"chaos-mesh-old"}]' ;;
                *) printf '[{"status":"deployed","chart":"chaos-mesh-%s"}]\n' "$CHAOS_MESH_VERSION" ;;
            esac ;;
        get)
            case "$mode" in
                values-error) return 43 ;;
                old-values) echo '{}' ;;
                *) cat mesh-values.json ;;
            esac ;;
        repo) return 0 ;;
        upgrade) echo upgrade ;;
        *) return 44 ;;
    esac
}
export -f kind kubectl helm

check() {
    local mode=$1 expected=$2 rc=0 output
    export mode
    output=$(CLUSTER=firewood-chaos bash ./run.sh up 2>&1) || rc=$?
    if [[ "$rc:$output" != "$expected"* ]]; then
        echo "$mode expected '$expected', got '$rc:$output'" >&2
        exit 1
    fi
}

check offline '1:Kubernetes API'
check list-error '42:'
check values-error '43:'
check absent '0:upgrade'
check old-chart '0:upgrade'
check old-values '0:upgrade'
check current '0:Reusing'
echo "Cluster setup tests passed"
