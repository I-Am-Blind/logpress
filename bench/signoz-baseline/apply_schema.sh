#!/usr/bin/env bash
# Apply logs_v2.sql to ClickHouse. The HTTP interface rejects multi-statement
# bodies, so statements are split on ';' and sent one at a time.
set -euo pipefail
CH="${CH:-http://localhost:18123}"
SQL="${1:-$(dirname "$0")/logs_v2.sql}"
python3 - "$SQL" <<'PY' | while IFS= read -r -d $'\0' stmt; do
import re, sys
src = open(sys.argv[1], encoding="utf-8").read()
src = re.sub(r"^\s*--.*$", "", src, flags=re.M)
for s in src.split(";"):
    if s.strip():
        sys.stdout.write(s.strip() + "\0")
PY
  curl -sS --fail-with-body "$CH/" --data-binary "$stmt" >/dev/null || { echo "FAILED: ${stmt:0:80}"; exit 1; }
done
echo "schema applied"
