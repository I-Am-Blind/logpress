#!/usr/bin/env bash
# Sweeps batch size and fsync interval to see whether a real Node exporter is
# limited by logpress's ingest or by its fsync wait.
#
# Predicted throughput: maxExportBatchSize / fsync_interval. The sweep checks
# measured throughput against that prediction.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")"

COUNT=${COUNT:-100000}
CORPUS=${CORPUS:-../data/lh2_Spark/Spark/Spark_full.log}
BIN=../../target/release/logpress
PORT=${PORT:-14318}

# Store directory, never /tmp: on systemd >= 256, Fedora, Arch and any fstab
# with `tmpfs /tmp`, /tmp is RAM, which would make the fsync wait measure
# nothing. bench/common/scratch.py enforces a real disk.
# clean=False: run() removes its own per-arm directory; this is just the base.
SCRATCH=$(python3 -c "
import importlib.util
s = importlib.util.spec_from_file_location('s', '../common/scratch.py')
m = importlib.util.module_from_spec(s); s.loader.exec_module(m)
print(m.scratch('otlp-node', clean=False))")

# Socket path lives in the system temp dir, not alongside the store: nothing
# measured runs through it, and AF_UNIX sun_path is capped at 104 bytes on
# macOS (108 on Linux), which a deep repo-relative path can exceed.
SOCK="${TMPDIR:-/tmp}/lp-sweep.sock"

run() {
  local batch=$1 fsync=$2
  local data="$SCRATCH/sweep-$batch-$fsync"
  rm -rf "$data"; rm -f "$SOCK"
  # Agent stderr goes beside the data directory, not inside it, so the store
  # holds only what the store itself wrote.
  env -u LOGPRESS_DATA -u LOGPRESS_SOCKET -u LOGPRESS_LOG \
    LOGPRESS_FSYNC_INTERVAL_MS="$fsync" \
    "$BIN" --data "$data" run --socket "$SOCK" \
    --otlp-listen "tcp:127.0.0.1:$PORT" >"$data.agent.log" 2>&1 &
  local pid=$!
  for _ in $(seq 1 100); do nc -z 127.0.0.1 "$PORT" 2>/dev/null && break || sleep 0.1; done
  local res
  res=$(node bench.js --exporter proto --url "http://127.0.0.1:$PORT/v1/logs" \
        --count "$COUNT" --corpus "$CORPUS" --batch "$batch")
  sleep 2
  kill -TERM "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true
  local st; st=$("$BIN" --data "$data" stats --json 2>/dev/null)
  node -e "
    const r=$res,s=$st;
    const pred = $batch / ($fsync/1000);
    console.log([
      String($batch).padStart(7),
      String($fsync).padStart(7),
      s.events===r.events ? '   ok' : ' LOST',
      Math.round(r.events_per_sec).toLocaleString().padStart(12),
      Math.round(pred).toLocaleString().padStart(12),
      (r.events_per_sec/pred).toFixed(2).padStart(8),
    ].join('  '));"
}

printf '%7s  %7s  %5s  %12s  %12s  %8s\n' batch fsync_ms stored measured predicted ratio
for b in 512 2048 8192 32768; do run "$b" 100; done
echo "--- same batch, different fsync interval ---"
for f in 50 100 400; do run 8192 "$f"; done
