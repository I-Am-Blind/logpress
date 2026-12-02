#!/usr/bin/env bash
# Build the two release binaries this benchmark compares.
#
# Both sides come from HEAD and only the changed side has this change
# applied, so other unfinished work in the tree cannot reach either binary.
# Writes to target/dayfile-ab so another lane cannot pick up its binary.
#
# Touches every source file before each build: with a shared target
# directory, cargo decides freshness by mtime.
#
# Usage: bench/day-file-atomicity/build-ab.sh <patch>
#   Leaves target/dayfile-ab/base/logpress and target/dayfile-ab/new/logpress.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."
export PATH="$HOME/.cargo/bin:$PATH"

PATCH="${1:?usage: build-ab.sh <patch file>}"
PATCH="$(cd "$(dirname "$PATCH")" && pwd)/$(basename "$PATCH")"
ROOT="$(pwd)"
SHARED="$ROOT/target/dayfile-ab/shared"
OUT="$ROOT/target/dayfile-ab"
mkdir -p "$OUT"

for side in base new; do
  WT="$OUT/$side-tree"
  git worktree remove --force "$WT" 2>/dev/null || true
  rm -rf "$WT"
  git worktree add -q --detach "$WT" HEAD
  if [ "$side" = new ]; then
    ( cd "$WT" && git apply "$PATCH" )
  fi
  echo "building $side" >&2
  ( cd "$WT" && find crates -name '*.rs' -exec touch {} + \
    && CARGO_TARGET_DIR="$SHARED" cargo build --release >&2 )
  mkdir -p "$OUT/$side" && cp "$SHARED/release/logpress" "$OUT/$side/logpress"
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
