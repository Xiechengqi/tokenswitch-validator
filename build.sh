#!/usr/bin/env bash
# Local release build for tokenswitch-validator.
#
# Cache policy (why target/ does not grow without bound):
#   * Release builds use an isolated target dir (.build-release/), never the
#     developer target/ used by `cargo test`. Debug/test artifacts never mix
#     with release artifacts.
#   * The isolated dir is wiped only when Cargo.lock changes: dependency
#     artifacts for superseded versions are the only unbounded growth source,
#     and they are useless once the lockfile moves on. With an unchanged
#     lockfile, cargo's own freshness tracking reuses the cache and the dir
#     stays roughly constant in size.
#   * --clean forces a wipe when you want a guaranteed cold build.
#
# Usage:
#   ./build.sh [--arch amd64|arm64] [--clean] [--no-smoke]
#
# Output:
#   dist/tokenswitch-validator-linux-<arch>       static musl binary when possible
#   dist/tokenswitch-validator-linux-<arch>.sha256
set -euo pipefail
cd "$(dirname "$0")"

ARCH="amd64"
CLEAN=0
SMOKE=1
while [[ $# -gt 0 ]]; do
  case "$1" in
    --arch) ARCH="${2:?--arch needs amd64 or arm64}"; shift 2 ;;
    --clean) CLEAN=1; shift ;;
    --no-smoke) SMOKE=0; shift ;;
    -h|--help) sed -n '2,20p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done

case "$ARCH" in
  amd64) TARGET="x86_64-unknown-linux-musl" ;;
  arm64) TARGET="aarch64-unknown-linux-musl" ;;
  *) echo "unsupported arch: $ARCH" >&2; exit 2 ;;
esac

BUILD_DIR=".build-release"
LOCK_HASH_FILE="${BUILD_DIR}/.cargo-lock-sha256"
LOCK_HASH="$(sha256sum Cargo.lock | cut -d' ' -f1)"

# --- cache invalidation ---------------------------------------------------
if [[ "$CLEAN" == "1" ]]; then
  echo ">> --clean: wiping ${BUILD_DIR}"
  rm -rf "$BUILD_DIR"
elif [[ -f "$LOCK_HASH_FILE" ]] && [[ "$(cat "$LOCK_HASH_FILE")" != "$LOCK_HASH" ]]; then
  echo ">> Cargo.lock changed: wiping stale dependency cache in ${BUILD_DIR}"
  rm -rf "$BUILD_DIR"
fi
mkdir -p "$BUILD_DIR" dist

# --- toolchain decision -----------------------------------------------------
# Preferred: cargo-zigbuild + zig -> static musl binary that runs anywhere.
# Fallback: plain cargo musl target (works if the musl std is installed and
# the linker can resolve; usually fine for pure-Rust + bundled C deps).
# Last resort: native glibc build, clearly marked non-portable.
MODE=""
if command -v cargo-zigbuild >/dev/null 2>&1; then
  # cargo-zigbuild needs a zig binary on PATH. Use the pip `ziglang` wheel
  # through a shim when no standalone zig is installed.
  if ! command -v zig >/dev/null 2>&1 && python3 -c "import ziglang" >/dev/null 2>&1; then
    mkdir -p "${BUILD_DIR}/shim"
    cat > "${BUILD_DIR}/shim/zig" <<'SH'
#!/bin/sh
exec python3 -m ziglang "$@"
SH
    chmod +x "${BUILD_DIR}/shim/zig"
    export PATH="${PWD}/${BUILD_DIR}/shim:${PATH}"
  fi
  if command -v zig >/dev/null 2>&1; then
    MODE="zigbuild"
  fi
fi

if [[ -z "$MODE" ]] && rustup target list --installed 2>/dev/null | grep -qx "$TARGET"; then
  MODE="cargo-musl"
fi
if [[ -z "$MODE" ]]; then
  case "$ARCH" in
    amd64) TARGET="x86_64-unknown-linux-gnu" ;;
    arm64) TARGET="aarch64-unknown-linux-gnu" ;;
  esac
  MODE="cargo-native"
  echo ">> WARNING: zig/cargo-zigbuild missing; building a non-portable glibc binary" >&2
  echo ">> install with: cargo install cargo-zigbuild --locked && pip3 install --user ziglang" >&2
fi
echo ">> build mode: ${MODE} (${TARGET})"

# --- build ------------------------------------------------------------------
export CARGO_TARGET_DIR="${PWD}/${BUILD_DIR}"
case "$MODE" in
  zigbuild)
    cargo zigbuild --release --locked --target "$TARGET"
    ;;
  *)
    cargo build --release --locked --target "$TARGET"
    ;;
esac

echo "$LOCK_HASH" > "$LOCK_HASH_FILE"

# --- package ----------------------------------------------------------------
BINARY="${BUILD_DIR}/${TARGET}/release/tokenswitch-validator"
test -s "$BINARY" || { echo "expected binary missing: $BINARY" >&2; exit 1; }
ASSET="dist/tokenswitch-validator-linux-${ARCH}"
# Write-then-rename: a running validator binary makes in-place cp fail with
# ETXTBSY, while rename(2) atomically swaps the path and leaves the old inode
# to the running process.
tmp_asset="${ASSET}.tmp.$$"
cp "$BINARY" "$tmp_asset"
chmod +x "$tmp_asset"
mv -f "$tmp_asset" "$ASSET"
sha256sum "$ASSET" > "${ASSET}.sha256"
ls -lh "$ASSET"

# --- smoke ------------------------------------------------------------------
if [[ "$SMOKE" == "1" ]]; then
  if [[ "$MODE" == "cargo-native" ]] || [[ "$ARCH" == "amd64" ]] || [[ -e /proc/sys/fs/binfmt_misc/qemu-aarch64 ]]; then
    scripts/smoke/release-asset-startup.sh "./$ASSET" "$ARCH"
  else
    echo ">> skipping smoke: arm64 binary without qemu binfmt on this host"
  fi
fi

# --- cache transparency -------------------------------------------------------
cache_size="$(du -sh "$BUILD_DIR" 2>/dev/null | cut -f1)"
echo ">> release cache size: ${cache_size} (auto-wiped when Cargo.lock changes; wipe now with: ./build.sh --clean)"
echo ">> done: ${ASSET}"
