#!/usr/bin/env bash
# Measure SigNoz's stock logs_v2 footprint for one corpus.
# usage: measure_corpus.sh <logfile> <name>
set -euo pipefail
LOG="$1"; NAME="$2"
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
CH="${CH:-http://localhost:18123}"
q() { curl -sS --max-time 3000 "$CH/" --data-binary "$1"; }

echo "[$NAME] emitting rows..."
cargo run -q --release -p logpress-codec --example emit_rows -- \
  "$LOG" "$ROOT/bench/out/${NAME}.jsonl" "$ROOT/bench/out/${NAME}_tpl.jsonl" "$NAME" 2>&1 | tail -1

q "DROP TABLE IF EXISTS signoz_logs.stg_${NAME}" >/dev/null
q "CREATE TABLE signoz_logs.stg_${NAME} (
     ts_bucket_start UInt64, resource_fingerprint String, timestamp UInt64,
     observed_timestamp UInt64, id String, id_hex String,
     severity_text LowCardinality(String), severity_number UInt8,
     template_id UInt32, body String, vars Array(String)
   ) ENGINE = MergeTree ORDER BY tuple()" >/dev/null

echo "[$NAME] loading..."
cat "$ROOT/bench/out/${NAME}.jsonl" | docker exec -i lp-ch clickhouse-client \
  --max_memory_usage 12000000000 \
  --query "INSERT INTO signoz_logs.stg_${NAME} FORMAT JSONEachRow"

q "DROP TABLE IF EXISTS signoz_logs.sz_${NAME}" >/dev/null
q "CREATE TABLE signoz_logs.sz_${NAME} AS signoz_logs.v0_stock" >/dev/null
q "INSERT INTO signoz_logs.sz_${NAME}
     (ts_bucket_start, resource_fingerprint, timestamp, observed_timestamp, id,
      severity_text, severity_number, body, resources_string)
   SELECT ts_bucket_start, resource_fingerprint, timestamp, observed_timestamp, id,
          severity_text, severity_number, body, map('service.name','${NAME}')
   FROM signoz_logs.stg_${NAME}" >/dev/null
q "OPTIMIZE TABLE signoz_logs.sz_${NAME} FINAL" >/dev/null
q "DROP TABLE signoz_logs.stg_${NAME}" >/dev/null
rm -f "$ROOT/bench/out/${NAME}.jsonl"

RAW=$(wc -c < "$LOG")
q "SELECT '${NAME}' AS corpus, sum(rows) AS rows, $RAW AS raw_bytes,
          sum(bytes_on_disk) AS signoz_bytes,
          round($RAW / sum(bytes_on_disk), 2) AS signoz_ratio
   FROM system.parts WHERE database='signoz_logs' AND active AND table='sz_${NAME}'
   FORMAT TSVWithNames"
