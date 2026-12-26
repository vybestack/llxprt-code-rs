#!/usr/bin/env bash
# Build llxprt-code-rs, llxprt-env and the static Linux worker from this checkout
# and install all three into PREFIX/bin. Nothing is downloaded: Cargo reads
# registry-vendor/, and the worker builds in a Rust image that the engine already
# holds, with no network.
set -euo pipefail

usage() {
  echo "usage: $0 --prefix DIR [--engine docker|podman] [--builder-image REF]" >&2
  exit 2
}

fail() {
  echo "error: $*" >&2
  exit 1
}

prefix=
engine=docker
image=docker.io/library/rust:1.99.1
while [ $# -gt 0 ]; do
  [ $# -ge 2 ] || usage
  case $1 in
    --prefix) prefix=$2 ;;
    --engine) engine=$2 ;;
    --builder-image) image=$2 ;;
    *) usage ;;
  esac
  shift 2
done
case $prefix in /*) ;; *) usage ;; esac
case $engine in docker | podman) ;; *) usage ;; esac

root=$(cd "$(dirname "$0")/.." && pwd -P)
host_binaries=(llxprt-code-rs llxprt-env)
worker=llxprt-code-rs-tools

for name in "${host_binaries[@]}" "$worker"; do
  [ ! -e "$prefix/bin/$name" ] || fail "$prefix/bin/$name exists; install into a new prefix"
done

image_id=$("$engine" image inspect --format '{{.Id}}' "$image") ||
  fail "builder image $image is not present; fetch it once with: $engine pull $image"
arch=$("$engine" image inspect --format '{{.Architecture}}' "$image")
case $arch in
  arm64) target=aarch64-unknown-linux-gnu ;;
  amd64) target=x86_64-unknown-linux-gnu ;;
  *) fail "unsupported builder architecture $arch" ;;
esac

if command -v sha256sum >/dev/null; then
  sha256=(sha256sum)
else
  sha256=(shasum -a 256)
fi

cd "$root"
python3 scripts/verify-registry-vendor.py

target_dir=${CARGO_TARGET_DIR:-$root/target}
cargo build --release --offline --locked --target-dir "$target_dir" \
  -p llxprt-code-rs --bin llxprt-code-rs -p llxprt-env --bin llxprt-env

mkdir -p "$prefix/bin" "$prefix/share/llxprt-code-rs"
stage=$(mktemp -d "$prefix/.install.XXXXXX")
trap 'rm -rf "$stage"' EXIT

# Sources go in on stdin and the binary comes back on stdout, so the build needs
# no bind mount (Podman Machine cannot see every host volume) and leaves no files.
# shellcheck disable=SC2016 # The script below expands inside the container.
COPYFILE_DISABLE=1 tar --no-xattrs -cf - \
  .cargo Cargo.toml Cargo.lock crates src vendor registry-vendor |
  "$engine" run --rm -i --pull=never --network none --env "TARGET=$target" \
    "$image_id" sh -euc '
      mkdir /tmp/source
      cd /tmp/source
      tar -xf -
      rustc -V >&2
      RUSTFLAGS="-C target-feature=+crt-static" cargo build --release --offline --locked \
        -p llxprt-worker --target "$TARGET" --target-dir /tmp/target >&2
      binary=/tmp/target/$TARGET/release/llxprt-code-rs-tools
      headers=$(readelf -l "$binary")
      case $headers in
        *INTERP*) echo "worker is dynamically linked" >&2; exit 1 ;;
      esac
      cat "$binary"
    ' >"$stage/$worker"

for name in "${host_binaries[@]}"; do
  cp "$target_dir/release/$name" "$stage/$name"
done
chmod 755 "$stage"/*
for name in "${host_binaries[@]}" "$worker"; do
  mv "$stage/$name" "$prefix/bin/$name"
done

(cd "$prefix" && "${sha256[@]}" "bin/${host_binaries[0]}" "bin/${host_binaries[1]}" "bin/$worker") \
  >"$prefix/share/llxprt-code-rs/SHA256SUMS"

commit=unknown
modified=unknown
if git -C "$root" rev-parse --verify -q HEAD >/dev/null 2>&1; then
  commit=$(git -C "$root" rev-parse HEAD)
  changes=$(git -C "$root" status --porcelain)
  if [ -n "$changes" ]; then modified=yes; else modified=no; fi
fi
cat >"$prefix/share/llxprt-code-rs/build-info" <<EOF
commit=$commit
modified=$modified
host_rustc=$(rustc -V)
worker_target=$target
builder_image=$image
builder_image_id=$image_id
EOF

cat "$prefix/share/llxprt-code-rs/SHA256SUMS"
echo "installed into $prefix/bin"
