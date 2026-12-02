# logpress

A log store for repetitive logs. Most log lines are the same sentence with
different values in it; logpress stores the sentence once and keeps the values
as typed columns. Every line comes back byte for byte.

- Accepts OpenTelemetry logs (OTLP over HTTP or gRPC), so existing exporters work unchanged.
- One binary. No JVM, Kafka, object store or cluster.
- Query by time, severity, service, host, text and trace id, from the CLI, an HTTP API or the desktop app.

## Numbers

Measured on an Azure Standard_E8pds_v5 VM (8 vCPU, arm64) unless noted. The
data is public production logs from [Loghub-2.0](https://github.com/logpai/loghub-2.0).
Every number comes from a results file in `bench/results/` and can be reproduced
with the harnesses in `bench/` ([docs/BENCHMARKS.md](docs/BENCHMARKS.md)).

### Storage

<!-- figure: readme-storage-table -->
| corpus | records | raw | logpress | ratio | vs gzip -6 | vs zstd -3 |
|---|---:|---:|---:|---:|---:|---:|
| Hadoop | 179,993 | 31,887,283 | 1,163,264 | 27.41x | 1.99x | 1.56x |
| OpenStack | 207,632 | 61,407,564 | 3,125,248 | 19.65x | 1.72x | 1.61x |
| HDFS | 11,167,740 | 1,565,682,217 | 72,896,512 | 21.48x | 2.13x | 2.09x |
| Spark | 16,075,117 | 1,629,352,119 | 25,571,328 | 63.72x | 3.69x | 3.88x |
| Thunderbird | 16,601,745 | 2,516,177,713 | 73,269,248 | 34.34x | 2.28x | 1.93x |
| **total** | **44,232,227** | **5,804,506,896** | **176,025,600** | **32.98x** | **2.41x** | **2.27x** |
<!-- /figure -->

Sizes are bytes on disk. The same five corpora in OpenObserve take
1,030,883,203 bytes, 5.9x more. The Spark log in SigNoz (`logs_v2`, ClickHouse
25.5.6, measured on a Mac) takes 337,156,693 bytes, 13.2x more.

Compression depends on the logs. Run `logpress ingest-file` on a day of your
own logs to see your ratio; it takes about a minute.

### Ingest

| | |
|---|---:|
| OTLP from the stock OpenTelemetry JS SDK (JSON, protobuf, gRPC) | 89,000–102,000 events/s |
| `ingest-file`, Spark, 16.1M lines, 2 cores | 205,000 events/s |
| `ingest-file`, the five corpora | 74,000–206,000 events/s |
| Agent memory at 100 / 10k / 50k events/s (Mac) | 6.6 / 18.1 / 66.4 MiB |

An OTLP request returns 200 only after its records are fsynced.

### Queries

Same data, against OpenObserve on the same VM:

| query | OpenObserve | logpress |
|---|---:|---:|
| newest 100 lines in a window | 17.4 ms | 28.3 ms |
| errors only | 23.7 ms | 55.4 ms |
| case-sensitive substring | 347.9 ms | 113.7 ms |
| per-minute histogram | 30.9 ms | 3.2 ms |
| count by severity | 46.4 ms | 3.0 ms |
| count in a window | 25.1 ms | 3.2 ms |

Over 3M events: every line of one trace in 90 ms, a rare substring in 311 ms.

Slow case: searching for a word that is in no line, on logs full of unique
payloads, decodes every block. That takes about 4.4 s over 11.35M lines.

## Install

Releases carry:

- `logpress-<version>-<target>.tar.gz` for Linux (x86_64, aarch64; glibc 2.35+) and macOS (x86_64, arm64), with `logpress.toml.example` and a systemd unit
- the desktop app: `.dmg` for macOS, `.deb` and `.AppImage` for Linux
- `SHA256SUMS`

Builds are not signed. On macOS, allow the app under System Settings > Privacy & Security.

From source (Rust 1.88+, a C compiler):

```sh
cargo build --release
```

A container image builds from the [Dockerfile](Dockerfile).

## Quick start

Try it on a file first. No server needed:

```sh
./target/release/logpress --data ./sample ingest-file crates/codec/tests/data/Apache_2k.log
./target/release/logpress --data ./sample stats
./target/release/logpress --data ./sample query --since 2000-01-01T00:00:00Z --contains error --limit 20
```

`ingest-file` stamps lines from a fixed date (2023-11-14) so the same file
always gives the same bytes. Query such a store with an explicit `--since`, and
keep it out of a running agent's data directory: retention would delete it.

## Running the agent

All network listeners are off by default. Turn them on in `logpress.toml`
(in the working directory, or `/etc/logpress/logpress.toml`):

```toml
[server]
otlp_listen      = "tcp:127.0.0.1:4318"   # OTLP/HTTP, protobuf or JSON
otlp_grpc_listen = "tcp:127.0.0.1:4317"   # OTLP/gRPC
probe_listen     = "tcp:127.0.0.1:9110"   # /healthz, /readyz, /metrics
```

```sh
logpress run                        # one agent per host
logpress query --since 1h --contains error
logpress detect --since 24h         # unusual lines, ranked
logpress query-server               # the query API, read-only, separate process
curl --unix-socket /tmp/logpress-query.sock 'http://localhost/v1/query?since=1h&contains=error'
```

Nothing in front of these ports authenticates requests. Bind them to localhost
or a private network; see [SECURITY.md](SECURITY.md).

Every key is listed at its default in [logpress.toml.example](logpress.toml.example).
Unknown keys are errors.

### Freshness

A line becomes queryable when its block seals. Pick a profile:

```toml
[profile]
name = "balanced"
```

| profile | queryable within | extra storage |
|---|---|---|
| `max-compression` | ~60 s | none |
| `balanced` (default) | ~5 s | 0% above 50k events/s |
| `realtime` | ~1 s | 3–8% above 50k/s, 32% at 10k/s |
| `max-realtime` | ~200 ms | as `realtime`, 20x the fsync rate |

Compaction later merges small blocks; on 3M Spark lines a compacted store is
within 0.2% of a full-block ingest.

### Many hosts

Each host runs an agent that forwards sealed blocks to a collector:

```sh
# on the collector
logpress auth add --data ./logpress-collector-data --label "web tier"   # prints sender_id and secret
logpress collector --listen tcp:0.0.0.0:4317
logpress query --data ./logpress-collector-data --host web-01 --since 1h --contains timeout
```

```toml
# on each host
[forward]
upstream    = "tcp:collector.internal:4317"
sender_id   = "4f2a9c01d7b3e850"
secret_file = "/etc/logpress/forward.secret"
```

Senders authenticate; the link is not encrypted. Use a private network or a
tunnel ([docs/TOPOLOGY.md](docs/TOPOLOGY.md)). If the collector is down, the
agent keeps writing locally and catches up later.

### Node SDK

Optional. OTLP works without it. The SDK sends a template id and typed values
instead of a formatted string, which saves CPU on the agent, not disk.

```js
import { init } from "@logpress/node";
const lp = init({ service: "checkout" });
lp.log.info("user {userId} paid {amountCents} in {ms}ms", { userId, amountCents, ms });
```

## Development

```sh
make check      # compile
make test       # tests (needs cargo-nextest)
make ci         # everything
make client-check
cd sdk/node && npm ci && npm test
```

See [docs/DEVELOPING.md](docs/DEVELOPING.md).

## Docs

- [docs/CONFIGURATION.md](docs/CONFIGURATION.md): every setting
- [docs/QUERY-API.md](docs/QUERY-API.md): the HTTP query API
- [docs/TOPOLOGY.md](docs/TOPOLOGY.md): deployment and sizing
- [docs/BACKUP-AND-RESTORE.md](docs/BACKUP-AND-RESTORE.md): read before you need it; `cp -r` of a running store is not a backup
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md): how it works
- [docs/BENCHMARKS.md](docs/BENCHMARKS.md): reproducing the numbers
- [docs/WIRE.md](docs/WIRE.md): the SDK and forwarding protocol
- [SECURITY.md](SECURITY.md)

## License

The engine and desktop app are AGPL-3.0-only. The Node SDKs in `sdk/` are
Apache-2.0. Loghub test data is CC-BY; see [NOTICE](NOTICE) and
[LICENSING.md](LICENSING.md).
