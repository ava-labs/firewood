#!/usr/bin/env bash

set -euo pipefail

# Keep downloads and build outputs outside the developer's existing caches.
temporary_dir="$(mktemp -d)"
export FIREWOOD_BAZEL_IGNORE_USER_RC=1
export FIREWOOD_BAZEL_OUTPUT_BASE="$temporary_dir/validation-output-base"
export BAZELISK_HOME="$temporary_dir/bazelisk"
export REPOSITORY_CACHE_DIR="$temporary_dir/repository-cache"
export GO_MOD_CACHE_DIR="$temporary_dir/go-mod-cache"
local_config_replaced=false

cleanup() {
    local status=$?
    ./scripts/run-bazel.sh shutdown > /dev/null 2>&1 || true
    if [[ "$local_config_replaced" == true ]]; then
        rm -f .bazelrc.local
    fi
    if [[ -e "$temporary_dir/bazelrc.local" || -L "$temporary_dir/bazelrc.local" ]]; then
        if ! mv "$temporary_dir/bazelrc.local" .bazelrc.local; then
            echo "error: could not restore .bazelrc.local; backup remains in $temporary_dir" >&2
            return 1
        fi
    fi
    # Go module sources and Bazel outputs can contain read-only directories.
    find "$temporary_dir" -type d -exec chmod u+w {} + || true
    rm -rf "$temporary_dir" || true
    return "$status"
}
trap cleanup EXIT

# Replace only local cache settings; keep the committed .bazelrc in effect.
# Do not run other Bazel commands in this workspace until validation finishes.
if [[ -e .bazelrc.local || -L .bazelrc.local ]]; then
    mv .bazelrc.local "$temporary_dir/bazelrc.local"
fi
local_config_replaced=true
mkdir -p "$BAZELISK_HOME" "$REPOSITORY_CACHE_DIR" "$GO_MOD_CACHE_DIR"
BAZEL_REMOTE_CACHE_URL='' BAZEL_REMOTE_CACHE_AUTH_HEADER='' \
    ./.github/actions/setup-bazel/configure-bazelrc.sh
# Do not replace the developer's workspace convenience symlinks.
printf '%s\n' 'build --symlink_prefix=/' >> .bazelrc.local

# The preparation script overrides the output base and deletes it on exit.
echo "Preparing Bazel inputs in empty caches..."
./.github/actions/setup-bazel/cache-ci-dependencies.sh

printf '%s\n' \
    'common --repository_disable_download' \
    'common --repo_env=GOPROXY=off' >> .bazelrc.local

echo "Checking metadata and building from prepared inputs in a fresh output base..."
./scripts/run-just.sh ci-check-bazel-metadata
./scripts/run-just.sh ci-check-bazel-toolchain
./scripts/run-just.sh ci-check-bazel-cargo-equivalence
./scripts/run-just.sh ci-test-ffi-bazel
echo "Bazel input-cache validation passed."
