#!/usr/bin/env bash
# The whole campaign, on one host, in order, refusing to start on a bad one.
#
# The preconditions below are not defensive programming: each one guards
# against a real way to get a wrong number or waste a run.
#
#   ./bench/campaign/run.sh --dry-run    check the host, run nothing, write nothing
#   ./bench/campaign/run.sh              the sweep
set -euo pipefail

DRY=0
[ "${1:-}" = "--dry-run" ] && DRY=1

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
BIN="$ROOT/target/release/logpress"
OUT="${OUT:-$ROOT/bench/out/campaign}"
ARCH="$(uname -m)"

say() { printf '\n\033[1m== %s\033[0m\n' "$*"; }

# In a dry run every precondition is reported rather than fatal, so one
# invocation lists everything wrong with a host instead of the first thing.
# A real run stops dead: a benchmark of an unknown tree, or of a memory-backed
# directory, is not a benchmark of anything.
FAILED=0
die() {
  if [ "$DRY" -eq 1 ]; then
    FAILED=$((FAILED + 1))
    printf '\033[33m  would refuse: %s\033[0m\n' "$*" >&2
    return 0
  fi
  printf '\n\033[31mrefusing to run: %s\033[0m\n' "$*" >&2
  exit 1
}

say "preconditions"

[ -x "$BIN" ] || die "$BIN is not built. cargo build --release"

# On many Linux distros /tmp is tmpfs (RAM); a durability or stored-size
# number measured there comes out faster, reading as a win.
python3 "$ROOT/bench/common/scratch.py" >/dev/null \
  || die "bench/common/scratch.py selftest failed"
SCRATCH_FS="$(python3 -c "
import importlib.util
s=importlib.util.spec_from_file_location('s','$ROOT/bench/common/scratch.py')
m=importlib.util.module_from_spec(s); s.loader.exec_module(m)
print(m.describe()['fstype'] or 'unknown')")"
case "$SCRATCH_FS" in
  tmpfs|ramfs) die "scratch is on $SCRATCH_FS, which is memory. Set LOGPRESS_BENCH_SCRATCH." ;;
esac
echo "  scratch filesystem   $SCRATCH_FS"

# Without /usr/bin/time every peak-RSS field is silently written as null.
python3 -c "
import importlib.util,sys
s=importlib.util.spec_from_file_location('h','$ROOT/bench/common/hostinfo.py')
m=importlib.util.module_from_spec(s); s.loader.exec_module(m)
sys.exit(0 if m.time_wrapper() else 1)" \
  || die "/usr/bin/time is missing; every RSS would be null. apt install time"
echo "  time wrapper         present"

git -C "$ROOT" diff --quiet && git -C "$ROOT" diff --cached --quiet \
  || die "the working tree is dirty; commit or stash before measuring"
COMMIT="$(git -C "$ROOT" rev-parse HEAD)"
echo "  commit               ${COMMIT:0:12}"
echo "  arch                 $ARCH"

# Five corpora, and the pinned digests depend on their exact contents.
MISSING=0
for c in lh2_Spark/Spark/Spark_full.log \
         lh2_Thunderbird/Thunderbird/Thunderbird_full.log \
         lh2_HDFS/HDFS/HDFS_full.log \
         lh2_OpenStack/OpenStack/OpenStack_full.log \
         lh2_Hadoop/Hadoop/Hadoop_full.log; do
  [ -f "$ROOT/bench/data/$c" ] || { echo "  MISSING bench/data/$c"; MISSING=1; }
done
[ "$MISSING" -eq 0 ] || die "corpora are missing; see bench/README.md"
echo "  corpora              5/5 present"

# corpus30, read by the otlp-ingest stage. A precondition that checks four
# fifths of the inputs is worse than none: it reads as though all were checked.
N30=0
[ -d "$ROOT/bench/data/corpus30/otlp" ] && \
  N30=$(find "$ROOT/bench/data/corpus30/otlp" -name '*.otlpstream' | wc -l | tr -d ' ')
[ "$N30" -gt 0 ] || die "bench/data/corpus30/otlp holds no .otlpstream files; the otlp-ingest stage reads it"
echo "  corpus30             $N30 otlpstream files"

# A dry run leaves nothing behind -- least of all a manifest asserting the tree
# was clean when the whole reason for the dry run may be that it was not.
if [ "$DRY" -eq 1 ]; then
  say "dry run"
  if [ "$FAILED" -eq 0 ]; then
    echo "  preconditions pass. Would run, in order:"
    echo "    storage  ingest  otlp-ingest  memory  binary-size"
  else
    echo "  $FAILED precondition(s) would stop a real run."
  fi
  exit 0
fi

mkdir -p "$OUT"

# A manifest, so a result directory says what produced it without anyone having
# to remember. Every harness stamps its own host block too; this is the index.
python3 - "$OUT/campaign.json" "$COMMIT" "$ARCH" "$SCRATCH_FS" "$ROOT" <<'PYEOF'
import importlib.util, json, sys, os
# ROOT is passed rather than derived: deriving it from the output path
# breaks the moment someone points OUT elsewhere.
out, commit, arch, fs, root = sys.argv[1:6]
spec = importlib.util.spec_from_file_location(
    "h", os.path.join(root, "bench", "common", "hostinfo.py"))
h = importlib.util.module_from_spec(spec); spec.loader.exec_module(h)
json.dump({"commit": commit, "arch": arch, "scratch_fstype": fs,
           "host": h.host(),
           "note": "Every file beside this one was written by bench/campaign/run.sh "
                   "on this host, at this commit, with a clean tree."},
          open(out, "w"), indent=1)
PYEOF
echo "  manifest             $OUT/campaign.json"

run() {
  local name="$1"; shift
  say "$name"
  if "$@"; then
    echo "  ok -> $OUT/$name.json"
  else
    printf '\n\033[31m%s failed. Nothing after it ran.\033[0m\n' "$name" >&2
    exit 1
  fi
}

run storage      python3 "$ROOT/bench/storage/measure.py"     --out "$OUT/storage.json"
run ingest       python3 "$ROOT/bench/ingest/measure.py"      --out "$OUT/ingest.json"
run otlp-ingest  python3 "$ROOT/bench/otlp-ingest/measure.py" --out "$OUT/otlp-ingest.json"
run memory       python3 "$ROOT/bench/memory/measure.py"      --out "$OUT/memory.json"
run binary-size  python3 "$ROOT/bench/binary-size/measure.py" --out "$OUT/binary-size.json"

say "done"
echo "  $OUT"
echo
echo "  Query and the OpenObserve head-to-head are not in this sweep:"
echo "  query-surface needs a large store and openobserve needs its container."
echo "  See bench/README.md."
