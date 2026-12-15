# Bazel Build of the Go FFI

## Table of Contents

- [Overview](#overview)
- [Usage](#usage)
  - [Consuming the FFI from Another Bazel Module](#consuming-the-ffi-from-another-bazel-module)
  - [Validating Changes in Firewood](#validating-changes-in-firewood)
- [Conceptual Model](#conceptual-model)
  - [Terms](#terms)
  - [Build Graph](#build-graph)
  - [Third-Party Crates](#third-party-crates)
  - [What the Root Module Controls](#what-the-root-module-controls)
- [Maintainer Guidance](#maintainer-guidance)
  - [CI Remote Cache](#ci-remote-cache)
  - [Equivalence with the Cargo Build](#equivalence-with-the-cargo-build)
  - [Known Differences](#known-differences)
  - [Invariants](#invariants)
  - [Design Decisions](#design-decisions)
  - [When to Revisit](#when-to-revisit)

## Overview

Most Go consumers use the published `github.com/ava-labs/firewood-go/ffi`
module. It contains static libraries that
[attach-static-libs](../.github/workflows/attach-static-libs.yaml) builds for
released Firewood commits. A consumer that needs an unreleased commit, or a
platform without a published library, must build Firewood from source.

The Bazel build supports x86-64 and Arm64 GNU/Linux and Arm64 macOS. CI builds
and tests the FFI natively on each.

The Bazel build lets a Bazel consumer such as AvalancheGo compile the Rust
library and the Go bindings in one build. The consumer keeps the same Go import
path and `go.mod` dependency, and Bazel replaces only the code behind that
import path. Builds that do not use Bazel do not change.

CI compares Bazel `fastbuild` with Cargo's debug build plan for the FFI: crate
names, package versions, editions, features, and selected code generation
settings. It also runs the Go FFI tests. This is not a comparison with the
published `maxperf` archive or a check that the binaries or compilers are
identical. See [Known Differences](#known-differences) before choosing a
release configuration.

## Usage

### Consuming the FFI from Another Bazel Module

In a Go Bazel workspace, keep the published dependency in `go.mod`. Pin the
Firewood source separately in your root `MODULE.bazel`; it is not in the Bazel
Central Registry. For example, replace the two placeholders below with a full
commit ID and the base64-encoded SHA-256 digest of its downloaded tarball:

```starlark
bazel_dep(name = "firewood", version = "0.0.0")
bazel_dep(name = "rules_rust", version = "0.69.0")

FIREWOOD_COMMIT = "<commit>"
archive_override(
    module_name = "firewood",
    urls = ["https://github.com/ava-labs/firewood/archive/" + FIREWOOD_COMMIT + ".tar.gz"],
    strip_prefix = "firewood-" + FIREWOOD_COMMIT,
    integrity = "sha256-<digest>",
)

rust = use_extension("@rules_rust//rust:extensions.bzl", "rust")
rust.toolchain(edition = "2024", versions = ["1.100.0"])
use_repo(rust, "rust_toolchains")
register_toolchains("@rust_toolchains//:all")
```

If your workspace already configures Rust, align that registration with the
Firewood revision's [`MODULE.bazel`](../MODULE.bazel) instead of adding a
second one. For Linux, copy the platform-specific config switch and BFD linker
settings from [`.bazelrc`](../.bazelrc) to avoid linking Rust with gold.

For Gazelle, put this directive in the root `BUILD.bazel` and regenerate your
Go targets. Without Gazelle, add `@firewood//ffi:ffi` to the `deps` of each Go
target that imports the FFI. Neither approach changes the Go import.

```starlark
# gazelle:resolve go github.com/ava-labs/firewood-go/ffi @firewood//ffi:ffi
```

Run `bazel test` on a Go target that opens a Firewood database to check the
Rust, C, and Go link in your workspace.

### Validating Changes in Firewood

The `just` recipes run Bazel through
[`scripts/run-bazel.sh`](../scripts/run-bazel.sh). That script uses Bazelisk,
or Nix if Bazelisk is missing, so every run uses the Bazel version in
[`.bazelversion`](../.bazelversion).

The metadata and equivalence checks also read Cargo's build plan. The option
that prints it, `--unit-graph`, is unstable, so the checks run Cargo with the
nightly that [`rust-toolchain.toml`](../rust-toolchain.toml) pins. Cargo only
plans the build and compiles nothing.

After you change Cargo dependencies, Cargo features, or Bazel module
dependencies, run:

```sh
just update-bazel-metadata
```

Commit every file that it changes: `MODULE.bazel`, `MODULE.bazel.lock`,
`Cargo.bazel.lock`, and `ffi_crate_deps.bzl`.

`just prepush` runs these checks, and `just prepush-lite` runs the first two.
CI runs all of them on Linux and macOS:

```sh
just ci-check-bazel-metadata           # generated Bazel metadata is current
just ci-check-bazel-toolchain          # Bazel's Rust pin matches the workspace MSRV and edition
just ci-check-bazel-cargo-equivalence  # compare crate compile settings
just ci-test-bazel-checks              # test metadata and cache validation failures
just ci-test-ffi-bazel                 # build //ffi:ffi and run //ffi:ffi_test
```

## Conceptual Model

### Terms

- **Build plan:** the list of crates that `cargo build` would compile, with the
  features and settings for each crate. `cargo --unit-graph` prints it.
- **Feature resolution:** Cargo's decision about which features each crate
  gets, from the requests of every crate that depends on it.
- **Build tools:** proc macros and build scripts. The build compiles them to
  run on the build machine, not to go into the library.
- **crate_universe:** the part of rules_rust that turns Cargo dependencies into
  Bazel targets.
- **Spec:** a `crate.spec` entry in `MODULE.bazel`. It names one third-party
  crate, its version, and its features.
- **Root module:** the Bazel module where the build starts. When AvalancheGo
  builds Firewood, AvalancheGo is the root module.

### Build Graph

```text
Cargo build plan ──update-bazel-ffi-crates.sh──▶ specs + ffi_crate_deps.bzl
                                                        │
Cargo.bazel.lock ──crate_universe (from_specs)──▶ @firewood_crates (third-party crates)
                                                        │
//metrics, //storage, //firewood, //firewood-macros ◀───┘  hand-written Rust targets
            │
//ffi:firewood_ffi_rust   rust_static_library, crate firewood_ffi, feature "logger"
            │
//ffi:firewood_ffi        cc_library: library + firewood.h + system libraries
            │
//ffi:ffi                 go_library with cgo, import path firewood-go/ffi
```

Firewood's own crates have hand-written `BUILD.bazel` files. Their crate names
and features match the build plan for `cargo build -p firewood-ffi --features
logger`. For example, storage gets both `logger` and `log`, because `logger`
enables the optional `log` dependency and Cargo gives that dependency a feature
of the same name.

The Go bindings and the C header are the same files that the Cargo build uses.
The repository contains `firewood.h`, so Bazel does not run `ffi/build.rs` to
generate it. `just ci-check-ffi-header` keeps the header current.

### Third-Party Crates

The generator,
[`scripts/update-bazel-ffi-crates.sh`](../scripts/update-bazel-ffi-crates.sh),
reads the build plan for `cargo build -p firewood-ffi --features logger` and
writes three things:

- **Specs** in `MODULE.bazel`, one for each third-party crate that a Firewood
  crate uses directly. Each spec sets the crate's `Cargo.lock` version and
  exactly the features that Cargo enables (`default_features = False`).
- **[`ffi_crate_deps.bzl`](../ffi_crate_deps.bzl)**, the third-party
  dependency labels and package versions for the hand-written Rust targets.
- **`Cargo.bazel.lock`**, the lockfile that crate_universe reads instead of
  `Cargo.lock`.

crate_universe lets Cargo resolve everything below those direct dependencies.
The equivalence check compares the resulting versions and features, with the
exceptions listed in [Known Differences](#known-differences).

The generator reads the build plan for each platform in
`supported_platform_triples` and fails if the platforms need different
dependencies, because the generated lists have no platform-specific parts.

For why Bazel needs a separate lockfile, see [Design Decisions](#design-decisions).

### What the Root Module Controls

Dependency modules can register toolchains, but the root module's registrations
have priority. In particular, the rules_rust extension takes its toolchain
configuration from the root module or its own defaults, not from Firewood's
toolchain tag when Firewood is a dependency. A consumer's Go SDK likewise takes
precedence over Firewood's test SDK with `cgocheck2`. Bazel does not import a
dependency's `.bazelrc`.

## Maintainer Guidance

### CI Remote Cache

The `ffi-bazel` job can reuse Bazel build and test results through a remote
cache. Set the repository secrets `BAZEL_REMOTE_CACHE_URL` to a `grpcs://`
endpoint and `BAZEL_REMOTE_CACHE_AUTH_HEADER` to a complete header, such as
`Authorization=Bearer <token>`. If either secret is unavailable, the job warns
and runs without the remote cache. This includes pull requests that cannot
access repository secrets.

The job configures the cache after the metadata and compile-settings checks.
Bazel's remote cache stores action outputs, not the analysis performed by those
checks or downloaded dependency inputs. It can also reuse test results; a passing
cached test does not execute again. The cache requires repository-secret
credentials for both reads and writes. Bazel-remote does not distinguish
read-only from read-write access, so give those secrets only to jobs trusted to
populate the cache. A configured but unreachable cache can fail the build
instead of falling back to local execution.

The [build and test recipe](../scripts/test-ffi-bazel.sh) passes both Bazel
commands a private temporary rc file and removes it on exit. No credentials
belong in the workspace; consumers choose their own cache settings.

When changing this setup, validate in CI that a build populates the cache and a
subsequent run on a fresh runner reports remote cache hits. Also check that jobs
without secrets build and test without the cache.

### Equivalence with the Cargo Build

Two checks compare selected compile settings and exercise the resulting FFI.

- **Compile settings.**
  [`scripts/check-bazel-cargo-equivalence.sh`](../scripts/check-bazel-cargo-equivalence.sh)
  reads Cargo's settings from the build plan and Bazel's from `bazel aquery`,
  which lists Bazel's compiler commands. For library and proc-macro units in
  the FFI's dependencies, it compares the crate name, version, edition, and
  features. It excludes build-script binaries. For library units, it also
  compares:
  - optimization level
  - debug assertions and overflow checks
  - panic strategy
  - LTO and explicit codegen-unit settings

  Cargo's incremental compilation can change the effective default number of
  codegen units; the check does not compare that default.

  The check fails on any difference that
  [Known Differences](#known-differences) does not list, and on a listed
  difference that does not occur.
- **Behavior.** The Bazel tests run the same Go tests as the Cargo `ffi` CI job
  (`just ci-test-ffi`):

  | Property | Cargo (`just ci-test-ffi`) | Bazel (`//ffi:ffi_test`) |
  | --- | --- | --- |
  | Hash modes | `firewood`, `ethhash` | `ffi_firewood_test`, `ffi_ethhash_test` |
  | Race detector | `-race` | `race = "on"` |
  | Full cgo pointer checks | `GOEXPERIMENT=cgocheck2` | `experiments` on the Go SDK in `MODULE.bazel` |
  | Test files | all of `ffi/*_test.go` | all of `ffi/*_test.go` |
  | Platforms | x86-64 Linux, Arm64 macOS | All supported Bazel platforms |
  | Rust optimization | debug profile | `fastbuild` (no optimization, debug assertions on) |

  Both builds skip the replay tests, because neither enables the
  `block-replay` feature and CI does not supply a replay log.

### Known Differences

The equivalence check accepts these differences. Bazel configuration cannot
remove them: crate_universe annotations can add features but cannot remove
them, and Cargo always plans `ffi/build.rs`. None of them changes what the FFI
does.

| Crate | Difference | Cause | Effect |
| --- | --- | --- | --- |
| `syn` 2 | Bazel does not enable `fold` | Cargo builds `cbindgen` for `ffi/build.rs`, and `cbindgen` enables `fold` on the `syn` that Firewood's proc macros also use. Bazel does not run `ffi/build.rs`. | Build tools only; `fold` adds functions. |
| `syn` 3 | Bazel adds `visit` | crate_universe adds every proc macro that `cargo metadata` lists, even ones that Cargo never builds for the platform. One of them, `wasm-bindgen-macro`, is for WebAssembly only and enables `visit`. | Build tools only; `visit` adds functions. |
| `jiff-core` | Bazel adds `default`, `tz-fat` | The same proc-macro behavior: `jiff` declares `jiff-static` under `cfg(any())`, which is never true, and `jiff-static` enables the defaults of `jiff-core`. | Unused code. `tz-fat` changes how `jiff` reads time zone files, but the FFI uses `jiff` only through `env_logger`, which writes UTC timestamps and reads no time zone files. |

The builds also differ in these ways, which the equivalence check does not
cover:

- **Build provenance.** Bazel pins Rust to the workspace's minimum supported
  version; Cargo CI uses the current stable compiler. A source archive also
  lacks the Git metadata needed for the optional `git describe` field in new
  database headers. The storage package version is present in both builds.
- **Release builds.** The published libraries and the Nix build
  ([`flake.nix`](flake.nix)) use the `maxperf` Cargo profile: `panic = "abort"`,
  fat LTO, and one codegen unit. Bazel has no matching configuration. With
  `-c opt`, Bazel optimizes but keeps unwinding panics and does not use LTO.
  A panic that [`src/lib.rs`](src/lib.rs) catches at the FFI boundary returns
  an error when unwinding is enabled; with `panic = "abort"`, it stops the process.
- **Compatibility suites.** The Cargo CI also runs the `ffi/tests`
  compatibility and differential fuzz tests. Bazel does not: these tests import
  AvalancheGo and libevm, which Firewood's Bazel module does not supply. They
  check hashing logic that both builds share, not build settings.

### Invariants

- Bazel compiles the FFI's library and proc-macro units with the settings
  compared with Cargo, except for the known differences
  (`just ci-check-bazel-cargo-equivalence`).
  This includes the crate names and `crate_features` in the hand-written
  `BUILD.bazel` files.
- The specs, `ffi_crate_deps.bzl`, `Cargo.bazel.lock`, and `MODULE.bazel.lock`
  agree with `Cargo.lock` and the Cargo manifests
  (`just ci-check-bazel-metadata`). Change these files only with
  `just update-bazel-metadata`.
- `rust-version` and `edition` in `Cargo.toml` match `rust.toolchain` in
  `MODULE.bazel` (`just ci-check-bazel-toolchain`).
- `//ffi:ffi` keeps the published import path, so consumers use the same
  import statements for Bazel builds.
- `ffi/BUILD.bazel` or the Go SDK settings in `MODULE.bazel` repeat each
  setting of the Cargo FFI tests: environment, Go experiments, and race
  detection.

### Design Decisions

- **Third-party crates come from Cargo's build plan, not from the workspace.**
  `crate.from_cargo` resolves features once for the whole workspace, so
  features that `benchmark`, `fwdctl`, or dev-dependencies request would also
  apply to the FFI. For example, `benchmark` enables `fastrace/enable`, which would
  compile tracing into the FFI. We rejected these alternatives:
  - Give `crate.from_cargo` only the FFI's manifests. This fails: crate_universe
    makes a temporary workspace from them, but the crates get `edition` and
    dependency versions from the root manifest (`workspace = true`).
  - Use Cargo or [rules_rs](https://github.com/hermeticbuild/rules_rs) to
    resolve features for one workspace member. Cargo can do this only with an
    unstable option
    ([cargo#14774](https://github.com/rust-lang/cargo/issues/14774)), and
    rules_rs cannot. Also, rules_rs has no `crate.spec`, and it replaces the
    rules_rust toolchains that AvalancheGo registers.
  - Accept the extra features. Bazel builds would then differ from the
    published libraries.
- **Specs copy Cargo's resolved features, for direct dependencies only.**
  When the specs copy Cargo's results, Bazel matches Cargo without repeating
  Cargo's resolution rules. Specs cannot list every crate: a spec names a
  package once, but the dependencies use two versions of some crates, such as
  `rand` and `parking_lot`.
- **A separate lockfile, from the generator.** Each time crate_universe runs,
  it writes its result to its `cargo_lockfile`. If that file were `Cargo.lock`,
  crate_universe would remove every crate that the FFI does not use.
  - rules_rust supplies `skip_cargo_lockfile_overwrite` for projects that
    manage their own lockfile
    ([rules_rust#3522](https://github.com/bazelbuild/rules_rust/issues/3522)).
    With `crate.from_specs`, this option makes feature resolution fail
    (`Failed to copy Cargo.lock ... explicit_proc_macro_deps`), because the
    generated package has no `Cargo.lock` to copy.
  - The generator writes the file that crate_universe writes, not a full copy
    of `Cargo.lock` for crate_universe to reduce. `MODULE.bazel.lock` records
    the hash of the file that crate_universe reads, not the one it writes, so
    with a full copy the committed files would depend on whether Bazel ran
    crate_universe again. With the generator's file, crate_universe writes
    back the same content.
- **Compare compile settings, not libraries.** rustc embeds paths and crate
  hashes that differ between build systems. Comparing selected settings makes
  unexpected differences actionable; the Go tests check behavior.
- **Hand-written `BUILD.bazel` files.** The FFI crosses Rust, C, and Go.
  Gazelle generates only the Go part, so `# gazelle:ignore` in
  `ffi/BUILD.bazel` keeps the Rust library, C link options, and Go import path
  in one reviewed file.
- **One FFI target.** Hash mode is a setting of each database at run time, so
  one library supports both modes and the tests run once for each mode.
- **Same import path as the published module.** Consumers switch between
  published libraries and source builds by changing Bazel dependencies, without
  changing Go code.
- **No consumer test project in Firewood.** Firewood tests `//ffi:ffi`
  directly. AvalancheGo validates its root-module configuration when it
  integrates a Firewood revision.

### When to Revisit

- **After you upgrade rules_rust:**
  - Run `just ci-check-bazel-cargo-equivalence`. It fails if an accepted
    difference does not occur; remove that difference from the list.
    [rules_rust#4456](https://github.com/bazelbuild/rules_rust/issues/4456)
    resolves features with Cargo's own resolver and should remove the `syn` 3
    and `jiff-core` differences.
  - If `skip_cargo_lockfile_overwrite` works with `crate.from_specs`, set it,
    point crate_universe at `Cargo.lock`, and delete `Cargo.bazel.lock`.
  - If `just ci-check-bazel-metadata` reports a change to `Cargo.bazel.lock`,
    crate_universe generates its package or lockfile differently from the
    generator, so update the generator to match.
- **If the FFI gets a platform-specific dependency**, the generator fails;
  extend it to generate `select` branches.
- **If Bazel builds go to production**, add a configuration that matches
  `maxperf` (panic strategy and LTO). Compare it with `cargo build-static-ffi`
  in the same way, and test it.
- **If Firewood publishes to the Bazel Central Registry**, consumers can use a
  registry version instead of a source archive override.
