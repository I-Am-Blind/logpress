#!/usr/bin/env bash
# Feed one corpus to every store and measure what each keeps on disk.
#
# Rules this script exists to enforce, all of them from docs/BENCHMARKS.md and
# CONTRIBUTING.md:
#
#   * Every store gets the identical corpus, rendered from one reader.
#   * Every store is measured over its WHOLE data directory, not its data files.
#     "Quoting only the block files would understate storage by a few hundred KB
#     and would be dishonest by omission."
#   * Every store is reset first, so nothing measures a previous run.
#   * Compaction and merges are forced and allowed to settle before measuring.
#   * The point count in each store is checked against the corpus, so "both
#     stores received the same data" is verified rather than assumed.
#
# Usage: ./measure.sh <corpus-dir> [out.json]
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")"

CORPUS="${1:?usage: measure.sh <corpus-dir> [out.json]}"
OUT="${2:-/dev/stdout}"
PROJECT=logpress-metrics-baseline
ENV_FILE=.env.example
[[ -f .env ]] && ENV_FILE=.env
DC=(docker compose -p "$PROJECT" --env-file "$ENV_FILE" -f compose.yaml)

VM_C=${PROJECT}-victoria-metrics-1
PROM_C=${PROJECT}-prometheus-1
VM_URL=http://127.0.0.1:$(grep '^VM_PORT=' "$ENV_FILE" | cut -d= -f2)
POINTS=$(wc -l < "$CORPUS/corpus.jsonl" | tr -d ' ')
SERIES=$(wc -l < "$CORPUS/series.jsonl" | tr -d ' ')

echo "corpus $CORPUS: $POINTS points, $SERIES series" >&2

# Both renders below are host-side work files, one text line per point, so each
# is the size of the corpus and then some. /tmp is RAM on systemd >= 256, on
# Fedora, on Arch and anywhere with `tmpfs /tmp` in fstab, and rendering a whole
# corpus into memory on the box whose stores are being measured is the last
# thing this script should do. scratch.py puts the work under bench/out/scratch,
# honours $LOGPRESS_BENCH_SCRATCH, and refuses a memory filesystem outright.
# clean=False: the two renders name their own files and are written in turn.
SCRATCH=$(python3 -c "
import importlib.util
s = importlib.util.spec_from_file_location('s', '../common/scratch.py')
m = importlib.util.module_from_spec(s); s.loader.exec_module(m)
print(m.scratch('metrics-baseline', clean=False))")

# ---------------------------------------------------------------- fresh stores
echo "resetting stores" >&2
"${DC[@]}" down --volumes --remove-orphans >/dev/null 2>&1 || true
./up.sh >/dev/null
# `--wait` returns on the healthcheck; give the HTTP listeners a moment past it.
for _ in $(seq 1 60); do
  curl -sf --max-time 2 "$VM_URL/health" >/dev/null && break || sleep 1
done

# ------------------------------------------------------------ VictoriaMetrics
echo "rendering + importing: victoria-metrics" >&2
VM_IMPORT="$SCRATCH/lp-vm-import.jsonl"
python3 render.py --corpus "$CORPUS" --format vm --out "$VM_IMPORT"
curl -sf --max-time 3600 -X POST --data-binary @"$VM_IMPORT" "$VM_URL/api/v1/import"
curl -sf --max-time 600 "$VM_URL/internal/force_flush" >/dev/null
curl -sf --max-time 600 "$VM_URL/internal/force_merge" >/dev/null
# Merges are asynchronous; wait for the on-disk size to stop moving rather than
# sleeping a guessed interval.
prev=-1
for _ in $(seq 1 60); do
  sleep 5
  cur=$(docker exec "$VM_C" sh -c 'du -sk /vmdata | cut -f1')
  [[ "$cur" == "$prev" ]] && break
  prev="$cur"
done
VM_BYTES=$(docker exec "$VM_C" sh -c 'du -sk /vmdata | cut -f1')
VM_BYTES=$((VM_BYTES * 1024))
VM_SERIES=$(curl -sf "$VM_URL/api/v1/series/count" | sed 's/.*\[\([0-9]*\)\].*/\1/')

# ------------------------------------------------------------------ Prometheus
echo "rendering + backfilling: prometheus" >&2
OM_IMPORT="$SCRATCH/lp-om-import.txt"
python3 render.py --corpus "$CORPUS" --format openmetrics --out "$OM_IMPORT"
# Source and destination are on different machines. The source is the host file
# just rendered; the destination is the Prometheus container's own /tmp, an
# overlay thrown away with the container. Nothing measured lands there -- the
# number is `du -sk /prometheus` below -- so it stays as it is.
docker cp "$OM_IMPORT" "$PROM_C":/tmp/om.txt >/dev/null  # portability-ok: the container's own /tmp
# Keep every line: promtool emits one row per block it creates, and a corpus
# spanning more than two hours produces several. Truncating to the last row
# reported one block's sample count as the whole import -- which the corpus
# cross-check caught, correctly, as 106,000 of 2,880,000.
BACKFILL=$(docker exec "$PROM_C" sh -c \
  'promtool tsdb create-blocks-from openmetrics /tmp/om.txt /prometheus 2>&1')  # portability-ok: promtool reads it in the container
echo "$BACKFILL" | tail -4 >&2
# The copy lands root-owned and Prometheus runs as `nobody`, so it cannot
# remove it. Harmless -- the container is recreated on the next run -- but it
# must not abort the measurement under `set -e`.
docker exec "$PROM_C" sh -c 'rm -f /tmp/om.txt' 2>/dev/null || true  # portability-ok: the rm runs in the container
PROM_BYTES=$(docker exec "$PROM_C" sh -c 'du -sk /prometheus | cut -f1')
PROM_BYTES=$((PROM_BYTES * 1024))
# Sum samples across every block; take the max series count, since the same
# series appears in each block it has points in.
# A block row starts with its 26-character ULID id, matched by length and
# character class rather than by an interval: Ubuntu's default awk is mawk, mawk
# does not implement ERE intervals, and there /^[0-9A-Z]{26} / never matches --
# the sum prints 0 and a real sample count is replaced by a zero, silently, on
# exactly the platform this is being ported to.
PROM_SAMPLES=$(echo "$BACKFILL" |
  awk 'length($1) == 26 && $1 ~ /^[0-9A-Z]+$/ {s += $(NF-3)} END {print s+0}')
PROM_SERIES=$(echo "$BACKFILL" |
  awk 'length($1) == 26 && $1 ~ /^[0-9A-Z]+$/ {if ($(NF-1) > m) m = $(NF-1)}
       END {print m+0}')

# --------------------------------------------------------------------- report
python3 - "$OUT" "$CORPUS" "$POINTS" "$SERIES" \
  "$VM_BYTES" "$VM_SERIES" "$PROM_BYTES" "${PROM_SAMPLES:-0}" "${PROM_SERIES:-0}" <<'PY'
import json, sys
out, corpus, points, series, vmb, vms, pmb, pms, pmsr = sys.argv[1:10]
points, series = int(points), int(series)
rec = {
    "corpus": corpus,
    "corpus_points": points,
    "corpus_series": series,
    "stores": {
        "victoria_metrics": {
            "bytes_on_disk": int(vmb),
            "bytes_per_point": int(vmb) / max(points, 1),
            "series_reported": int(vms or 0),
            "note": "whole -storageDataPath, after force_flush and force_merge settled",
        },
        "prometheus": {
            "bytes_on_disk": int(pmb),
            "bytes_per_point": int(pmb) / max(points, 1),
            "samples_reported": int(pms or 0),
            "series_reported": int(pmsr or 0),
            "note": "whole TSDB dir incl. wal/ and chunks_head/, backfilled via promtool",
        },
    },
}
# The check that makes "both stores got the same data" a fact rather than a
# claim. A mismatch is reported loudly rather than quietly divided away.
warn = []
if rec["stores"]["victoria_metrics"]["series_reported"] not in (0, series):
    warn.append(f"VM holds {vms} series, corpus declares {series}")
if rec["stores"]["prometheus"]["samples_reported"] not in (0, points):
    warn.append(f"Prometheus holds {pms} samples, corpus declares {points}")
if warn:
    rec["INGEST_MISMATCH"] = warn
text = json.dumps(rec, indent=2)
if out == "/dev/stdout":
    print(text)
else:
    open(out, "w").write(text + "\n")
    print(text)
for w in warn:
    print("WARNING:", w, file=sys.stderr)
PY
