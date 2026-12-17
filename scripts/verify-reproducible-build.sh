#!/usr/bin/env bash
# Copyright (c) Lumina contributors
# SPDX-License-Identifier: MIT
#
# Build the registry wasm twice, each time in a fresh container, and check that
# both builds produce the same bytes.
#
# Usage:
#   ./scripts/verify-reproducible-build.sh [git-ref] [expected-sha256]
#
# Only committed files at <git-ref> (default: HEAD) are built. The verified wasm
# is left in target/reproducible/. Requires git and Docker.

set -euo pipefail

# rust-toolchain.toml's channel, pinned by digest so the image cannot move.
IMAGE="rust:1.88.0-slim-bookworm@sha256:38bc5a86d998772d4aec2348656ed21438d20fcdce2795b56ca434cf21430d89"
PROJECT_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT_DIR="$PROJECT_ROOT/target/reproducible"
REF="${1:-HEAD}"
EXPECTED="${2:-}"

# Source goes in on stdin and the wasm comes out on stdout, so nothing from the
# host's working tree or cargo cache can leak into the build.
build() {
    git -C "$PROJECT_ROOT" archive "$REF" |
        docker run --rm --interactive --platform linux/amd64 "$IMAGE" sh -euc '
            mkdir /src && tar -x -C /src && cd /src
            rustup target add wasm32v1-none >&2
            cargo build --locked --release --target wasm32v1-none -p lumina-registry >&2
            cat target/wasm32v1-none/release/lumina_registry.wasm
        ' > "$1"
}

sha256() {
    if command -v sha256sum > /dev/null; then
        sha256sum "$1"
    else
        shasum -a 256 "$1"
    fi | awk '{print $1}'
}

mkdir -p "$OUT_DIR"
build "$OUT_DIR/lumina_registry.wasm"
build "$OUT_DIR/second.wasm"

first=$(sha256 "$OUT_DIR/lumina_registry.wasm")
second=$(sha256 "$OUT_DIR/second.wasm")

if [ "$first" != "$second" ]; then
    echo "Build is not reproducible: $first != $second" >&2
    exit 1
fi
if [ -n "$EXPECTED" ] && [ "$first" != "$EXPECTED" ]; then
    echo "Hash mismatch: built $first, expected $EXPECTED" >&2
    exit 1
fi
echo "$first"
