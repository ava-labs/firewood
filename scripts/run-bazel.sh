#!/usr/bin/env bash

set -euo pipefail

# Cache validation still loads the committed workspace build settings.
startup_options=()
if [[ "${FIREWOOD_BAZEL_IGNORE_USER_RC:-}" == 1 ]]; then
    startup_options+=(--nosystem_rc --nohome_rc)
fi
if [[ -n "${FIREWOOD_BAZEL_OUTPUT_BASE:-}" ]]; then
    startup_options+=("--output_base=$FIREWOOD_BAZEL_OUTPUT_BASE")
fi

# Bash before 4.4 (including macOS's 3.2) treats an empty array as unbound
# under set -u; the guarded expansion preserves arguments without disabling it.
if command -v bazelisk &> /dev/null; then
    exec bazelisk ${startup_options[@]+"${startup_options[@]}"} "$@"
elif command -v nix &> /dev/null; then
    exec nix run nixpkgs#bazelisk -- ${startup_options[@]+"${startup_options[@]}"} "$@"
else
    echo "Error: Neither bazelisk nor nix is installed." >&2
    echo "" >&2
    echo "Please install one of the following:" >&2
    echo "" >&2
    echo "Option 1 - Install Bazelisk:" >&2
    echo "  - Visit: https://github.com/bazelbuild/bazelisk#installation" >&2
    echo "" >&2
    echo "Option 2 - Install Nix:" >&2
    echo "  - Visit: https://nixos.org/download/" >&2
    echo "  - Or run (multi-user install): curl -L https://nixos.org/nix/install | sh -s -- --daemon" >&2
    exit 1
fi
