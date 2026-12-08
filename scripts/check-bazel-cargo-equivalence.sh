#!/usr/bin/env bash

# Check that Bazel compiles the FFI's Rust crates with the same settings as
# Cargo. See ffi/bazel.md, "Equivalence with the Cargo Build".
#
# Neither build compiles anything here: Cargo prints its build plan with
# --unit-graph and Bazel prints its compile commands with aquery. For every
# crate in the FFI's dependency graph, the check compares features and edition,
# and for crates compiled into the library also the settings that change
# generated code. Settings that do not (debug info, incremental compilation,
# linker arguments) are ignored.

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
    -p firewood-ffi --features logger --target "$host" --unit-graph >"$tmp/cargo.json"

./scripts/run-bazel.sh aquery \
    'mnemonic("Rustc", deps(//ffi:firewood_ffi_rust))' \
    --output=jsonproto >"$tmp/bazel.json" 2>"$tmp/bazel.log" || {
    cat "$tmp/bazel.log" >&2
    exit 1
}

# Each line is "<context> <crate type> <crate name>@<version> <setting>=<value>".
# Workspace crates use the version "workspace" because Bazel does not record
# their Cargo version.

# Bazel uses the checked-in firewood.h instead of running ffi/build.rs, so leave
# out units that only that build script needs (cbindgen and its dependencies).
jq -r '
    .units as $units
    | [range($units | length) | select($units[.].target.kind == ["custom-build"]
        and ($units[.].pkg_id | test("#firewood-ffi@")))] as $skip
    | {todo: .roots, seen: {}}
    | until(.todo == [];
        .todo[0] as $i
        | .todo |= .[1:]
        | if .seen[$i | tostring] or ($skip | index($i)) then .
          else .seen[$i | tostring] = true | .todo += [$units[$i].dependencies[].index] end)
    | .seen | keys | map($units[tonumber])[]
    | select(.mode == "build" and (.target.kind | index("custom-build") | not))
    | (.pkg_id | split("#")[1] | split("@")) as [$_, $version]
    | (.target.name | gsub("-"; "_")) as $name
    | (if (.pkg_id | startswith("path+")) then "workspace" else $version end) as $version
    | (if .platform == null then "host" else "target" end) as $context
    | (.target.kind[0] | if . == "lib" then "rlib" else . end) as $kind
    | "\($context) \($kind) \($name)@\($version)" as $key
    | ("\($key) edition=\(.target.edition)",
       (.features[] | "\($key) feature=\(.)"),
       (select($context == "target") | .profile
        | "\($key) opt-level=\(.opt_level)",
          "\($key) debug-assertions=\(.debug_assertions)",
          "\($key) overflow-checks=\(.overflow_checks)",
          "\($key) panic=\(.panic)",
          "\($key) lto=\(if .lto == "false" then "default" else .lto end)",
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
    | (if ($l | startswith("//")) then "workspace" else $env.CARGO_PKG_VERSION end) as $version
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
+target rlib either@1.19.0 feature=std
+target rlib either@1.19.0 feature=use_std
LINES
)
# Causes, in the order listed: cbindgen (built only by Cargo, for ffi/build.rs);
# proc macros crate_universe adds although Cargo never builds them
# (wasm-bindgen-macro, jiff-static); one feature set per crate for both the
# library and proc macros (either).

diff -u "$tmp/cargo.txt" "$tmp/bazel.txt" | grep -E '^[-+][^-+]' | sort >"$tmp/actual" || true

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

echo "Bazel and Cargo compile the FFI's $(cut -d' ' -f1-3 "$tmp/cargo.txt" | sort -u | wc -l) Rust crate units with the same settings, apart from the accepted differences."
