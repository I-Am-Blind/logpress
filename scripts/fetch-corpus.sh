#!/usr/bin/env bash
# Fetches one Loghub-2.0 corpus into bench/data/lh2_<Name>/<Name>/<Name>_full.log,
# the layout every harness and docs/BENCHMARKS.md expect. Idempotent: an
# existing corpus is left alone and its path printed.
#
#     scripts/fetch-corpus.sh Hadoop
#     scripts/fetch-corpus.sh Spark

set -euo pipefail

# zenodo.org/records/8275861, "Loghub-2.0: a collection of large-scale
# datasets for log parsing". Cited by NOTICE and docs/BENCHMARKS.md; CC BY 4.0.
RECORD=8275861
API="https://zenodo.org/api/records/$RECORD"

usage() {
    cat >&2 <<'EOF'
usage: scripts/fetch-corpus.sh <Dataset> [dest]

  <Dataset>  a Loghub-2.0 dataset name, e.g. Hadoop, OpenStack, Spark, HDFS,
             Thunderbird. Run with --list to see what the record holds.
  [dest]     where bench/data/ lives, if not the repository's own.

Prints the path of the extracted *_full.log on stdout. Everything else goes to
stderr, so `LOGPRESS_ROUNDTRIP_FILE=$(scripts/fetch-corpus.sh Hadoop)` works.
EOF
    exit 2
}

[ $# -ge 1 ] || usage

# Reads the record once and prints "key<TAB>size<TAB>md5<TAB>url" per file.
# Fails loudly rather than emptily if the record is gone or the shape changed.
record_files() {
    curl -fsSL --retry 3 --retry-delay 5 "$API" | python3 -c '
import json, sys
r = json.load(sys.stdin)
files = r.get("files") or []
if not files:
    sys.exit("zenodo record '"$RECORD"' lists no files")
for f in files:
    print("\t".join([
        f["key"],
        str(f["size"]),
        (f.get("checksum") or "").removeprefix("md5:"),
        f["links"]["self"],
    ]))
'
}

if [ "$1" = "--list" ]; then
    record_files | cut -f1 | sed 's/\.zip$//' | sort
    exit 0
fi

DATASET=$1
ROOT=${2:-$(cd "$(dirname "$0")/.." && pwd)}
DEST="$ROOT/bench/data/lh2_$DATASET"
LOG="$DEST/$DATASET/${DATASET}_full.log"

if [ -f "$LOG" ]; then
    echo "have $DATASET already" >&2
    echo "$LOG"
    exit 0
fi

entry=$(record_files | awk -F'\t' -v k="$DATASET.zip" '$1 == k')
if [ -z "$entry" ]; then
    {
        echo "zenodo record $RECORD has no $DATASET.zip. It holds:"
        record_files | cut -f1 | sed 's/^/  /'
    } >&2
    exit 1
fi

size=$(echo "$entry" | cut -f2)
want=$(echo "$entry" | cut -f3)
url=$(echo "$entry" | cut -f4)

mkdir -p "$DEST"
zip="$DEST/$DATASET.zip"
echo "fetching $DATASET.zip ($size bytes) from zenodo record $RECORD" >&2
# -sS, not a progress meter: on a non-tty curl redraws it as hundreds of lines.
curl -fsSL --retry 3 --retry-delay 5 -o "$zip" "$url"

# Verified against the record's own md5, so a truncated download can't
# quietly unzip to a shorter log and pass the round-trip.
if command -v md5sum >/dev/null 2>&1; then
    got=$(md5sum "$zip" | cut -d' ' -f1)
else
    got=$(md5 -q "$zip")          # macOS has no md5sum
fi
if [ -n "$want" ] && [ "$got" != "$want" ]; then
    echo "$DATASET.zip is md5 $got, the record says $want" >&2
    rm -f "$zip"
    exit 1
fi

unzip -q -o "$zip" -d "$DEST"
rm -f "$zip"

if [ ! -f "$LOG" ]; then
    {
        echo "$DATASET.zip did not contain $DATASET/${DATASET}_full.log. It holds:"
        find "$DEST" -type f | sed "s|^$DEST/|  |"
    } >&2
    exit 1
fi

echo "$LOG"
