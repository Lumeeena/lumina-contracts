#!/usr/bin/env bash
# Rebuilds the frozen version 7 upgrade fixture in registry/tests/fixtures/v7:
#
#   lumina_registry_v7.wasm   the version 7 contract
#   storage.json              the ledger entries that wasm wrote
#
# Usage:
#   scripts/build-v7-fixture.sh           rebuild both files in place
#   scripts/build-v7-fixture.sh --check   rebuild to a temporary directory and
#                                         fail if the committed files differ
#
# See registry/tests/fixtures/v7/README.md for why this commit was chosen.
set -euo pipefail

# The source is pinned by full hash; the ref only says where to fetch it from.
UPSTREAM="https://github.com/Lumeeena/lumina-contracts"
V7_REF="refs/pull/211/head"
V7_COMMIT="f8639a8bb239e66ab8ad6a13c3a9f942eeaf3948"

CHECK=0
case "${1:-}" in
  "") ;;
  --check) CHECK=1 ;;
  *) echo "usage: $0 [--check]" >&2; exit 2 ;;
esac

cd "$(dirname "${BASH_SOURCE[0]}")/.."
FIXTURES="registry/tests/fixtures/v7"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
# Rust tools on Windows need a drive path rather than Git Bash's /tmp.
if command -v cygpath >/dev/null 2>&1; then WORK="$(cygpath -m "$WORK")"; fi
mkdir "$WORK/src" "$WORK/out"

if ! git cat-file -e "$V7_COMMIT^{commit}" 2>/dev/null; then
  echo "Fetching $V7_COMMIT from $UPSTREAM"
  git fetch --quiet --no-tags "$UPSTREAM" "$V7_REF"
fi

# Doc comments are compiled into the contract spec, so a checkout with CRLF
# line endings would produce a different wasm.
git -c core.autocrlf=false -c core.eol=lf archive --format=tar -o "$WORK/src.tar" "$V7_COMMIT"
tar -xf - -C "$WORK/src" < "$WORK/src.tar"

# Panic messages embed source paths. Map them to fixed ones so the result does
# not depend on, or leak, where this machine keeps its files.
CARGO_DIR="${CARGO_HOME:-$HOME/.cargo}"
if command -v cygpath >/dev/null 2>&1; then CARGO_DIR="$(cygpath -w "$CARGO_DIR")"; fi
SEP=$'\x1f'
FLAGS="--remap-path-prefix=$CARGO_DIR=/cargo${SEP}--remap-path-prefix=registry=/lumina/registry"

# A prefix mapping keeps the backslashes in the rest of a Windows path, so on
# Windows map each embedded file in full to the path other systems produce.
if command -v cygpath >/dev/null 2>&1; then
  (cd "$WORK/src" && env -u RUSTUP_TOOLCHAIN cargo fetch --locked)
  CARGO_UNIX="$(cygpath -u "$CARGO_DIR")"
  while IFS= read -r file; do
    FLAGS+="${SEP}--remap-path-prefix=$(cygpath -w "$file")=/cargo${file#"$CARGO_UNIX"}"
  done < <(find "$CARGO_UNIX"/registry/src/*/soroban-sdk-22.*/src -name '*.rs' | sort)
  FLAGS+="${SEP}--remap-path-prefix=registry\\src\\lib.rs=/lumina/registry/src/lib.rs"
fi

echo "Building the version 7 wasm"
# Runs inside the old tree so that its own rust-toolchain.toml and Cargo.lock
# apply, not today's.
(
  cd "$WORK/src"
  env -u RUSTFLAGS -u RUSTUP_TOOLCHAIN -u CARGO_BUILD_TARGET \
    CARGO_ENCODED_RUSTFLAGS="$FLAGS" CARGO_TARGET_DIR="$WORK/target" \
    cargo build --locked -p lumina-registry --target wasm32v1-none --release
)
cp "$WORK/target/wasm32v1-none/release/lumina_registry.wasm" "$WORK/out/lumina_registry_v7.wasm"

if [ "$CHECK" -eq 1 ]; then
  # Compare the wasm first: the storage below is written by the committed one.
  cmp "$WORK/out/lumina_registry_v7.wasm" "$FIXTURES/lumina_registry_v7.wasm" || {
    echo "ERROR: the committed wasm does not match a fresh build of $V7_COMMIT" >&2
    exit 1
  }
else
  cp "$WORK/out/lumina_registry_v7.wasm" "$FIXTURES/lumina_registry_v7.wasm"
fi

echo "Writing version 7 storage"
# The upgrade tests embed today's wasm, so it has to exist before they compile.
cargo build --workspace --target wasm32v1-none --release
V7_STORAGE_OUT="$WORK/out/storage.json" \
  cargo test -p lumina-registry --test upgrade_from_v7 -- \
  --ignored --exact write_v7_storage_fixture

if [ "$CHECK" -eq 1 ]; then
  cmp "$WORK/out/storage.json" "$FIXTURES/storage.json" || {
    echo "ERROR: the committed storage does not match what version 7 writes" >&2
    exit 1
  }
  echo "OK: the version 7 fixture is reproducible"
else
  cp "$WORK/out/storage.json" "$FIXTURES/storage.json"
  echo "Wrote $FIXTURES"
fi
