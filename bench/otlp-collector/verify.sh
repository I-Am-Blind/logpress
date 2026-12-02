#!/usr/bin/env bash
# Proves logpress ingests from a stock OpenTelemetry Collector: the bytes on
# the wire are produced by the Collector's own otlphttp exporter, with its
# own defaults (including gzip), not by our own encoder.
#
# Flow:  this script --(OTLP/HTTP)--> Collector --(otlphttp, gzip)--> logpress
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")"

ENV_FILE=.env.example
[[ -f .env ]] && ENV_FILE=.env
# shellcheck disable=SC1090
source "$ENV_FILE"

# Agent data directory, never /tmp: on systemd >= 256, Fedora, Arch and any
# fstab with `tmpfs /tmp`, that is RAM, so a store written there is not
# evidence anything reached disk. bench/common/scratch.py enforces a real
# disk.
SCRATCH=$(python3 -c "
import importlib.util
s = importlib.util.spec_from_file_location('s', '../common/scratch.py')
m = importlib.util.module_from_spec(s); s.loader.exec_module(m)
print(m.scratch('otlp-collector', clean=False))")
DATA=${DATA:-$SCRATCH/store}
# Agent stderr, beside the data directory, not inside it; tailed on failure
# below.
LOG="$DATA.agent.log"
AGENT_PORT=${AGENT_PORT:-14318}
BIN=../../target/release/logpress
DC=(docker compose -p logpress-otlp-verify --env-file "$ENV_FILE" -f compose.yaml)

cleanup() {
  [[ -n "${AGENT_PID:-}" ]] && kill -TERM "$AGENT_PID" 2>/dev/null && wait "$AGENT_PID" 2>/dev/null || true
  "${DC[@]}" down --remove-orphans >/dev/null 2>&1 || true
}
trap cleanup EXIT

rm -rf "$DATA"
echo "starting logpress on 0.0.0.0:$AGENT_PORT" >&2
# Socket goes to the system temp dir, not to scratch with the store: the
# Collector reaches this agent over TCP, so nothing measured runs through the
# control socket. AF_UNIX sun_path is capped at 104 bytes on macOS (108 on
# Linux), which a deep repo-relative path can exceed.
LOGPRESS_LOG=info "$BIN" --data "$DATA" run \
  --socket "${TMPDIR:-/tmp}/lp-otlpv-$$.sock" \
  --otlp-listen "tcp:0.0.0.0:$AGENT_PORT" >"$LOG" 2>&1 &
AGENT_PID=$!
for _ in $(seq 1 100); do
  nc -z 127.0.0.1 "$AGENT_PORT" 2>/dev/null && break || sleep 0.1
done

echo "starting the stock collector (otel/opentelemetry-collector-contrib:$OTELCOL_VERSION)" >&2
"${DC[@]}" up -d >/dev/null
for _ in $(seq 1 120); do
  nc -z 127.0.0.1 "$OTLP_HTTP_PORT" 2>/dev/null && break || sleep 0.5
done
sleep 2

N=${N:-500}
echo "sending $N records into the collector" >&2
python3 send.py --port "$OTLP_HTTP_PORT" --count "$N"

# Poll for the count: the collector batches on a 1s timeout and logpress
# fsyncs on its own interval.
for _ in $(seq 1 60); do
  GOT=$("$BIN" --data "$DATA" stats --json 2>/dev/null | python3 -c 'import json,sys;print(json.load(sys.stdin)["events"])')
  [[ "$GOT" -ge "$N" ]] && break
  sleep 1
done

echo >&2
echo "collector log (exporter lines):" >&2
"${DC[@]}" logs collector 2>&1 | grep -iE "error|refused|failed|permanent" | head -10 >&2 || true

echo "logpress received: $GOT of $N" >&2
if [[ "$GOT" -lt "$N" ]]; then
  echo "FAIL: records did not arrive" >&2
  tail -30 "$LOG" >&2
  exit 1
fi

echo >&2; echo "sample of what came back out:" >&2
"$BIN" --data "$DATA" query --since 4000d --limit 3 >&2 2>/dev/null
echo >&2
"$BIN" --data "$DATA" stats --json 2>/dev/null
echo "PASS: a stock collector's gzip-compressed otlphttp export round-tripped" >&2
