#!/usr/bin/env bash
# Build the two release binaries this benchmark compares.
#
# `scripts/ab-build.sh` builds "new" from the working tree, which during a
# parallel build can hold other people's unfinished work too. Both sides are
# built from HEAD instead, with only the changed side patched.
#
# Touches every source file before each build: with a shared target
# directory, cargo decides freshness by mtime.
#
# Usage: bench/alert-rollups/build-ab.sh <patch>
#   Leaves target/rollup-ab/base/logpress and target/rollup-ab/new/logpress.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."
export PATH="$HOME/.cargo/bin:$PATH"

PATCH="${1:?usage: build-ab.sh <patch file>}"
PATCH="$(cd "$(dirname "$PATCH")" && pwd)/$(basename "$PATCH")"
ROOT="$(pwd)"
SHARED="$ROOT/target/rollup-ab/shared"
OUT="$ROOT/target/rollup-ab"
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

# sha256sum where it exists, shasum (perl, slim containers may lack it)
# where it does not. A missing tool yields an empty digest, and two empty
# digests would compare equal, hiding a real difference.
sha256() { if command -v sha256sum >/dev/null 2>&1; then sha256sum; else shasum -a 256; fi; } # portability-ok: this IS the fallback
if [ "$(sha256 <"$OUT/base/logpress")" = "$(sha256 <"$OUT/new/logpress")" ]; then
  echo "WARNING: the two binaries are byte-identical; do not publish a comparison." >&2
  exit 1
fi
# sha256 reads stdin, so the file each digest belongs to is named here.
for f in "$OUT/base/logpress" "$OUT/new/logpress"; do
  echo "$(sha256 <"$f" | cut -d' ' -f1)  $f" >&2
done
echo "$OUT/base/logpress"
echo "$OUT/new/logpress"
