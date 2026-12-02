# Deferred ideas

Nothing here is scheduled. This file exists so "while I'm here" features leave the
code alone. Items move out of this file only by explicit decision.

## Deferred by the PoC-first re-prioritisation

The immediate goal is a working proof of concept benchmarked head-to-head against
SigNoz. Everything below is planned but explicitly *after* that:

- Purpose-built trace and metric frames in the codec. Both signals are accepted
  today and stored as ordinary events — a span is one row, a data point is one
  row — so what is deferred is a format of their own, not the ingest. What one
  would be worth for metrics is measured in `bench/results/metrics-ingest.json`.
- Auto-instrumentation (http/fetch, Express/Fastify, pg, ioredis, OpenAI, Anthropic)
- Embedded web UI, and the query crate. What has landed is a query *API*:
  `crates/query/src/api.rs`, documented in `docs/QUERY-API.md`, serving
  byte-for-byte what `logpress query --json` prints. What is still deferred is a
  UI to put in front of it and a crate of its own to hold it.
- Alert engine, including the novel-template rule
- The whole DX layer: flight recorder, function pulse, VS Code extension,
  instant log points
- LLM prompt dedup via content-defined chunking

## Known holes, recorded rather than fixed

- **Invariant detection is one branch away, not one SDK away.** The plan for
  deliverable 24 refused this class on the grounds that it needed a v2 SDK.
  That premise is false. `docs/ANOMALY-ATTRIBUTES.md` is a normative contract
  and the shipped `@logpress/otel` already writes it: `logger.ts` emits an
  ordinary OTLP record carrying `logpress.anomaly.class = "invariant"`,
  `logpress.anomaly.name` and a typed `logpress.anomaly.held`, and it records
  both outcomes so a violation has a denominator. What is missing is entirely
  on the agent side — nothing indexes `logpress.anomaly.*`. It is one more
  branch in the loop `logpress detect --metrics` already runs, so it needs no
  extra read of the store. Left unbuilt deliberately: the deliverable's
  instruction was to report a wrong premise rather than widen its own scope.

- ~~**`bench/alert-rollups/` still turns compaction off, and its reason no
  longer holds.**~~ **Done.** It is back to the product default. The reason it
  was off — a store holding 18,246,560 events for the 11,351,504 posted — was
  real but misattributed: two agents were sharing one data directory, which the
  directory lock allowed once the directory was deleted underneath a running
  agent. Compaction cannot produce that result on this corpus because it never
  runs on it, which is now measured from two directions. The original store's
  agent lived 76 seconds against a 300 second check interval, so no pass could
  fire; and with the interval dropped to 20 seconds so that one had every
  chance, the load still logs no pass and stores 11,351,504 events in 44 blocks,
  identical to compaction off. A block is a candidate only below
  `storage.block_events / 8`, or 32,768 events, and this corpus seals blocks of
  roughly 258,000.

- **`ingest.span_ids_original` no longer buys the waterfall anything, and the
  option is still there.** A log line now names its span by the number the
  receiver gave it, so `bench/results/log-span-ids.json` measures the default
  configuration attaching every line and finding every crashed request — the
  two things the flag used to be needed for, at 71,083 block bytes instead of
  505,975. What the flag still buys is the one case its own documentation
  names: finding a span by an id minted somewhere else, an application having
  printed a raw span id into its own log text. `config.rs` now documents that
  and nothing wider, and `waterfall.rs` no longer suggests turning it on except
  where it could still help. **What is still open is whether one case earns an
  option at all.** Turning it on takes a span from 10.2 block bytes to 25.2
  (`bench/results/span-as-events.json`), so it costs half again as much as
  everything else about a span put together — and nothing here measures how
  often anyone needs the case it buys. Removing the key is not free either:
  unknown keys are refused rather than ignored, so anyone who set it would fail
  to start.

- **The trace-id filter's 1% target was tuned against a 44-block store, and
  there is no setting for it.** The waste a filter causes is its rate times the
  blocks a lookup considers, and the second half grows with the store while the
  rate stays where it was set. At 1%, a store of about 215 blocks is back where
  44 blocks were at the old 5% target, and `bench/results/storage-5gb.json`
  reached 412 blocks on 27 million events. The nine-point sweep is in
  `bench/results/codec-bloom-minutes.json` and the curve is written up in
  `docs/ARCHITECTURE.md`. `TRACE_BLOOM_FP` is a constant in
  `crates/codec/src/block/build/seal.rs`, so retuning is a rebuild and a
  reseal, and filters already on disk keep the rate they were built with.
  Making it a setting, or sizing it from the store's own block count at seal
  time, would both work; neither is worth doing before a store that large
  exists.

- **Duration, the D of RED, is not rolled up and no column was invented to
  pretend it is.** `logpress rate` answers rate and error rate per service from
  the minute counters with no block read, which is two of the three a dashboard
  asks for. The third is blocked by three separate things, not one: nothing
  summarised at seal time carries a duration, although a span's start is its row
  timestamp and its end is its observed time so the subtraction exists per row;
  nothing marks a row as a span, so a duration column would be averaging over
  rows that have none; and a route is a span attribute rather than a column, so
  no seal-time count is keyed by one and the cardinality of one that were is
  unbounded in a way a service name is not. `bench/red-rollups/README.md` states
  what each would cost. `logpress waterfall` answers duration per request today,
  which is the right shape for debugging one request and the wrong shape for a
  dashboard.

- **`logpress rate` is not on the query API.** `Store::red_query` answers it
  with no block read and the CLI exposes it; `crates/query/src/api.rs`
  does not, because that file belonged to another lane while this was built. A
  dashboard is an HTTP client before it is a shell, so the command is the
  smaller half. What is needed is one handler taking the same three parameters
  and emitting the object `logpress rate --json` already prints.

- **The write path does not prove a sealed block's columns decode.** It used to
  decode every block again before storing it, and that was doing two jobs:
  producing the minute counts, and proving the payload read back. The codec now
  supplies the counts as `SealedBlock::minutes`, and restoring the walk for the
  second job alone was measured at 2.4% of what an event costs to ingest,
  against the 2.6% that deleting it gained -- so it stays out.
  `bench/results/day-file-atomicity.json` has that number and the two that
  replaced it: the seal's own two summaries of the same rows must agree, and the
  payload's directory must parse and state the range the block is indexed under,
  together 1.6 ns an event. What is still not checked at the door is
  whether the columns decode. A block that fails only there is stored, and found
  afterwards by `logpress verify` or `logpress reindex`, which is what those
  commands' help now says.

- **Span-id renumbering does not survive a restart.** `crates/otlp/src/spans.rs`
  replaces each arriving span id with a counter within its trace, which is what
  takes span id plus parent from 14.7 bytes a span to 0.5. The table that does it
  is in memory, so after a restart a trace that is still arriving is numbered
  from zero again on top of numbers already on disk, and nothing can see that
  happen. Eviction is covered — an evicted trace goes into a rotating bloom and
  its later spans keep their real ids — but a restart is not, because there is
  nothing left to consult. It is bounded by the traces in flight at that moment.
  Two things would close it: persisting the table's high-water mark per trace,
  or the v2 path, where the counter rides in the W3C `tracestate` header and each
  service takes a range, so there is no table to lose.

- **`blocks.template_bloom` is built on every seal and read by nothing.** The
  thing a query consults is `block_templates`, and `store.rs` says so in the
  schema comment above that table. The bloom is still encoded into every row.
  Measured at 1,027 bytes a block, about 45 KB across the 11.35M-event
  `corpus30` store — 0.01% of it. Left in place deliberately: removing a NOT
  NULL column from the day-file schema needs a version bump and a compat path
  for stores already written, and 0.01% does not buy that.

- **`block_severities` is written by `insert_block_meta` and read by no query.**
  Severity pruning consults `block_meta.max_severity`; the per-severity counts
  are read only by two tests that check the metadata against a full scan. The
  conclusion is the same as the bloom above and **the reason given for it was
  wrong, so it is restated here rather than left to be re-derived.** It is not
  "the same reasoning": a whole table is not a `NOT NULL` column. Dropping it
  from `DAY_SCHEMA` needs no version bump and no compat path — `CREATE TABLE IF
  NOT EXISTS` simply stops creating it, nothing selects from it, and a store
  already written keeps an orphan table that nothing opens. The only residue is
  that removing it from `BLOCK_TABLES` would leave those old rows undeleted by
  `reindex`, in a table nobody reads.

  What actually keeps it is the cost, which had never been put next to the
  bloom's. `bench/results/block-metadata.json` counts 36 rows for Spark's 12
  blocks and 102 for Thunderbird's 64 — one to three rows a block — and
  attributes the whole of the added-bytes figure to `block_templates`, calling
  the other three tables "a handful of rows per block between them". So this
  costs on the order of a tenth of the 0.01% the bloom was declined at. Nor is
  it ingest work: `BlockCounts::severities` is computed in the codec because
  `max_severity()` is `severities.last()`, so it would still be built with the
  table gone, and what would be saved is two `INSERT`s a seal. Against that,
  deleting it deletes the only check anywhere that per-block metadata agrees
  with decoding every row.

- **`forward_senders.last_seen` is still never written; the column that
  displayed it is gone.** Nothing has ever stamped it: the only `INSERT` names
  `(sender_id, secret_hash, label, created_at)` and the only `UPDATE` sets
  `revoked_at`. `Store::senders` still selects it and `logpress auth list
  --json` still emits `"last_seen":null`.

  What has been done is the smaller honest half this entry already recommended:
  `auth.rs` no longer prints a `LAST SEEN` column. It said `never` for every
  credential, including one a collector had authenticated a second earlier —
  and `never` is a positive claim, false for exactly the senders an operator
  would be checking on. The `--json` field stays, because `null` there is the
  absence of a value rather than an assertion, and removing a key breaks every
  script that reads the shape.

  It became reachable rather than merely unwritten when `b44dc72` gave a
  forwarding sender a handshake to prove itself in — before that there was no
  moment to stamp. `2c93618` had already deleted `touch_sender` as dead code,
  correctly at the time, and the column it wrote was left displayed.

  **Writing it is still deferred, and still for the same reason: it is a design
  decision rather than a restoration.** `auth::stored_hash` deliberately opens
  `meta.db` fresh per handshake and read-only, so that a revocation takes
  effect on the next connection with no cache to invalidate — `logpress auth
  revoke` prints a sentence that depends on it. Stamping `last_seen` means a
  write from the listener's side of the process, on a path whose current
  guarantee is that it writes nothing. Whoever takes that decision gets the
  column back with it.

- **`templates.params` has never been written and has never been read.** It has
  been in `META_SCHEMA` since the first store commit (`3c3a405`, 2026-08-18),
  and unlike its neighbours `superseded`, `overflow` and `authored` it is in no
  `INSERT` column list and no `SELECT`. It therefore only ever holds its schema
  `DEFAULT ''`, and because the one write is an `INSERT OR REPLACE`, a re-save
  resets a value nothing could have put there. The single reader in the tree is
  `crates/agent/tests/determinism.rs`, which compares two stores column by
  column and would compare an empty column to an empty column.

  Recorded rather than deleted because intent could not be established, and the
  two answers differ. `forward_senders.tenant` is the same shape — a reserved
  column carrying no data — and it is deliberate, with three lines above it
  explaining that `store.rs` has no migration mechanism so a column must be
  there from the start or never. If `params` is that, it needs the same comment.
  If it is not, it is one line in `DAY_SCHEMA`'s sibling plus one identifier in
  `determinism.rs`, and it should go. Nobody has said which.

- **The forwarding sidecar's bloom paths cannot be reached.**
  `forward.rs` encodes and decodes `SIDECAR_TEMPLATE_BLOOM` and
  `SIDECAR_TRACEID_BLOOM`, and `forwarder.rs:80` sends `None` for both,
  unconditionally. That is correct rather than broken: `docs/WIRE.md` says a
  forwarder SHOULD omit them under `reseal` because the receiver rebuilds them,
  and MUST send them under `remap`, which is not implemented. The code stays
  because it is the half of `remap` that is already written and tested.

## Deferred by the platform brief (anti-scope-creep, binding)

- Kubernetes operator, multi-node, replication
- RBAC and user management. The query API authenticates with one shared read
  token (`[query] auth_token_file`) and stops there: no accounts, no roles, no
  per-tenant view. That is the whole model, and `SECURITY.md` says so plainly
  rather than implying more.
- **TLS inside the agent. Deferred on 2026-08-31, and the reason has changed.**
  The old reason recorded here was the dependency budget, and it does not
  survive being costed: `tokio-rustls` on `ring` with `default-features = false`
  measures +1.0 MB, +14 crates and 3-4 seconds of build, with no new C
  toolchain. That is affordable. Nor is the integration the hard part —
  `net/transport.rs` is already generic over `AsyncRead + AsyncWrite` for
  exactly this, so it is one `Endpoint` variant, one `Stream` and one
  `Listener`. The honest cost is 5-7 days, plus a licence decision: `ring`
  distributes under a licence *file* combining ISC-style and OpenSSL-derived
  terms rather than under one of the plain SPDX expressions `deny.toml` allows,
  so it lands on that file's `confidence-threshold` and would need the first
  entry in an `exceptions` list whose own comment says it should stay empty.
  Run `cargo deny check` before believing any particular outcome there; the
  point is that it is a decision someone takes in writing for an AGPL binary,
  not a checkbox. `aws-lc-rs` avoids the question and costs +2.4 MB instead of
  +1.0.

  What actually keeps it out is that for both paths something else does the job
  better, and each for its own reason.

  **The forwarding hop is a link between two machines you run.** A tunnel
  authenticates by a key exchanged out of band — the same trust model
  `logpress auth add` already uses — and it authenticates the *collector to the
  agent*, which is the half nothing in the protocol does today and which
  in-process TLS would supply only along with a trust store to configure. A key
  also does not expire. A public certificate does, on a shrinking published
  schedule: CA/Browser Forum ballot SC-081v3 caps them at 200 days from
  2026-03-15, 100 days from March 2027 and 47 days from March 2029. Building
  TLS in makes certificate rotation a permanent operating cost of running
  logpress — hot reload behind a swappable `ResolvesServerCert`, and an
  in-process ACME client at the end of that road. A tunnel keeps all of it out
  of the binary. `docs/TOPOLOGY.md` § *Encrypting the hop* is the worked
  configuration; the gap that made this look like missing code was a missing
  recipe.

  **The query API's client already speaks TLS**, because it is `curl`, a
  dashboard or a browser rather than this binary. An HTTP terminator in front
  of it is a solved problem, and it supplies the rate limiting, the access log
  and the second credential the API deliberately does not have.

  **Plaintext-by-default is the category norm, and that is evidence rather than
  an excuse.** OpenObserve, SigNoz, the OpenTelemetry Collector, Grafana Alloy
  and Vector all ship plaintext ingest; OpenObserve's and SigNoz's Helm charts
  both expose ingest as a plaintext `ClusterIP` with `ingress.enabled: false`,
  and SigNoz's self-hosted documentation says outright that there is no
  ingestion key and that auth and TLS belong at your proxy or ingress.

  **The counter-evidence, in the same breath, because it is the thing that
  would reopen this.** "Nobody turns it on by default" is well supported.
  "Nobody builds it in" is false: OpenObserve terminates TLS in-process, with
  documented `ZO_HTTP_TLS_ENABLED`, `ZO_HTTP_TLS_CERT_PATH`,
  `ZO_HTTP_TLS_KEY_PATH` and `ZO_HTTP_TLS_MIN_VERSION` settings and separate
  gRPC and syslog surfaces — and it built them *because* users objected to
  being made to run a reverse proxy for it, arguing in issue #2341 that an
  ingress adds unnecessary complexity. So this is deferred, not rejected. The
  same pressure arriving here is the signal to revisit, and it is a reason with
  an expiry date rather than a principle.
- Dashboard builder UI (user dashboards stay JSON files)
- Python / Go / browser SDKs

## Deferred *within* OTLP ingest

OTLP/HTTP logs ingest **has landed** — `crates/otlp/src/lib.rs` and
`otlp_http.rs`, `server.otlp_listen`. It left this list because
`bench/results/sdk-wire-value.json` showed the compression is the storage
engine's and not the SDK's, which makes "point your existing OpenTelemetry
pipeline at it" the adoption path rather than a nice-to-have. OTLP/JSON and OTLP/gRPC have since landed too — JSON because
`@opentelemetry/exporter-logs-otlp-http` sends it and refusing it refused the
most common Node deployment there is, gRPC because it is the Collector's own
default receiver protocol. What is still outstanding, with the reason rather
than a silence:

- **Verbatim `Resource` protobuf alongside the flattened blob.** `SPEC.md` §4.8
  says a `ROLE_RESTBL` blob *is* an OTLP `Resource` protobuf. Nothing has ever
  written that; every producer writes `\u{1}`-separated `key=value`, and
  `query::resource_attr` parses it back for `--host`. Storing real protobuf
  would be spec-conformant and break querying, so the spec was corrected
  instead. The cost is that array and kvlist resource attributes are rendered to
  text and cannot be recovered exactly. Storing both forms would fix it and is
  not worth a column yet.
- **`schema_url`, scope attributes, and `event_name`.** No column exists for any
  of them, and adding one is a `FORMAT_VERSION` bump — an on-disk contract
  change. Not carried at all today rather than carried under reserved attribute
  keys, because a reserved key that later becomes a column is a migration nobody
  asked for.
- **Reordering out-of-order batches.** OTLP batches need not be monotonic, and
  blocks are pruned on `ts_min`/`ts_max`, so out-of-order arrival widens ranges
  and degrades pruning. Accepted as-is; the loss is not yet measured.

## Ideas worth keeping

- **GPU-shaped column layout, and WASM decode in the browser.** Revisit, but
  only after the CPU read path stops doing orders of magnitude more work than
  it needs to, and only once slow queries are shown to be a real complaint
  rather than an assumed one.

  What [`query-shapes.json`](../bench/results/query-shapes.json) measures is
  why it is deferred rather than tried: on a full 3M-event scan, decode splits
  **1.1% decompressing / 5.3% decoding columns / 93.6% building the
  `Vec<Event>`** (summed CPU, bench VM). The building is
  variable-length heap allocation and pointer chasing, which is the worst thing
  to put on a GPU: GPUs cannot allocate. The GPU-shaped part is the column
  decode, and even there varint is sequentially dependent (element N's offset is
  not known without decoding N−1), so it needs a prefix-sum reformulation.
  Delta-of-delta is a prefix sum and would map well.

  The stronger objection is that it would accelerate the wrong thing. The read
  path's large wins are work it does not do: blocks ruled out before decode and
  rows never built past a full page. A GPU speeds up work that is done, by maybe
  5x; skipping it is worth more, and it has to be taken first or a GPU result
  measures nothing.

  It is also not novel, which matters for how it would be received: nvCOMP,
  RAPIDS cuDF's GPU Parquet reader, HeavyAI since 2013 and a decade of GPU
  compressed-scan papers all cover this ground.

  What **would** justify revisiting it:
  - a full-scan or aggregation workload over a wide time range, where the work
    is genuinely irreducible rather than wasted;
  - substring/regex matching over a fixed-stride layout, which is
    embarrassingly parallel and well studied — this is the one that might
    warrant *transcoding* a column into a GPU-friendly shape;
  - unified memory, which is a real advantage and removes the PCIe round trip
    that usually kills GPU query engines on small data. The counterweight is
    that the block payload of a whole 3M-event store is 4.6 MB, so the read
    path is not bandwidth-bound.

  **WASM is the more promising half and is a separate idea.** A Spark block's
  payload is about 391 KB for 26 MB of log text
  ([`storage.json`](../bench/results/storage.json)), so shipping *blocks* to a
  browser and decoding them client-side is a real bandwidth win and moves
  decode off the server entirely. That needs no GPU — the codec compiled to
  WASM would do it — and it composes with a hosted product in a way the GPU
  work does not.

  **The precondition for any of it:** nobody has established that query
  latency is a complaint against *this* engine. The external research found the
  category's pain is real (Alibaba engineers: a few seconds good, under a minute
  tolerable, several minutes frustrating; Loki timeout issues #3753, #4582,
  #7084). On 3M Spark events the slowest shape here, every line, takes
  3,310 ms, 381 ms to its first line; on corpus30 a `--contains` needle that no
  filter can rule out takes 4.4 s (`docs/BENCHMARKS.md` §4). Find the pain
  point before building for it.



- **Build-time template manifest.** The SDK uses first-use registration, which needs no
  build step. A manifest would add template linting and marginally better cold start.
  Superseded in part by the DX layer's tagged call-site IDs.
- **`unplugin` transform** for apps pre-bundled into a single file; the runtime loader
  hook covers everything else.
- **Drop SigNoz's per-row ULID.** Measured at 25.3% of their log storage. Not our code,
  but it is the single biggest saving available to them and worth reporting.
- **Sequence anomaly mining.** The sequence store records `hash(sequence) -> count`;
  mining it is deliberately unbuilt.

## Ingest and query speed

Measured against OpenObserve in `bench/openobserve/` (`LESSONS.md`) and with the
harnesses under `bench/`; each item has a number behind it.

- **Template mining is sequential.** `ingest-file` runs `prepare` on several
  threads (`map_in_order`, `crates/ingest/src/mined.rs`) and uses 1.9 to 2.5
  cores on the five Loghub corpora on the bench VM
  ([`ingest.json`](../bench/results/ingest.json)). Mining itself does not
  parallelise, and `bench/results/ingest-phases.json`
  (`why_mining_cannot_be_split`) argues it cannot be split: Drain rewrites
  templates as it classifies, so record N's template depends on records 1 to
  N-1. Its cost is algorithmic: `fast_match` (`crates/codec/src/drain/miner.rs`)
  is an O(clusters in the leaf x tokens) linear scan whose length guard never
  fires, because the leaf is already keyed on token count. More cores do not
  fix it. `bench/results/ingest-parallel.json` carries a
  `single_threaded_confirmed` key from an older build; ingest is not
  single-threaded, and no document should say it is.

  An ingest-rate comparison with OpenObserve is not like for like: OpenObserve
  sizes every pool to the machine (`ZO_QUERY_THREAD_NUM`, `ZO_HTTP_WORKER_NUM`,
  `ZO_JOB_RUNTIME_WORKER_NUM` all default to 0, all cores), and on the bench VM
  that is eight cores against logpress's 1.9 to 2.5.

- **Resolve `--contains` against the stored strings instead of the rows.** Two
  filters rule a block out before it is decoded: the byte-pair map, and the
  token filter (ADR 0012), which tests a needle's UUIDs and hex runs. A needle
  with neither, whose byte pairs all occur in a block, decodes that block. On
  corpus30, where payload dumps put nearly every byte pair in every block,
  `zzqqxxabsent`, which no line holds, decodes all 44 blocks and takes 4.4 s at
  the default block size, and `19.90.216.45`, which one line holds, takes 4.5 s
  ([`block-size.json`](../bench/results/block-size.json); ADR 0013 measures the
  same for SKUs). On Spark the byte-pair map rules out every block for
  `zzqqxxabsent` (3.9 ms).

  The distinct strings a needle could be matched against instead, the template
  literals and the global dictionary, are 156,858 bytes on Spark; that lookup
  costs 0.041-0.213 ms and prunes 96.8% of blocks for `OutOfMemoryError`
  (`bench/openobserve/LESSONS.md` §5). The tiering matters: template text alone
  finds 6.7% of `TaskSetManager`'s matches, because recurring values live in
  the global dictionary, and a day file has no map from a dictionary entry to
  the blocks that cite it. ADR 0013 proposes a per-block n-gram filter for the
  needles neither filter covers; it is not built.

- **Judging each dictionary value once, not each row.** Measured and not
  merged; the code is on branch `step4-per-value-predicate`. A template whose
  interior literals are all at least `needle.len() - 1` bytes is answered per
  value (the literal tail, the value and the literal head), cached per
  dictionary id; other templates use the per-row matcher. Answers are identical
  on every shape. Against the base binary, interleaved, median of 5, on corpus30
  and the 16M-line Spark store (2026-10-15, an Apple M4 Pro laptop): page,
  histogram and group-by for a rare, a middling and a common needle moved
  0.99-1.02x, and the predicate phase did not move. Two Spark shapes got slower
  (`OutOfMemoryError` page and histogram, 0.72x, under 110 ms). The estimate it
  was built on (5-13x on the predicate, `query-predicate-cost.json`) assumed the
  values tested per row are dictionary entries; where the predicate time goes on
  these stores is not attributed by column kind, and that measurement comes
  before another attempt.

- **The rare-needle inversion.** `--contains --limit 100` stops at the first
  block that fills the page, so it is fast for a common needle and slow for a
  rare one. On corpus30 at the default block size, `/api/v1/search` answers in
  479 ms from one block, and `19.90.216.45`, in one line, takes 4.5 s, reading
  every block. A rare UUID is fast: the token filter rules out every block that
  lacks it (438 ms, one of 44 blocks decoded). Searching for something rare is
  what an operator does during an incident, and for a value with no UUID or hex
  run in it this is the slowest query.

- **Query stats on by default.** `--explain` / `LOGPRESS_QUERY_STATS_JSON` carry
  more than OpenObserve's `took_detail`, but are opt-in, so nobody has them when
  they need them. A small always-on summary would close this.

- **Re-partition blocks during compaction, over data already ingested.**
  On corpus30 **every block spans every severity and every service**: 262,144
  events, severities `[5, 9, 13, 17, 21]`, 10 resources. So
  `blocks_pruned_severity` and `blocks_pruned_service` are correct and never
  fire, because sealing in arrival order mixes everything into everything. A
  `--min-severity 17` query with no `--limit` decodes all 44 blocks to find the
  ERROR rows.

  Partitioning at *ingest* fights itself: 10 services x 5 severities is up to 50
  open builders, each sealing at a fraction of `block_events`, so blocks get
  smaller, dictionaries get smaller and compression gets worse: the same trap as
  a low-volume tenant not earning the block benefit, recreated inside one store.
  And 50 open builders is 50x the working memory.

  Doing it at *compaction* has neither problem: ingest stays one open block in
  arrival order, and a later pass re-clusters sealed blocks by a low-cardinality
  key. Write-optimised path, read-optimised storage, which is what Parquet,
  Iceberg and ClickHouse all do. `[compaction]` rewrites blocks in one
  transaction with an event-count check, and merges only *small* blocks. **This
  is the item: a compaction strategy that re-clusters, and it must work on
  blocks already on disk, since the interesting stores are the ones that
  exist.**

  It may also switch on a fast path that does not fire on such a store:
  `--explain` reports `bucketing: 0 blocks counted by popcount, 44 row by row`,
  because interleaved services arrive out of time order. Clustering would likely
  restore the sorted-timestamp assumption the popcount bucketing needs.

- **Audit which block groupings pay at query time.** Before building the above,
  measure rather than assume. The candidate keys are severity (5 values, and the
  most common filter), `service.name` (10 here, unbounded in general), host, and
  template id. Each wants an answer to: how much does pruning improve on the real
  query shapes in `bench/query-surface/measure.py`'s *realistic* table; how much
  does clustering change stored bytes, using `logpress stats --columns` to say
  which encodings moved; and what does it cost at high cardinality, where a
  partition key with 10,000 distinct values would produce blocks too small to
  compress.

  The null hypothesis is that severity alone is worth it (five buckets, bounded,
  and the filter operators reach for first) and that service is not, because its
  cardinality is a customer's choice.

## Block size

`storage.block_events` is 262,144 events (`DEFAULT_BLOCK_EVENTS`). Lowering it
is the owner's decision, and nothing here changes it. The measurement is
`docs/BENCHMARKS.md` §4c, from
[`block-size.json`](../bench/results/block-size.json): Spark and corpus30 at
262,144, 131,072 and 65,536 events per block, on the bench VM.

What it shows:

- **Stored bytes rise as blocks shrink**: +3.7% at 131,072 and +11.3% at 65,536
  on Spark, +5.4% and +21.3% on corpus30.
- **A query that stops at its first block gets faster**: at 65,536 the newest
  100 lines, the first 100 errors and the first page of a common needle are
  2.2–3.1x faster on Spark and 1.9–2.9x faster on corpus30. A rare needle on
  Spark, whose three blocks the byte-pair map leaves, is 2.9x faster.
- **A query that decodes every block does not get faster, and at 65,536 gets
  slower**: on corpus30 `zzqqxxabsent` takes 4.42 s at 262,144, 4.25 s at
  131,072 and 4.90 s at 65,536, and `19.90.216.45` the same within 1%.
- **The token filter rules out less as blocks multiply**: the corpus30 UUID
  needle decodes one block at 262,144 and at 131,072 and four at 65,536 (388 ms,
  against 248 ms at 131,072), because the filter's false positives are a rate
  per block.
- **A needle the byte-pair map rules out costs a little more as blocks
  multiply**: 3.8 ms at 262,144 and 5.6 ms at 65,536 on Spark, from reading
  more maps.
- **`--histogram 1m` and `--group-by severity` over the whole store decode no
  block at any size**: the minute counters and block summaries answer them in
  4 to 5 ms.
- **`ingest-file` takes about the same time at every size**: 76 s against 71 s
  on Spark, 169 s against 159 s on corpus30.

What else bears on it:

- **A smaller block does not make the byte-pair map rule out more.** The map is
  a fixed 65,536-bit bitmap per block whatever `storage.block_events` is
  (`MAP_BYTES`, `crates/codec/src/bigram.rs`), and it rules a block out only on
  a clear bit. Log text uses a small, fixed set of byte pairs, and a block
  reaches nearly all of them at any size, so a smaller block does not let the
  map rule out more of the blocks a needle is not in.
- **A `--limit` row query decodes its first block alone** (`batch_cap`,
  `crates/query/src/scan/engine.rs`) and stops once the page is full, so for the
  page a log UI opens with, the block size is the scan. The page cap stops
  building rows once the page is full; what it does not remove is matching
  every row of the block it decodes (`predicate_ms`, `vars_ms`, `columns_ms`).
- **Anything that visits every block pays a fixed cost per block**, so it moves
  the other way from anything answered by one block.
- **Memory.** One open block is sized at 200 B/event
  (`BYTES_PER_EVENT`, `crates/config/src/ceilings.rs`): about 52 MB at 262,144
  events, 13 MB at 65,536.
- **`logpress advise` sweeps `block_events`** and recommends a value on stored
  bytes alone, so it does not weigh the query side.
