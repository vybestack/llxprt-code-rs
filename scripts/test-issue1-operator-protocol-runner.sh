#!/usr/bin/env bash
# Issue #27 current-interface entrypoint. Fixtures are xtask-driven Python.
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
cd "$root"
exec cargo +stable xtask test-issue1-operator-protocol-runner "$@"
