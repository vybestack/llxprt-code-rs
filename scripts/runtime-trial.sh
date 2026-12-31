#!/usr/bin/env bash
set -euo pipefail
usage() { echo 'Usage: bash scripts/runtime-trial.sh [--interactive | --nudge "short non-sensitive text"]'; }
case "${1-}:$#" in
    :0) mode=default ;;
    --interactive:1) mode=interactive ;;
    --nudge:2) mode=stdin
        if [[ -z ${2//[[:space:]]/} || $2 == *[[:cntrl:]]* || ${#2} -gt 256 ]]; then usage >&2; exit 2; fi ;;
    --help:1) usage; exit 0 ;;
    *) usage >&2; exit 2 ;;
esac
if [[ $(uname -s) != Darwin ]]; then
    echo 'R6 trial requires macOS Seatbelt; no host fallback.' >&2
    exit 1
fi
cd "$(dirname "$0")/.."
export LIBSQLITE3_SYS_USE_PKG_CONFIG=0 CARGO_NET_OFFLINE=true CARGO_BUILD_JOBS=4
export CARGO_TARGET_DIR="$PWD/llxprt-project/target"
export CARGO_HOME="$CARGO_TARGET_DIR/cargo-home" TMPDIR="$CARGO_TARGET_DIR/tmp"
mkdir -p "$CARGO_HOME" "$TMPDIR"
echo 'R6 · building worker and project offline (macOS Seatbelt)'
cargo build --quiet --locked --offline --bin llxprt-code-rs
trial() {
    LLXPRT_R6_TRIAL=$mode cargo test --quiet --locked --offline \
        --manifest-path llxprt-project/Cargo.toml --all-features --test runtime \
        delegation::operator_trial -- --exact --nocapture
}
if [[ $mode == stdin ]]; then printf '%s\n' "$2" | trial; else trial; fi
