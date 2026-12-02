#!/usr/bin/env bash
# Builds a base and a changed binary from one shared target directory, for an A/B comparison.
#
# Usage: scripts/ab-build.sh <base-ref>
#   Leaves target/ab/base/logpress and target/ab/new/logpress.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
export PATH="$HOME/.cargo/bin:$PATH"

BASE_REF="${1:?usage: ab-build.sh <base-ref>   e.g. HEAD, or a commit}"
ROOT="$(pwd)"
WT="$ROOT/target/ab/base-tree"
SHARED="$ROOT/target/ab/shared"
OUT="$ROOT/target/ab"
mkdir -p "$OUT"

# Base side: a worktree at the reference, built into the shared target dir.
git worktree remove --force "$WT" 2>/dev/null || true
rm -rf "$WT"
git worktree add -q --detach "$WT" "$BASE_REF"
echo "building base ($BASE_REF)" >&2
# Touch every source file first: cargo keys freshness off mtime, and same-minute
# checkouts of one commit can otherwise look identical to it after patching.
( cd "$WT" && find crates -name '*.rs' -exec touch {} + \
  && CARGO_TARGET_DIR="$SHARED" cargo build --release >&2 )
mkdir -p "$OUT/base" && cp "$SHARED/release/logpress" "$OUT/base/logpress"

# Changed side: the working tree, same shared directory.
echo "building new (working tree)" >&2
find crates -name '*.rs' -exec touch {} +
CARGO_TARGET_DIR="$SHARED" cargo build --release >&2
mkdir -p "$OUT/new" && cp "$SHARED/release/logpress" "$OUT/new/logpress"

git worktree remove --force "$WT" 2>/dev/null || true
# The two outputs must differ, or the comparison is a binary against itself.
# sha256sum where it exists, shasum (needs perl) where it does not.
sha256() { if command -v sha256sum >/dev/null 2>&1; then sha256sum; else shasum -a 256; fi; } # portability-ok: this IS the fallback
if [ "$(sha256 <"$OUT/base/logpress")" = "$(sha256 <"$OUT/new/logpress")" ]; then
  echo "WARNING: the two binaries are byte-identical." >&2
  echo "Either the change has no effect on compiled output, or cargo reused a" >&2
  echo "stale build. Do not publish a comparison until you know which." >&2
fi

echo "$OUT/base/logpress"
echo "$OUT/new/logpress"
