# 11. Decisions whose reasons left the code

**Status:** accepted, 2026-10-15
**Affects:** every crate

## Context

Code comments state what the code does and why it is correct. They do not
argue past choices, quote measurements as an argument, or name the options
that lost. Before this rule was enforced, many comments did exactly that.
Removing those arguments must not lose the decisions themselves, so each one
is recorded here with its evidence.

Each entry names the code, the decision, and the evidence. A results file
under `bench/results/` is the primary record where one exists; the figures
quoted here are what that file or the removed comment said.

## Codec

| Code | Decision | Evidence |
|---|---|---|
| `block/build/config.rs` | 262,144 events per block, not 65,536 | 30.8% smaller on disk, marginally faster. A 65,536 default helps row queries 3.3x and costs histograms 1.21x; unchanged pending an owner decision. |
| `block/build/seal.rs` | Trace bloom at 1% false positives, 524,288-bit ceiling | At 5%: a median of 2 empty blocks and 9.2 MiB decoded per lookup. 1% costs 0.41% of storage. A 262,144-bit ceiling capped the rate at 2.4%. |
| `block/build/compress.rs` | Columns compressed in parallel, claimed dynamically | 6.0x on 8 threads; about 1% of end-to-end ingest (`ingest-parallel.json`). |
| `block/codecs.rs` | Decompression reserves from the bytes in hand, never from `raw_len` | Highest ratios seen 10,485x and 10,080x, against zstd's limit of 32,768x; no column of 406,355 needed the growth path. |
| `block/codecs.rs` | No trained zstd dictionary for small per-event streams | 14% to 17% worse with one. |
| `column/encode.rs` | Some encodings ranked on compressed size | `logpress advise` found wrong picks on 30–49% of columns; one Hadoop column: 5,724 bytes frame-of-reference against 334 front-coded. |
| `column/encode.rs`, `block/codecs.rs` | The observed-time column has an encoding choice and its own divisor | 9.15% from frame-of-reference; the divisor gives 27% (ms) and 39% (µs); a millisecond clock is 46.6% worse undivided. |
| `column/opts.rs` | `measure_above_bytes` off by default | No threshold wins on both OpenStack and Hadoop. |
| `column/opts.rs` | `dict_cost_compressed` off by default | Hadoop 1,028,096 → 987,136 bytes; OpenStack 2,871,296 → 2,940,928. |
| `column/opts.rs` | Frozen dictionary membership off by default | HDFS 72.2 MB against 100.3 MB. Needs a better `worth_interning` rule first. |
| `column/decode_str.rs` | A shared packed dictionary per block | Values phase −44%, predicate +45% before packing; 57.5% of columns stop rendering per row. See ADR 0010. |
| `column/decode_int.rs` | Constant integer columns are recognised | Decoding them was 37% of the column phase on Spark, 13% on OTLP. |
| `block/decode/plan.rs` | The projection drops only group value and attribute columns and the string dictionary | Those are 69.0% and 13.1% of stored bytes; the rest is a few percent each. |
| `block/decode/walk.rs` | The predicate is timed only when there is one | Two clock reads per row were 19% of a histogram. |
| `drain/matcher.rs`, `block/decode/filter.rs` | Template shapes compiled once; rows that fail the filter are not built | Per-row filtering cost 2,319 ms against 104 ms (`query-predicate-cost.json`). |
| `drain/config.rs`, `config/src/ingest.rs` | Mining `min_matches` defaults to 2 | A third fewer templates for the same or fewer bytes (`template-splitting.json`). |
| `block/probe.rs` | Seam halves are deduplicated as they are learned | Without it the probe took 98 s where a full scan takes 1.6 s. |
| `block/probe.rs` | A block's row count is trusted up to 64 events per stored byte | The densest real block is 6.88 events per byte (`declared-store`). |
| `block/probe.rs`, `column/decode_str.rs` | The shared dictionary is tested once per block | Per column, the probe went from 1,433 ms to 7,353–13,593 ms on corpus30. |
| `block/probe.rs` | The needle searcher is built once per block | No measurable gain over `str::contains` per value (53.2 ms against 53.3 ms). |
| `semconv.rs` | `ATTR_TABLE_VERSION` is derived from the sorted key list | The removed comment, in `git show d782b38 -- crates/codec/src/semconv.rs`. |

## Wire, receivers

| Code | Decision | Evidence |
|---|---|---|
| `wire/src/proto.rs` | The forwarding credential needs protocol version 5 | A version-4 receiver ignores trailing bytes and unknown frames, so a field on 4 would be dropped without an error. |
| `receivers/Cargo.toml` | prost and the generated OTLP messages, not a hand-written decoder | 0.6% of the binary (`otlp-binary-cost.json`). |
| `receivers`, `otlp_receiver/grpc.rs` | OTLP/gRPC ships | +328,512 bytes (`otlp-binary-cost.json`). |
| `receivers/src/net/forwarder/queue.rs` | The forward queue drops and backfills; no backpressure | The removed comment, in `git show 169db90 -- crates/receivers/src/net/forwarder/queue.rs`. |

## Ingest, config, agent

| Code | Decision | Evidence |
|---|---|---|
| `ingest/src/writer/seal.rs` | A value is promoted to the global dictionary only when seen in a second block | Promoting on any second sighting: 47.6% more storage and 1,048,576 timestamp entries. |
| `config/src/profiles.rs` | `realtime` is not the default profile | `realtime-profiles.json`. |
| `agent/src/cli.rs` | The write path does not decode each block as it arrives | It would cost 2.4% of ingest. |
| `agent/src/logging.rs` | A hand-written JSON log format | `tracing-subscriber`'s `json` feature adds a dependency and nests fields differently. |
| `agent/src/auth.rs` | `forward_senders.last_seen` is never written | Writing it would make the per-handshake credential lookup write. That lookup opens `meta.db` read-only so a revocation applies on the next connection with no cache to invalidate. |
| Root `Cargo.toml` | zstd without `legacy` | 155,280 bytes smaller. |
| Root `Cargo.toml` | `toml`, not `basic-toml` | Keeps the error spans `Config::parse_error` points with; `basic-toml` would save about 100 KB. |
| `.clippy.toml` | `too-many-arguments-threshold = 8` | Clippy's default is 7; six functions carried `#[allow(clippy::too_many_arguments)]` when this was set. |

## OTLP

| Code | Decision | Evidence |
|---|---|---|
| `otlp/src/spans.rs` | A span is one row, not an enter row and an exit row | 10.21 against 15.48 block bytes per span (`span-as-events.json`). |
| `otlp/src/spans.rs`, `spans/lines.rs` | Span ids are renumbered by default; the arriving id is kept on request | 0.51 against 14.70 bytes per span (`log-span-ids.json`). |
| `otlp/src/metrics.rs` | Metrics are accepted though a time-series database stores a point smaller | VictoriaMetrics is 2.68x smaller; metrics are about 1.5% of points (`metrics-ingest.json`). |
| `otlp/src/metrics.rs` | One template per metric name; rows are not regrouped by series | Regrouping: 2.16x on a real capture, 1.37x synthetic; partial runs of 8 or 32 lose. |
| `otlp/src/model.rs` | The resource blob is `key=value` text, not the verbatim `Resource` protobuf `SPEC.md` §4.8 describes | `--host` reads `key=value`. `SPEC.md` is the side to correct. |

## Detect

| Code | Decision | Evidence |
|---|---|---|
| `detect/src/baseline.rs` | Quantile bands, not mean ± 3σ; decay 1.0; warm-up of 8 visits; counts from `rollup_1m`, not block metadata | `baseline.json`. The warm-up figure comes from BGL. |
| `detect/src/fingerprint.rs` | `Canon::Cycles` kept; thread ids are not an emitter | Cycles: 6% against 56% for run-length collapse (`path-fingerprints.json`). |
| `detect/src/rules.rs`, `rules/paths.rs` | Paths are ranked, not paged, and reported on a second sighting | 11 an hour, 432 in the worst hour, 40.2% of paths taken once (`path-fingerprints.json`). |

## Query, store, auth

| Code | Decision | Evidence |
|---|---|---|
| `query/src/scan/flags.rs` | `LOGPRESS_QUERY_PROBE` is off by default | corpus3: 1,525 ms with it against 509 ms without. `bench/results/contains-probe.json` holds the current figures. |
| `query/src/scan/cost.rs` | A block is split rather than scanned when `N + 8 > 5 * walk` | Timing table on `bench/data/q0-store`. |
| `query/src/scan/rollups.rs` | `--service` histograms are not answered from the counters; `--service` group-bys are | Not measured. |
| `query/src/cmd.rs` | Per-query counters go to stderr, not into an always-present `_summary` | `docs/QUERY-API.md` promises a plain row query returns only rows. |
| `query/src/api.rs` | The query API has no TLS and no users, roles or tenants | `docs/DEFERRED.md`. |
| `store/src/rollup_query.rs` | Templates are not counted per minute | `alert-rollups.json`. |
| `store/src/schema.rs` | No per-minute counter per template | 6.20M rows and 80.7 MB on corpus30, 19.4% of the store against 3.7% for `rollup_1m`; a five-minute grain still costs 60.5% of the rows (`alert-rollups.json`). |
| `store/src/schema.rs` | The global dictionary is stored as compressed chunks | One TEXT row per entry measured 41.7 MB for 31.8 MB of strings. |
| `store/src/schema.rs` | Day files set `auto_vacuum=INCREMENTAL` | Without it a compacted day file held 6.80 MB for 4.55 MB of blocks on the 3M-line Spark corpus. |
| `store/src/rollup_red.rs` | No duration or per-route breakdown in the RED rollup, and no service-keyed index | `red-rollups.json`. |
| `auth/src/lib.rs` | The query token file holds the plaintext | Hashing it means a different protocol, a new config key and a migration, to protect a value the client must hold anyway. |

## Consequences

A comment that needs a reason beyond the present code points here or to a
results file. A change that reverses one of these decisions updates its row.
