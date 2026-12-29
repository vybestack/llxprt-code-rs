#!/bin/sh
# Open this checkout's project view. Extra arguments go directly to chat.
set -eu
root=$(CDPATH='' cd -P "$(dirname "$0")" && pwd)
chat="$root/llxprt-chat/target/release/llxprt-chat"
worker="$root/target/release/llxprt-code-rs"
if [ ! -x "$worker" ] || [ ! -x "$chat" ]; then
    echo 'Build the release binaries from the repository root first:' >&2
    echo '  cargo build --locked --release --bin llxprt-code-rs' >&2
    echo '  cargo build --locked --release --manifest-path llxprt-chat/Cargo.toml' >&2
    exit 1
fi
exec "$chat" --worker "$worker" --cwd "$root" --project llxprt-code-rs "$@"
