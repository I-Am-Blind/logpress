#!/usr/bin/env bash
# Build the 30-day corpus, prove it is reproducible, load it, measure it.
#
# One command, because a corpus whose build is four commands in a README is a
# corpus nobody rebuilds. Everything it does:
#
#   1. generate the corpus into $OUT
#   2. generate it a second time into a scratch directory and compare the
#      checksums and the manifest byte for byte -- the reproducibility claim is
#      verified here, not asserted
#   3. generate a two-day A/B pair that differs only in whether storm lines
#      repeat, so the REPEAT path has a controlled measurement
#   4. load $OUT into a store over OTLP and write bench/results/corpus30.json
#
# The output goes under bench/data/, which .gitignore already covers. The
# corpus is not checked in; the generator, this script and the result are.
#
# Usage: ./build.sh [days]
#   ./build.sh          the full 30-day corpus
#   ./build.sh 3        a three-day slice, for working on the harness
#
# Environment:
#   SKIP_VERIFY=1   skip the second generation (halves the time, drops the proof)
#   SKIP_AB=1       skip the REPEAT A/B pair
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."
export PATH="$HOME/.cargo/bin:$PATH"

DAYS="${1:-30}"
OUT=${OUT:-bench/data/corpus30}
STORE=${STORE:-bench/data/corpus30-store}
GEN="python3 bench/corpus30/gen_corpus30.py"

[[ -x target/release/logpress ]] || { echo "building the release binary" >&2; cargo build --release; }

echo "==> generating $DAYS days into $OUT" >&2
rm -rf "$OUT"
START=$SECONDS
$GEN --out "$OUT" --days "$DAYS"
GEN_SECONDS=$((SECONDS - START))

# The claim is that the same seed gives the same bytes, checked by doing it
# into a different directory and comparing -- including manifest.json, which
# is why the output path is not one of the parameters recorded in it.
if [[ "${SKIP_VERIFY:-0}" != "1" ]]; then
  echo "==> regenerating into a scratch directory to verify reproducibility" >&2
  COPY=$(mktemp -d "${TMPDIR:-/tmp}/corpus30-verify.XXXXXX")
  trap 'rm -rf "$COPY"' EXIT
  $GEN --out "$COPY" --days "$DAYS" >/dev/null
  if ! cmp -s "$OUT/SHA256SUMS" "$COPY/SHA256SUMS"; then
    echo "FAIL: the two runs produced different file checksums" >&2
    diff "$OUT/SHA256SUMS" "$COPY/SHA256SUMS" | head -20 >&2
    exit 1
  fi
  if ! cmp -s "$OUT/manifest.json" "$COPY/manifest.json"; then
    echo "FAIL: the two runs produced different manifests" >&2
    diff "$OUT/manifest.json" "$COPY/manifest.json" | head -20 >&2
    exit 1
  fi
  echo "    identical: $(wc -l < "$OUT/SHA256SUMS" | tr -d ' ') files plus the manifest" >&2
  rm -rf "$COPY"
  trap - EXIT
fi

# Two days is enough: the pair exists to isolate what the byte-identical storm
# runs are worth, and that shows up in the first block.
AB_ARGS=()
if [[ "${SKIP_AB:-0}" != "1" ]]; then
  echo "==> generating the REPEAT A/B pair (2 days each)" >&2
  rm -rf "$OUT-ab-repeat" "$OUT-ab-norepeat"
  $GEN --out "$OUT-ab-repeat"   --days 2 --format otlp >/dev/null
  $GEN --out "$OUT-ab-norepeat" --days 2 --format otlp --storm-repeat-fraction 0 >/dev/null
  AB_ARGS=(--ab-repeat "$OUT-ab-repeat" --ab-no-repeat "$OUT-ab-norepeat")
fi

echo "==> loading and measuring" >&2
# ${AB_ARGS[@]+...}, not plain "${AB_ARGS[@]}": bash 3.2 (macOS) under set -u
# treats an empty array as unbound and aborts.
python3 bench/corpus30/measure.py \
  --corpus "$OUT" --data "$STORE" \
  --generation-seconds "$GEN_SECONDS" \
  ${AB_ARGS[@]+"${AB_ARGS[@]}"}
