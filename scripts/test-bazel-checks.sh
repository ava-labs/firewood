#!/usr/bin/env bash

# Check FFI configuration, metadata regeneration, and cache validation.
set -euo pipefail
cd "$(dirname "$0")/.."
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# Consumer flags must not override the FFI's production panic strategy.
./scripts/run-bazel.sh aquery -c opt \
    --@rules_rust//rust/settings:extra_rustc_flags=-Cpanic=unwind \
    --@rules_rust//rust/settings:extra_rustc_flag=-Cpanic=unwind \
    --@rules_rust//rust/settings:extra_rustc_flag=-Cforce-frame-pointers=yes \
    'mnemonic("Rustc", deps(//ffi:firewood_ffi))' --output=jsonproto >"$tmp/actions.json"
jq -e '
    (.configuration | map({key: (.id | tostring), value: (.isTool // false)}) | from_entries) as $tool
    | [.actions[] | select(($tool[.configurationId | tostring] | not)
        and (.arguments | index("--crate-type=bin") | not))] as $actions
    | ($actions | length > 0) and
      ([$actions[] | [.arguments[] | select(startswith("-Cpanic="))] as $panic
        | select(($panic | last) != "-Cpanic=abort"
            or (.arguments | index("-Cforce-frame-pointers=yes") | not))] | length == 0)
' "$tmp/actions.json" >/dev/null || {
    echo 'error: consumer flags override the FFI panic strategy or are lost' >&2
    exit 1
}
checkout="$tmp/src + %23 #"
mkdir "$checkout"
git ls-files -co --exclude-standard -z | while IFS= read -r -d '' file; do
    if [[ -e "$file" || -L "$file" ]]; then printf '%s\0' "$file"; fi
done | tar -cf - --null -T - | tar -xf - -C "$checkout"
cd "$checkout"
git init -q
git add -A

# The generated metadata must not depend on how Cargo encodes the checkout path.
./scripts/update-bazel-ffi-crates.sh >"$tmp/output" 2>&1 || { cat "$tmp/output" >&2; exit 1; }
git diff --exit-code -- Cargo.lock ffi_crate_deps.bzl .bazel/Cargo.toml .bazel/Cargo.lock

# Stale content must fail even when the file was already modified, and checking
# must not replace the contributor's edits.
printf '\n# stale metadata\n' >>ffi_crate_deps.bzl
cp ffi_crate_deps.bzl "$tmp/stale"
if ./scripts/check-bazel-metadata.sh >"$tmp/output" 2>&1; then
    echo 'error: metadata check accepted stale content' >&2
    exit 1
fi
cmp "$tmp/stale" ffi_crate_deps.bzl
grep -q 'ffi_crate_deps.bzl is stale' "$tmp/output" || { cat "$tmp/output" >&2; exit 1; }

if BAZEL_REMOTE_CACHE_URL=http://invalid BAZEL_REMOTE_CACHE_AUTH_HEADER=Authorization=test \
    ./scripts/test-ffi-bazel.sh >"$tmp/output" 2>&1; then
    echo 'error: Bazel cache accepted a non-TLS URL' >&2
    exit 1
fi
grep -q 'must use the grpcs:// scheme' "$tmp/output" || { cat "$tmp/output" >&2; exit 1; }
echo 'Bazel metadata and cache checks passed.'
