#!/usr/bin/env bash
set -euo pipefail
export TSV_OFFLINE=1
binary="${1:?pass the built amd64 binary}"
python3 scripts/smoke/regression.py "$binary"
python3 scripts/smoke/diagnostics.py "$binary"
python3 scripts/smoke/recovery.py "$binary"
python3 scripts/smoke/self_upgrade.py "$binary"
for mode in chromium webkit auth capacity; do
    browser=""
    case "$mode" in
        chromium|auth) browser="${CHROMIUM_BIN:-}" ;;
        webkit) browser="${WEBKIT_BIN:-}" ;;
    esac
    if [[ -n "$browser" ]]; then
        BROWSER_BIN="$browser" python3 scripts/smoke/acceptance.py "$binary" "$mode"
    else
        python3 scripts/smoke/acceptance.py "$binary" "$mode"
    fi
    if [[ "$mode" == chromium || "$mode" == webkit ]]; then
        BROWSER_BIN="$browser" python3 scripts/smoke/api_console.py "$binary" "$mode"
    fi
done
