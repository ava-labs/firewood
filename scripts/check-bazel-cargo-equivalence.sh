#!/usr/bin/env bash

# Compare selected settings for the FFI's Rust crates between Bazel and Cargo.
# See ffi/bazel.md, "Equivalence with the Cargo Build".

set -euo pipefail

cd "$(dirname "$0")/.."

# --unit-graph is unstable, so plan with the nightly pinned by
# rust-toolchain.toml. Cargo resolves features and profiles the same way on
# stable, which builds the FFI.
export RUSTUP_TOOLCHAIN=
host=$(rustc -vV | awk '/^host:/ { print $2 }')

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# --target separates crates compiled into the library from build tools, which
# Cargo otherwise builds for the same host platform. --locked keeps Cargo from
# rewriting Cargo.lock.
cargo --locked -Z unstable-options build \
    -p firewood-ffi --features logger --profile maxperf --target "$host" --unit-graph >"$tmp/cargo.json"

./scripts/run-bazel.sh aquery -c opt \
    'mnemonic("Rustc", deps(//ffi:firewood_ffi))' \
    --output=jsonproto >"$tmp/bazel.json" 2>"$tmp/bazel.log" || {
    cat "$tmp/bazel.log" >&2
    exit 1
}

# Each line is "<context> <crate type> <crate name>@<version> <setting>=<value>".

# Bazel uses the checked-in firewood.h instead of running ffi/build.rs, so leave
# out units that only that build script needs (cbindgen and its dependencies).
jq -r '
    .units as $units
    | $units[.roots[0]].pkg_id as $ffi
    | {todo: .roots, seen: {}}
    | until(.todo == [];
        .todo[0] as $i
        | .todo |= .[1:]
        | if .seen[$i | tostring] or ($units[$i] | .pkg_id == $ffi and .target.kind == ["custom-build"]) then .
          else .seen[$i | tostring] = true | .todo += [$units[$i].dependencies[].index] end)
    | .seen | keys | map($units[tonumber])[]
    | select(.mode == "build" and (.target.kind | index("custom-build") | not))
    | (.pkg_id | split("#") | last | split("@") | last) as $version
    | (.target.name | gsub("-"; "_")) as $name
    | (if .platform == null then "host" else "target" end) as $context
    | (.target.kind[0] | if . == "lib" then "rlib" else . end) as $kind
    | "\($context) \($kind) \($name)@\($version)" as $key
    | ("\($key) edition=\(.target.edition)",
       (.features[] | "\($key) feature=\(.)"),
       (select($context == "target") | .profile
        | "\($key) opt-level=\(.opt_level)",
          "\($key) debuginfo=\(.debuginfo)",
          "\($key) debug-assertions=\(.debug_assertions)",
          "\($key) overflow-checks=\(.overflow_checks)",
          "\($key) panic=\(.panic)",
          "\($key) lto=\(.lto)",
          "\($key) codegen-units=\(.codegen_units // "default")"))
' "$tmp/cargo.json" | sort -u >"$tmp/cargo.txt"

jq -r '
    (.configuration | map({key: (.id | tostring), value: (.isTool // false)}) | from_entries) as $tool
    | (.targets | map({key: (.id | tostring), value: .label}) | from_entries) as $label
    | .actions[]
    | $label[.targetId | tostring] as $l
    # Third-party crates come from crate_universe; workspace crates from the main
    # repository. Other repositories hold rules_rust tools, and the binaries
    # are build scripts.
    | select($l | test("^@@rules_rust\\+\\+crate\\+firewood_crates__|^//"))
    | select(.arguments | index("--crate-type=bin") | not)
    | (.environmentVariables | map({key, value}) | from_entries) as $env
    # Normalize "-Cx=y", "-C x=y", and "--codegen=x=y" to "x=y".
    | [.arguments as $a | range($a | length) as $i
       | if $a[$i] == "-C" or $a[$i] == "--codegen" then empty
         elif $i > 0 and ($a[$i - 1] == "-C" or $a[$i - 1] == "--codegen") then $a[$i]
         elif ($a[$i] | startswith("--codegen=")) then $a[$i][10:]
         elif ($a[$i] | startswith("-C")) then $a[$i][2:]
         else empty end] as $codegen
    | def flag($k): [$codegen[] | select(startswith("\($k)="))] | last | if . then split("=")[1] else null end;
      def bool: if . == "on" or . == "yes" or . == "y" then "true" elif . == "off" or . == "no" or . == "n" then "false" else . end;
      [.arguments as $a | range($a | length) as $i
       | select($i > 0 and $a[$i - 1] == "--cfg" and ($a[$i] | startswith("feature=")))
       | $a[$i] | ltrimstr("feature=\"") | rtrimstr("\"")] as $features
    | (if $tool[.configurationId | tostring] then "host" else "target" end) as $context
    | (.arguments[] | select(startswith("--crate-type=")) | ltrimstr("--crate-type=")) as $kind
    | $env.CARGO_PKG_VERSION as $version
    | (.arguments[] | select(startswith("--crate-name=")) | ltrimstr("--crate-name=")) as $name
    | "\($context) \($kind) \($name)@\($version)" as $key
    | (flag("opt-level")) as $opt
    # rustc enables debug assertions by default only without optimization, and
    # overflow checks by default only with debug assertions.
    | (flag("debug-assertions") // (if $opt == "0" then "true" else "false" end) | bool) as $da
    # rustc defaults to the 2015 edition when --edition is absent.
    | ("\($key) edition=\([.arguments[] | select(startswith("--edition=")) | ltrimstr("--edition=")] | first // "2015")",
       ($features[] | "\($key) feature=\(.)"),
       (select($context == "target")
        | "\($key) opt-level=\($opt)",
          "\($key) debuginfo=\(flag("debuginfo") // "0")",
          "\($key) debug-assertions=\($da)",
          "\($key) overflow-checks=\(flag("overflow-checks") // $da | bool)",
          "\($key) panic=\(flag("panic") // "unwind")",
          "\($key) lto=\(flag("lto") // "default")",
          "\($key) codegen-units=\(flag("codegen-units") // "default")"))
' "$tmp/bazel.json" | sort -u >"$tmp/bazel.txt"

# Accepted differences, as "-" (Cargo only) or "+" (Bazel only) lines of the
# comparison. None can be removed by Bazel configuration, and none changes FFI
# behavior. See ffi/bazel.md, "Known Differences".
expected=$(sort <<'LINES'
-host rlib syn@2.0.119 feature=fold
+host rlib syn@3.0.10 feature=visit
+target rlib jiff_core@0.1.5 feature=default
+target rlib jiff_core@0.1.5 feature=tz-fat
LINES
)
{
    comm -23 "$tmp/cargo.txt" "$tmp/bazel.txt" | sed 's/^/-/'
    comm -13 "$tmp/cargo.txt" "$tmp/bazel.txt" | sed 's/^/+/'
} | sort >"$tmp/actual"

if ! cmp -s "$tmp/actual" <(echo "$expected"); then
    unexpected=$(comm -23 "$tmp/actual" <(echo "$expected"))
    resolved=$(comm -13 "$tmp/actual" <(echo "$expected"))
    if [[ -n "$unexpected" ]]; then
        echo "$unexpected" >&2
        echo "error: Bazel compiles the FFI's Rust crates differently from Cargo (- Cargo only, + Bazel only)." >&2
    fi
    if [[ -n "$resolved" ]]; then
        echo "$resolved" >&2
        echo "error: these accepted differences no longer occur; remove them from $0." >&2
    fi
    exit 1
fi

echo "Bazel and Cargo compile the FFI's $(cut -d' ' -f1-3 "$tmp/cargo.txt" | sort -u | wc -l) Rust crate units with the same checked settings, apart from the accepted differences."
