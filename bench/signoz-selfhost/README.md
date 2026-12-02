# SigNoz self-host — operational-weight comparison stack

This is the *operational weight* side of the head-to-head with SigNoz. It stands
up a real, pinned, single-node SigNoz self-host deployment and measures what it
costs to run: containers, processes, threads, idle RAM and CPU, image bytes,
config lines, and time-to-first-ingest.

Storage/compression is **not** measured here — that is `../signoz-baseline`.

## Provenance: this is SigNoz's own deployment, pinned

SigNoz deprecated `install.sh` and the bundled `deploy/docker-compose.yaml`.
The documented install is now [Foundry](https://signoz.io/docs/install/docker/):
you write a `casting.yaml`, `foundryctl forge` generates the manifests, and
`foundryctl cast` applies them.

`compose.yaml` here **is** the output of `foundryctl forge -f casting.yaml`
(foundryctl `v0.2.17`, 2026-08-18) with the stock all-defaults casting, which is
checked in as `casting.yaml`:

```yaml
apiVersion: v1alpha1
kind: Installation
metadata:
  name: signoz
spec:
  deployment:
    flavor: compose
    mode: docker
```

Everything under `config/` is verbatim generated output — the collector
pipeline, the ClickHouse server config, the ClickHouse Keeper config, the opamp
pointer and the `histogramQuantile` UDF declaration. Nothing in them was tuned
up or down. This is SigNoz at its own defaults.

Four modifications were made to the generated `compose.yaml`, all for
reproducibility and for coexisting safely on a shared machine:

1. Project name is `logpress-signoz`, not `signoz`.
2. Every `:latest` tag is pinned, sourced from `.env.example`.
3. Host ports moved into a verified-free `38xxx` range, bound to `127.0.0.1`.
4. `container_name:`, the network `name:` and the volume `name:` overrides are
   dropped, so Compose namespaces every resource under the project name instead
   of claiming global names like `signoz-network`.

One functional deviation, documented rather than hidden:

- `LOW_CARDINAL_EXCEPTION_GROUPING=false` is set on the ingester. Foundry's
  generated collector config references `${env:LOW_CARDINAL_EXCEPTION_GROUPING}`
  but its generated compose never sets it. The collector does not fail on
  this — it logs `Configuration references unset environment variable` and
  coerces empty to false — so setting it explicitly changes no behaviour, it
  only makes the deployment deterministic. Verified by running the collector
  against the unmodified config with the variable unset.

## Pinned versions

| component | image | version | why this version |
|---|---|---|---|
| SigNoz (UI + query service + opamp server) | `signoz/signoz` | `v0.137.1` | what `:latest` resolved to on 2026-08-18 |
| Ingester + schema migrator | `signoz/signoz-otel-collector` | `v0.144.8` | what `:latest` resolved to on 2026-08-18 |
| Telemetry store | `clickhouse/clickhouse-server` | `25.12.5` | Foundry's default |
| Telemetry keeper | `clickhouse/clickhouse-keeper` | `25.12.5` | Foundry's default |
| Metastore | `postgres` | `16` | Foundry's default |

Two notes on versions:

- **There is no `signoz/signoz-schema-migrator` image any more.** Migrations run
  from the `signoz-otel-collector` image via `migrate bootstrap | sync up |
  async up`. The same image is therefore pulled once and used by two services.
- **ClickHouse is 25.12.5 here, not the 25.5.6 used by `../signoz-baseline`.**
  25.5.6 is what SigNoz's older bundled compose pinned; Foundry's current
  default is 25.12.5. This directory tracks what an operator gets *today*.
  It does not affect the storage baseline, which pins its own version
  deliberately.

## Port map

Everything is remapped out of SigNoz's defaults and bound to loopback. All three
were checked free (`lsof -nP -iTCP:<port> -sTCP:LISTEN`) before being chosen.

| purpose | SigNoz default | here | bind |
|---|---|---|---|
| OTLP gRPC | 4317 | **38317** | `127.0.0.1` |
| OTLP HTTP | 4318 | **38318** | `127.0.0.1` |
| SigNoz UI + API | 8080 | **38080** | `127.0.0.1` |

ClickHouse (8123/9000), ClickHouse Keeper (9181/9234), Postgres (5432), the
collector health check (13133) and pprof (1777) are **not** published to the
host — that matches the generated deployment, which publishes only the three
ports above. Reach them with `docker exec` if you need to.

Ports are defined once, in `.env.example`.

## Running it

```bash
cd bench/signoz-selfhost

./up.sh          # docker compose -p logpress-signoz up -d --wait
./down.sh        # stop + remove containers and network, keep data volumes
./down.sh -v     # also delete this project's four data volumes
```

Both wrappers are hard-scoped to `-p logpress-signoz` plus this directory's
`compose.yaml`. They cannot touch a container, volume, network or image they did
not create; there is no `prune` anywhere in this directory.

### You must create an account before anything can be ingested

This is the single biggest operational surprise in the stack, and it is on the
critical path to the first byte:

SigNoz's collector takes its live pipeline config from the SigNoz server over
opamp. Until an organisation exists, the server answers every agent
registration with `cannot create agent without orgId`, and the collector falls
back to a degraded config in which **all four pipelines are rewired to
`nop` receivers and `nop` exporters**. Ports 4317/4318 are not listening at all
— a connection to them is accepted by the Docker proxy and immediately closed.

So a freshly-`up`'d SigNoz accepts no telemetry whatsoever until somebody
completes first-run signup. `measure_ops.sh` does it over the API:

`measure_ops.sh` generates `BENCH_PASSWORD` per run and exports `BENCH_EMAIL`;
both can be overridden from the environment. Nothing here is a real credential —
the org lives for minutes inside a loopback-only stack whose volumes are then
dropped — but no password is committed either.

```bash
curl -X POST http://127.0.0.1:38080/api/v1/register \
  -H 'Content-Type: application/json' \
  -d '{"name":"bench","orgName":"logpress-bench",
       "email":"'"$BENCH_EMAIL"'","password":"'"$BENCH_PASSWORD"'"}'
```

Roughly 20 s after the org exists, opamp re-registers the agent, the real
pipelines load, and OTLP starts answering 200.

### Verifying ingest by hand

```bash
# OTLP/HTTP logs
curl -X POST http://127.0.0.1:38318/v1/logs -H 'Content-Type: application/json' \
  -d '{"resourceLogs":[{"resource":{"attributes":[{"key":"service.name",
       "value":{"stringValue":"probe"}}]},"scopeLogs":[{"logRecords":[
       {"timeUnixNano":"'"$(date +%s)000000000"'","severityText":"INFO",
        "body":{"stringValue":"hello"}}]}]}]}'

# confirm it landed
docker exec logpress-signoz-signoz-telemetrystore-clickhouse-0-0-1 \
  clickhouse-client -q "SELECT count(), any(body) FROM signoz_logs.logs_v2"
```

## Measuring

```bash
./measure_ops.sh                 # cold start + 60s settle + 60s idle sampling
./measure_ops.sh --no-coldstart  # measure a stack that is already up
./measure_ops.sh --sample-seconds 120 --out ops.json
```

Writes a readable table to stdout and machine-readable JSON to `ops.json`.

What each number means:

- **containers / processes / threads** — running containers, plus the two
  one-shot containers that run to completion and stay in `Exited (0)`. Processes
  are counted with `docker top`; threads are summed from each container's own
  `/proc/*/status`, because ClickHouse is one process and hundreds of threads
  and the process count alone badly understates what is scheduled.
- **idle RAM / CPU** — mean over repeated `docker stats --no-stream` sweeps
  (default: every 5 s for 60 s, after a 60 s settle following startup). Idle
  means no telemetry is being sent; the stack still runs its own internal
  bookkeeping. CPU is reported both as percent-of-one-core (what `docker stats`
  gives) and normalised to the host's core count.
- **image size** — `compressed` is the sum of layer blob sizes in each image's
  registry manifest for this host architecture, i.e. what a `pull` downloads.
  `on_disk` is the unpacked size from the Docker Engine API. Note that with the
  containerd image store, `docker image inspect .Size` reports the *content*
  (compressed) size, not disk usage; the script reads `/images/json` from the
  Engine socket to get the real on-disk bytes and falls back to `image inspect`
  with the source recorded in the JSON.
- **config lines** — non-blank, non-comment lines, split into the file an
  operator actually authors (`casting.yaml`) and the generated configuration
  that must exist on disk for the stack to run.
- **cold start** — wall-clock from `up.sh` to the first OTLP POST returning 200,
  with intermediate marks. Images are pre-pulled; pull time is reported
  separately below.

### Time to first rendered dashboard

**Not measured, deliberately.** Two reasons, both honest rather than convenient:

1. A *rendered* dashboard needs a real browser painting a real page. Nothing in
   this directory drives a browser, so any number would be invented.
2. SigNoz ships **zero** dashboards by default — `GET /api/v2/dashboards` on a
   fresh install returns `{"dashboards":[],"total":0}`. "First dashboard" would
   therefore be measuring how fast a human can author one.

What *is* measured, and reported as `cold_start.probe_row_queryable_ms`, is the
API-level equivalent: the `POST /api/v5/query_range` call that every SigNoz
explorer view and dashboard panel makes, polled until it returns the ingested
row. That is the point at which a view would have data to paint.

## Measured results

Host: Apple Silicon, 12 cores, 11.7 GiB available to Docker (OrbStack), Docker
Engine 29.4.0, containerd image store. Full detail in `ops.json`.

| metric | value |
|---|---|
| containers running | 5 |
| containers incl. completed one-shots | 7 |
| processes in running containers | 11 |
| OS threads in running containers | 829 |
| idle RAM, mean over 60 s | **1016 MB** (min 793 MB, max 1126 MB) |
| idle CPU, mean | **11.7 % of one core** (0.98 % of a 12-core host) |
| image size, compressed | **776 MB** |
| image size, on disk | **3.36 GB** |
| config lines authored (`casting.yaml`) | 8 |
| config lines generated + pinned on disk | 439 |
| cold start → `up.sh` returns | 17.6 s |
| cold start → UI/API health 200 | 17.6 s |
| cold start → org created | 17.8 s |
| cold start → **first OTLP ingest 200** | **38.0 s** |
| cold start → probe row queryable via API | 44.6 s |
| first `docker compose pull` of all 5 images | 75 s (measured once, not part of cold start) |

Idle RAM breaks down as: ClickHouse 683 MB, ClickHouse Keeper 141 MB, ingester
84 MB, SigNoz 78 MB, Postgres 31 MB.

Two caveats on the cold-start figures, both making them **flattering to SigNoz**:

- Images were already pulled. A genuine first install adds the 75 s pull.
- The signup POST fires the instant the API answers healthy. A human clicking
  through the signup screen is strictly slower, so 38.0 s is a lower bound on
  time-to-first-ingest, not a typical one.

## Verified working

- OTLP **HTTP** logs on `38318` → `200` → row present in `signoz_logs.logs_v2`.
- OTLP **HTTP** traces → row present in `signoz_traces.signoz_index_v3`.
- OTLP **HTTP** metrics → row present in `signoz_metrics.samples_v4`.
- OTLP **gRPC** logs on `38317` (via `grpcurl` with the OTLP protos, since the
  collector does not expose gRPC reflection) → row present in
  `signoz_logs.logs_v2`.
- SigNoz API healthy on `38080`, signup, login and `v5/query_range` returning the
  ingested row.
- Schema migrator ran to completion and exited 0.

## Caveats and gotchas hit while building this

- **`docker compose up --wait` returns before the stack can ingest.** The
  ingester has no compose-level healthcheck, so Compose calls it healthy the
  moment the container is running — while it is still blocked in
  `migrate sync check`. Never treat `up.sh` returning as readiness; poll OTLP.
- **The nop-pipeline trap** described above. If OTLP connections are being
  accepted and instantly closed, check
  `docker exec <ingester> cat /var/tmp/collector-config.yaml`: if the pipelines
  read `nop -> nop`, no org exists yet.
- **SigNoz logs a critical security warning on every boot** at its default
  config: `🚨 CRITICAL SECURITY ISSUE: No JWT secret key specified!`
  (`SIGNOZ_TOKENIZER_JWT_SECRET` unset). Foundry's default deployment does not
  set it. Left as-is here because the brief is to measure the default.
- **One service needs the public internet at start-up.**
  `signoz-telemetrystore-clickhouse-user-scripts` downloads the
  `histogram-quantile` binary from GitHub Releases on every fresh volume, and
  ClickHouse will not start until it completes successfully. An air-gapped
  install does not come up.
- **`docker image inspect .Size` lies under the containerd image store** —
  see the image-size note above.
- **The `.env.example` `POSTGRES_VERSION=16` etc. are consumed by Compose
  interpolation**, so `docker compose` must be run from this directory (both
  wrappers `cd` first) and must be given `--env-file`. Compose only auto-loads a
  file literally named `.env`; the tracked file is `.env.example`, so `up.sh`,
  `down.sh` and `measure_ops.sh` all pass `--env-file` explicitly. Copy it to
  `.env` if you want local overrides -- the scripts prefer that copy when it
  exists, and `.gitignore` keeps it out of the repository.

## Files

| file | what it is |
|---|---|
| `casting.yaml` | the Foundry input, all defaults — the only file an operator authors |
| `compose.yaml` | forged from `casting.yaml`, then pinned/renamed/re-ported |
| `.env.example` | every pinned version and host port, in one place; copy to `.env` to override locally |
| `config/` | verbatim `foundryctl forge` output (collector, ClickHouse, Keeper, opamp) |
| `up.sh` / `down.sh` | project-scoped lifecycle wrappers |
| `measure_ops.sh` | the measurement harness |
| `ops.json` | last measurement result |
