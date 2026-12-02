#!/usr/bin/env bash
# Report SigNoz's on-disk footprint for what is currently loaded.
set -euo pipefail
CH="${CH:-http://localhost:18123}"
q() { curl -sS "$CH/" --data-binary "$1"; }
q "OPTIMIZE TABLE signoz_logs.logs_v2 FINAL" >/dev/null
q "OPTIMIZE TABLE signoz_logs.logs_v2_resource FINAL" >/dev/null
q "SELECT
     sum(rows)                    AS rows,
     sum(data_uncompressed_bytes) AS uncompressed,
     sum(data_compressed_bytes)   AS data_compressed,
     sum(marks_bytes)             AS marks,
     sum(secondary_indices_compressed_bytes) AS skip_indexes,
     sum(bytes_on_disk)           AS total_on_disk
   FROM system.parts
   WHERE database='signoz_logs' AND active
   FORMAT TSVWithNames"
echo "--- per column (top 12 by compressed size) ---"
q "SELECT table, column, sum(column_data_compressed_bytes) AS c, sum(column_data_uncompressed_bytes) AS u
   FROM system.parts_columns WHERE database='signoz_logs' AND active
   GROUP BY table, column ORDER BY c DESC LIMIT 12 FORMAT TSVWithNames"
echo "--- skip indexes ---"
q "SELECT table, name, sum(data_compressed_bytes) AS c
   FROM system.data_skipping_indices WHERE database='signoz_logs'
   GROUP BY table, name ORDER BY c DESC FORMAT TSVWithNames"
