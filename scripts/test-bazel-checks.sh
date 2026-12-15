#!/usr/bin/env bash

# Check path independence and failure paths in Bazel metadata and cache validation.
set -euo pipefail
cd "$(dirname "$0")/.."
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir "$tmp/src with space"
git ls-files -co --exclude-standard -z | while IFS= read -r -d '' file; do
    if [[ -e "$file" || -L "$file" ]]; then printf '%s\0' "$file"; fi
done | tar -cf - --null -T - | tar -xf - -C "$tmp/src with space"
cd "$tmp/src with space"
git init -q
git add -A

# Cargo package IDs URL-encode paths; generation must not depend on the checkout path.
cp ffi_crate_deps.bzl "$tmp/deps"
./scripts/update-bazel-ffi-crates.sh >"$tmp/output" 2>&1 || { cat "$tmp/output" >&2; exit 1; }
diff -u "$tmp/deps" ffi_crate_deps.bzl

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

# A missing closing marker must not truncate the module or change other output.
awk '$0 != "# END GENERATED FFI CRATES"' MODULE.bazel >"$tmp/module"
cp "$tmp/module" MODULE.bazel
cp Cargo.bazel.lock "$tmp/lock"
if ./scripts/update-bazel-ffi-crates.sh >"$tmp/output" 2>&1; then
    echo 'error: generator accepted a missing closing marker' >&2
    exit 1
fi
cmp "$tmp/module" MODULE.bazel
cmp "$tmp/stale" ffi_crate_deps.bzl
cmp "$tmp/lock" Cargo.bazel.lock
grep -q 'exactly one ordered pair' "$tmp/output" || { cat "$tmp/output" >&2; exit 1; }

if BAZEL_REMOTE_CACHE_URL=http://invalid BAZEL_REMOTE_CACHE_AUTH_HEADER=Authorization=test \
    ./scripts/test-ffi-bazel.sh >"$tmp/output" 2>&1; then
    echo 'error: Bazel cache accepted a non-TLS URL' >&2
    exit 1
fi
grep -q 'must use the grpcs:// scheme' "$tmp/output" || { cat "$tmp/output" >&2; exit 1; }
echo 'Bazel metadata and cache checks passed.'
