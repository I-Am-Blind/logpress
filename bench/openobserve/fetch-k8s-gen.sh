#!/usr/bin/env bash
#
# Fetch OpenObserve's own K8s log generator and apply the one-line seed fix.
#
#     bench/openobserve/fetch-k8s-gen.sh [dest-dir]
#
# Their generator is not vendored here, deliberately. It is their code, it has a
# canonical home, and a copy in this tree would be a second copy to keep in sync
# with no way to tell when it had drifted. What this repository carries is the
# one line we change and the reason -- `patches/02-k8s-gen-seed.patch` -- which
# is the same shape as `patches/01-severity-pruning.patch`.
#
# docs/BENCHMARKS.md §2c used to cite `bench/openobserve/k8s_gen_seeded.py` as
# though it were in the tree. It never was: it lived on the bench VM's ephemeral
# disk and was destroyed by the first `az vm deallocate`. This script is what
# that citation should always have been.
set -euo pipefail

DEST="${1:-$(dirname "$0")/gen}"
URL="https://raw.githubusercontent.com/openobserve/o2-vs-elasticsearch-benchmark/main/generator/k8s_gen.py"

# Pinned, because "fetch whatever is at main today" is not a reproducible
# corpus. Recovered from the bench VM 2026-09-02 and confirmed byte-identical to
# upstream on the same day. If this check fires, their generator changed: read
# the diff before re-pinning, because the corpus and every number taken on it
# move with it.
SHA256="795b6a30c8fc85e0ca6dbb62b115ea47defc2b774e4c596e4385af6836034bb3"

mkdir -p "$DEST"
curl -fsSL "$URL" -o "$DEST/k8s_gen.py"

got=$(shasum -a 256 "$DEST/k8s_gen.py" | cut -d' ' -f1)
if [ "$got" != "$SHA256" ]; then
  echo "k8s_gen.py does not match the pinned digest." >&2
  echo "  expected $SHA256" >&2
  echo "  got      $got" >&2
  echo "Their generator has changed. Read the diff, then re-pin here." >&2
  exit 1
fi

cp "$DEST/k8s_gen.py" "$DEST/k8s_gen_seeded.py"
patch -s -p1 -d "$DEST" --posix "$DEST/k8s_gen_seeded.py" \
  < "$(dirname "$0")/patches/02-k8s-gen-seed.patch" 2>/dev/null \
  || patch -s "$DEST/k8s_gen_seeded.py" < "$(dirname "$0")/patches/02-k8s-gen-seed.patch"

# Prove the fix does what it claims before anyone generates 100 GiB with it.
#
# `pipefail` is off for exactly these two lines. Their generator is an infinite
# `while True`, so `head` closing the pipe is how it is meant to stop -- python
# then exits 141 on SIGPIPE, and with pipefail on that takes the whole script
# down through `set -e` with no output at all. That is not a failure, it is the
# design of the tool being invoked.
set +o pipefail
a=$(K8S_GEN_SEED=1 python3 "$DEST/k8s_gen_seeded.py" 2>/dev/null | head -c 4096 | shasum -a 256)
b=$(K8S_GEN_SEED=2 python3 "$DEST/k8s_gen_seeded.py" 2>/dev/null | head -c 4096 | shasum -a 256)
set -o pipefail
if [ "$a" = "$b" ]; then
  echo "Two seeds produced the identical stream. The patch did not take." >&2
  exit 1
fi

echo "$DEST/k8s_gen.py        (theirs, pinned $SHA256)"
echo "$DEST/k8s_gen_seeded.py (theirs + patches/02-k8s-gen-seed.patch)"
echo "two seeds verified to differ"
