#!/usr/bin/env bash

# Share CI's remote-cache settings across Bazel build and test invocations.
set -euo pipefail

cd "$(dirname "$0")/.."

url=${BAZEL_REMOTE_CACHE_URL:-}
header=${BAZEL_REMOTE_CACHE_AUTH_HEADER:-}

if [[ -z "$url" || -z "$header" ]]; then
    echo '::warning::Bazel remote-cache URL or authorization is unavailable; continuing without the remote cache.'
    exit 0
fi

case "$url" in
    grpcs://*) ;;
    *)
        echo 'error: BAZEL_REMOTE_CACHE_URL must use the grpcs:// scheme.' >&2
        exit 1
        ;;
esac

cat >> .bazelrc.local <<EOF
# CI-only remote cache
build --remote_cache=${url}
build --remote_upload_local_results=true
build --remote_timeout=60
build --remote_retries=3
build --remote_cache_compression
build --remote_header="${header}"
EOF
