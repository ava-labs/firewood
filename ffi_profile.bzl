"""Apply Cargo's maxperf settings only to the Rust side of the FFI link."""

load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")

_MODE = "//command_line_option:compilation_mode"
_FLAGS = "@rules_rust//rust/settings:extra_rustc_flag"
_LTO = "@rules_rust//rust/settings:lto"
_UNITS = "@rules_rust//rust/settings:codegen_units"

def _profile_impl(settings, _attr):
    if str(settings[_MODE]) != "opt":
        return {}
    return {
        # rules_rust appends extra_rustc_flag after extra_rustc_flags.
        _FLAGS: settings[_FLAGS] + ["-Cpanic=abort"],
        _LTO: "fat",
        _UNITS: 1,
    }

_profile = transition(
    implementation = _profile_impl,
    inputs = [_MODE, _FLAGS],
    outputs = [_FLAGS, _LTO, _UNITS],
)

def _archive_impl(ctx):
    archive = ctx.attr.archive[0]
    return [archive[CcInfo], DefaultInfo(files = archive.files)]

ffi_archive = rule(
    implementation = _archive_impl,
    attrs = {
        "archive": attr.label(cfg = _profile, mandatory = True, providers = [CcInfo]),
        "_allowlist_function_transition": attr.label(
            default = "@bazel_tools//tools/allowlists/function_transition_allowlist",
        ),
    },
)
