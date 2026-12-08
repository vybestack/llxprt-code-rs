#!/usr/bin/env bash
# Compatibility entrypoint. Release orchestration lives in xtask; keeping this tiny
# wrapper keeps existing local callers working.
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
cd "$root"
exec cargo +1.88.0 xtask release-gates "$@"
