# Configuration

Everything logpress can be tuned with, what it does, what it defaults to, and —
where one exists — the measurement that decided the default.

`logpress.toml.example` at the repository root is the same set of knobs as a
copy-and-edit file. This document is the reference.

## Where settings come from

### Discovery

The first of these that exists is used; the rest are not consulted.

1. `--config <path>` — must exist. A `--config` pointing at a missing file is an
   error, not a fallback, because the alternative is running on defaults while
   believing you are running on the file.
2. `./logpress.toml`
3. `/etc/logpress/logpress.toml`
4. No file at all: every setting takes its built-in default.

A file that is found but does not parse — bad TOML, an unknown key, a value of
the wrong type, or a value outside its valid range — stops the agent before it
opens the store. The message names the file, the key and the line.

```
$ logpress stats
Error: /etc/logpress/logpress.toml: bad configuration key `zstd_levl`

TOML parse error at line 3, column 1
  |
3 | zstd_levl = 3
  | ^^^^^^^^^
unknown field `zstd_levl`, expected one of `block_events`, `zstd_level`, …
```

Unknown keys are rejected rather than ignored (`deny_unknown_fields` on every
section). A misspelled key that silently left a setting at its default is the
exact failure this file exists to prevent.

### Upper bounds, and why some of them depend on your machine

Several settings here are a count multiplied by a per-unit cost, which makes a
large value a memory request rather than a preference. `block_events` is the
clearest: it is events per open block, an open block costs roughly 200 bytes an
event, and `block_events = 100000000` used to parse, validate, and be killed on
the first seal. Those settings now have ceilings, and the error shows its
working:

```
storage.block_events = 100,000,000 asks for 18.6 GiB of one open block, and no
single setting may ask for more than 6.0 GiB — a quarter of this machine's
24.0 GiB of memory. The largest value that fits here is 32,212,254.
```

**The ceiling comes from the host, so the same file can be valid on one machine
and refused on another.** That is unusual enough to say out loud, and it is the
check working rather than a bug: there is no number that is right everywhere —
20 million events a block is fine on a 256 GB server and fatal on a 2 GB VM —
and being told at startup beats an OOM kill at the first seal. Where the machine
will not say what it has, 4 GiB is assumed; even that only refuses values around
twenty times the defaults.

The share is a quarter of physical memory, per setting. The agent is one process
on a host with other work, SQLite wants page cache it does not allocate itself,
and each bounded setting is one allocation among several. Settings are checked
one at a time and not summed: an open block, a compaction pass and a burst of
queued frames are three different moments, and adding them up would refuse
working configurations to catch a case the check cannot see anyway.

Bounded this way: `storage.block_events`, `compaction.max_blocks_per_pass`,
`ingest.max_queued_bytes`, `ingest.max_connections`, `ingest.promote_max_seen`,
`ingest.span_id_traces`, `forward.max_queued_bytes`, `query.max_connections` and
`capture.trace_context_hold_lines`. Two more have ceilings that are not about
memory: `query.max_concurrent` is capped where a semaphore would panic rather
than refuse, and `query.result_cache_max_bytes` is refused above
`retention.max_disk_bytes`, since the cache is not stored data and the disk
limit does not bound it.

One caveat. The figure read is *physical* memory, not a cgroup or `ulimit`
limit, so a container with 512 MB on a 64 GB host sees 64 GB and gets ceilings
that are correspondingly too generous. That is the direction to be wrong in:
these bounds exist to catch the value that is absurd on any machine, and one
that read a container limit wrongly would refuse configurations that work.

### Precedence

For any one setting, highest first:

| | source | example |
|---|---|---|
| 1 | command-line flag | `--data /var/lib/logpress` |
| 2 | environment variable | `LOGPRESS_DATA=/var/lib/logpress` |
| 3 | `logpress.toml` | `data_dir = "/var/lib/logpress"` |
| 4 | built-in default | `./logpress-data` |

The environment sits **above** the file deliberately. Environment variables were
the only way to tune logpress before the file existed, so a systemd unit that
sets `LOGPRESS_BLOCK_EVENTS` keeps winning over a `logpress.toml` someone later
drops next to the binary. Nothing that worked before this file existed stops
working because of it.

Only settings with a `LOGPRESS_*` name in the tables below can be set from the
environment. Everything else is file-only. An environment variable that is set
but cannot be parsed (`LOGPRESS_ZSTD_LEVEL=maximum`) is an error; it used to
fall silently back to the default.

Resolution happens once, at startup, in `crates/config/src/`.

---

## `[profile]`

A named starting point for the one tradeoff that has no universally right
answer. A profile is a **base layer**: applied underneath this file's own keys,
so `profile = "realtime"` plus an explicit `block_max_age_ms` uses the profile
for everything else and your value for that one setting. Env vars and flags
still beat both.

```bash
logpress profile            # list
logpress profile realtime   # show exactly what it sets
```

| profile | `block_max_age_ms` | `fsync_interval_ms` | queryable within |
|---|---:|---:|---|
| `max-compression` | 60000 | 200 | ~60s |
| `balanced` *(default)* | 5000 | 100 | ~5s |
| `realtime` | 1000 | 10 | ~1s |
| `max-realtime` | 200 | 5 | ~200ms |

Every profile leaves `block_events` at 262,144. That is not laziness — it is the
measured optimum on real logs, beating 524,288 at 1.57 against 1.59 bytes/event
([`realtime-profiles.json`](../bench/results/realtime-profiles.json)). Raising it
buys nothing and lowering it costs compression without improving freshness,
because the age trigger is what controls freshness below the count threshold.

### Why this dial exists

**A log line is not queryable until its block seals.** Durability and visibility
are separate clocks: a client is ACKed once its batch is fsynced, typically
within `fsync_interval_ms`, and still cannot *see* that line until the block
containing it seals. So freshness and compression are the same setting.

### What it costs, measured

Bytes/event on 3,000,000 lines of Loghub-2.0 Spark:

| events/sec | 5s blocks | 1s blocks | penalty |
|---:|---:|---:|---:|
| 100 | 7.54 | 11.29 | +50% |
| 1,000 | 2.43 | 4.70 | +93% |
| 10,000 | 1.69 | 2.07 | +22% |
| 50,000 | 1.57 | 1.69 | +8% |
| 100,000 | 1.57 | 1.61 | +3% |
| 262,144+ | 1.57 | 1.57 | 0% |

Two things follow, and neither is obvious:

- **Realtime is nearly free for a busy service and expensive for a quiet one.**
  Above ~262,144 events/sec the count trigger fires inside a second regardless,
  so the setting is inert. That is why `realtime` is not the default despite
  costing 3% at 100,000 events/sec.
- **The default is itself wrong for very quiet services.** At 100 events/sec,
  `balanced` stores 7.54 bytes/event where 1.57 is achievable. If a service logs
  a little and nobody is watching a live tail, `max-compression` is strictly
  better. This is the case `max-compression` exists for.

One caveat carried from the measurement: it is one corpus. Spark has 491
templates across 16M lines; a corpus with far more templates per block amortises
block overhead differently. The direction is structural — fewer events per block
means less to amortise the block dictionary over and shorter columns for zstd —
but the magnitudes are Spark's.

## `[server]`

| key | default | env | flag |
|---|---|---|---|
| `socket` | `/tmp/logpress.sock` | `LOGPRESS_SOCKET`, `LOGPRESS_COLLECTOR_LISTEN` | `--socket` (on `run`), `--listen` (on `collector`) |
| `data_dir` | `./logpress-data` | `LOGPRESS_DATA` | `--data` |
| `otlp_listen` | *(off)* | `LOGPRESS_OTLP_LISTEN` | `--otlp-listen` (on `run` and `collector`) |
| `otlp_grpc_listen` | *(off)* | `LOGPRESS_OTLP_GRPC_LISTEN` | `--otlp-grpc-listen` (on `run` and `collector`) |
| `probe_listen` | *(off)* | `LOGPRESS_PROBE_LISTEN` | `--probe-listen` (on `run` and `collector`) |

**`socket`** — where the server accepts connections. One agent per host serves
every process on it, so the path does not vary by service; the service name
arrives in the client's HELLO instead.

The value is parsed through the endpoint grammar in `transport::Endpoint`, so
three forms work:

| form | meaning |
|---|---|
| `/tmp/logpress.sock` | a Unix socket, which is what a bare path has always meant |
| `unix:/run/logpress/agent.sock` | the same, said explicitly |
| `tcp:0.0.0.0:4317` | a TCP listener — what a collector wants, since it receives from other machines |

A `tcp:` endpoint must carry a port: `tcp:collector.internal` is refused rather
than given a default nobody has defined.

**A `tcp:` listener serves two kinds of peer with two different answers.** A
forwarder must authenticate, and the agent refuses to bind a `tcp:` address at
all until at least one credential exists — with none, every forwarder would be
turned away while the open port said otherwise. An **SDK client** is refused
outright: `LOG_BATCH` and the two registration frames ahead of it are rejected on
a network endpoint and the connection is closed, because nothing an SDK sends can
prove where it came from. Point an SDK at the agent on its own host and forward
from there. Nothing on either path is encrypted, and the agent logs a warning
naming the endpoint when it binds one. Keep the address on a link only your own
machines can reach: [`TOPOLOGY.md`](TOPOLOGY.md#encrypting-the-hop) is the worked
configuration for that, and `SECURITY.md` is the position it comes from.

**`data_dir`** — holds `meta.db` (templates, attribute keys, the database-wide
string dictionary, trained zstd dictionaries, and the instance's own identity)
and one `logs-YYYYMMDD.db` per day. Retention is deleting a day file, which is
why blocks live in per-day files rather than in one table.

The directory is held under an exclusive `flock` for as long as a writer is
open. Two writers on one directory corrupt the SQLite WAL and race each other,
and nothing used to detect it; now the second to start fails with an error that
names the directory. `logpress stats` and `logpress query` open read-only and
are unaffected.

**`otlp_listen`** — a second listener speaking **OTLP/HTTP**, so an existing
OpenTelemetry pipeline can point at logpress with nothing else changed. Off
unless set.

```toml
[server]
otlp_listen = "tcp:0.0.0.0:4318"
```

It takes the same endpoint grammar as `socket`, so `unix:` and `memory:` work
too — which is how the tests run it without picking a port.

The surface is one route:

| | |
|---|---|
| route | `POST /v1/logs` |
| body | `application/x-protobuf` (`ExportLogsServiceRequest`) |
| compression | `Content-Encoding: gzip`, which is what the OTel Collector's `otlphttp` exporter sends by default |
| framing | `Content-Length` or `Transfer-Encoding: chunked` |
| response | `200` with `ExportLogsServiceResponse`; `partial_success` only when records were refused |

**`application/json` is supported**, and it is not an edge case:
`@opentelemetry/exporter-logs-otlp-http` — the package every Node guide names —
sends JSON, chunked, with no `Content-Length` and no gzip. `-proto` is the one
you have to know to ask for. Measured on 500,000 real lines, JSON and protobuf
store within 10 bytes of each other; protobuf ingests about 9% faster
(`bench/results/otlp-node-sdk.json`).

Errors follow OTLP's retryable/non-retryable split, which the SDK's own
protocol never had a way to express: `400` for a body that can never parse,
`415` for a media type we do not speak, `413` over 16 MiB, and `503` with
`Retry-After` when the ingest queue is full or the writer has stopped — so an
exporter backs off and keeps its batch rather than discarding it.

**A `200` means fsynced, not queued.** The response is held until the batch is
durable, which costs up to one `ingest.fsync_interval_ms` (100 ms by default)
and is nothing against an exporter that batches on a multi-second schedule. It
is the same rule the agent already applies to forwarded blocks, where
`Writer::admit_block` refuses to acknowledge before fsync because doing so
"would promise durability a crash could take back".

**There is no authentication on this listener at all** — not even the
forwarding path's, since OTLP carries nowhere to put a credential this agent
would recognise. An OTLP listener is TCP by definition, so the agent logs a
warning naming the endpoint at startup unless it is on loopback, and whatever
restricts reach to the port is the entire access control rather than a layer
over one. See `SECURITY.md`,
and [`TOPOLOGY.md`](TOPOLOGY.md#encrypting-the-hop) for the tunnel and proxy
recipes.

**`probe_listen`** — `/healthz`, `/readyz` and `/metrics` for **this agent**.
Off unless set.

```toml
[server]
probe_listen = "tcp:127.0.0.1:9110"
```

| route | 200 | 503 |
|---|---|---|
| `/healthz` | `alive` | the writer has not answered for 30s |
| `/readyz` | `ready` | the writer is behind its queue, or the store is refusing writes |
| `/metrics` | Prometheus exposition | — |

`/metrics` carries six series and no store figures:

| series | |
|---|---|
| `logpress_build_info` | the version, as a label |
| `logpress_agent_uptime_seconds` | how long this agent has been running |
| `logpress_writer_progress_total` | round trips completed through the writer's queue. **Alert on the rate, not the value** — flat is the outage |
| `logpress_writer_progress_age_seconds` | since the writer last answered |
| `logpress_writer_roundtrip_seconds` | the writer's queue latency; rises before the agent stops accepting |
| `logpress_writer_store_stalled` | set while the store is refusing writes and nothing is being made durable |
| `logpress_data_dir_free_bytes` | space left on the filesystem holding `data_dir`, absent rather than zero when the syscall fails |

**The last two are not the same signal and one is not a substitute for the
other.** Free space is a leading indicator: it says the disk is filling, not
that anything has been refused, and a quota, a read-only remount or a
permissions change stalls the store without moving it at all.
`logpress_writer_store_stalled` is the store's own verdict on the only question
that matters — is anything this agent accepts being made durable — and it is
what `/readyz` turns into a 503. `/healthz` stays green throughout, on purpose:
a restart does not add disk.

**This is not the same `/healthz` as the query server's.** `logpress
query-server` serves three routes with the same names, and they answer a
different question: that process opens the store with `Store::open_readonly`
and takes no writer lock, deliberately, so it can run beside an agent or on
another host. Its probe is the liveness of something that *reads* the store,
and it stays green over a writer that has been dead for a day. Scrape both, or
know which one you have.

**What it can report that `Restart=on-failure` cannot.** A writer that *ends*
already takes the process with it, so systemd, Docker and Kubernetes all see
it. A writer that is **wedged** — the thread alive, the queue not draining —
takes nothing with it: the process is up, the listeners keep accepting, and not
one record is stored. `/healthz` is the only thing in the tree that sees that.
It is answered by putting a marker through the writer's own inbox and waiting
for the reply, so a green answer means the writer has drained everything queued
ahead of it, not that it reached a line that sets a flag.

**It answers under the conditions it reports on.** Every number is read out of
this process's memory, plus one `statvfs` for the free space, so nothing it
serves can be broken by the store it is reporting on. It is a listener of its
own rather than a route on the OTLP server for the same reason: a probe sharing
an accept loop and a connection budget with ingest is refused under exactly the
flood it exists to report, and a refused probe is a supervisor killing a healthy
process.

**Bind it to loopback.** There is no authentication on it — the query server's
`auth_token_file` belongs to that process — and it serves the build version,
uptime, the writer's progress and the free space on `data_dir`. The agent logs a
warning at startup when the address is not local. `SECURITY.md` has the
paragraph.

Off by default for the boring half of the reason the OTLP listeners are: opening
a port by default is a collision an upgrade discovers on somebody's host, and
this is one that would take down the agent it was added to watch. It is a
`[server]` key rather than only a flag because `deploy/logpress.service` passes
`--config` and deliberately no `LOGPRESS_*`, and the `Dockerfile`'s `CMD` is a
bare `run` — a health endpoint reachable only from a hand-written command line
is one no deployment has. The shipped image turns it on
(`deploy/docker/logpress.toml`); the shipped unit tells you to.

### The collector's defaults

`logpress collector` is the same server as `logpress run` with two different
built-in defaults:

| | `run` | `collector` |
|---|---|---|
| `socket` | `/tmp/logpress.sock` | `/tmp/logpress-collector.sock` |
| `data_dir` | `./logpress-data` | `./logpress-collector-data` |

They differ so that a collector and an agent can share a host — the ordinary
development setup — without the second to start failing on the data-directory
lock. The substitution applies **only where no layer said anything**: anything
this file, the environment or a flag set is left exactly as written, and
`--listen` therefore still wins. Writing a value down counts even when the value
is the agent's default — `data_dir = "./logpress-data"` in a file keeps
`./logpress-data`, and does not become the collector's directory. A collector is
normally bound to TCP:

```bash
logpress collector --listen tcp:0.0.0.0:4317
```

It still accepts direct SDK connections, so one process can serve both its own
host and a fleet.

**The substitution belongs to the `collector` subcommand only, and this catches
people.** `logpress query` and `logpress stats` do not know they are looking at a
collector, so on a host where both defaults are in play they read
`./logpress-data` — the agent's — and report an empty store rather than an error:

```bash
logpress query --data ./logpress-collector-data --host web-01 --since 1h
logpress stats --data ./logpress-collector-data
```

Setting `data_dir` explicitly in a `logpress.toml` the collector and the query
share removes the whole class of mistake, and is what a real deployment should do:

```toml
[server]
data_dir = "/var/lib/logpress-collector"
```

---

## `[storage]`

| key | default | env |
|---|---|---|
| `block_events` | `262144` | `LOGPRESS_BLOCK_EVENTS` |
| `zstd_level` | `7` | `LOGPRESS_ZSTD_LEVEL` |
| `block_max_age_ms` | `5000` | `LOGPRESS_BLOCK_MAX_AGE_MS` |
| `global_dict_chunk` | `8192` | — |
| `sqlite_synchronous` | `"normal"` | — |
| `sqlite_cache_size` | unset | — |
| `sqlite_mmap_size` | unset | — |
| `contains_filter` | `false` | `LOGPRESS_CONTAINS_FILTER` |

**`block_events`** — events per block, and the single biggest storage lever.

Measured on the SDK path, 10,000,000 events: 64k-event blocks stored 95,145,988
bytes; 256k-event blocks stored 65,798,144, a **30.8% reduction**, and
marginally *faster*. Longer columns amortise the block dictionary and give zstd
more context, and fewer seals means less fixed per-block overhead.

The costs are coarser query pruning — a block is the unit of skipping, so a
selective query decodes more to find the same rows — and roughly 50 MB resident
per open block. Lower it on a memory-constrained host; raise it if storage
dominates and queries are broad.

**`zstd_level`** — 1..=22. Past 7 compression time grows much faster than the
ratio. This also sets the level at which candidate encodings are compared when
`experimental.measure_above_bytes` is on, so the two can no longer disagree.

`logpress advise <logfile>` sweeps `block_events` and `zstd_level` end to end on
a sample of your own logs and reports what each would really save, by ingesting
at each setting rather than extrapolating.

**`block_max_age_ms`** — seal a partial block after this long even if it is not
full, so a quiet service becomes queryable instead of sitting in memory until
its 262,144th event. This is the ceiling on query staleness, not a durability
setting: durability is `ingest.fsync_interval_ms` and the WAL.

**`global_dict_chunk`** — entries per stored chunk of the database-wide string
dictionary. The dictionary is stored as compressed chunks rather than one row
per entry: as individual `TEXT` rows it measured 41.7 MB for 31.8 MB of strings,
which made moving a string out of a compressed block dictionary into it a net
loss. Chunk boundaries are recorded per row, so changing this on an existing
store is safe — old chunks stay readable.

**`sqlite_synchronous`** — `off`, `normal`, `full`, or `extra`, applied to
`meta.db` and every day file.

The databases run in WAL mode, where `normal` means a commit does not fsync: a
power loss can lose recent commits but cannot corrupt the file. logpress does
not rely on that fsync for durability — the ingest WAL does, and it is flushed
on `ingest.fsync_interval_ms` — which is why `normal` is the default. `full`
fsyncs per commit; use it if you would rather pay that than replay.

**`sqlite_cache_size`** — `PRAGMA cache_size`. Positive is a page count,
negative is KiB, following SQLite's own convention. Unset leaves SQLite's
default (`-2000`, i.e. 2 MB per connection). Worth raising on a query-heavy
host: `-262144` gives each connection 256 MB.

**`sqlite_mmap_size`** — `PRAGMA mmap_size`, in bytes. Unset leaves SQLite's
default. Mapping day files rather than `read()`ing them saves a copy per page on
the read path. Applied to the read-only day connections a query opens as well as
to the writer's.

**`contains_filter`** — build per-block filters that let `--contains` skip a
block holding no line with the word searched for, instead of decoding it. When
on, the filters take disk space and building them takes ingest time. It applies
to blocks written or reindexed after it is set. Off by default.

---

## `[retention]`

| key | default | meaning |
|---|---|---|
| `max_age_days` | `30` | delete day files older than this; `0` disables. Env: `LOGPRESS_RETENTION_MAX_AGE_DAYS` |
| `max_disk_bytes` | unset | delete oldest days while the directory exceeds this |
| `check_interval_secs` | `300` | how often retention is evaluated |
| `rollup_max_age_days` | `365` | delete minute alert counters older than this; `0` keeps them forever |

Both limits apply and whichever is reached first wins, oldest day first. **The
day currently being written is never removed.**

Retention is by whole day file, which is why the store is one SQLite file per
UTC day: expiry is `rm logs-20260818.db`, not a `DELETE` that leaves the file
exactly as large as it was and then needs a `VACUUM` rewrite to return the
space. The database-wide dictionary lives in `meta.db` precisely so removing a
day can never orphan a string a surviving block still references.

Two things to know before relying on it:

- **`max_disk_bytes` is the one that protects a disk**, and it is off by
  default. The age limit alone does not bound size — thirty days of an unusually
  busy week can still fill a volume. A default byte limit is not shipped because
  it would delete data on a schedule nobody chose.
- **`meta.db` is append-only apart from the rollup counters.** Templates,
  attribute keys and the global dictionary are never pruned. Deleting days
  reclaims the bulk, which is nearly all of it, but that metadata grows
  monotonically. `rollup_max_age_days` below is the one limit that reaches
  inside `meta.db`.

A retention failure — a permission problem, a read-only volume — is logged and
retried at the next interval. It never stops ingest: dropping live data in order
to tidy up old data is the wrong trade.

### When the disk fills anyway

There is no setting for this and nothing to configure; it is here because it is
what an operator meets when the advice above was not taken, and because the
behaviour changed.

The durability contract holds throughout: a record is acknowledged only after
the write-ahead log has been fsynced, so a disk with no room on it never
produces a false acknowledgement. What happens around that is:

- **The agent stops accepting records** for as long as the store will not take a
  block. SDK batches are not acknowledged, so the sender keeps them and applies
  its own policy — the shipped SDKs drop oldest and count what they dropped.
  OTLP exporters are answered with a rejection naming the reason, which is what
  an exporter retries. This is deliberate backpressure and it is the honest
  answer: the alternative is accepting records into an open block that nothing
  can empty, where `storage.block_events` has stopped being a ceiling, and
  appending them to a write-ahead log whose one-block bound stopped holding at
  the first refused write — on the disk that is already full. Neither choice
  stores anything. Only one of them tells somebody.
- **A block the store refuses is kept and offered again** every
  `ingest.fsync_interval_ms`, and the write-ahead log is not truncated until it
  is really stored. Before this, sealing a block that could not then be written
  discarded its events from memory — 262,144 of them at the default
  `storage.block_events` — and only a restart recovered them from the log.
- **The refusal is reported on a backing-off cadence**, not once per tick. The
  1st, 2nd, 4th, 8th … 1,024th consecutive failure and every 1,024th after
  that, which against the default 100 ms tick is eleven lines over the first
  hundred seconds and then one line every hundred seconds. The first line
  carries the free bytes on the data directory and the reason, because "database
  or disk is full" does not say how full or whether the disk is even the cause.
  A line is written when it recovers, too.
- **Everything comes back on its own** once there is room. Nothing has to be
  restarted, and no data that was accepted before the stall is lost.

Two things this does *not* do, both worth knowing before you rely on it:

- **There is no metric and no probe for it.** `logging.format = "json"` puts
  `consecutive` and `stalled_secs` on the line as top-level JSON numbers, so a
  threshold alert on the agent's own logs is expressible — see `[logging]`
  below. That is the whole of the machine-readable signal. `/healthz`,
  `/readyz` and `/metrics` belong to `logpress query-server`, a different
  process against the same directory, and nothing on that port reports the
  ingest agent's writer. Publishing a counter would not help either: the
  counters go into `meta.db`, on the filesystem that has just refused a write.
- **It does not free space.** Retention still runs on its own interval and may
  clear the condition; nothing accelerates it, and `retention.max_disk_bytes`
  is still the setting that would have prevented this.

### Retention will delete a store built with `ingest-file`

This trap costs a corpus if you meet it unprepared, so it is worth knowing
first. It is no longer silent: when the first retention pass after a store is
opened would delete more than half of it, the agent warns and names
`retention.max_age_days`, how many day files and events are going, the dates
they cover, and what survives. Only the first pass warns — a steady-state
deployment dropping its oldest day is normal and stays quiet. The pass still
deletes what it selected; a running deployment expires exactly what it expires
today.

`logpress ingest-file` does **not** parse timestamps out of the lines it reads.
It stamps records from a fixed synthetic base — `1_700_000_000_000_000_000` ns,
i.e. `2023-11-14T22:13:20Z` — and adds exactly 1 ms per record (`ingest_file` in
`crates/ingest/src/file_ingest.rs`). The file's own timestamps stay inside the body
text, which is exactly what ClickHouse receives in the SigNoz comparison, so
neither store gets an advantage from the other's clock.

That is deliberate and it is load-bearing for the benchmarks: ingesting the same
corpus twice produces identical bytes, which is what makes every number in
[`BENCHMARKS.md`](BENCHMARKS.md) reproducible rather than approximately
reproducible.

The consequence is that **every store built with `ingest-file` is already years
older than the 30-day default.** Its day files are stamped `logs-20231114.db`
and friends. Point a `logpress run` or `logpress collector` at that directory and
the first retention check — within `check_interval_secs`, and the first check
happens immediately at startup rather than one interval in — deletes all of it.
Nothing is wrong; retention did precisely what it was configured to do.

Two consequences to plan around:

- **Turn the age limit off on a benchmark or corpus store:**

  ```toml
  [retention]
  max_age_days = 0
  ```

- **Query such a store with an explicit lower bound.** `--since 24h` matches
  nothing, because nothing in it is from the last 24 hours. Use
  `--since 2000-01-01T00:00:00Z`. `logpress query` says so itself when a query
  returns nothing and the store's time span is known — it prints the range the
  store actually holds.

`crates/agent/tests/compaction.rs` writes `max_age_days = 0` for this reason and
records why at the call site.

### `rollup_max_age_days`

The minute counters an alert rule reads instead of a block are not in the day
files. They are in `meta.db`, because retention deletes a day file whole with
`unlink` and a rollup kept inside one would die with the raw it summarises —
which is the opposite of the point. So they get a limit of their own, enforced
by `DELETE` rather than by unlinking, since the rows are small enough for one.

A year by default: long enough for the year-on-year comparison a rollup exists
to make possible, short enough that an unattended store still stops growing. `0`
keeps them forever.

**It must not be shorter than `max_age_days`, and a configuration that makes it
shorter is refused at startup, naming both keys.** A rollup that expires before
its raw does is worse than no rollup: the blocks are still there, so a query
silently reads the ones the rollup was built to avoid, and the counters that were
supposed to outlive those blocks are the first thing gone. `0` on either side
means "keep forever" on that side and cannot put the rollup behind the raw, so
the check passes.

One consequence worth stating: **a rollup that outlives its raw cannot be
recomputed**, because the blocks it would be recomputed from are gone. That is
why every count is added exactly once, on the path that first makes an event
durable, and why compaction does not touch these tables at all.

## `[compaction]`

| key | default | env |
|---|---|---|
| `enabled` | `true` | `LOGPRESS_COMPACTION_ENABLED` |
| `min_block_events` | unset (`storage.block_events / 8`) | `LOGPRESS_COMPACTION_MIN_BLOCK_EVENTS` |
| `max_blocks_per_pass` | `16` | `LOGPRESS_COMPACTION_MAX_BLOCKS_PER_PASS` |
| `check_interval_secs` | `300` | `LOGPRESS_COMPACTION_CHECK_INTERVAL_SECS` |

Merging small blocks back into full ones.

### Why it exists

A block that seals on its **age** trigger rather than its count pays the same
fixed cost as a full one — header, column directory, block dictionary, and a
zstd frame per column — spread over a fraction of the events. That is the price
of freshness, and it is the whole reason the `realtime` profile costs 32% at
10,000 events/sec while costing nothing at 262,144 (see [`[profile]`](#profile)).

Compaction takes that back afterwards, when nobody is waiting. It decodes a
bounded set of small blocks and re-seals them as one, which recovers the
per-block overhead and gives zstd longer columns — the same lever measured at
−30.8% for 256k-event blocks over 64k ones under
[`[storage]`](#storage).

Measured on 3,000,000 lines of Loghub Spark
([`compaction.json`](../bench/results/compaction.json)):

| | on disk | vs full blocks |
|---|---:|---:|
| 262,144-event blocks | 4,726,784 | — |
| 10,000-event blocks, what a 1s seal produces at 10k/sec | 6,217,728 | +31.5% |
| the same store after compaction | 4,734,980 | **+0.2%** |

So the freshness penalty is recovered essentially in full, and every line still
renders byte for byte afterwards. Two caveats worth knowing: the pass runs on the
writer thread, so its cost is ingest latency and that cost has not been measured
under concurrent load; and each pass handles one day file and one merge, which is
untested at fleet scale.

### What a pass does

On the writer thread, at most once per `check_interval_secs`: take the first day
file that has at least two candidate blocks, decode them, push their events
through the same `Writer::repack` that reseals a forwarded block, seal the
result, and swap it for the originals in one SQLite transaction
(`Store::replace_blocks`).

Deliberate properties, each for a reason worth stating:

- **Atomic per pass.** One transaction inserts the merged block and deletes the
  originals. A crash between the two halves would either duplicate every event
  in the block or lose them; there is no ordering of two statements that is safe,
  so they are one.
- **Bounded, not exhaustive.** One day file, one merge, at most
  `max_blocks_per_pass` blocks. The pass runs on the writer thread, so its cost
  *is* ingest latency, and a timer that fires again in five minutes is a better
  place to do more work than a loop that holds the thread now.
- **The event count is checked before the originals are replaced.** If the merge
  produced a different number of events than went in, it refuses to replace
  anything. The block format carries no checksum, so this cross-check is one of
  very few integrity signals available.
- **Failures are swallowed and retried.** Same reasoning as retention: this is
  housekeeping over data that is already safely stored, and no amount of it is
  worth dropping a live event for. A failed pass leaves the original blocks
  exactly as they were.
- **Templates are persisted before the merged block lands.** Re-mining an
  overflow sink can mint a template even on this path, so the ordering rule that
  protects every other write applies here too.

Day files created since compaction existed are opened with
`PRAGMA auto_vacuum=INCREMENTAL`, and a pass runs `PRAGMA incremental_vacuum`
after the swap. Without it a compacted day file keeps every page the deleted
blocks occupied and looks larger on disk than the data it holds. Day files
predating that setting keep their old behaviour: the freed pages are reused by
later inserts rather than returned to the filesystem.

**`enabled`** — on by default. The cost is bounded and the alternative is that a
low-latency profile quietly stores several times what it needs to. Turn it off
if it ever misbehaves; nothing else depends on it.

**`min_block_events`** — the event count below which a block is a candidate.
Unset resolves to `storage.block_events / 8` at startup. The eighth is not
arbitrary: a threshold at or near the full block size would make a freshly merged
block a candidate itself, which is how a compactor ends up rewriting the same
data forever. Resolving it from `block_events` rather than fixing a number means
lowering the block size does not silently make every block a candidate.

**`max_blocks_per_pass`** — a pass decodes all of its candidates into memory at
once, so this is the bound on that transient cost. Must be at least 2; merging
one block with nothing is not compaction, and the configuration is rejected at
startup rather than doing nothing at runtime.

**`check_interval_secs`** — how often a pass is considered. Unlike retention, the
clock starts at startup rather than one interval in the past, so an agent that
restarts frequently does not compact on every start. A freshly opened store has
nothing worth compacting anyway.

## `[forward]`

| key | default | env |
|---|---|---|
| `upstream` | unset (forwarding off) | — |
| `sender_id` | unset — **required with `upstream`** | — |
| `secret_file` | unset — **required with `upstream`** | — |
| `max_inflight_blocks` | `4` | — |
| `max_queued_bytes` | `67108864` (64 MiB) | — |
| `reconnect_initial_ms` | `100` | — |
| `reconnect_max_ms` | `30000` | — |
| `handshake_timeout_ms` | `10000` | — |

**None of these can be set from the environment.** Forwarding is file-only, by
omission rather than by rule — but the omission is worth knowing, because
`LOGPRESS_FORWARD_UPSTREAM` does not exist and setting it does nothing.

Setting `upstream` turns this agent into a **forwarder**: it keeps storing
everything locally exactly as before, and each sealed block is additionally
offered to the instance named. The receiving side is `logpress collector`. The
wire contract for the hop is normative in [`WIRE.md`](WIRE.md); the invariant
that makes it safe is in [`ARCHITECTURE.md`](ARCHITECTURE.md); whether you want
this hop at all is in [`TOPOLOGY.md`](TOPOLOGY.md). Nothing here encrypts the
hop; [`TOPOLOGY.md` § *Encrypting the hop*](TOPOLOGY.md#encrypting-the-hop) is
the worked configuration for doing it around the agent.

### The credential

**`sender_id` and `secret_file` are required whenever `upstream` is set**, and the
agent refuses to start without them. That is deliberate and it is the same shape as
`query.auth_token_file`: from protocol version 5 a collector authenticates every
forwarder, so an agent with no credential connects, is refused, and forwards
nothing. Failing at startup says so; a warning in a log two hours later does not.

Mint the pair on the **collector**, not on the agent:

```
$ logpress auth add --label "web tier, eu-west-1"
sender_id  4f2a9c01d7b3e850
secret     6f1c…                       (64 hex characters, printed once)
```

Then on the agent:

```toml
[forward]
upstream    = "tcp:collector.internal:4317"
sender_id   = "4f2a9c01d7b3e850"
secret_file = "/etc/logpress/forward.secret"
```

`sender_id` is public — it travels in the handshake in the clear and only names
which secret the collector should check against — so it belongs in a config file
that is safe to commit. The **secret does not**, for exactly the reason
`query.auth_token_file` exists: a secret in `logpress.toml` lands in a commit and
one on a command line lands in `ps`. Put the 64 hex characters, alone, in the file
`secret_file` names and `chmod 600` it. The agent does not set its permissions.

The secret never crosses the wire — the collector sends a one-time challenge and the
agent answers with a proof — so a recording of one handshake is worth nothing
against the next. What the collector stores is a hash from which no proof can be
made, so a backup of its `meta.db` does not hand anyone a working credential.

Rotation needs no downtime, because `forward_senders` holds as many active
credentials as you like: `logpress auth add` a second one, move agents onto it, then
`logpress auth revoke` the first. A revoked credential is refused from its next
connection onward without restarting the collector.

`logpress auth list` shows what exists. There is no command that can print a secret
again — lose it and revoke it.

### The ordering that makes it safe to enable

**Local first, always.** A block is sealed, written to the local day file, and
only then handed to the forwarder. A collector that acknowledges a block the
forwarder then loses would leave the only copy on a machine that never had it, so
the order is not negotiable.

**The queue never blocks ingest.** The forwarder is a separate task with a
bounded queue that drops the *oldest* entry when full rather than waiting.
Nothing about a collector being down, slow, or refusing reaches the SDK clients
connected here — that is the contract
`crates/agent/tests/forward.rs::an_unreachable_collector_does_not_stall_ingest`
exists to hold.

One qualification on "bounded", because it is a memory bound and memory bounds
should be stated exactly: the drop-oldest rule is applied on the path that runs
**between** connection attempts. Blocks handed over while a connection is live and
established are appended without it. So the bound holds while an upstream is
unreachable — the case it was written for, and the one that lasts — but a
*connected* upstream that stops acknowledging, or one slower than this agent seals,
lets the queue grow past `max_queued_bytes` until the connection next fails. Treat
the setting as a bound on the disconnected case, not on every case.

### What "best-effort" means, precisely

Read this before treating a collector as a complete copy of a fleet's logs.

A block reaches the forwarder's queue **once**, at seal time. The forwarder does
not read blocks back out of local storage, and the `blocks` table carries no
forwarding sequence number to read them back by. So a block is not sent, and is
never retried, in each of these cases:

- the queue was over `max_queued_bytes` and the block was dropped as the oldest;
- the block was larger than the limit the receiver advertised, so it was skipped
  with a warning;
- the receiver refused it permanently (a malformed frame, a content-hash
  mismatch, an event-count mismatch);
- it was in flight when the connection dropped.

In every one of those cases the events are still in this agent's own store and
are still queryable here. What is lost is the *copy* on the collector, silently,
and cumulative acknowledgement means a later accepted block advances the
receiver's mark past the gap. Forwarding is a shipping mechanism, not a
replication mechanism, and the difference is exactly this.

**`upstream`** — `tcp:host:port` or `unix:/path`, the same grammar as
`server.socket`. Validated at startup, so a typo is an error before the agent
opens its store rather than a warning an hour later. Unset is the default and
the standalone agent's code path, which forwarding must not disturb.

**`max_inflight_blocks`** — blocks sent but not yet acknowledged. The receiver
advertises its own limit in its capability frame and **the smaller of the two
applies**; this build's collector advertises 4 and does not take that number
from configuration. Four default blocks is roughly 5.6 MB and up to a million
events in flight, which covers a round trip without letting a stalled receiver
accumulate unbounded work on the sender.

An explicit credit window rather than relying on TCP: the kernel's socket buffer
is not sized in blocks, so "stop reading" would bound bytes in flight only by
accident, and a receiver that stops reading with an unknown number of blocks
already in flight cannot bound its own recovery.

**`max_queued_bytes`** — bytes of sealed blocks queued for sending before the
oldest are dropped. Bounded in bytes rather than blocks because block size is
configurable and a count would bound the wrong thing: 512 messages of
`LOG_BATCH` size and 512 messages of block size differ by two orders of
magnitude.

The estimate charged against this budget counts the block payload plus its
template, key and dictionary sync entries. On a corpus with many templates those
are not a rounding error, and a bound that ignored them would not be a bound.

**`reconnect_initial_ms`, `reconnect_max_ms`** — backoff between connection
attempts, doubling from the first to the second. The failure is reported once per
connection rather than once per attempt: a collector that is down for an hour
should not produce an hour of identical warnings.

**`handshake_timeout_ms`** — how long to wait for the receiver's capability frame
before abandoning the connection.

This exists for one specific failure. A build older than protocol version 4
*ignores* frame types it does not recognise rather than refusing them — that rule
is what lets the frame-type space grow, and it is exactly wrong here. Such a
receiver accepts the connection, reads the hello, answers nothing, and would
silently discard every block sent to it. Without a deadline the forwarder waits
on that receiver forever while its queue drops the oldest block. Ten seconds is
generous enough that a slow link is not mistaken for an old build.

When it fires, the message says so and says no blocks were sent. It is not
retried at a lower protocol version: retrying downward lands in the case where
blocks are accepted and silently discarded, which is the outcome the whole
handshake exists to prevent.

### The origin claim

Every forwarded block carries the sending host's name, and the collector folds it
into the resource it interns for those events, alongside the sender's
`forwarder_id`. That is what `logpress query --host` matches on, and it is why
two hosts running the same service stay distinguishable inside one collector
block.

The name is resolved once at startup, first hit wins:

1. `LOGPRESS_HOSTNAME`, if set and non-empty
2. the name the operating system reports, the one `hostname` prints
3. `unknown`

`LOGPRESS_HOSTNAME` is the override for a container that has an identity its
kernel does not know about. It is a **claim**, not an authentication: the
receiver records it and may override it with something it actually knows, such as
the peer address. Nothing in the block acceptance path is built to trust it.

## `[ingest]`

| key | default | env |
|---|---|---|
| `threads` | `0` (one per core) | — |
| `fsync_interval_ms` | `100` | `LOGPRESS_FSYNC_INTERVAL_MS` |
| `promote_min_len` | `12` | — |
| `promote_max_seen` | `4000000` | — |
| `max_queued_bytes` | `67108864` (64 MiB) | — |
| `max_connections` | `1024` | — |
| `otlp_templates` | `true` | `LOGPRESS_OTLP_TEMPLATES` |
| `span_id_traces` | `65536` | `LOGPRESS_SPAN_ID_TRACES` |
| `span_id_ttl_secs` | `30` | `LOGPRESS_SPAN_ID_TTL_SECS` |
| `span_ids_original` | `false` | `LOGPRESS_SPAN_IDS_ORIGINAL` |

**`threads`** — threads a block's columns are compressed on when the block is
sealed. `0` resolves to `available_parallelism()`, falling back to 4.
`ingest-file --threads N` overrides it for one run.

Its own number rather than a share of `[query] threads`. That one is the budget
the read path takes *from* the write path, so a single setting for both would
mean tuning the reader silently retuned the writer.

Only the compression is spread. Which encoding each column gets is decided
sequentially first, because every column prices its dictionary candidate
against what the columns before it interned — the cascade measured in
`crates/codec/src/column.rs`. The bytes a block stores are therefore identical
at every thread count, which `bench/ingest-parallel/digest.py` checks.

**What it can reach is small, and worth knowing before you tune it.** The phase
itself scales almost linearly — on one Spark block, 11.8 ms on one thread and
1.95 ms on eight, a 6.0x speedup over 989 columns. But that phase is 5.8% of
sealing the block, sealing is 24% of a Spark `ingest-file` run, and on
Thunderbird sealing is only 4.9% of the run because template matching dominates
there. So the whole setting is worth about 1% of a Spark ingest and about 0.3%
of a Thunderbird one — smaller than an end-to-end A/B on a shared machine can
see. Past the number of *performance* cores it stops helping: 12 threads
measured no better than 8 on a machine with 8 performance and 4 efficiency
cores. `bench/results/ingest-parallel.json` has the runs and what they
resolved.

**`fsync_interval_ms`** — how often the writer fsyncs the ingest WAL and sends
the ACKs that follow. The most operationally significant setting here, and until
now a hardcoded `Duration::from_millis(100)`.

This is the group-commit interval. It is the floor on end-to-end ACK latency —
a producer waiting for an ACK waits at most this long — and inversely it is how
large a batch each fsync amortises. Lower it for latency-sensitive producers and
pay in fsyncs per second; raise it on a busy host to spend fewer. Nothing is
acknowledged before it is durable at any setting, so this trades latency against
IOPS and never against durability.

**`promote_min_len`** — minimum length for a value to be considered for the
database-wide dictionary. A dictionary reference costs about three bytes, so
below this a global entry cannot pay for itself; short values are cheap inline.

**`promote_max_seen`** — cap on each of the two sighting sets used to spot values
recurring *across* blocks, so a stream of unique values cannot grow them without
limit. About 8 bytes per entry, in two sets: the default is a ~64 MB ceiling.

Promotion requires a sighting in a *different* block from the first. An earlier
version promoted on the second sighting anywhere in the stream, filled the
dictionary with ISO timestamps that recur only because milliseconds collide
inside one block, and produced 1,048,576 useless entries and a **47.6% storage
regression** on the raw-ingest path. The two bounds were previously two separate
`const MAX_SEEN` declarations that happened to hold the same value; they bound
the two halves of one sighting set and are now one setting.

### `max_queued_bytes`

Default `64 MiB`. Bytes of un-applied frames that may be queued for the writer
thread before the connections feeding it are made to wait.

This is the agent's **only** backpressure. The queue was unbounded until now,
which meant a burst outrunning the writer was absorbed as memory until the
process died. Bounded, the reader stops reading, the socket buffer fills, and
the pressure reaches the client — which is the only place it can actually be
handled, because the SDK's ring is designed to drop oldest under exactly this
condition.

**Measured in bytes, not messages, and the distinction is the whole point.** A
message count is not a memory bound: frames run to `MAX_FRAME_LEN` (16 MiB) and
the SDK's own ceiling is 15 MiB, so a 512-message queue admits 7.5 GB — which is
the failure this setting exists to prevent. Each frame reserves its own weight
and holds it until the frame has actually been applied.

64 MiB gives room for a burst without being a memory liability. The minimum
accepted is one `MAX_FRAME_LEN`, because a budget smaller than the largest
single frame would deadlock on it rather than apply backpressure. Raising it
buys a longer hiccup you can absorb, at the cost of memory and a longer delay
before the client learns anything is wrong.

The fsync tick is deliberately `try_send` rather than a queued send: a tick that
waits behind a full queue is a tick that fsyncs late, and the next one does the
same work anyway.

**`otlp_grpc_listen`** — the same ingest over **OTLP/gRPC**, the OTel
Collector's own default receiver protocol and the third stock exporter
(`@opentelemetry/exporter-logs-otlp-grpc`).

```toml
[server]
otlp_grpc_listen = "tcp:0.0.0.0:4317"
```

A separate endpoint from `otlp_listen` because gRPC is HTTP/2 and the other is
HTTP/1.1 — one socket cannot serve both without protocol sniffing, and OTLP's
own 4317/4318 convention already assumes two. The payload is byte-identical, so
gRPC and HTTP land in the store identically; `grpc_and_http_store_the_same_thing`
holds that.

It costs 328,512 bytes of binary for a payload the HTTP path already carries
(`bench/results/otlp-binary-cost.json`). Carried anyway, because being
unreachable from a pipeline that already exists is a worse problem than a
larger binary.

**`otlp_templates`** — use a producer's own `{OriginalFormat}` message template
instead of mining the body, when it sends one. OTel .NET and
Microsoft.Extensions.Logging do, and with `IncludeFormattedMessage` false — the
default — the rendered string is not even transmitted, so without this a reader
sees the raw `User {UserId} logged in`.

Worth **1.25x on stored bytes** and a few percent on throughput, measured on an
identical payload with the setting flipped
(`bench/results/otlp-template-fast-path.json`). Not the 8.4x the SDK path gets,
and structurally it cannot be: OTLP still pays protobuf decode and HTTP framing
either way, and the argument attributes are stored either way. What this removes
is the regex mask and the Drain tree.

Set it to `false` if a producer's template convention ever disagrees with what
the receiver expects. It should not — a record is only taken down the fast path
when re-rendering the template with the extracted arguments reproduces the
transmitted body byte for byte, and a mismatch falls back to mining — but the
escape hatch costs nothing and flipping it is also how the benchmark above
isolates the two variables.

### `max_connections`

Default `1024`. Connections the ingest listener holds open at once. One past it
is accepted and closed immediately, with a line in the log naming the key.

**A different bound from `max_queued_bytes` above, and it is worth being clear
why both exist.** That one limits the frames a connection has in flight, and it
is charged when a frame arrives. This one limits the connections themselves,
which cost memory before they have sent anything at all: a 64 KiB read buffer
each, an outbound channel, and an entry in the writer's map. Nothing bounded
that, so the number of them was whatever a caller decided.

The default is a division rather than a preference. 64 MiB is what
`max_queued_bytes` already declares the network path may hold, and 64 MiB /
64 KiB is 1,024. The rule behind it: **the buffers a listener holds may not
outweigh the queue they feed.** A listener that can allocate ten times its own
queue in read buffers has not been bounded, it has had its bound moved somewhere
nobody is looking. Lower this alongside `max_queued_bytes` on a small host;
raise it if you have thousands of quiet SDK clients and the memory for them.

Refused rather than left in the kernel's backlog on purpose. A client sitting on
a socket it believes is connected learns nothing until it gives up, and once the
backlog fills too the kernel drops the SYN silently. A close reaches the client
at once, so an SDK reconnects with its backoff. The wire has no frame for
"busy" — `docs/WIRE.md` defines `BLOCK_REJECT` for a block and nothing general —
so the refusal is the close and the visibility is the log line, which is emitted
once per episode of being full rather than once per connection.

**A connection has ten seconds to send its `HELLO`.** Not a setting; it is here
because it is the other half of the cap. `docs/WIRE.md` requires the
introduction first and the listener refuses every other frame until it arrives,
so a connection that has not sent one has declared nothing while holding a slot
and its 64 KiB buffer against both. Every real sender writes `HELLO` in the same
breath as the connect.

There is deliberately **no timeout after that**. `PING` keepalives are defined
in `docs/WIRE.md` and not implemented in this tree, so nothing a healthy client
sends distinguishes "quiet" from "gone", and a service that logs once an hour is
quiet for an hour. Closing on silence would drop live SDK clients in order to
bound an attacker who need only send one frame to be exempt. If you are exposing
this port to something you do not trust, the connection cap is the bound that
applies and `docs/TOPOLOGY.md` is the deployment that avoids the question.

The HTTP front ends are bounded differently and by protocol rather than by
policy: a query-API or OTLP/HTTP connection is closed after 60 seconds with no
request begun, and a request head that has begun has 10 seconds to finish
arriving. Both are shorter than the upstream idle timeouts of the proxies in
`docs/TOPOLOGY.md`, which is the direction that matters — a server that closes
an idle keep-alive connection first is ordinary HTTP that every client handles,
where a proxy that closes first leaves this end holding a slot for a socket
nobody will use.

### Span id renumbering

A span id is eight random bytes, which is the one shape the column encodings
cannot compress: not repeated, not sequential, nothing to delta against. So an
arriving span id is replaced by a dense counter within its own trace — 0, 1,
2 — which is exactly what the delta and frame-of-reference encodings exist for.
`bench/results/span-as-events.json` measures the difference. Three keys govern
it, and the first two are the memory it costs.

**`span_id_traces`** — traces whose ids are being renumbered at once. The table
holds one entry per trace still arriving, and each entry holds one id per span
seen, at roughly 16 bytes an id: about 13 MB at the default on an eight-span
trace, with a backstop on total ids capping it near 50 MB where a trace is
larger than that.

Raise it on a collector taking more than `span_id_traces / span_id_ttl_secs` new
traces a second. **Too small is not wrong data, only larger data** — a trace that
falls out of the table keeps the real ids it arrived with. It must be at least
1; to keep the real ids deliberately, set `span_ids_original` instead.

**`span_id_ttl_secs`** — how long a trace may go on arriving and still be
numbered consistently. Past it its numbering is dropped and its later spans keep
their real ids. Thirty seconds covers an OpenTelemetry batch processor's
five-second default flush several times over, including the spans a second
service exports for the same trace.

**`span_ids_original`** — also store the span ids that arrived, alongside the
numbers that replaced them. Off by default, and it buys exactly one thing:
**finding a span by an id minted somewhere else.** An application that printed a
raw span id into its own log text, and someone who later wants that exact span,
is the case.

Nothing else needs it. The waterfall, the parent links, grouping and
fingerprinting all work off the trace id and the number; a log line names its
span by number, because the receiver renumbers the line at the same boundary it
renumbers the span; and an OTLP *export* derives a valid, stable span id from
those two rather than reading a stored one, so a downstream consumer is
unaffected either way.

It is not free. `bench/results/span-as-events.json` measures a span at 10.2 block
bytes with the flag off and 25.2 with it on — 15.0 bytes added, so the flag costs
half again as much as everything else about a span put together. On the same
binary both ways, `bench/results/log-span-ids.json` finds 30 of 30 crashed
requests in 71,083 block bytes with it off, and the same 30 in 505,975 with it
on.

## `[capture]`

**This is the only section that deletes data.** It is off by default and it
should stay off until you have read this whole section.

| key | default | env |
|---|---|---|
| `min_severity` | unset (keep everything) | `LOGPRESS_CAPTURE_MIN_SEVERITY` |
| `keep_new_templates` | `false` | `LOGPRESS_CAPTURE_KEEP_NEW_TEMPLATES` |
| `trace_context` | unset (off) | `LOGPRESS_CAPTURE_TRACE_CONTEXT` |
| `trace_context_requests` | `64` | `LOGPRESS_CAPTURE_TRACE_CONTEXT_REQUESTS` |
| `trace_context_hold_lines` | `65536` | `LOGPRESS_CAPTURE_TRACE_CONTEXT_HOLD_LINES` |

```toml
[capture]
min_severity = "warn"
```

With that set, a line below `WARN` is dropped when it arrives. It is not
written to the write-ahead log, it never reaches a block, and there is no
setting that brings it back afterwards. The only trace it leaves is a number in
`logpress stats`.

### What it saves

Most log lines are `INFO` and most requests succeed, so a severity minimum
removes most of the volume. On the `bench/corpus30` corpus, `min_severity =
"warn"` drops 8,419,649 of 11,351,504 lines — 74.2% — and takes the store from
415 MB to 142 MB, a **2.93x** reduction. The same corpus ingested both ways, and
every line above the minimum diffed between the two stores, is in
`bench/results/capture-filter.json`.

That number is a property of a workload, not of logpress. Yours will differ, and
the way to find out is to run without the filter for a day and read the severity
mix out of your own store.

Note that the byte saving is smaller than the line saving: 74.2% of the lines
are 65.8% of the bytes. `INFO` lines are the repetitive ones, so they are the
ones the columnar encoding already compresses best. A severity filter removes
the cheapest lines first.

### What it costs, and it is not only bytes

**Keeping only errors means a request that succeeded and did the wrong thing
leaves nothing behind.** The slow-but-no-error case, the wrong-price case, the
sent-to-the-wrong-customer case: none of them logs at `ERROR`, and after a
severity filter none of them is in the store to find. That is a real class of
incident, and it is the reason this is off by default rather than a recommended
setting.

Three narrower consequences worth knowing before you turn it on:

- **A dropped line is not in a trace either.** If you later look up a trace id,
  you get the lines that survived the filter and nothing else. The trace looks
  complete and is not.
- **Per-template counts stop describing your service.** A template that only
  ever logs at `INFO` disappears from the store, so `logpress query --group-by
  template` describes the errors rather than the work. `keep_new_templates`
  below is a partial answer.
- **It cannot be undone in one direction.** Turning the filter off restores
  future lines. Nothing restores past ones.

### What is never dropped

A line whose severity number is outside OTLP's `1..=24` is kept whatever
`min_severity` says. A producer that leaves the field at zero is not telling you
its lines are unimportant, and deleting a service's entire output because of an
unset field is not a trade anyone would choose.

That cuts both ways: a service that never sets a severity is not filtered at
all, and if you expected it to be, the reason is here. Those lines come back
from a query with a severity of `UNSET`, and the drop counters show they were
never counted as dropped — the two together are how you tell "kept because it
was severe enough" from "kept because nobody said".

Blocks arriving from a forwarding agent are also not filtered. They were already
sealed by the agent that made them, and that agent's own `[capture]` decided
what is in them. Set the filter on the edge agents, not on the collector, or set
it on both.

### Writing the minimum

Either a level name or a number:

```toml
min_severity = "warn"   # or "trace", "debug", "info", "error", "fatal"
min_severity = 14       # OTLP's own scale, so this is WARN2
```

Names are matched in any case, and `"warning"` is accepted for `"warn"`. The
numeric form is there because a threshold sometimes belongs between two bands:
`13` keeps all of `WARN`, `14` keeps everything above plain `WARN`.

The six names map to `1`, `5`, `9`, `13`, `17` and `21`, which is where each
OTLP band starts.

### `keep_new_templates`

```toml
[capture]
min_severity = "warn"
keep_new_templates = true
```

Keeps the **first** line of each message shape whatever its severity, so a
shape that only ever logs below the minimum is still in the store once, and
still in the template registry. Everything after that first line is dropped as
usual. It is a floor under the filter, not a filter of its own, and setting it
without `min_severity` is a startup error.

What it buys is that `logpress query --group-by template` still lists the shapes
your service actually emits. What it does not buy is counts: one line per shape
says a shape exists, not how often it ran.

**Off by default, and on the measured corpus it is expensive.** It was cheap in
theory and is not in practice, which is why it is a separate switch rather than
part of the filter. On `bench/corpus30`, against the same filter at `"warn"`:

| | filter alone | with the floor |
|---|---:|---:|
| lines stored | 2,931,855 | 3,062,927 |
| stored bytes | 142 MB | 262 MB |
| templates in the registry | 4,950 | 14,192 (of 14,674 unfiltered) |
| ingest rate vs no filter | 4.73x | 1.22x |

So it buys back 95% of the template registry, and costs **85% more stored bytes
and three quarters of the filter's speed advantage** to do it.

Both costs have the same cause: a line that is unlike anything else is a shape
of its own. 4.9% of that corpus is malformed lines — truncated, mojibake,
overlong — and each one is a new shape, so each one is rescued, and each one is
stored raw because there is no template to store it under. Those are the most
expensive lines in the corpus and the floor keeps all of them.

The CPU cost has the same root. On the mined path a line's shape is only known
after the regex mask has run, and masking is the expensive half of ingest, so
the floor pays for masking every line the filter would have skipped. Producers
that send their own message template (OTel .NET, and anything using
`{OriginalFormat}`) do not pay it: the template is already in the payload.

The floor is bounded at 131,072 distinct shapes, and `bench/corpus30` fills
every slot. Past the bound it keeps one line of the first 131,072 shapes rather
than one of each, and stops rescuing. That bound is memory safety, not a tuning
knob: the set lives on the writer thread.

There is also one inexactness, and it errs towards keeping more. On the mined
path the floor keys on the masked shape of the line, because the miner has not
run yet and there is no template id to key on. Drain merges several masked
shapes into one template, so where the two disagree the floor keeps one line of
each shape rather than one of each template.

If what you want is the template inventory rather than the lines, an unfiltered
store for one day answers it once and costs nothing afterwards. That is usually
the better trade.

### `trace_context`: keeping the rest of a request that failed

```toml
[capture]
min_severity = "warn"
trace_context = "error"
```

The first bullet under **What it costs** above says that a dropped line is not
in a trace either: look a trace id up afterwards and you get the lines that
survived the filter and nothing else, so the trace looks complete and is not.
This is the answer to that.

With it set, a line at or above `"error"` that survives the minimum and carries
a trace id means *this request failed*. The other lines of the same request are
then stored too — the ones already waiting, and the ones that arrive
afterwards. An incident shows what the request did before it failed rather than
only the moment it did.

**It is not a saving. It is the opposite of one.** `min_severity` deletes lines
and this one puts some of them back. What it costs is one whole request's worth
of lines for each failure you have, which on a healthy service is small and
during an incident is not — hence the governor below. On the measured workload
at a 1% error rate the store grew 0.3% and ingest was 1.3% slower, against a
negative control of 0.5% — that is a machine with other work on it, so read the
cost as "about a percent" rather than as a figure. Both numbers and how they
were taken are in `bench/results/trace-capture.json`.

It has to be at or above `min_severity`, and setting it without one is a
startup error. A trigger the minimum would itself delete could never fire.

### What trace context is worth to you, before you turn it on

Everything about it turns on one number: the share of your lines that carry a
trace id. `logpress stats` reports it, and the section below on trace coverage
says why. A line with no trace id has no request to be put back with, so it is
deleted exactly as before and the feature never sees it.

The counter counts lines rather than requests, and a request's lines usually
all carry an id or all lack one, so read it as roughly the share of your
failures that can come back readable. At 65% most of them can; at 10% almost
none can, and the honest thing is to fix the instrumentation first. The counter
is there so that this is a number you read rather than one you hope for.

### How far back it can see

A line can only be put back if it is still being held when its request fails.
Two things end the wait:

- **`trace_context_hold_lines`** — how many lines may be waiting at once, 65,536
  by default, which is about 13 MB on the writer thread. When it is full the
  request that has been waiting longest is dropped first. Raise it for slow
  requests or a high line rate.
- **The block sealing.** This one is not a tuning question. A held line is
  durable only through the write-ahead log, and the log is discarded when the
  block it covers is sealed — so a line still waiting at that moment is either
  stored or deleted there, and the minimum severity said to delete it. Carrying
  it forward instead would mean a crash could take back a line the sender was
  already told was safe.

So context reaches back to the start of the open block and no further. At the
shipped defaults a block is at most `storage.block_max_age_ms` old, which is
five seconds. A request that straddles a seal keeps the part of itself that
arrived after it, and the part before is counted as deleted like any other
dropped line.

Two smaller bounds, both backstops rather than settings. One request may put
back at most 1,024 lines, so a trace id reused for a whole session cannot take
the hold to itself and cannot go on storing everything it logs for ever. And
the governor tracks at most 4,096 distinct error shapes at once; past that, a
shape it has not seen gets no context until the next block.

### The storm governor

The failure mode this has to survive was written down by Brian Marick in 2000,
about ring-buffer logging: during an error storm "you may end up dumping a
largeish ring buffer to disk many times a second, which defeats the purpose".
If every request is failing, putting every request's context back puts back
everything the filter removed, and it does it exactly when the machine can
least afford it. The savings invert precisely when the incident happens.

So context is rationed:

```toml
trace_context_requests = 64   # whole requests per error shape, per block
```

The unit is the **error message shape**, not the total, and that is the half
that matters. A global cap would ration uniformly, which during a storm leaves
every request a few lines short and none of them readable — the opposite of the
point. Per shape, a storm of one error cannot take the context away from the
one error that is new: whatever else is happening, each distinct error keeps
this many whole requests.

Error *lines* are never rationed. Every failure is still stored, at its own
severity, exactly as `min_severity` alone would store it. What the governor
rations is the quiet lines around them.

The budget refreshes when the block seals, which is the same moment the hold
empties — the block is the one unit this feature is measured in. In practice
that is once every `storage.block_max_age_ms`, five seconds by default: a
filtered store fills a block on its event count far more slowly than an
unfiltered one, because most of the lines are gone. So the shipped default is
about thirteen whole requests a second for each distinct error.

What that is worth in both directions was measured, in
`bench/results/trace-capture.json`. At a 1% error rate the store grows by
**0.3%** and every failure that had a trace id came back whole. With every
request failing it holds the store to **1.003x** what the filter alone
produced, against **1.836x** with the governor taken out. That second number is
the inversion, and it is the whole reason the setting exists.

The default was 8 before it was measured, which turned down 514 of 530 failures
at a perfectly healthy error rate. If you find yourself raising it a long way,
read `trace_context_governed` first: that is the number saying how often it
bites.

### What it does not reach

- **Lines with no trace id.** There is nothing to group them by. `logpress
  ingest-file` reads plain text and derives no trace id at all, so this setting
  does nothing there.
- **A request that fails after its context is gone.** See how far back it can
  see, above.
- **Blocks from a forwarding agent.** They arrive already sealed, like every
  other part of `[capture]`.
- **The order lines are stored in.** A line put back is stored at the moment
  its request failed, not the moment it arrived. Its timestamp does not change,
  and a query filtered by time or by trace id reads the same either way — but
  within a block the row order is arrival order, so a rescued line sits next to
  the error that rescued it. Out-of-order arrival is already normal here: OTLP
  does not promise ordered batches and nothing reorders them.

### Counting what it put back

```console
$ logpress stats
...
trace context  31428 line(s) put back below capture.min_severity, for 5238 failed request(s)
               0 failed request(s) turned down by the storm governor,
               so their other lines stayed deleted.
```

The same three numbers are in `logpress stats --json` as `trace_context_lines`,
`trace_context_requests` and `trace_context_governed`, and in `meta.db` under
those names.

`trace_context_lines` is lines stored that `min_severity` would have deleted;
`trace_context_requests` is failures whose context was put back;
`trace_context_governed` is failures the governor turned down. A rising
`governed` during an incident is the governor working. A rising one the rest of
the time means `trace_context_requests` is below your error rate.

Lines the hold let go are counted in `capture_dropped` in their own severity
band, exactly as if the feature were off, so the property that makes the
counters worth having still holds: every line was either stored or counted as
deleted, exactly once.

An agent that put lines back also says so in its log when it stops.

### What a `200` means for a dropped line

The OTLP receiver's `200` normally means **fsynced** — the batch is on disk and
a crash cannot take it back. For a request whose records are all below
`min_severity`, it means **accepted and discarded by policy**. Nothing was
stored, so nothing was made durable, and the response comes back immediately
instead of waiting for the next fsync.

It is deliberately not an OTLP `partial_success` rejection. A rejection is what
an exporter retries, and retrying would send the same lines to be dropped again.
Nothing about the request failed; the receiver was configured to throw those
lines away.

A request with a mix of lines takes the ordinary path: it is logged, fsynced,
and its `200` means what it always did. The lines below the minimum are still
dropped before they reach a block.

### Counting what was dropped

Silent deletion is what would make a setting like this untrustworthy, so every
dropped line is counted, per severity band:

```console
$ logpress stats --json | jq '.capture_dropped, .capture_dropped_total'
{"TRACE":0,"DEBUG":682217,"INFO":7737432,"WARN":0,"ERROR":0,"FATAL":0}
8419649
```

The counts are cumulative for the data directory and survive a restart. They are
not pruned by retention, so they describe every line the directory was ever
offered rather than the lines it still holds. An agent that dropped anything
also says so in its log when it stops.

A crash can lose at most one `ingest.fsync_interval_ms` of counting: the
counters are written on the tick, and lines replayed from the write-ahead log
after a crash are stored again but not counted again, since the store's copy
already includes them.

## Trace coverage, and the decision it is for

Two counters run whether or not `[capture]` is on, and cost one branch per line:

```console
$ logpress stats --json | jq '.trace_id_lines, .untraced_lines, .trace_coverage'
7435935
3915569
0.6551
```

`trace_coverage` is the share of arriving lines that carried a trace id.

It is there to answer one question with your own data: **would a trace-keyed
feature be worth turning on?** A feature that decides what to keep by looking at
a whole trace cannot do anything at all with a line that has no trace id, so
untraced lines are a floor on what such a feature stores and therefore a ceiling
on what it can save. `bench/results/buffer-ceiling.json` measured that ceiling
at exactly `1 / untraced_fraction`: at 50% coverage the whole idea is worth 2x,
at 65% it is worth 2.9x, and at 25% it is worth 1.3x. Read the row for the
coverage you can demonstrate, not the one you hope for.

Nothing else in this repository can measure that fraction for your fleet, which
is why the counter exists before the feature does.

That ceiling is for a feature that keeps *only* errored traces and throws the
rest away. `capture.trace_context` above is not that feature: it sits on top of
`min_severity`, which already handles the untraced lines, so coverage decides
how often you get context rather than how much you save. Read the number for
the same reason either way — it is what says whether the idea can work on your
data at all.

Two things it does not count. Lines replayed from the write-ahead log after a
crash, for the same reason the drop counters do not — at most one tick's worth.
And blocks admitted from a forwarding agent, which arrive already sealed; run
the counter on the agents, not on the collector.

## `[mining]`

Drain parse-tree tuning (He et al., "Drain: An Online Log Parsing Approach with
Fixed Depth Tree", ICWS 2017). The tree parameters are the paper's.
`min_matches` is not: the paper makes the first line of a new shape a template,
and logpress waits for the second. All of them are what every measurement in
`bench/results` was taken at.

| key | default | env |
|---|---|---|
| `depth` | `4` | — |
| `sim_threshold` | `0.5` | — |
| `max_children` | `100` | — |
| `min_stable_tokens` | `3` | — |
| `max_tokens` | `512` | — |
| `min_matches` | `2` | — |

Changing these affects newly mined lines only. Templates already persisted keep
their ids and their text, and blocks written earlier keep decoding: template ids
are dense, assigned in first-seen order, and never reused or renumbered.

**`depth`** — total tree depth counting root and leaf; must be at least 3.
Layer 0 is the root, layer 1 keys on token count, the next `depth - 3` layers key
on successive tokens, and the final layer holds a cluster list searched linearly.
`depth = 4` therefore means one token layer, matching the paper's figure and its
reference implementation. Deeper discriminates on more leading tokens: fewer
lines per cluster, more templates, more precisely identified variables. Below 3
the tree has no leaf layer at all, which is why it is rejected rather than
clamped.

Raising it is usually a no-op, and `bench/results/drain-depth.json` measures why.
The layers key on tokens 0, 1, 2 ... of the *masked* line, and a token still
holding a mask marker sends every line to the same wildcard child — so a layer
that lands on a timestamp costs a pointer hop and splits nothing. On Spark,
depth 5 is bit-for-bit identical to depth 4 (token 1 is the severity word, which
the scope already keys on) and depth 6 is the first depth that moves. On
Thunderbird, depths 4, 5 and 6 are all bit-for-bit identical and only depth 7
reaches a discriminating token — at which point the template table goes from
11,800 to 30,160 and the store grows 13.5% to buy 4% of ingest wall clock.
Neither corpus gets faster from a deeper tree; check the `leaf scan` line of
`ingest-file` before assuming yours will.

**Lowering it to 3 removes the token layer entirely, and that is a fidelity
change rather than a speed one.** On all five Loghub corpora depth 3 stores
byte-identical output and runs ~0.4% faster, because every one of them begins
with a timestamp that masking turns into a marker — so the layer splits nothing.
But a corpus whose lines lead with a meaningful word behaves differently:
`START job 5` and `ABORT job 5` are 75% similar, which clears `sim_threshold`,
so without the token layer they collapse into one template with the verb turned
into a variable. `distinct_leading_tokens_do_not_merge` in `drain.rs` pins that
they must not. The default stays 4 for that case, not for the corpora above.

**`sim_threshold`** — minimum token similarity, in `(0.0, 1.0]`, for a line to
join an existing cluster. Higher splits more: closer templates, more of them.

**`max_children`** — maximum distinct children per internal node. Beyond it, new
tokens are funnelled into that node's wildcard child instead of branching
further. This is what bounds the tree on logs whose first token is unbounded.

**`min_stable_tokens`** — a cluster whose template has fewer stable
(non-wildcard) tokens than this is not a template; it becomes an overflow sink
and its lines are stored as text. Raising it is the conservative direction.
Setting it above the token count of every line turns mining off entirely.

**`max_tokens`** — lines with more tokens than this skip the tree and go straight
to overflow. A bound on per-line parsing cost, so one pathological line cannot
make ingest quadratic.

**`min_matches`** — how many lines a message shape has to match before it earns
a template. `1` is the paper: the first line of a new shape is already a
template. The default is `2`, because a shape seen once describes one line, and
giving it a template puts a row in the table that will never be cited again — it
also makes "a template nobody has seen before" mean nothing more than "a line
arrived".

Lines that arrive before their shape earns its template are stored raw, so this
costs bytes and never fidelity; every line still reads back byte for byte. Most
of that cost is not paid at all, because a block holds its rows until it seals
and a row stored raw is rewritten as a templated row the moment its shape earns
a template. What is left is the shape that never recurs inside one block, which
is the case the setting exists for. On the Loghub corpora, `2` mines a quarter
to a third fewer templates and stores between 0.01% and 3.4% *fewer* bytes.

Raising it further keeps trading raw lines for a smaller template table. Setting
it to `1` restores the paper's behaviour. One interaction is worth knowing:
`sim_threshold` set so high that a line does not match even its own cluster —
every line carries at least one masked token, and a masked position counts
against similarity — means no shape ever recurs, so above `1` nothing is mined
at all.

### Where `[mining]` applies, and where it does not

`DrainConfig` reaches three of the four places a miner is constructed:

* `ingest::Writer::new` — the agent's live ingest path.
* `ingest::ingest_file` — `logpress ingest-file`.
* `advise::run_config` — the advisor's in-memory ingests, so its measurements
  match what a real ingest would produce.

It deliberately does **not** reach `query::run`. The read path only resolves
persisted template ids to their text and never mines a line, so the parse tree
is never walked. Restoring a query's miner with whatever `[mining]` has since
been changed to would rebuild a tree that code path does not use, and would make
a query's answer appear to depend on a setting it does not depend on. There is a
comment at that call site saying so.

---

## `[query]`

| key | default | env |
|---|---|---|
| `threads` | `0` (one per core) | — |
| `listen` | `"unix:/tmp/logpress-query.sock"` | — |
| `auth_token_file` | unset | — |
| `max_concurrent` | `4` | — |
| `max_connections` | `819` | — |
| `max_blocks_scanned` | `4096` | — |
| `result_cache` | `true` | `LOGPRESS_QUERY_CACHE` |
| `result_cache_max_bytes` | `268435456` (256 MiB) | — |
| `cors_allow_origin` | unset (no CORS headers) | — |

**`threads`** — threads used to decode blocks. `0` resolves to
`available_parallelism()`, falling back to 4.

Decoding is about 96% of a query and blocks are independent, so this is the read
path's main lever. The first block is always decoded alone: a `--limit 10` is
usually answered by it, and decoding a batch to satisfy ten lines is slower than
not batching. Set this explicitly to stop queries taking the whole machine on a
host that is also ingesting.

### The query API

The next five keys configure the network query API, which answers
`GET /v1/query`, `POST /v1/query` and `POST /v1/aggregate` with exactly the
bytes `logpress query --json` prints — one JSON object per line, streamed as
they are found.

**`listen`** — `unix:/path.sock`, `tcp:host:port`, or a bare path, which means
a Unix socket. The default is a socket file, so nothing is reachable off the
host until someone asks for it.

**`auth_token_file`** — a file holding the bearer token every request must
present as `Authorization: Bearer <token>`. Surrounding whitespace is trimmed,
so `echo` and `echo -n` both work.

A file rather than an inline value, because a token in `logpress.toml` gets
committed and a token on a command line shows up in `ps`.

`logpress auth token <path>` writes one: 256 bits from the operating system,
mode `0600`, and it refuses rather than overwrites if the file is already there.
With no path it uses this key. A token you wrote yourself still works — what the
command buys is that the token's strength stops being whatever you thought of at
the time. Repeated wrong tokens from one address are then slowed on a doubling
delay capped at eight seconds, cleared by one success, and `docs/QUERY-API.md`
has the schedule and what a `unix:` endpoint does instead.

`GET /healthz` is the one route this token does not cover, so a Kubernetes
liveness probe needs no header. `/readyz` and `/metrics` still do, and
`docs/QUERY-API.md` argues the split.

**Binding a `tcp:` address without this key is refused at startup**, and the
error names the key. A query returns every stored log line; an unauthenticated
port that does that is not a default anyone should be able to reach by leaving
a key out.

**That refusal keys on the listen address, not on what is in front of it.** A
`unix:` listener with no token is accepted, because filesystem permissions are
the access control there — and a reverse proxy on a public port in front of that
socket serves the whole corpus to anything that reaches the proxy, which nothing
in the agent can see. Set the token whenever something other than a local
process can reach the API, the supported proxy deployment included.

One token, no users, no roles, no tenants. `docs/DEFERRED.md` binds those out,
and one shared read token is an honest match for the threat model in
`SECURITY.md` rather than the beginning of an access-control system.

**There is no TLS**, and the reason is not the dependency budget — that one was
costed and it is affordable. It is that this API's client is `curl`, a dashboard
or a browser, every one of which already speaks TLS, so a terminator in front
needs nothing on the client side and supplies the general rate limiting, the
access log and the second credential this API deliberately does not have. It
does not supply the one this API keeps for itself — a growing per-address delay
on repeated credential failures, which a proxy cannot do because it cannot see
which requests were refused. `docs/QUERY-API.md` has the schedule. Put the query API
behind a reverse proxy that terminates TLS. That is the supported deployment,
[`TOPOLOGY.md`](TOPOLOGY.md#encrypting-the-hop) has the nginx block, and
`DEFERRED.md` records the decision and what would reopen it.

**`max_concurrent`** — queries allowed to run at once. A request that arrives
with every slot taken waits, and after five seconds is told to retry with a
`503` and a `Retry-After`. A running query uses `threads` cores, so
`max_concurrent × threads` is how much of the machine the read path can take
from the write path.

**`max_connections`** — connections the query API holds open at once. One past
it gets a `503` with `Retry-After: 1` and is closed.

Not the same bound as `max_concurrent`, and the difference is why it exists.
That one counts queries that are *running*, and a request only reaches it after
its head has been read and its token checked. A caller that connects and sends
nothing never gets that far — so before this key there was no limit at all on
how many of those there could be, and each one held a task and a buffer.

819 is a division: a connection here holds at most 16 KiB of request head plus
the 64 KiB body behind it, and 64 MiB / 80 KiB is 819. The odd number is the
evidence that it was derived and not chosen.

The refusal is written before anything is read, which looks backwards for HTTP
and is the point: the caller this bound exists for has sent nothing, and reading
a request head to be polite would do on the refusal path exactly the work the
refusal is protecting. HTTP/1.1 allows a response ahead of a request, and a
client that was mid-request reads it on its next poll. A `503` rather than the
silent close the ingest listener uses, because here there is a protocol that can
say it: `curl` prints it, a proxy logs it, and a reset would be
indistinguishable from the server being gone.

This bounds how *many* callers may wait. How *long* each may is bounded
separately, in `read_head`: ten seconds to send a request head and sixty idle
between requests on a kept-alive connection. Both are constants rather than
settings, on the reasoning that a caller who cannot send a request line in ten
seconds is not one this server is for.

**`max_blocks_scanned`** — refuse a query whose time range covers more blocks
than this, with a `422` naming the limit and its value. `0` removes the bound.

Streaming already means a large `limit` costs no memory, but it still costs the
whole scan, and over a socket that is somebody else's CPU and disk. The count
comes from the block index and reads no payloads, so the refusal is cheap. The
default of 4,096 is about a billion events at the default `storage.block_events`
— far more than an interactive query wants, and far less than a large store
holds.

**`cors_allow_origin`** — the one web origin a browser may read the query API
from, sent back verbatim as `Access-Control-Allow-Origin`. `"*"` means any
origin. Unset, which is the default, sends no CORS headers at all and a browser
refuses the preflight.

Unset rather than open, and this is the decision in the key. A query returns
every stored log line. The supported deployment for this API is behind a reverse
proxy that terminates TLS, and such a proxy is often the thing supplying the
`Authorization` header — so with a wildcard origin in that deployment, any page
the operator visits can read the whole corpus out of their logged-in browser. A
reach that large should be something someone asked for, not something they got
by leaving a key out.

One origin rather than a list, for the same reason `auth_token_file` is one
token: the value is echoed verbatim, so nothing has to read the request's
`Origin` back, decide whether it matches, and then get `Vary` right. A
deployment that really does serve two origins already has the reverse proxy the
TLS story requires, and a list of origins belongs there.

Startup refuses a value a browser would never match — a trailing slash, a bare
host with no scheme, a space, anything with a control character in it. Each of
those otherwise fails silently: the browser blocks the response on its own side
and the agent's log says nothing at all.

`curl`, the SDK and anything else that is not a browser send no `Origin` and are
unaffected by this key either way. `docs/QUERY-API.md` has the request and
response detail, including why the preflight is answered above the credential
check and why that is not a hole in it.

`docs/QUERY-API.md` is the request and response reference: parameters, the
NDJSON shape, and what an error looks like before and after the first byte.

### The result cache

**`result_cache`** — keep each sealed block's answer to a question, so the next
asking of it reads no block. On by default.

The one `[query]` key with an environment variable, because it is also the
escape hatch that runs a single query cold — `LOGPRESS_QUERY_CACHE=0` — without
a config file to edit. It is an ordinary environment variable and behaves like
one: it beats the file in **both** directions, so `LOGPRESS_QUERY_CACHE=1` also
turns the cache on for one run over a `logpress.toml` that has it off, which is
the other arm a warm-against-cold measurement needs.

A dashboard or an alert rule asks one question on a timer over a window that is
almost entirely immutable, and without this every asking decodes every block
again. Measured on the thirty-day corpus in `bench/data` — 11.4 M events in 44 blocks —
repeat latency falls from 211 ms to 1.1 ms for a substring page, from 1,681 ms
to 8.3 ms for a filtered hourly histogram, and from 607 ms to 8.8 ms for a
`--group-by severity`. Every one of those warm answers is byte-identical to the
cold one, stderr histogram included. Keeping the answers to all eight measured
shapes costs 668 KB against 415 MB of blocks. Full numbers, including the shapes
it does not help, are in
[`bench/results/query-cache.json`](../bench/results/query-cache.json).

**What is cached is one block's contribution to one question**, not a query's
answer. Two things follow from that, and they are the whole reason to build it
this way rather than as a query-to-answer map:

* **A hit is provably the same answer, not a fresh-enough one.** A sealed block
  never changes, and the block's identity is in the key. Nothing has to notice a
  deletion: compaction gives the merged block a new id, so the old entries are
  unreachable, and retention unlinks a day file, so its blocks name nothing at
  all. There is no invalidation to get wrong.
* **A window that has moved still hits.** "The last 15 minutes", asked twice 30
  seconds apart, is two different ranges — which is why an exact-match result
  cache disappoints. Keyed per block, the only entry the two askings do not
  share is the one block the window's lower edge cuts through, and that block is
  recomputed. Measured hit rate on a window moved by a non-multiple of a block:
  **98.6%** with no upper bound, which is the shape a dashboard sends, and 82.6%
  with both edges pinned inside the data.

**What is not cached**, and why:

* a block the window cuts, unless the window's edges are the same — its answer
  depends on where the cut fell, so its key carries them;
* a histogram whose `--since` is not a whole number of buckets from the epoch —
  counts are stored on the absolute grid, and an unaligned grid cannot be
  re-split exactly;
* a page above `--limit 10000`, which is an export asked once;
* any single entry over 1 MiB — an unbounded page of rendered rows is the
  answer, not a cache entry. Aggregates for the same query are still stored,
  because they are counts;
* nothing at all when `LOGPRESS_QUERY_PUSHDOWN=0`, which shares no entry with
  the pushdown path, so the A/B between them stays a comparison.

**`result_cache_max_bytes`** — the ceiling, enforced by eviction rather than by
refusing to store: the least-recently-used entries go when a write takes the
total past it. `0` turns the cache off, so a size of nothing cannot mean an
unbounded cache.

It lives in `<data_dir>/query-cache/`, a subdirectory rather than a file beside
the day files. That is deliberate: `logpress stats` and the
`retention.max_disk_bytes` check both walk the data directory a file at a time,
so a cache in a subdirectory is counted as neither stored data nor pressure on
the retention limit — which is right, because deleting log lines to make room
for answers would be absurd. **The two budgets therefore add**: a store may use
`retention.max_disk_bytes` plus `result_cache_max_bytes`. `logpress stats`
reports the cache on its own line, and `stats --json` as `cache_bytes`, so it is
never invisible.

Deleting `<data_dir>/query-cache/` at any time is safe and loses nothing but
time.

A query writes to the cache, which is the one thing on the read path that
writes anywhere. It never creates a data directory that does not exist, and any
failure to write — a read-only filesystem, a full disk — is logged at debug and
the query answers anyway.

---

## `[logging]`

| key | default | env | flag |
|---|---|---|---|
| `level` | `"info"` | `LOGPRESS_LOG` | `--log-level` |
| `format` | `"text"` | `LOGPRESS_LOG_FORMAT` | `--log-format` |

`level` is a `tracing` env-filter directive, not just a level: `info`, or
something targeted like `logpress_ingest=debug,warn`. This controls the
agent's own diagnostics and has nothing to do with the telemetry it stores. An
unparseable directive falls back to `info` rather than refusing to start, so a
bad filter cannot make the agent unbootable.

`format` is `text` or `json`. Any other value is refused at startup and names
both.

### `format = "json"`

One object per line, on stderr, where the human-readable line used to go:

```json
{"ts":"2026-08-31T10:39:48.722Z","level":"DEBUG","target":"logpress","msg":"no configuration file found; using defaults"}
```

Four keys, always in that order. `ts` is the same RFC 3339 rendering a stored
event is printed in, so the agent's own line and the line it is complaining
about spell one instant one way. `level` is `tracing`'s own token — `TRACE`,
`DEBUG`, `INFO`, `WARN`, `ERROR` — unchanged from the text format, so one rule
matches both. `target` is the emitting module path.

**Be exact about what this buys.** Every `tracing` call in the agent passes one
formatted sentence and no fields of its own, so the numbers an alert would want
— records dropped, connections refused, blocks skipped — are inside `msg` as
text. What becomes machine-readable is the envelope, which is enough for

```
level >= WARN and target starts with "logpress_receivers::net::forwarder"
```

and is not enough for "more than 500 records dropped". Turning those into
fields means changing the call sites that emit them, one subsystem at a time;
the formatter already writes a field as a top-level key of its own, and a
numeric field as a JSON number rather than a string, so each conversion lands
without touching this setting.

`stdout` is unaffected either way. `query --json` and `stats --json` are data
and have always been the only things written there; diagnostics have always
gone to stderr, and this changes what they look like, not where they go.

---

## `[experimental]`

**Everything here is off, and everything here has been measured.**

These are not features awaiting a switch. Each was implemented, benchmarked
against real corpora, and found not to pay. They are kept configurable so the
result is reproducible and so a corpus unlike the ones already measured can be
tried — not because any of them is expected to be a win.

| key | default | env |
|---|---|---|
| `measure_above_bytes` | unset (off) | `LOGPRESS_MEASURE_ABOVE` |
| `measure_top_k` | unset (all) | `LOGPRESS_MEASURE_TOP_K` |
| `dict_cost_compressed` | `false` | `LOGPRESS_DICT_COMPRESSED_COST` |
| `freeze_dict` | `false` | `LOGPRESS_FREEZE_DICT` |
| `train_zdicts` | `false` | `LOGPRESS_TRAIN_ZDICTS` |

### `measure_above_bytes`

Compress candidate encodings before choosing between them, for columns whose
smallest candidate is at least this many bytes. Unset compares them
uncompressed.

Uncompressed size *is* a biased proxy: bit-packed encodings straddle byte
boundaries and destroy the redundancy zstd feeds on, so they win the
uncompressed comparison and lose the real one. `logpress advise` measured the
selector choosing a non-smallest encoding on 29.7% (OpenStack), 45.7% (Hadoop)
and 48.9% (HDFS) of columns. Restricted to columns over 1 KiB, where the choice
can actually matter: 8 of 107, 20 of 114, and 31 of 56. On one Hadoop column,
frame-of-reference stored 5,724 bytes where front coding stores 334.

So compressing the finalists ought to be a strict improvement. It is not.

Total stored bytes, measured:

| threshold | OpenStack | Hadoop |
|---|---|---|
| off | **2,871,296** | 1,028,096 |
| 64 KiB | 2,973,696 | **1,007,616** |
| 16 KiB | 2,973,696 | 1,036,288 |
| 1 KiB | 2,977,792 | 1,028,096 |

The block dictionary is a *shared* resource. A column that chooses it interns
strings which later columns then see as already present and therefore free, so
they cascade into dictionary references too. Every decision is locally optimal
and the total is worse — on OpenStack the paths and timestamps that cascade into
the dictionary lose the front coding they were exploiting. No threshold wins on
both corpora, and Hadoop's response is not even monotonic in the threshold,
which is the signature of an interaction rather than of a tunable optimum.

The principled fix is to decide dictionary membership once for the whole block
before any column is encoded. Not built.

### `measure_top_k`

How many candidates to compress when the above is on. Unset means all of them,
and that is the point: uncompressed size ranks the real winner low, so
restricting the measurement to the smallest few defeats it. The Hadoop column
above is the case — frame-of-reference is the *smallest uncompressed* candidate
and stores 5,724 bytes, while front coding, much larger uncompressed, stores
334.

### `dict_cost_compressed`

Charge the dictionary candidate for its new entries at compressed rather than
raw size. More accurate in isolation, and it feeds the same cascade:

| corpus | raw entry cost | compressed entry cost |
|---|---|---|
| Hadoop | 1,028,096 | **987,136** |
| OpenStack | **2,871,296** | 2,940,928 |

No single setting is right for both corpora. `logpress advise` exists to
recommend one per corpus.

### `freeze_dict`

Freeze block-dictionary membership after the block-wide pre-intern pass, so no
column can add entries while being encoded. This removes the cascade above
outright — and it is net negative on four corpora out of five.

Total stored bytes, measured:

| corpus | columns may intern | membership frozen | change |
|---|---|---|---|
| HDFS | 72,204,288 | 100,343,808 | +38.97% |
| Thunderbird | 72,159,232 | 83,288,064 | +15.42% |
| OpenStack | 2,867,200 | 3,117,056 | +8.71% |
| Hadoop | 1,024,000 | 1,101,824 | +7.60% |
| Spark | 24,629,248 | 24,170,496 | −1.86% |

Columns denied the dictionary do not degrade gracefully. On Hadoop, dict columns
fall from 193 (205,388 bytes) to 84 (41,931), while front-coded columns rise from
241 (428,814) to 322 (680,590) and frame-of-reference from 94 (50,806) to 109
(132,514). The cascade is real, and it is still cheaper than the alternative.

The prerequisite is a better membership rule, not freezing: `worth_interning`
estimates a string's non-dictionary alternative at `len/2 - 3`, which is far too
pessimistic, so the pre-intern pass rejects strings individual columns genuinely
need. Deciding membership on each column's actual best non-dictionary cost has
to come first; only then is freezing safe.

### `train_zdicts`

Collect column samples and train per-role zstd dictionaries, keyed by
`(role, value type)`. Costs a full extra copy of every block while sampling.

Column-level estimates said **+0.41%**. The real end-to-end answer was **−0.8%**:
55,443,456 bytes off, 55,877,632 on. Seven dictionaries occupy 445,350 bytes
while saving roughly 87,000 bytes of column data.

Per group: dictionary-reference columns +0.7%, front-coded strings +0.8%, IPv4
and frame-of-reference columns −0.0%, and the small per-event streams (resource,
scope, flags, dropped, kind, observed-time) **−13.9%**, because the dictionary's
framing exceeds anything it can save on a few hundred bytes of output.

The reason there is nothing to win: logpress's own typed encoders have already
removed the redundancy a dictionary would exploit. References point into a
dictionary that already deduplicated the strings, front coding already stripped
the shared prefixes, and the high-volume columns compress at 1.1–1.2x, i.e. they
are at entropy.

This one is worth keeping in mind as the *methodology* example. It was first
rejected on the reasoning that columns are megabytes so zstd has enough context
of its own; dumping real column bytes showed they average 17–77 KB, exactly the
range where dictionaries normally help. The reasoning was wrong and the
conclusion happened to be right, which is only knowable because it was measured.

---

## Every environment variable

The complete list, so nothing has to be discovered by grep. Each of these
outranks the file and loses to a flag. A variable that is set but cannot be
parsed is an error at startup, not a silent fallback.

### Overriding a `logpress.toml` key

| variable | sets |
|---|---|
| `LOGPRESS_SOCKET` | `server.socket` |
| `LOGPRESS_COLLECTOR_LISTEN` | `server.socket`, for `logpress collector` only (it is the `--listen` flag's env fallback) |
| `LOGPRESS_DATA` | `server.data_dir` |
| `LOGPRESS_OTLP_LISTEN` | `server.otlp_listen`; empty turns it off, so a container can unset an inherited endpoint |
| `LOGPRESS_OTLP_GRPC_LISTEN` | `server.otlp_grpc_listen`; empty turns it off |
| `LOGPRESS_FSYNC_INTERVAL_MS` | `ingest.fsync_interval_ms` |
| `LOGPRESS_QUERY_CACHE` | `query.result_cache`; `0` runs one query cold, `1` runs one warm over a file that has the cache off. How `bench/results/query-cache.json` measures the two arms in one binary. |
| `LOGPRESS_OTLP_TEMPLATES` | `ingest.otlp_templates` |
| `LOGPRESS_SPAN_ID_TRACES` | `ingest.span_id_traces` |
| `LOGPRESS_SPAN_ID_TTL_SECS` | `ingest.span_id_ttl_secs` |
| `LOGPRESS_SPAN_IDS_ORIGINAL` | `ingest.span_ids_original` |
| `LOGPRESS_CAPTURE_MIN_SEVERITY` | `capture.min_severity`; empty turns the filter off, so a container can drop an inherited one |
| `LOGPRESS_CAPTURE_KEEP_NEW_TEMPLATES` | `capture.keep_new_templates` |
| `LOGPRESS_CAPTURE_TRACE_CONTEXT` | `capture.trace_context`; empty turns it off, like the minimum above |
| `LOGPRESS_CAPTURE_TRACE_CONTEXT_REQUESTS` | `capture.trace_context_requests` |
| `LOGPRESS_CAPTURE_TRACE_CONTEXT_HOLD_LINES` | `capture.trace_context_hold_lines` |
| `LOGPRESS_LOG` | `logging.level` |
| `LOGPRESS_LOG_FORMAT` | `logging.format` |
| `LOGPRESS_BLOCK_EVENTS` | `storage.block_events` |
| `LOGPRESS_ZSTD_LEVEL` | `storage.zstd_level` |
| `LOGPRESS_BLOCK_MAX_AGE_MS` | `storage.block_max_age_ms` |
| `LOGPRESS_CONTAINS_FILTER` | `storage.contains_filter` |
| `LOGPRESS_RETENTION_MAX_AGE_DAYS` | `retention.max_age_days`; `0` keeps data of any age |
| `LOGPRESS_COMPACTION_ENABLED` | `compaction.enabled` |
| `LOGPRESS_COMPACTION_MIN_BLOCK_EVENTS` | `compaction.min_block_events` |
| `LOGPRESS_COMPACTION_MAX_BLOCKS_PER_PASS` | `compaction.max_blocks_per_pass` |
| `LOGPRESS_COMPACTION_CHECK_INTERVAL_SECS` | `compaction.check_interval_secs` |
| `LOGPRESS_MEASURE_ABOVE` | `experimental.measure_above_bytes` |
| `LOGPRESS_MEASURE_TOP_K` | `experimental.measure_top_k` |
| `LOGPRESS_DICT_COMPRESSED_COST` | `experimental.dict_cost_compressed` |
| `LOGPRESS_FREEZE_DICT` | `experimental.freeze_dict` |
| `LOGPRESS_TRAIN_ZDICTS` | `experimental.train_zdicts` |

Booleans accept `1`, `true`, `yes`, `on` and their negations; anything else is an
error. **No `[forward]` or `[mining]` key has an environment variable, and of
`[query]` only `result_cache`** — the exclusions include `forward.sender_id` and
`forward.secret_file`, which is deliberate for the second: a secret passed
through the environment is visible to anything that can read `/proc`. Of
`[retention]` only `max_age_days` does, and of `[ingest]` only
`fsync_interval_ms`, `otlp_templates` and the three span-id keys. Those sections
are otherwise file-only.

One wrinkle in the precedence model, for the six variables that are also a flag's
fallback (`LOGPRESS_DATA`, `LOGPRESS_LOG`, `LOGPRESS_LOG_FORMAT`,
`LOGPRESS_SOCKET`, `LOGPRESS_OTLP_LISTEN`, `LOGPRESS_OTLP_GRPC_LISTEN`) and for
`LOGPRESS_COLLECTOR_LISTEN`, which is a flag's fallback and nothing else: the
command-line parser resolves a flag over its own env fallback before the config
layers run, so those act at **flag** precedence, not environment precedence. It
makes no observable difference for the six, which set the same field to the same
value whichever path they take. It does for `LOGPRESS_COLLECTOR_LISTEN`: on
`logpress collector` it arrives as `--listen` and therefore beats
`LOGPRESS_SOCKET`, which arrives as an environment variable.

### Not a `logpress.toml` key

No precedence question arises for these: there is no key for them to outrank.
The query switches are deliberately not settings — they are A/B and debugging
switches for one run, and a store should not be able to be left in one of those
states by a file nobody rereads.

Each one restores the behaviour its optimisation replaced, so a claim about that
optimisation can be re-measured in **one binary on one machine** rather than
across two builds on two days. That matters more here than it sounds: this
machine's throughput wanders by more than several of these changes are worth,
and an A/B in one process is the only measurement that survives it.

| variable | effect |
|---|---|
| `LOGPRESS_QUERY_PUSHDOWN` | `0` disables pushing `--contains`, `--min-severity` and `--trace-id` into the block decoder. An escape hatch, and how the pushdown's numbers are A/B'd in one binary. |
| `LOGPRESS_QUERY_ROLLUP` | `0` stops `--histogram` and `--group-by` being answered from the minute counters, putting both back on a scan of every block. That includes the window split: a window whose edges are not on minutes is answered as whole counted minutes plus a row walk of the partial minute at each end, and this switch is what measures the split against the scan it replaces. The same escape hatch, for the same two reasons: `bench/results/query-fast-paths.json` was measured with it. |
| `LOGPRESS_QUERY_PROBE=1` | test whether a block can hold a `--contains` needle before decoding it. Off because it is measured as a net loss; the switch exists so the next attempt has an A/B to beat. |
| `LOGPRESS_QUERY_BIGRAM` | `0` stops a `--contains` needle being tested against each block's byte-pair map, so every block is read rather than skipped from its index row. On by default. Unlike `LOGPRESS_QUERY_PROBE`, which walks a block's payload to answer the same question, this is decided beside `ts_min` before the payload is fetched — so the A/B it offers is a read avoided, not a decode avoided. Only blocks are skipped, never rows: a block it prunes contains no matching row, so both arms return the same answer. |
| `LOGPRESS_QUERY_TOKENS` | `0` stops a `--contains` needle's UUIDs and hex ids being tested against each block's token filter. On by default, and decided from the index row as `LOGPRESS_QUERY_BIGRAM` is. A needle with no UUID and no hex id bounded by other characters is never tested. Only blocks are skipped, never rows, so both arms return the same answer. See ADR 0012. |
| `LOGPRESS_QUERY_PROJECT` | `0` restores decompressing every column of every block, whatever the query reads. On by default: an aggregate never renders a row, and the variable columns it therefore never opens are 69% of stored bytes. |
| `LOGPRESS_QUERY_ORIGINS=1` | restores building each row's template variables on the query path. They are only read by compaction and forwarding, and building them costs `V + 1` heap allocations on every row — paid once on a decode thread and again when the block is freed on the single thread that walks the results. |
| `LOGPRESS_HOSTNAME` | the origin host claim a forwarder puts on its blocks; falls back to the name the operating system reports, then `unknown` |
| `LOGPRESS_BREAKDOWN=1` | accumulate per-role byte totals during ingest and print them at shutdown |
| `LOGPRESS_DUMP_COLUMNS=<dir>` | write each block's uncompressed columns to `<dir>`, grouped by role and value type. Also forces `keep_uncompressed`, so it costs a full extra copy of every block |
| `LOGPRESS_ZDICT_TRAIN_AFTER=<bytes>` | sample material required before training a zstd dictionary (default 8 MiB) |
| `LOGPRESS_ROUNDTRIP_FILE`, `LOGPRESS_ROUNDTRIP_LINES` | corpus for the ignored round-trip test |

The client library reads two of its own, documented in
[`sdk/node/README.md`](../sdk/node/README.md): `LOGPRESS_ENDPOINT` and
`LOGPRESS_LEVEL`. The agent never reads either.

---

## Worked examples

### Latency-sensitive producers

```toml
[ingest]
fsync_interval_ms = 10   # 10 ms ACK floor, 10x the fsyncs

[storage]
block_max_age_ms = 1000  # queryable within a second of arrival
```

### Storage-constrained, queries are broad

```toml
[storage]
block_events = 524288
zstd_level = 12
```

Run `logpress advise <a-sample-of-your-logs>` first: it measures both sweeps end
to end and prints what they would actually save on your data.

### A fleet: agents forwarding to one collector

First, on the collector, one credential per agent or per tier:

```
$ logpress auth add --label "web tier"
```

On every application host, `/etc/logpress/logpress.toml`:

```toml
[forward]
upstream    = "tcp:10.99.0.1:4317"    # the collector's address on the tunnel
sender_id   = "4f2a9c01d7b3e850"      # public; from `logpress auth add`
secret_file = "/etc/logpress/forward.secret"   # chmod 600

[retention]
max_age_days = 2                  # the local copy is a buffer, not the archive
max_disk_bytes = 10737418240      # 10 GiB, because the age limit alone bounds nothing
```

On the collector:

```toml
[server]
socket = "tcp:10.99.0.1:4317"     # the tunnel address, not 0.0.0.0; --listen wins

[retention]
max_age_days = 30
max_disk_bytes = 1099511627776    # 1 TiB
```

Run them as `logpress run` and `logpress collector` respectively. Three things
to be deliberate about:

- **Shortening local retention shortens the only complete copy.** Forwarding is
  best-effort (see [`[forward]`](#forward)) — a dropped or refused block is never
  re-sent — so what the collector holds is not guaranteed to be a superset of
  what the agents held. Two days is a judgement, not a safe default.
- **The collector authenticates forwarders and nothing else.** It refuses to bind
  a `tcp:` address until at least one credential exists, and refuses a forwarder that
  cannot prove which one it holds. But an SDK client on that same port still
  authenticates nothing, and **there is no TLS**: the proof is safe in the clear by
  construction, the log records that follow it are not.
- **So the hop belongs in a tunnel, and the addresses above are one.** They are
  WireGuard addresses because that is the recipe
  [`TOPOLOGY.md`](TOPOLOGY.md#encrypting-the-hop) works through end to end,
  with the configuration for both peers. Two reasons it is a tunnel rather than
  a proxy: the forwarder checks nothing about who answered its connection, so on
  an open link anything occupying the collector's address collects the fleet's
  blocks; and the agent is not a TLS client, so a terminator in front of the
  collector has nothing to talk to. Bind the tunnel address rather than
  `0.0.0.0` — on `0.0.0.0` the port also exists on every other interface, where
  the tunnel has bought nothing. `SECURITY.md` has the full position.

### Query host, also ingesting

```toml
[query]
threads = 4                       # leave cores for the writer
result_cache_max_bytes = 1073741824   # 1 GiB of answers; dashboards repeat

[storage]
sqlite_cache_size = -262144       # 256 MB per connection
sqlite_mmap_size  = 268435456     # 256 MB mapped
```

### Verifying what is in effect

```
logpress --log-level debug stats
```

logs `configuration from /etc/logpress/logpress.toml`, or `no configuration file
found; using defaults`.
