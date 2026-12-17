#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
OUT_DIR="${1:-/tmp/engram_camilladsp_out}"
IMAGE_NAME="engram-camilladsp-builder"
VERSION="${CAMILLADSP_VERSION:-v3.0.1}"

mkdir -p "$OUT_DIR"

echo "Building CamillaDSP ${VERSION} for armv7-unknown-linux-gnueabihf (glibc 2.27 sysroot)..."
docker build \
    --build-arg "CAMILLADSP_VERSION=${VERSION}" \
    -t "$IMAGE_NAME" \
    -f "$SCRIPT_DIR/Dockerfile.build" \
    "$SCRIPT_DIR"

CID=$(docker create "$IMAGE_NAME")
trap 'docker rm -f "$CID" >/dev/null 2>&1 || true' EXIT

docker cp "$CID:/src/target/armv7-unknown-linux-gnueabihf/release/camilladsp" "$OUT_DIR/camilladsp"
chmod +x "$OUT_DIR/camilladsp"

echo "Built: $OUT_DIR/camilladsp ($(ls -lh "$OUT_DIR/camilladsp" | awk '{print $5}'))"
docker run --rm -v "$OUT_DIR:/out" "$IMAGE_NAME" arm-linux-gnueabihf-readelf -V /out/camilladsp | grep -E 'GLIBC_|Name:' | sort -u
