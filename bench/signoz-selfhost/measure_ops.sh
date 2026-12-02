#!/usr/bin/env bash
# Measure the operational weight of the SigNoz self-host stack.
#
# Emits a readable table on stdout and machine-readable JSON to --out
# (default ops.json in this directory).
#
# SAFETY: every docker command is either read-only (stats / inspect / manifest)
# or scoped to `-p logpress-signoz` with this directory's compose.yaml. This
# script never prunes and never names a container it did not create.
#
# Usage:
#   ./measure_ops.sh                    full run: cold start + 60s idle sampling
#   ./measure_ops.sh --no-coldstart     measure the stack that is already up
#   ./measure_ops.sh --sample-seconds 120
#   ./measure_ops.sh --keep-volumes     cold start without deleting this
#                                       project's data volumes (warm start)
#   ./measure_ops.sh --out /path/ops.json
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")"

PROJECT=logpress-signoz

# Pinned versions and host ports live in .env.example, which is tracked. Copy
# it to .env to override anything locally; that copy wins when it exists and
# is not committed. Passed explicitly because Compose only auto-loads `.env`.
ENV_FILE=.env.example
[[ -f .env ]] && ENV_FILE=.env

COMPOSE=(docker compose -p "$PROJECT" --env-file "$ENV_FILE" -f compose.yaml)

SAMPLE_SECONDS=60
SAMPLE_INTERVAL=5
SETTLE_SECONDS=60
OUT="ops.json"
DO_COLDSTART=1
DROP_VOLUMES=1

BENCH_EMAIL="${BENCH_EMAIL:-bench@logpress.local}"
# Generated per run rather than committed. This account exists for a few minutes
# inside a loopback-only SigNoz whose volumes are dropped afterwards, so the
# value never mattered -- but a literal password in a tracked file trips every
# secret scanner, and "it is only a benchmark" is exactly the argument that ends
# with a real one committed the same way.
BENCH_PASSWORD="${BENCH_PASSWORD:-Bench-$(LC_ALL=C tr -dc 'A-Za-z0-9' </dev/urandom | head -c 16)}"
BENCH_ORG="logpress-bench"
BENCH_USER="bench"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --sample-seconds) SAMPLE_SECONDS="$2"; shift 2 ;;
    --settle-seconds) SETTLE_SECONDS="$2"; shift 2 ;;
    --out) OUT="$2"; shift 2 ;;
    --no-coldstart) DO_COLDSTART=0; shift ;;
    --keep-volumes) DROP_VOLUMES=0; shift ;;
    -h|--help) sed -n '2,20p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done

# shellcheck disable=SC1091
set -a; source "./$ENV_FILE"; set +a

BASE_UI="http://127.0.0.1:${SIGNOZ_UI_PORT}"
BASE_OTLP="http://127.0.0.1:${OTLP_HTTP_PORT}"

now_ms() { python3 -c 'import time;print(int(time.time()*1000))'; }
now_ns() { python3 -c 'import time;print(int(time.time()*1e9))'; }
say()    { printf '\n\033[1m== %s\033[0m\n' "$*" >&2; }
note()   { printf '   %s\n' "$*" >&2; }

# --------------------------------------------------------------------------
# Probes
# --------------------------------------------------------------------------

# 200 once the collector's OTLP/HTTP receiver is live.
probe_otlp() {
  curl -s -o /dev/null -w '%{http_code}' --max-time 5 \
    -X POST "$BASE_OTLP/v1/logs" \
    -H 'Content-Type: application/json' \
    -d '{"resourceLogs":[]}' 2>/dev/null || echo 000
}

probe_ui_health() {
  curl -s -o /dev/null -w '%{http_code}' --max-time 5 "$BASE_UI/api/v1/health" 2>/dev/null || echo 000
}

# First-run signup. SigNoz refuses to open its OTLP receivers until an org
# exists (the opamp server answers "cannot create agent without orgId" and the
# collector falls back to nop->nop pipelines), so this is on the critical path
# to the first byte ingested, not a convenience.
register_org() {
  curl -s -o /dev/null -w '%{http_code}' --max-time 20 \
    -X POST "$BASE_UI/api/v1/register" \
    -H 'Content-Type: application/json' \
    -d "{\"name\":\"$BENCH_USER\",\"orgName\":\"$BENCH_ORG\",\"email\":\"$BENCH_EMAIL\",\"password\":\"$BENCH_PASSWORD\"}" \
    2>/dev/null || echo 000
}

login_jwt() {
  local org token
  org=$(curl -s --max-time 15 "$BASE_UI/api/v2/sessions/context?email=$BENCH_EMAIL" 2>/dev/null \
        | python3 -c 'import sys,json
try:
    print(json.load(sys.stdin)["data"]["orgs"][0]["id"])
except Exception:
    print("")' )
  [[ -z "$org" ]] && return 1
  token=$(curl -s --max-time 15 -X POST "$BASE_UI/api/v2/sessions/email_password" \
            -H 'Content-Type: application/json' \
            -d "{\"email\":\"$BENCH_EMAIL\",\"password\":\"$BENCH_PASSWORD\",\"orgID\":\"$org\"}" 2>/dev/null \
          | python3 -c 'import sys,json
try:
    d=json.load(sys.stdin)["data"]
    print(d.get("accessToken") or d.get("accessJwt") or "")
except Exception:
    print("")' )
  [[ -z "$token" ]] && return 1
  printf '%s' "$token"
}

send_probe_log() {
  local marker="$1" ts
  ts=$(now_ns)
  curl -s -o /dev/null -w '%{http_code}' --max-time 15 \
    -X POST "$BASE_OTLP/v1/logs" \
    -H 'Content-Type: application/json' \
    -d "{\"resourceLogs\":[{\"resource\":{\"attributes\":[{\"key\":\"service.name\",\"value\":{\"stringValue\":\"$marker\"}}]},\"scopeLogs\":[{\"logRecords\":[{\"timeUnixNano\":\"$ts\",\"severityText\":\"INFO\",\"severityNumber\":9,\"body\":{\"stringValue\":\"$marker probe\"}}]}]}]}" \
    2>/dev/null || echo 000
}

# The v5 query_range endpoint is what every SigNoz explorer view and dashboard
# panel calls. Returning the probe row is the API-level equivalent of a panel
# painting data; it is not a browser render (see README).
query_probe_visible() {
  local jwt="$1" marker="$2" start end
  end=$(now_ms); start=$((end - 900000))
  curl -s --max-time 30 -X POST "$BASE_UI/api/v5/query_range" \
    -H "Authorization: Bearer $jwt" -H 'Content-Type: application/json' \
    -d "{\"schemaVersion\":\"v1\",\"start\":$start,\"end\":$end,\"requestType\":\"raw\",\"compositeQuery\":{\"queries\":[{\"type\":\"builder_query\",\"spec\":{\"name\":\"A\",\"signal\":\"logs\",\"disabled\":false,\"limit\":10}}]}}" \
    2>/dev/null \
  | python3 -c "import sys,json
try:
    d=json.load(sys.stdin)
    rows=d['data']['data']['results'][0]['rows']
    print('yes' if any('$marker' in json.dumps(r) for r in rows) else 'no')
except Exception:
    print('no')"
}

# --------------------------------------------------------------------------
# Cold start
# --------------------------------------------------------------------------

COLD_T0=""; T_UP_RETURNED=""; T_UI_HEALTHY=""; T_ORG=""; T_OTLP=""; T_QUERY=""
COLDSTART_MODE="not measured"

if [[ "$DO_COLDSTART" == "1" ]]; then
  say "cold start"
  if [[ "$DROP_VOLUMES" == "1" ]]; then
    COLDSTART_MODE="cold (images pre-pulled, project volumes deleted)"
    ./down.sh --volumes >/dev/null 2>&1 || true
  else
    COLDSTART_MODE="warm (images pre-pulled, project volumes reused)"
    ./down.sh >/dev/null 2>&1 || true
  fi

  MARKER="logpress-coldstart-$(date +%s)"
  COLD_T0=$(now_ms)
  note "t0 -> up.sh"
  ./up.sh >/dev/null 2>&1 || true
  T_UP_RETURNED=$(now_ms)
  note "up.sh returned after $(( (T_UP_RETURNED - COLD_T0) ))ms"

  # SigNoz API up
  for _ in $(seq 1 120); do
    [[ "$(probe_ui_health)" == "200" ]] && { T_UI_HEALTHY=$(now_ms); break; }
    sleep 2
  done
  note "UI/API health 200 after $(( (${T_UI_HEALTHY:-0} - COLD_T0) ))ms"

  # First-run signup (mandatory before OTLP opens)
  for _ in $(seq 1 60); do
    code=$(register_org)
    if [[ "$code" == "200" || "$code" == "201" || "$code" == "409" ]]; then
      T_ORG=$(now_ms); break
    fi
    sleep 2
  done
  note "org created after $(( (${T_ORG:-0} - COLD_T0) ))ms"

  # First OTLP 200
  for _ in $(seq 1 180); do
    [[ "$(probe_otlp)" == "200" ]] && { T_OTLP=$(now_ms); break; }
    sleep 2
  done
  note "first OTLP 200 after $(( (${T_OTLP:-0} - COLD_T0) ))ms"

  # First query-visible row (dashboard-backing API)
  if [[ -n "$T_OTLP" ]]; then
    send_probe_log "$MARKER" >/dev/null
    JWT=$(login_jwt || true)
    if [[ -n "${JWT:-}" ]]; then
      for _ in $(seq 1 60); do
        [[ "$(query_probe_visible "$JWT" "$MARKER")" == "yes" ]] && { T_QUERY=$(now_ms); break; }
        send_probe_log "$MARKER" >/dev/null
        sleep 3
      done
    fi
  fi
  note "probe row queryable after $(( (${T_QUERY:-0} - COLD_T0) ))ms"
else
  say "cold start skipped (--no-coldstart)"
fi

# --------------------------------------------------------------------------
# Settle, then sample idle RAM / CPU
# --------------------------------------------------------------------------

say "settling ${SETTLE_SECONDS}s before idle sampling"
sleep "$SETTLE_SECONDS"

CIDS=(); while IFS= read -r l; do [[ -n "$l" ]] && CIDS+=("$l"); done < <("${COMPOSE[@]}" ps -q)
CIDS_ALL=(); while IFS= read -r l; do [[ -n "$l" ]] && CIDS_ALL+=("$l"); done < <("${COMPOSE[@]}" ps -aq)

say "sampling idle RAM/CPU for ${SAMPLE_SECONDS}s (every ${SAMPLE_INTERVAL}s)"
SAMPLE_FILE=$(mktemp)
trap 'rm -f "$SAMPLE_FILE"' EXIT

samples=0
deadline=$(( $(date +%s) + SAMPLE_SECONDS ))
while [[ $(date +%s) -lt $deadline ]]; do
  docker stats --no-stream --no-trunc \
    --format '{{.Name}}\t{{.CPUPerc}}\t{{.MemUsage}}' "${CIDS[@]}" \
    | sed "s/^/$samples\t/" >> "$SAMPLE_FILE" 2>/dev/null || true
  samples=$((samples + 1))
  sleep "$SAMPLE_INTERVAL"
done
note "collected $samples docker-stats sweeps"

# --------------------------------------------------------------------------
# Static facts: containers, processes, images, config lines
# --------------------------------------------------------------------------

say "collecting container / process / image facts"

CONTAINERS_RUNNING=${#CIDS[@]}
CONTAINERS_TOTAL=${#CIDS_ALL[@]}

PROC_FILE=$(mktemp); trap 'rm -f "$SAMPLE_FILE" "$PROC_FILE"' EXIT
for cid in "${CIDS[@]}"; do
  name=$(docker inspect --format '{{.Name}}' "$cid" | sed 's|^/||')
  n=$(docker top "$cid" -eo pid 2>/dev/null | tail -n +2 | grep -c . || echo 0)
  # Threads, read straight out of the container's own /proc. ClickHouse in
  # particular is one process and hundreds of threads, so the process count
  # alone understates what is actually scheduled.
  t=$(docker exec "$cid" sh -c 'awk "/^Threads:/ {s+=\$2} END {print s+0}" /proc/[0-9]*/status' 2>/dev/null || echo "")
  printf '%s\t%s\t%s\n' "$name" "$n" "${t:-0}" >> "$PROC_FILE"
done

IMG_FILE=$(mktemp); trap 'rm -f "$SAMPLE_FILE" "$PROC_FILE" "$IMG_FILE"' EXIT
"${COMPOSE[@]}" config --images | sort -u > "$IMG_FILE.refs"
trap 'rm -f "$SAMPLE_FILE" "$PROC_FILE" "$IMG_FILE" "$IMG_FILE.refs"' EXIT

HOST_ARCH=$(docker version --format '{{.Server.Arch}}') \
IMG_REFS="$IMG_FILE.refs" IMG_OUT="$IMG_FILE" python3 - <<'PY'
import json, os, subprocess

arch = os.environ['HOST_ARCH']
refs = [l.strip() for l in open(os.environ['IMG_REFS']) if l.strip()]

def run(*a):
    p = subprocess.run(a, capture_output=True, text=True)
    return p.stdout if p.returncode == 0 else ''

# On-disk size. With the containerd image store `docker image inspect .Size`
# reports the *content* (compressed) size, not disk usage, so read the exact
# byte count from the Engine API instead and only fall back to inspect.
api = {}
for sock in ('/var/run/docker.sock', os.path.expanduser('~/.orbstack/run/docker.sock')):
    if not os.path.exists(sock):
        continue
    out = run('curl', '-s', '--unix-socket', sock, 'http://localhost/images/json')
    try:
        for i in json.loads(out):
            for t in (i.get('RepoTags') or []):
                api[t] = int(i.get('Size') or 0)
    except Exception:
        continue
    if api:
        break

def compressed(ref):
    out = run('docker', 'manifest', 'inspect', '--verbose', ref)
    if not out:
        return 0
    try:
        d = json.loads(out)
    except Exception:
        return 0
    if isinstance(d, dict):
        d = [d]
    for m in d:
        p = (m.get('Descriptor') or {}).get('platform') or {}
        if p.get('architecture') == arch and p.get('os') == 'linux':
            man = m.get('SchemaV2Manifest') or m.get('OCIManifest') or {}
            return sum(l.get('size', 0) for l in man.get('layers', []))
    return 0

with open(os.environ['IMG_OUT'], 'w') as fh:
    for ref in refs:
        iid = run('docker', 'image', 'inspect', ref, '--format', '{{.Id}}').strip()
        ondisk = api.get(ref)
        src = 'engine-api'
        if ondisk is None:
            ondisk = int(run('docker', 'image', 'inspect', ref,
                             '--format', '{{.Size}}').strip() or 0)
            src = 'image-inspect-fallback'
        fh.write(f'{ref}\t{iid}\t{ondisk}\t{compressed(ref)}\t{src}\n')
PY

# Config lines: non-empty, non-comment lines the operator must have on disk.
CFG_FILE=$(mktemp); trap 'rm -f "$SAMPLE_FILE" "$PROC_FILE" "$IMG_FILE" "$CFG_FILE"' EXIT
for f in compose.yaml "$ENV_FILE" casting.yaml \
         config/ingester/ingester.yaml config/ingester/opamp.yaml \
         config/telemetrykeeper/clickhousekeeper/keeper-0.yaml \
         config/telemetrystore/clickhouse/config-0-0.yaml \
         config/telemetrystore/clickhouse/functions.yaml; do
  [[ -f "$f" ]] || continue
  n=$(grep -cve '^[[:space:]]*$' -e '^[[:space:]]*#' "$f" || true)
  printf '%s\t%s\n' "$f" "$n" >> "$CFG_FILE"
done

# --------------------------------------------------------------------------
# Render
# --------------------------------------------------------------------------

export SAMPLE_FILE PROC_FILE IMG_FILE CFG_FILE OUT
export COLD_T0 T_UP_RETURNED T_UI_HEALTHY T_ORG T_OTLP T_QUERY COLDSTART_MODE
export CONTAINERS_RUNNING CONTAINERS_TOTAL SAMPLE_SECONDS SAMPLE_INTERVAL SETTLE_SECONDS
export SIGNOZ_VERSION SIGNOZ_OTEL_COLLECTOR_VERSION CLICKHOUSE_VERSION \
       CLICKHOUSE_KEEPER_VERSION POSTGRES_VERSION \
       OTLP_GRPC_PORT OTLP_HTTP_PORT SIGNOZ_UI_PORT

python3 - <<'PY'
import json, os, re, subprocess, sys, datetime

def env(k, d=""): return os.environ.get(k, d) or d

def parse_bytes(s):
    m = re.match(r'^([0-9.]+)\s*([KMGT]?i?B)$', s.strip(), re.I)
    if not m: return 0.0
    v = float(m.group(1)); u = m.group(2).lower()
    mult = {'b':1,'kib':1024,'mib':1024**2,'gib':1024**3,'tib':1024**4,
            'kb':1000,'mb':1000**2,'gb':1000**3,'tb':1000**4}
    return v * mult.get(u, 1)

# ---- samples ----
per_sweep = {}          # sweep -> {name: (cpu, mem)}
for line in open(env('SAMPLE_FILE')):
    parts = line.rstrip('\n').split('\t')
    if len(parts) < 4: continue
    sweep, name, cpu, mem = parts[0], parts[1], parts[2], parts[3]
    cpu = float(cpu.strip().rstrip('%') or 0)
    mem = parse_bytes(mem.split('/')[0])
    per_sweep.setdefault(sweep, {})[name] = (cpu, mem)

sweeps = sorted(per_sweep)
totals_cpu = [sum(v[0] for v in per_sweep[s].values()) for s in sweeps]
totals_mem = [sum(v[1] for v in per_sweep[s].values()) for s in sweeps]

def mean(xs): return sum(xs)/len(xs) if xs else 0.0

per_container = {}
for s in sweeps:
    for name, (c, m) in per_sweep[s].items():
        per_container.setdefault(name, {'cpu': [], 'mem': []})
        per_container[name]['cpu'].append(c)
        per_container[name]['mem'].append(m)

ncpu = int(subprocess.run(['docker','info','--format','{{.NCPU}}'],
                          capture_output=True, text=True).stdout.strip() or 1)

# ---- processes / threads ----
procs, threads = {}, {}
for line in open(env('PROC_FILE')):
    n, c, t = line.rstrip('\n').split('\t')
    procs[n] = int(c or 0)
    threads[n] = int(t or 0)

# ---- images ----
images, seen_ids = [], set()
ondisk_total = compressed_total = 0
size_source = 'unknown'
for line in open(env('IMG_FILE')):
    ref, iid, ondisk, comp, src = line.rstrip('\n').split('\t')
    ondisk, comp = int(ondisk or 0), int(comp or 0)
    size_source = src
    dup = iid in seen_ids
    seen_ids.add(iid)
    images.append({'image': ref, 'on_disk_bytes': ondisk,
                   'compressed_bytes': comp, 'counted': not dup})
    if not dup:
        ondisk_total += ondisk
        compressed_total += comp

# ---- config ----
cfg, cfg_total = [], 0
for line in open(env('CFG_FILE')):
    f, n = line.rstrip('\n').split('\t')
    cfg.append({'file': f, 'lines': int(n)})
    cfg_total += int(n)
authored = next((c['lines'] for c in cfg if c['file'] == 'casting.yaml'), 0)
# casting.yaml is the operator-authored input; everything else is generated
# from it by `foundryctl forge`. Both numbers are reported.
generated_total = cfg_total - authored

# ---- cold start ----
def ms(a, b):
    if not a or not b: return None
    return int(b) - int(a)

t0 = env('COLD_T0')
cold = {
    'mode': env('COLDSTART_MODE'),
    'up_sh_returned_ms':        ms(t0, env('T_UP_RETURNED')),
    'ui_api_health_200_ms':     ms(t0, env('T_UI_HEALTHY')),
    'org_created_ms':           ms(t0, env('T_ORG')),
    'first_otlp_200_ms':        ms(t0, env('T_OTLP')),
    'probe_row_queryable_ms':   ms(t0, env('T_QUERY')),
    'note': ('Measured with images already present locally. Image pull is '
             'excluded and reported separately in README.md.'),
}

result = {
    'measured_at': datetime.datetime.now(datetime.timezone.utc).isoformat(),
    'stack': 'signoz-selfhost',
    'compose_project': 'logpress-signoz',
    'host': {'ncpu': ncpu,
             'arch': subprocess.run(['docker','version','--format','{{.Server.Arch}}'],
                                    capture_output=True, text=True).stdout.strip()},
    'versions': {
        'signoz': env('SIGNOZ_VERSION'),
        'signoz_otel_collector': env('SIGNOZ_OTEL_COLLECTOR_VERSION'),
        'clickhouse_server': env('CLICKHOUSE_VERSION'),
        'clickhouse_keeper': env('CLICKHOUSE_KEEPER_VERSION'),
        'postgres': env('POSTGRES_VERSION'),
    },
    'ports': {
        'otlp_grpc': int(env('OTLP_GRPC_PORT', '0')),
        'otlp_http': int(env('OTLP_HTTP_PORT', '0')),
        'ui_http':   int(env('SIGNOZ_UI_PORT', '0')),
    },
    'containers': {
        'running': int(env('CONTAINERS_RUNNING', '0')),
        'total_including_completed_oneshots': int(env('CONTAINERS_TOTAL', '0')),
    },
    'processes': {
        'total_in_running_containers': sum(procs.values()),
        'per_container': procs,
    },
    'threads': {
        'total_in_running_containers': sum(threads.values()),
        'per_container': threads,
    },
    'idle': {
        'sampling': {'settle_seconds': int(env('SETTLE_SECONDS', '0')),
                     'window_seconds': int(env('SAMPLE_SECONDS', '0')),
                     'interval_seconds': int(env('SAMPLE_INTERVAL', '0')),
                     'sweeps': len(sweeps)},
        'ram_bytes_mean':  int(mean(totals_mem)),
        'ram_bytes_min':   int(min(totals_mem)) if totals_mem else 0,
        'ram_bytes_max':   int(max(totals_mem)) if totals_mem else 0,
        'cpu_percent_of_one_core_mean': round(mean(totals_cpu), 2),
        'cpu_percent_of_host_mean':     round(mean(totals_cpu)/ncpu, 3),
        'per_container': {
            n: {'ram_bytes_mean': int(mean(v['mem'])),
                'cpu_percent_of_one_core_mean': round(mean(v['cpu']), 2)}
            for n, v in sorted(per_container.items())
        },
    },
    'images': {
        'unique_images': len(seen_ids),
        'on_disk_bytes_total': ondisk_total,
        'compressed_bytes_total': compressed_total,
        'on_disk_size_source': size_source,
        'detail': images,
        'note': ('compressed = sum of layer blob sizes in the registry manifest '
                 'for this host arch (what a pull downloads); on_disk = '
                 'unpacked size reported by the Docker Engine API.'),
    },
    'config_lines': {
        'operator_authored_casting_yaml': authored,
        'generated_and_pinned_on_disk': generated_total,
        'total': cfg_total,
        'detail': cfg,
        'note': ('Non-blank, non-comment lines. casting.yaml is the file a '
                 'SigNoz operator writes; foundryctl forge generates the rest, '
                 'which must still exist on disk for the stack to run.'),
    },
    'cold_start': cold,
    'time_to_first_rendered_dashboard': {
        'browser_render_ms': None,
        'measured': False,
        'reason': ('Not scripted. A rendered dashboard requires a browser and a '
                   'user-authored dashboard; SigNoz ships no dashboard by '
                   'default. cold_start.probe_row_queryable_ms is the '
                   'API-level proxy: the v5/query_range call that every '
                   'explorer view and dashboard panel makes, returning the '
                   'ingested row.'),
    },
}

with open(env('OUT', 'ops.json'), 'w') as fh:
    json.dump(result, fh, indent=2)
    fh.write('\n')

# ---- table ----
def mb(b): return f'{b/1e6:.1f} MB'
def gb(b): return f'{b/1e9:.2f} GB'
def sec(v): return '—' if v is None else f'{v/1000:.1f} s'

W = 46
print()
print('SigNoz self-host — operational weight')
print('=' * 72)
print(f"{'measured at':<{W}} {result['measured_at']}")
print(f"{'host':<{W}} {ncpu} cores, {result['host']['arch']}")
print('-' * 72)
print(f"{'containers running':<{W}} {result['containers']['running']}")
print(f"{'containers incl. completed one-shots':<{W}} "
      f"{result['containers']['total_including_completed_oneshots']}")
print(f"{'processes in running containers':<{W}} "
      f"{result['processes']['total_in_running_containers']}")
print(f"{'OS threads in running containers':<{W}} "
      f"{result['threads']['total_in_running_containers']}")
print('-' * 72)
i = result['idle']
print(f"{'idle RAM (mean over window)':<{W}} {mb(i['ram_bytes_mean'])}")
print(f"{'idle RAM (min / max)':<{W}} {mb(i['ram_bytes_min'])} / {mb(i['ram_bytes_max'])}")
print(f"{'idle CPU (% of one core)':<{W}} {i['cpu_percent_of_one_core_mean']}%")
print(f"{'idle CPU (% of host, ' + str(ncpu) + ' cores)':<{W}} {i['cpu_percent_of_host_mean']}%")
print(f"{'sampling':<{W}} {i['sampling']['sweeps']} sweeps over "
      f"{i['sampling']['window_seconds']}s after {i['sampling']['settle_seconds']}s settle")
print('-' * 72)
im = result['images']
print(f"{'unique images':<{W}} {im['unique_images']}")
print(f"{'image size, on disk':<{W}} {gb(im['on_disk_bytes_total'])}")
print(f"{'image size, compressed (registry)':<{W}} {gb(im['compressed_bytes_total'])}")
print('-' * 72)
cl = result['config_lines']
print(f"{'config lines authored (casting.yaml)':<{W}} {cl['operator_authored_casting_yaml']}")
print(f"{'config lines generated + pinned on disk':<{W}} {cl['generated_and_pinned_on_disk']}")
print(f"{'config lines total':<{W}} {cl['total']}")
print('-' * 72)
c = result['cold_start']
print(f"{'cold start mode':<{W}} {c['mode']}")
print(f"{'  up.sh returned':<{W}} {sec(c['up_sh_returned_ms'])}")
print(f"{'  UI/API health 200':<{W}} {sec(c['ui_api_health_200_ms'])}")
print(f"{'  org created (required before OTLP)':<{W}} {sec(c['org_created_ms'])}")
print(f"{'  first OTLP ingest -> 200':<{W}} {sec(c['first_otlp_200_ms'])}")
print(f"{'  probe row queryable via API':<{W}} {sec(c['probe_row_queryable_ms'])}")
print('-' * 72)
print(f"{'time to first rendered dashboard':<{W}} not measured (see ops.json)")
print('=' * 72)
print(f"JSON written to {env('OUT','ops.json')}")
PY
