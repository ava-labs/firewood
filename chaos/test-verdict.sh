#!/usr/bin/env bash
# Exercise the driver against synthetic Kubernetes and Chaos Mesh records.
set -euo pipefail
cd "$(dirname "$0")"
# shellcheck source=chaos/run.sh
source ./run.sh
unset GITHUB_STEP_SUMMARY
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT

injection() {
    local kind=$1 action=$2 at=$3 result=${4:-Succeeded}
    cat <<JSON
{"kind":"$kind","uid":"$kind","action":"$action","duration":"10s",
 "status":{"experiment":{"containerRecords":[{"id":"firewood-chaos/firewood-workload-0/workload",
 "events":[{"type":"$result","operation":"Apply","timestamp":"2026-01-01T00:00:${at}Z"}]}]}}}
JSON
}

termination() {
    cat <<JSON
{"kind":"Pod","status":{"containerStatuses":[{"name":"workload","lastState":{
 "terminated":{"startedAt":"2026-01-01T00:00:${3:-00}Z","finishedAt":"2026-01-01T00:00:20Z","exitCode":$1,"reason":"$2"}}}]}}
JSON
}

check() {
    local expected=$1 scenario=$2 status=$3 extra=${4:-} actual=FAIL
    {
        echo "2026-01-01T00:00:00Z START pod=test"
        if [[ -n "$extra" ]]; then echo "2026-01-01T00:00:19Z $extra"; fi
        echo "2026-01-01T00:00:20Z EXIT code=$status"
        echo "2026-01-01T00:00:21Z START pod=test"
        echo "2026-01-01T00:00:30Z EXIT code=0"
    } >"$dir/events.log"
    if summarize "$scenario" COMPLETE "$dir/events.log" >"$dir/summary"; then actual=PASS; fi
    if [[ $actual != "$expected" ]]; then
        cat "$dir/summary" >&2
        echo "expected $expected for $scenario exit=$status $extra" >&2
        exit 1
    fi
}

evidence="$dir/evidence.jsonl"
termination 137 Error >"$evidence"
check FAIL container-kill 137
injection PodChaos container-kill 20 >>"$evidence"
check PASS container-kill 137
check FAIL container-kill 3
check FAIL container-kill 101
check FAIL container-kill 137 "VIOLATION: corrupt"
check FAIL container-kill 2 "EIO read"
check FAIL io-latency-kill 137
injection IOChaos latency 15 Failed >>"$evidence"
check FAIL io-latency-kill 137
injection IOChaos latency 05 >>"$evidence"
check FAIL io-latency-kill 137
injection IOChaos latency 15 >>"$evidence"
check PASS io-latency-kill 137
termination 137 Error 17 >"$evidence"
injection PodChaos container-kill 20 >>"$evidence"
injection IOChaos latency 15 >>"$evidence"
check FAIL io-latency-kill 137

injection StressChaos StressChaos 15 >"$evidence"
termination 137 Error >>"$evidence"
check FAIL oom 137
termination 137 OOMKilled >>"$evidence"
check PASS oom 137

injection IOChaos fault 15 >"$evidence"
termination 2 Error >>"$evidence"
check FAIL io-fault 2
check PASS io-fault 2 "EIO write"
check FAIL io-fault 3 "EIO read"
echo "Scenario verdict tests passed"
