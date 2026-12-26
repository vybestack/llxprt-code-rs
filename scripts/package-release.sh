#!/usr/bin/env bash
set -euo pipefail

root=$(git rev-parse --show-toplevel)
cd "$root"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$root/target/release-package}"
cargo build --offline --locked --release --bin llxprt-code-rs
cargo build --offline --locked --release --manifest-path llxprt-chat/Cargo.toml --bin llxprt-chat

host=$(rustc -vV | awk '/^host:/ {print $2}')
name="llxprt-${host:?missing rustc host}"
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/$name" "${DIST_DIR:-dist}"
cp "$CARGO_TARGET_DIR/release/llxprt-code-rs" "$CARGO_TARGET_DIR/release/llxprt-chat" "$stage/$name/"
cp -R LICENSE THIRD_PARTY_LICENSES llxprt-chat/README.md "$stage/$name/"
git rev-parse HEAD > "$stage/$name/REVISION"
"$stage/$name/llxprt-code-rs" --session-state-versions
printf '%s\n' '{"v":1,"id":"probe","op":"capabilities"}' | "$stage/$name/llxprt-code-rs" ui --api-version 1 | python3 -c 'import json,sys; r=json.load(sys.stdin); sys.exit(not (r["ok"] and r["id"] == "probe"))'
cd "${DIST_DIR:-dist}"
COPYFILE_DISABLE=1 tar -czf "$name.tar.gz" -C "$stage" "$name"
shasum -a 256 "$name.tar.gz" > "$name.tar.gz.sha256"
shasum -a 256 -c "$name.tar.gz.sha256"
