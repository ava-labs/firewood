#!/usr/bin/env bash

# Share optional CI cache credentials across the FFI build and test without
# persisting them in the checkout.
set -euo pipefail
cd "$(dirname "$0")/.."

url=${BAZEL_REMOTE_CACHE_URL:-}
header=${BAZEL_REMOTE_CACHE_AUTH_HEADER:-}
unset BAZEL_REMOTE_CACHE_URL BAZEL_REMOTE_CACHE_AUTH_HEADER
rc=
if [[ -n "$url" && -n "$header" ]]; then
    if [[ "$url" != grpcs://* ]]; then
        echo 'error: BAZEL_REMOTE_CACHE_URL must use the grpcs:// scheme.' >&2
        exit 1
    fi
    # Keep credentials out of argv, the checkout, and subsequent invocations.
    rc=$(mktemp)
    trap 'rm -f "$rc"' EXIT
    cat >"$rc" <<EOF
build --remote_cache="${url}"
build --remote_cache_header="${header}"
build --remote_cache_compression
build --remote_timeout=60
build --remote_retries=3
EOF
elif [[ -n "${GITHUB_ACTIONS:-}" ]]; then
    echo '::warning::Bazel remote-cache URL or authorization is unavailable; continuing without the CI remote cache.'
fi

./scripts/run-bazel.sh ${rc:+"--bazelrc=$rc"} build -c opt //ffi:ffi
./scripts/run-bazel.sh ${rc:+"--bazelrc=$rc"} test -c opt //ffi:ffi_test
