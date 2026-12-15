#!/usr/bin/env bash
# Container entrypoint: run the workload, which checks the database the
# previous incarnation left behind and then resumes.
#
# Every line also goes to $DATA_DIR/meta/events.log, which survives container
# restarts, so run.sh can summarize the whole run. A final outcome (COMPLETE or
# VIOLATION) goes to $DATA_DIR/meta/result, after which every incarnation only
# sleeps, so the restart policy cannot rerun the workload.
#
# No `set -e`: the workload's exit status is handled below.
set -uo pipefail

DATA_DIR="${DATA_DIR:-/data}"
DB_DIR="$DATA_DIR/db"
META_DIR="$DATA_DIR/meta"
mkdir -p "$DB_DIR" "$META_DIR" || exit 1
EVENTS="$META_DIR/events.log"
RESULT="$META_DIR/result"

log() { echo "$(date -u +%FT%TZ) $*" | tee -a "$EVENTS"; }

finish() {
    # Rename into place, so a kill never leaves a partial result behind.
    echo "$1" >"$RESULT.tmp" && mv "$RESULT.tmp" "$RESULT" || exit 1
    log "RESULT $1"
    exec sleep infinity
}

# Kubernetes does not guarantee the previous incarnation's processes are gone
# when this one starts, and run.sh's inspector pod reads /data while the
# workload may be running. Children inherit fd 9, so the lock is held until the
# whole incarnation is gone.
exec 9>"$META_DIR/lock" || exit 1
if ! flock -n 9; then
    log "WAIT previous incarnation still holds the lock"
    flock 9 || exit 1
fi

[[ -s "$RESULT" ]] && exec sleep infinity

log "START pod=${HOSTNAME:-unknown}" || exit 1

chaos-workload --db-dir "$DB_DIR" --commit-log "$META_DIR/commits.log" "$@" 2>&1 |
    while IFS= read -r line; do log "$line" || exit 1; done
statuses=("${PIPESTATUS[@]}")
status=${statuses[0]}
log "EXIT code=$status" || exit 1
if ((statuses[1] != 0)); then
    finish "VIOLATION could not log workload output"
fi
case "$status" in
    0) finish COMPLETE ;;
    2) exit 2 ;;     # An error a restart recovers from.
    137) exit 137 ;; # SIGKILL, including the OOM killer; restart and recover.
    3) finish "VIOLATION workload" ;;
    *) finish "VIOLATION workload exited with code $status" ;;
esac
