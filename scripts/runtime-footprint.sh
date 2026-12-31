#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
[[ $(uname -s) == Darwin ]] || { echo 'macOS Seatbelt and libproc required' >&2; exit 1; }
export LIBSQLITE3_SYS_USE_PKG_CONFIG=0 CARGO_NET_OFFLINE=true CARGO_BUILD_JOBS=4
export CARGO_TARGET_DIR="$PWD/llxprt-project/target"
export CARGO_HOME="$CARGO_TARGET_DIR/cargo-home" TMPDIR="$CARGO_TARGET_DIR/tmp"
mkdir -p "$CARGO_HOME" "$TMPDIR"
scratch=$(mktemp -d "$TMPDIR/r6.XXXXXXXX")
trap 'rm -rf -- "$scratch"' EXIT
base=591f0100a70bb0e1f78f9ef98da93657ec47515c
mkdir "$scratch/src"
git archive "$base" | tar -xf - -C "$scratch/src"
build() {
    cargo build --target-dir "$1" --quiet --locked --offline --bin llxprt-code-rs
    cargo build --target-dir "$1" --quiet --locked --offline --manifest-path llxprt-project/Cargo.toml --all-features
}
# Independent build outputs: same package versions must never alias R6 artifacts.
echo "Building R5 $base and current checkout (dev)"
(cd "$scratch/src"; build "$scratch/build")
build "$CARGO_TARGET_DIR"
python3 -I - "$scratch" "$CARGO_TARGET_DIR" <<'PY'
import json, pathlib, statistics, subprocess, sys, time
scratch, current = map(pathlib.Path, sys.argv[1:])
for name, args, request in [
    ('llxprt-project', ['request', '--json'], dict(v=1, op='project.list')),
    ('llxprt-code-rs', ['ui', '--api-version', '1'], dict(v=1, id='test', op='capabilities')),
]:
    binaries = [root / 'debug' / name for root in (scratch / 'build', current)]
    sizes = [exe.stat().st_size for exe in binaries]
    samples = [[], []]
    data = json.dumps(request).encode()
    for i in range(21):
        for j in ([0, 1] if i % 2 else [1, 0]):
            home = scratch / str(j)
            home.mkdir(mode=0o700, exist_ok=True)
            env = dict(HOME=home, LLXPRT_CONFIG_HOME=home, LLXPRT_PROJECT_TEST_ROOT=home)
            if not i and name == 'llxprt-project':
                seed = dict(v=1, op='profiles.set', expected_rev=0, key='profiles', profiles={'trial':'1'})
                subprocess.check_output([binaries[j], *args], input=json.dumps(seed).encode(), env=env, timeout=10)
            start = time.monotonic_ns()
            out = subprocess.check_output([binaries[j], *args], input=data, env=env, timeout=10)
            elapsed = (time.monotonic_ns() - start) / 1e6
            if not json.loads(out)['ok']:
                raise RuntimeError('startup request failed')
            if i:
                samples[j].append(elapsed)
    a, b = map(statistics.median, samples)
    print(f'{name} R5→R6 bytes {sizes[0]}→{sizes[1]} ({sizes[1]-sizes[0]:+}); '
          f'warm median ms {a:.4f}→{b:.4f} ({b-a:+.4f})')
PY
cargo test --locked --offline --manifest-path llxprt-project/Cargo.toml --all-features \
    --test runtime footprint::four_admitted -- --ignored --exact --nocapture
