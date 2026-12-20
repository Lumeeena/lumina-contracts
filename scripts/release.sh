#!/usr/bin/env bash
set -euo pipefail

TAG="${1:-${GITHUB_REF_NAME:-}}"
CONTRACT_VERSION="$(grep -E 'pub const CONTRACT_VERSION' registry/src/lib.rs | sed -E 's/.*"([^"]+)".*/\1/')"

if [ -n "$TAG" ] && [ "${TAG#v}" != "$CONTRACT_VERSION" ]; then
  echo "Tag $TAG does not match CONTRACT_VERSION ($CONTRACT_VERSION)" >&2
  exit 1
fi

cargo build --target wasm32v1-none --release

WASM_PATH="target/wasm32v1-none/release/lumina_registry.wasm"
if command -v sha256sum >/dev/null 2>&1; then
  sha256sum "$WASM_PATH" > "${WASM_PATH}.sha256"
else
  shasum -a 256 "$WASM_PATH" > "${WASM_PATH}.sha256"
fi
cat "${WASM_PATH}.sha256"
