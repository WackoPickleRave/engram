#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
STATION_HOST="${STATION_HOST:?Set STATION_HOST (e.g. STATION_HOST=root@192.168.x.x)}"
STATION_PORT="${STATION_PORT:-2222}"
BIN_DIR="${BIN_DIR:-/tmp/engram_camilladsp_out}"

for f in camilladsp room-calibrator; do
    if [ ! -x "$BIN_DIR/$f" ]; then
        echo "Missing $BIN_DIR/$f; run build.sh / build-calibrator.sh first." >&2
        exit 1
    fi
done

echo "Deploying binaries and configs to $STATION_HOST:$STATION_PORT (/data/camilladsp)..."
tar -cf - -C "$BIN_DIR" camilladsp room-calibrator \
    | ssh -p "$STATION_PORT" "$STATION_HOST" "mkdir -p /data/camilladsp/backups && tar -xf - -C /data/camilladsp && chmod +x /data/camilladsp/camilladsp /data/camilladsp/room-calibrator"

tar -cf - -C "$SCRIPT_DIR" asound.conf watchdog.sh \
    | ssh -p "$STATION_PORT" "$STATION_HOST" "tar -xf - -C /data/camilladsp && chmod +x /data/camilladsp/watchdog.sh"

echo "Deploy complete."
