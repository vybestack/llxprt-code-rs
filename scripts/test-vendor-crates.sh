#!/usr/bin/env bash
# Exercise the vendored crates directly; the workspace does not run their own tests.
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
cd "$root"

check_crate() {
  local package=$1
  shift
  local args=(--offline --locked --manifest-path "vendor/$package/Cargo.toml" "$@")
  cargo clippy "${args[@]}" --all-targets -- -D warnings
  cargo test "${args[@]}"
}

check_crate serdes-ai-models --features openai
check_crate serdes-ai-models --all-features
check_crate serdes-ai-responses
check_crate serdes-ai-providers --no-default-features --features openai
