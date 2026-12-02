#!/usr/bin/env bash
# Builds the two release binaries this benchmark compares: base (HEAD) and
# new (HEAD with <patch> applied). Writes to target/red-ab.
#
# The `touch` before each build is load-bearing: cargo picks freshness by
# mtime in the shared target dir, so skipping it can hand both sides the same
# binary.
#
# Usage: bench/red-rollups/build-ab.sh <patch>
#   Leaves target/red-ab/base/logpress and target/red-ab/new/logpress.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."
export PATH="$HOME/.cargo/bin:$PATH"

PATCH="${1:?usage: build-ab.sh <patch file>}"
PATCH="$(cd "$(dirname "$PATCH")" && pwd)/$(basename "$PATCH")"
ROOT="$(pwd)"
SHARED="$ROOT/target/red-ab/shared"
OUT="$ROOT/target/red-ab"
mkdir -p "$OUT"

build() { # build <name> <worktree>
  echo "building $1" >&2
  ( cd "$2" && find crates -name '*.rs' -exec touch {} + \
    && CARGO_TARGET_DIR="$SHARED" cargo build --release >&2 )
  mkdir -p "$OUT/$1" && cp "$SHARED/release/logpress" "$OUT/$1/logpress"
}

for side in base new; do
  WT="$OUT/$side-tree"
  git worktree remove --force "$WT" 2>/dev/null || true
  rm -rf "$WT"
  git worktree add -q --detach "$WT" HEAD
  if [ "$side" = new ]; then
    ( cd "$WT" && git apply "$PATCH" )
  fi
  build "$side" "$WT"
  git worktree remove --force "$WT" 2>/dev/null || true
done

# sha256sum where available, shasum otherwise: macOS ships only shasum.
sha256() { if command -v sha256sum >/dev/null 2>&1; then sha256sum; else shasum -a 256; fi; } # portability-ok: this IS the fallback
if [ "$(sha256 <"$OUT/base/logpress")" = "$(sha256 <"$OUT/new/logpress")" ]; then
  echo "WARNING: the two binaries are byte-identical; do not publish a comparison." >&2
  exit 1
fi
# Prints the same two digests for a human to read; sha256 reads stdin, so the
# file name is added here.
for f in "$OUT/base/logpress" "$OUT/new/logpress"; do
  echo "$(sha256 <"$f" | cut -d' ' -f1)  $f" >&2
done
echo "$OUT/base/logpress"
echo "$OUT/new/logpress"
