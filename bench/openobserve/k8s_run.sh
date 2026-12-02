#!/usr/bin/env bash
# Reproduce OpenObserve's own published benchmark with logpress in place of
# Elasticsearch, on two Azure VMs.
#
#   https://github.com/openobserve/o2-vs-elasticsearch-benchmark
#
# Driven from a workstation rather than from either VM, so that neither store's
# box is running the orchestrator while it is being measured. The generator VM
# produces the corpus and feeds OpenObserve over HTTP; the store VM runs
# OpenObserve and then logpress, one at a time, on identical hardware.
#
# Read the ingest-rate numbers this prints with the asymmetry in mind:
# OpenObserve is fed over its HTTP API from another host, logpress reads a local
# file through `ingest-file`. Those are both the bulk path each store actually
# offers, but they are not the same path, and a throughput ratio between them is
# not a like-for-like result. Storage is.
#
# usage: k8s_run.sh <store-ip> <gen-ip> <ssh-key> [stream]
set -euo pipefail

STORE_IP="${1:?store VM public IP}"
GEN_IP="${2:?generator VM public IP}"
KEY="${3:?ssh private key}"
STREAM="${4:-logs_bench}"          # their query set names the stream logs_bench
STORE_PRIV="${STORE_PRIV:-10.0.0.4}"

SSH="ssh -n -i $KEY -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR"
store() { $SSH bench@"$STORE_IP" "$@"; }
gen()   { $SSH bench@"$GEN_IP" "$@"; }

CORPUS=/mnt/bench/gen/k8s-100g.jsonl
OUT=/mnt/bench/logpress/bench/out/oo-k8s.json

say() { echo "[$(date -u +%H:%M:%S)] $*"; }

# --- 1. logpress first, so the fast answer arrives first ------------------
# The corpus is copied to the store VM because ingest-file reads a local file.
# It is the same bytes the generator VM will POST to OpenObserve.
say "copying corpus to the store VM"
gen "cat $CORPUS" | store "cat > /mnt/bench/k8s-100g.jsonl"
# The digests are the guard that the pipe above did not truncate 100 GB, and
# they are the only thing this script writes to the machine it is driven from.
# Both are a couple of lines of text, both are read back by the `cat` below and
# never again, and no measured byte passes through either -- the numbers all
# come off /mnt/bench on the two VMs, whose layout is theirs and not this
# script's to choose. A memory-backed /tmp here cannot move a result.
store "ls -la /mnt/bench/k8s-100g.jsonl; md5sum /mnt/bench/k8s-100g.jsonl" > /tmp/k8s-store-sum.txt  # portability-ok: a digest transcript, not measured bytes
gen "md5sum $CORPUS" > /tmp/k8s-gen-sum.txt  # portability-ok: the other side of the same comparison
say "checksums (must match):"; cat /tmp/k8s-store-sum.txt /tmp/k8s-gen-sum.txt  # portability-ok: reads back the two lines written just above

say "logpress: template pre-flight on a 100k sample"
store "head -100000 /mnt/bench/k8s-100g.jsonl > /mnt/bench/k8s-sample.jsonl && \
       /mnt/bench/logpress/target/release/logpress advise /mnt/bench/k8s-sample.jsonl 2>&1 | tail -20"

say "logpress: ingesting the full corpus"
store "rm -rf /mnt/bench/lp-k8s && \
       /usr/bin/time -v /mnt/bench/logpress/target/release/logpress \
         --data /mnt/bench/lp-k8s ingest-file /mnt/bench/k8s-100g.jsonl --service k8s 2>&1 | tail -25"
store "find /mnt/bench/lp-k8s -type f -printf '%s\n' | awk '{s+=\$1} END {print \"logpress_bytes=\" s}'"

# --- 2. OpenObserve, same corpus, same box --------------------------------
say "OpenObserve: fresh store, bound to the VNet so the generator VM can reach it"
store "cd /mnt/bench/logpress/bench/openobserve && OO_BIND=0.0.0.0 ./down.sh -v || true"
store "cd /mnt/bench/logpress/bench/openobserve && OO_BIND=0.0.0.0 ./up.sh"
store "cd /mnt/bench/logpress/bench/openobserve && \
       find data -type f -printf '%s\n' | awk '{s+=\$1} END {print \"empty_store_bytes=\" s}'"

say "OpenObserve: loading from the generator VM"
gen "cd /mnt/bench/gen && python3 k8s_load.py $CORPUS --stream $STREAM \
       --url http://$STORE_PRIV:35080 --workers 8"

say "OpenObserve: restart, then settle"
store "cd /mnt/bench/logpress/bench/openobserve && \
       docker compose -p logpress-openobserve --env-file .env stop -t 180 && OO_BIND=0.0.0.0 ./up.sh"
store "cd /mnt/bench/logpress && python3 - <<'PY'
import sys, time
sys.path.insert(0, 'bench/openobserve')
import measure
class A:
    poll, stable_polls, settle_max, min_seconds = 30, 5, 7200, 900
print(measure.settle(A, lambda m: print(m, flush=True)))
PY"

say "OpenObserve: final bytes"
store "cd /mnt/bench/logpress/bench/openobserve && \
       find data -type f -printf '%s\n' | awk '{s+=\$1} END {print \"data_dir_bytes=\" s}' && \
       for d in stream/files/default/logs stream/files/default/index stream/files/default/metadata wal db mmdb cache tmp; do \
         printf '%-40s ' \$d; find data/\$d -type f -printf '%s\n' 2>/dev/null | awk '{s+=\$1} END {print s+0}'; done"

say "OpenObserve: row count, so a partial load cannot look like good compression"
store "curl -s -u bench@logpress.local:'Benchmark#2026' -X POST \
  'http://127.0.0.1:35080/api/default/_search?type=logs' -H 'Content-Type: application/json' \
  -d '{\"query\":{\"sql\":\"SELECT count(*) AS n FROM \\\"$STREAM\\\"\",\"start_time\":1600000000000000,\"end_time\":1800000000000000,\"from\":0,\"size\":1}}'"

say "done -- assemble the result into $OUT"
