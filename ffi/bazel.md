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

The Bazel build lets a Bazel consumer such as AvalancheGo compile the Rust
library and the Go bindings in one build. The consumer keeps the same Go import
path and `go.mod` dependency, and Bazel replaces only the code behind that
import path. Builds that do not use Bazel do not change.

The Bazel build must produce the same library as Cargo, with the same crates,
features, and compiler settings. CI checks this, and
[Known Differences](#known-differences) lists the few differences that Bazel
cannot avoid.

## Usage

### Consuming the FFI from Another Bazel Module

1. Add a `firewood` module dependency with a `git_override` that points at a
   Firewood commit that Bazel can download. Firewood is not in the Bazel
   Central Registry.
2. In your root module, register the Rust toolchain from
   [`MODULE.bazel`](../MODULE.bazel). A dependency module cannot select
   toolchains for the build.
3. On Linux, copy the linker settings from Firewood's [`.bazelrc`](../.bazelrc),
   because Bazel does not read the `.bazelrc` of a dependency. Without them,
   Bazel can select the gold linker, which is deprecated and links Rust code
   incorrectly.
4. Keep the Go import path `github.com/ava-labs/firewood-go/ffi`. In
   `BUILD.bazel` files, make Go targets that import it depend on
   `@firewood//ffi:ffi`.

AvalancheGo is the reference consumer. See its
[Bazel documentation](https://github.com/ava-labs/avalanchego/blob/master/docs/bazel.md).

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
just ci-check-bazel-toolchain          # Cargo and Bazel use the same Rust version and edition
just ci-check-bazel-cargo-equivalence  # Bazel compiles each crate with Cargo's settings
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
  dependencies of each Firewood crate, which the `BUILD.bazel` files load.
- **`Cargo.bazel.lock`**, the lockfile that crate_universe reads instead of
  `Cargo.lock`.

crate_universe lets Cargo resolve everything below those direct dependencies,
so the indirect dependencies also get the versions and features that Cargo
uses.

The generator reads the build plan for each platform in
`supported_platform_triples` and fails if the platforms need different
dependencies, because the generated lists have no platform-specific parts.

crate_universe never reads or writes `Cargo.lock`. Instead, it resolves the
specs as dependencies of a package that it generates,
`direct-cargo-bazel-deps`, and writes the result to `Cargo.bazel.lock`. The
generator resolves the same package with Cargo, starting from `Cargo.lock`, so
it already writes what crate_universe would write: the `Cargo.lock` entries for
the specs and their dependencies, plus the generated package. When
crate_universe writes the file, nothing changes, and one `bazel mod tidy`
records its hash in `MODULE.bazel.lock`.

### What the Root Module Controls

Bazel uses toolchains and `.bazelrc` settings from the root module only. When
Firewood is a dependency, the consumer's Rust toolchain, Go SDK, and linker
settings apply. Firewood's settings apply only when Firewood is the root module,
as in Firewood's CI. That is why consumers must register the Rust toolchain and
copy the linker settings, and why Firewood's `cgocheck2` setting does not reach
them.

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

[`scripts/configure-bazel-remote-cache.sh`](../scripts/configure-bazel-remote-cache.sh)
appends the configuration and authorization header to the ignored
`.bazelrc.local`. Do not print, commit, or upload that file. The configuration is
CI-only; consumers choose their own cache settings.

When changing this setup, validate in CI that a build populates the cache and a
subsequent run on a fresh runner reports remote cache hits. Also check that jobs
without secrets build and test without the cache.

### Equivalence with the Cargo Build

Two checks keep the builds equivalent. One compares how each crate is
compiled, and the other compares how the result behaves.

- **Compile settings.**
  [`scripts/check-bazel-cargo-equivalence.sh`](../scripts/check-bazel-cargo-equivalence.sh)
  reads Cargo's settings from the build plan and Bazel's from `bazel aquery`,
  which lists Bazel's compiler commands. For every crate in the FFI's
  dependencies, it compares the crate name, version, edition, and features.
  For crates in the library, it also compares:
  - optimization level
  - debug assertions and overflow checks
  - panic strategy
  - LTO and codegen units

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
  | Platforms | Linux, macOS | Linux, macOS |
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

- **Release builds.** The published libraries and the Nix build
  ([`flake.nix`](flake.nix)) use the `maxperf` Cargo profile: `panic = "abort"`,
  fat LTO, and one codegen unit. Bazel has no matching configuration. With
  `-c opt`, Bazel optimizes but keeps unwinding panics and does not use LTO.
  [`src/lib.rs`](src/lib.rs) converts panics to errors only when panics unwind,
  so a panic that stops a published build returns an error in a Bazel build.
- **Compatibility suites.** The Cargo CI also runs the `ffi/tests`
  compatibility and differential fuzz tests. Bazel does not: these tests import
  AvalancheGo and libevm, which Firewood's Bazel module does not supply. They
  check hashing logic that both builds share, not build settings.

### Invariants

- Bazel compiles every crate in the FFI's dependencies with Cargo's settings,
  except for the known differences (`just ci-check-bazel-cargo-equivalence`).
  This includes the crate names and `crate_features` in the hand-written
  `BUILD.bazel` files.
- The specs, `ffi_crate_deps.bzl`, `Cargo.bazel.lock`, and `MODULE.bazel.lock`
  agree with `Cargo.lock` and the Cargo manifests
  (`just ci-check-bazel-metadata`). Change these files only with
  `just update-bazel-metadata`.
- crate_universe never writes `Cargo.lock`.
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
- **Compare compile settings, not libraries.** A byte-for-byte comparison of
  the libraries would always fail, because rustc embeds paths and crate hashes
  that Cargo and Bazel calculate differently. The same compiler, sources, and
  settings give equivalent code, and the tests check behavior.
- **Hand-written `BUILD.bazel` files.** The FFI crosses Rust, C, and Go.
  Gazelle generates only the Go part, so `# gazelle:ignore` in
  `ffi/BUILD.bazel` keeps the Rust library, C link options, and Go import path
  in one reviewed file.
- **One FFI target.** Hash mode is a setting of each database at run time, so
  one library supports both modes and the tests run once for each mode.
- **Same import path as the published module.** Consumers switch between
  published libraries and source builds by changing Bazel dependencies, without
  changing Go code.
- **No consumer test project in Firewood.** Consumers depend on the same
  `//ffi:ffi` target that Firewood tests. Only root-module settings differ, and
  AvalancheGo's Bazel CI tests them.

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
- **If Firewood publishes to the Bazel Central Registry**, replace the
  `git_override` instructions.
