#!/usr/bin/env bash
# Real OTel JS SDK -> logpress, one arm at a time, on real production logs.
#
# Each arm gets a fresh data directory and agent; a warm store would inherit
# template and dictionary state and skew the compression ratio.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")"

COUNT=${COUNT:-200000}
CORPUS=${CORPUS:-../data/lh2_Spark/Spark/Spark_full.log}
BIN=../../target/release/logpress
PORT=${PORT:-14318}
GPORT=${GPORT:-14317}
OUT=${OUT:-}

# Store directory, never /tmp: on systemd >= 256, Fedora, Arch and any fstab
# with `tmpfs /tmp`, that is RAM, which would turn every stored-byte number
# this harness prints into a measurement of memory. bench/common/scratch.py
# enforces a real disk.
# clean=False: run_arm removes its own per-arm directory; this is just the base.
SCRATCH=$(python3 -c "
import importlib.util
s = importlib.util.spec_from_file_location('s', '../common/scratch.py')
m = importlib.util.module_from_spec(s); s.loader.exec_module(m)
print(m.scratch('otlp-node', clean=False))")

raw_of() { node -e "
const fs=require('fs'),rl=require('readline');
(async()=>{let n=0,b=0;
 for await (const l of rl.createInterface({input:fs.createReadStream('$CORPUS'),crlfDelay:Infinity})){
   if(!l)continue; b+=Buffer.byteLength(l)+1; if(++n>=$COUNT)break;}
 console.log(JSON.stringify({lines:n,raw_bytes:b}));})();"; }

run_arm() {
  local arm=$1 url=$2
  local data="$SCRATCH/$arm"
  # Socket stays in the system temp dir, not in scratch beside the store:
  # nothing measured runs through it, and AF_UNIX sun_path is capped at 104
  # bytes on macOS (108 on Linux), which a deep repo-relative path can exceed.
  local sock="${TMPDIR:-/tmp}/lp-otlpnode-$arm.sock"
  rm -rf "$data"; rm -f "$sock"
  # Agent stderr goes beside the data directory, never inside it: `du -sk
  # "$data"` below is reported as dir_bytes, so a log file in the store would
  # inflate it.
  env -u LOGPRESS_DATA -u LOGPRESS_SOCKET -u LOGPRESS_BLOCK_EVENTS -u LOGPRESS_LOG \
    "$BIN" --data "$data" run --socket "$sock" \
    --otlp-listen "tcp:127.0.0.1:$PORT" \
    --otlp-grpc-listen "tcp:127.0.0.1:$GPORT" >"$data.agent.log" 2>&1 &
  local pid=$!
  for _ in $(seq 1 100); do nc -z 127.0.0.1 "$PORT" 2>/dev/null && break || sleep 0.1; done

  local res
  res=$(node bench.js --exporter "$arm" --url "$url" --count "$COUNT" --corpus "$CORPUS")

  # Let the agent seal and flush what the exporter just handed it.
  sleep 3
  kill -TERM "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true

  local st dir dg
  st=$("$BIN" --data "$data" stats --json 2>/dev/null)
  dir=$(du -sk "$data" | cut -f1)
  # File sizes and block payloads, via the same digest bench/storage/measure.py
  # uses.
  dg=$(python3 ../ingest-parallel/digest.py "$data")
  # Confirms logpress stored what Node sent; the OTel JS SDK can silently
  # drop records on a full export queue.
  node -e "
    const r=$res, s=$st, d=$dg;
    const out = {...r, stored_bytes:s.stored_bytes, events_stored:s.events,
      templates:s.templates, dropped_by_agent:s.dropped_records, dir_bytes:$dir*1024,
      ratio_vs_raw: r.raw_bytes/Math.max(s.stored_bytes,1),
      store_bytes:d.store_bytes, payload_bytes:d.payload_bytes,
      ratio_vs_raw_whole_store: r.raw_bytes/Math.max(d.store_bytes,1)};
    if (s.events !== r.events) {
      out.INGEST_MISMATCH = \`emitted \${r.events}, stored \${s.events} -- \` +
        \`ratio and throughput below are NOT comparable and must not be quoted\`;
      console.error('MISMATCH: ' + out.INGEST_MISMATCH);
    }
    console.log(JSON.stringify(out));"
}

echo "corpus: $(raw_of)" >&2

NULLARM=$(node bench.js --exporter null --count "$COUNT" --corpus "$CORPUS")
echo "null (SDK emit ceiling, no serialisation): $NULLARM" >&2

JSONARM=$(run_arm json "http://127.0.0.1:$PORT/v1/logs")
echo "json:  $JSONARM" >&2
PROTOARM=$(run_arm proto "http://127.0.0.1:$PORT/v1/logs")
echo "proto: $PROTOARM" >&2
GRPCARM=$(run_arm grpc "http://127.0.0.1:$GPORT")
echo "grpc:  $GRPCARM" >&2

node -e "
const rec = {
  question: 'What does a real Node service using the stock OpenTelemetry SDK get?',
  corpus: '$CORPUS',
  requested_events: $COUNT,
  sdk: 'OpenTelemetry JavaScript ' + require('@opentelemetry/sdk-logs/package.json').version,
  arms: { null_emit_ceiling: $NULLARM, otlp_json: $JSONARM, otlp_protobuf: $PROTOARM, otlp_grpc: $GRPCARM },
};
const text = JSON.stringify(rec, null, 2);
console.log(text);
if ('$OUT') require('fs').writeFileSync('$OUT', text + '\n');
"

# The date, the machine and the build, through the one writer that refuses a
# file without them.
if [ -n "$OUT" ]; then
  python3 - "$OUT" "$BIN" <<'PY'
import json
import sys
sys.path.insert(0, "../common")
import hostinfo  # noqa: E402
import stamp  # noqa: E402

path, binary = sys.argv[1], sys.argv[2]
with open(path) as f:
    doc = json.load(f)
doc["harness"] = "bench/otlp-node/run.sh + bench.js"
doc["host"] = hostinfo.host()
stamp.write(path, doc, binary=binary, indent=2)
PY
fi
