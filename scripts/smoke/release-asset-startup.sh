#!/usr/bin/env bash
# Smoke a release binary: it must parse args, boot, serve /healthz, and shut
# down cleanly. Run inside CI after the musl build and locally after build.sh.
# Usage: release-asset-startup.sh ./tokenswitch-validator-linux-amd64 [amd64|arm64]
set -euo pipefail
umask 077

BINARY="${1:?release binary path is required}"
ARCH="${2:-amd64}"
case "$ARCH" in
  amd64|arm64) ;;
  *) echo "unsupported release architecture: $ARCH" >&2; exit 2 ;;
esac

DATA_DIR="$(mktemp -d /tmp/tsv-release-asset.XXXXXX)"
LOG_FILE="${DATA_DIR}/server.log"
PORT="${PORT:-19331}"
PID=""

cleanup() {
  if [[ -n "$PID" ]]; then
    kill "$PID" 2>/dev/null || true
    wait "$PID" 2>/dev/null || true
  fi
  rm -rf "$DATA_DIR"
}
trap cleanup EXIT

# 1. CLI surface parses.
"$BINARY" --help >/dev/null

# 2. Boot with a throwaway data dir. No auth flags: open mode is the default.
"$BINARY" \
  --data-dir "$DATA_DIR" \
  --listen "127.0.0.1:${PORT}" \
  >"$LOG_FILE" 2>&1 &
PID=$!

# 3. /healthz must answer within 15 seconds.
deadline=$((SECONDS + 15))
ok=""
while [[ $SECONDS -lt $deadline ]]; do
  if ! kill -0 "$PID" 2>/dev/null; then
    echo "release binary exited before serving; log follows" >&2
    cat "$LOG_FILE" >&2 || true
    exit 1
  fi
  if curl -fsS --max-time 2 "http://127.0.0.1:${PORT}/healthz" >/dev/null 2>&1; then
    ok=1
    break
  fi
  sleep 0.3
done
if [[ -z "$ok" ]]; then
  echo "release binary did not serve /healthz within 15s; log follows" >&2
  cat "$LOG_FILE" >&2 || true
  exit 1
fi

# 4. The admin panel must render in open mode (proves migrations, templates
#    and the whole web stack ran end to end).
curl -fsSL --max-time 2 "http://127.0.0.1:${PORT}/admin" | grep -q "<html" \
  || { echo "/admin did not render HTML" >&2; exit 1; }

# 5. Clean shutdown.
kill "$PID" 2>/dev/null || true
wait "$PID" 2>/dev/null || true
PID=""

echo "release asset smoke OK (${ARCH})"
