#!/bin/sh
# Builds the multiverse binary from source: the bootstrap-plugin.sh fallback
# when no release asset matches this platform, and the CI release job's
# per-target build step.
#
# Usage: scripts/build.sh [target-triple]
#   No argument: host build, output at target/release/multiverse.
#   With a target triple: cross/native target build, output at
#   target/<triple>/release/multiverse.
#   x86_64-pc-windows-msvc also gets multiverse-quiet.exe, which starts the
#   timer's jobs without a window, and the C runtime inside both programs, so
#   that a PC needs no Visual C++ package.
set -eu

TARGET=${1:-}

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
PLUGIN_ROOT=$(CDPATH='' cd -- "$SCRIPT_DIR/.." && pwd)
cd "$PLUGIN_ROOT"

if [ "$TARGET" = x86_64-pc-windows-msvc ]; then
    CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS='-C target-feature=+crt-static'
    export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS
    cargo build --release --locked -p mv-cli --features quiet-timer --target "$TARGET"
elif [ -n "$TARGET" ]; then
    cargo build --release --locked -p mv-cli --target "$TARGET"
else
    cargo build --release --locked -p mv-cli
fi
