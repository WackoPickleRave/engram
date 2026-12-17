#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
OUT_DIR="${1:-/tmp/engram_camilladsp_out}"
IMAGE_NAME="engram-room-calibrator-builder"

mkdir -p "$OUT_DIR"

if ! docker image inspect engram-camilladsp-builder >/dev/null 2>&1; then
    echo "Base builder image engram-camilladsp-builder not found; building it first..."
    "$SCRIPT_DIR/build.sh" "$OUT_DIR"
fi

echo "Building room-calibrator for armv7-unknown-linux-gnueabihf (glibc 2.27 sysroot)..."
docker build \
    -t "$IMAGE_NAME" \
    -f "$SCRIPT_DIR/Dockerfile.calibrator" \
    "$REPO_ROOT"

CID=$(docker create "$IMAGE_NAME")
trap 'docker rm -f "$CID" >/dev/null 2>&1 || true' EXIT

docker cp "$CID:/workspace/target/armv7-unknown-linux-gnueabihf/release/room-calibrator" "$OUT_DIR/room-calibrator"
chmod +x "$OUT_DIR/room-calibrator"

echo "Built: $OUT_DIR/room-calibrator ($(ls -lh "$OUT_DIR/room-calibrator" | awk '{print $5}'))"
docker run --rm -v "$OUT_DIR:/out" "$IMAGE_NAME" arm-linux-gnueabihf-readelf -V /out/room-calibrator | grep -E 'GLIBC_|Name:' | sort -u
