#!/usr/bin/env bash

set -euo pipefail
cd "$(dirname "$0")/.."
root=$PWD
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir "$tmp/src"

# Check the working tree, not HEAD: an unstaged manifest or a new crate can
# change the result. Neither the generator nor `bazel mod tidy` is read-only.
git ls-files -co --exclude-standard -z | while IFS= read -r -d '' file; do
    if [[ -e "$file" || -L "$file" ]]; then printf '%s\0' "$file"; fi
done | tar -cf - --null -T - | tar -xf - -C "$tmp/src"
cd -P "$tmp/src"
# Do not leave a Bazel server or output base for a disposable workspace.
printf 'startup --batch\nstartup --output_base="%s/output"\n' "$tmp" >.bazelrc.local
./scripts/run-just.sh update-bazel-metadata

for file in MODULE.bazel MODULE.bazel.lock ffi_crate_deps.bzl .bazel/Cargo.toml .bazel/Cargo.lock Cargo.lock; do
    if ! diff -u "$root/$file" "$file"; then
        echo "error: $file is stale. Run just update-bazel-metadata." >&2
        exit 1
    fi
done
