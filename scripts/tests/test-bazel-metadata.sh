#!/usr/bin/env bash

set -euo pipefail

cd "$(dirname "$0")/../.."
root="$PWD"
temporary_dir="$(mktemp -d)"
trap 'rm -rf "$temporary_dir"' EXIT
failures=0

check_case() {
    local name="$1" expected="$2" transform="$3" status=0
    awk "$transform" "$root/MODULE.bazel" > "$temporary_dir/MODULE.bazel"
    (
        cd "$temporary_dir"
        "$root/scripts/update-bazel-rust-toolchain-shas.sh" --check
    ) > "$temporary_dir/output" 2>&1 || status=$?
    if [[ "$status" == "$expected" ]]; then
        printf 'PASS: %s\n' "$name"
    else
        printf 'FAIL: %s (expected exit %s, got %s)\n' "$name" "$expected" "$status" >&2
        failures=$((failures + 1))
    fi
}

check_case 'complete archive set' 0 '{ print }'
check_case 'partial version update' 1 '
    /\.tar.xz"/ { if (seen++) gsub(/-[0-9]+\.[0-9]+\.[0-9]+-/, "-0.0.0-") }
    { print }
'
check_case 'missing archive' 1 '/\.tar.xz"/ && !seen++ { next } { print }'
check_case 'duplicate archive' 1 '{ print } /\.tar.xz"/ && !seen++ { print }'
check_case 'unexpected archive' 1 '{ sub(/aarch64-unknown-linux-gnu/, "unknown-platform"); print }'
check_case 'short hash' 1 '/\.tar.xz"/ && !seen++ { sub(/": "[^"]+"/, "\": \"abc\"") } { print }'
check_case 'non-hexadecimal hash' 1 '/\.tar.xz"/ && !seen++ { sub(/": "./, "\": \"z") } { print }'
check_case 'missing begin marker' 1 '!/BEGIN GENERATED RUST TOOLCHAIN SHA256S/ { print }'
check_case 'missing end marker' 1 '!/END GENERATED RUST TOOLCHAIN SHA256S/ { print }'
# shellcheck disable=SC2016 # awk expands $0.
check_case 'duplicate block' 1 '
    /BEGIN GENERATED RUST TOOLCHAIN SHA256S/ { in_block = 1 }
    { print; if (in_block) block = block $0 "\n" }
    /END GENERATED RUST TOOLCHAIN SHA256S/ { in_block = 0; printf "%s", block }
'

# An empty PATH makes unintended command substitution fail without running just.
diagnostic="$(awk '/echo "error: Bazel metadata is stale; run/ { print; exit }' justfile)"
expected="error: Bazel metadata is stale; run \`just update-bazel-metadata\`, then stage or commit the changes."
bash_path="$(command -v bash)"
actual="$(PATH='' "$bash_path" -c "$diagnostic" 2>&1)"
if [[ "$actual" == "$expected" ]]; then
    printf 'PASS: stale-metadata diagnostic is literal\n'
else
    printf 'FAIL: stale-metadata diagnostic is not literal: %s\n' "$actual" >&2
    failures=$((failures + 1))
fi

[[ "$failures" == 0 ]]
