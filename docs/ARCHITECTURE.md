# Architecture

How the pieces fit, and why they are shaped the way they are. For the on-the-wire
contract see [`WIRE.md`](WIRE.md); for what to try next see
[`COMPRESSION-IDEAS.md`](COMPRESSION-IDEAS.md).

```
  your process                        one agent per host
 ┌──────────────────┐               ┌──────────────────────────────────────────┐
 │ @logpress/node   │               │  listener ──► WAL ──► BlockBuilder       │
 │                  │  Unix socket  │      │         (fsync)      │            │
 │  log.info(...)   │──────────────►│      │                      ▼            │
 │   │              │  length-      │      │                  seal every       │
 │   ▼              │  prefixed     │      │                  256k events      │
 │  ring buffer     │  binary       │      ▼                  or 5 seconds     │
 │  (drop-oldest)   │◄──────────────│    ACK after fsync           │            │
 └──────────────────┘   ACK         │                              ▼            │
                                    │                       meta.db  logs-YYYYMMDD.db
                                    └──────────────────────────────────────────┘
```

Twelve libraries and one binary. Every arrow points down, and Cargo enforces
it: a crate cannot name one above it, and a cycle is a compile error rather
than a convention. [`adr/0005`](adr/0005-detect-sits-above-query.md) argues the
one ordering that is not obvious, and
[`adr/0009`](adr/0009-what-enters-the-binary.md) the rule for what may become a
dependency of any of them.

| | |
|---|---|
| `crates/codec` | the storage format. Signal-agnostic, no I/O, no async. Column layout and what it bought: [`adr/0010`](adr/0010-packed-string-columns.md). |
| `crates/util` | formatting, clocks, host limits and thread fan-out. Depends on no other logpress crate; [`adr/0001`](adr/0001-a-utility-crate-and-what-may-live-in-it.md) is the rule for what may be added. |
| `crates/version` | the build stamp, and nothing else. No dependencies at all. |
| `crates/wire` | framing and payload codecs for the socket protocols, and the transport and HTTP/1.1 they run over. |
| `crates/config` | every setting: where it is declared, what it defaults to, and the rules it must satisfy before the agent starts. |
| `crates/otlp` | OpenTelemetry logs, spans and metrics, decoded into the codec's event model. |
| `crates/store` | one metadata database plus one SQLite block file per day, and everything that reads or repairs them. Every SQL statement in the tree is here; [`adr/0006`](adr/0006-the-store-owns-its-schema.md) says why. |
| `crates/auth` | the credential a forwarding sender holds, the proof it makes over a challenge, and the query API's bearer token. |
| `crates/ingest` | the write path: records in, a write-ahead log, group commit, sealed blocks out. |
| `crates/query` | the read path: the scan engine, the result cache, the HTTP query API. Opens a store read-only and takes no writer lock. |
| `crates/detect` | anomaly detection: what a signal normally does, what changed, and whether it is worth saying. |
| `crates/receivers` | the sockets: the SDK's own protocol, OTLP over HTTP and gRPC, and the forwarder that sends blocks upstream. |
| `crates/agent` | the process that wires them together: the command line, the run loop, the health probe and the advisor. Its allocator is [`adr/0008`](adr/0008-jemalloc-and-its-decay-settings.md). |
| `sdk/node` | `@logpress/node`, the client. No runtime dependencies. |
| `sdk/node/otel` | `@logpress/otel`, the OpenTelemetry distro. Same public API as the client, wrapping standard OpenTelemetry auto-instrumentation. Separate package because it needs real dependencies and the client's zero-dependency claim is load-bearing. |

---

## The idea the whole thing rests on

A log line is mostly constant. `user 8123 paid 4999 in 31ms` and
`user 9004 paid 250 in 12ms` share every byte except three numbers. Conventional
stores compress the *rendered* line and rediscover that redundancy with a
general-purpose compressor, over and over, in a window a few hundred kilobytes
wide.

logpress separates the two parts before storing anything:

- the **template** — `user {} paid {} in {}ms` — stored once for the life of the
  database, and
- the **variables** — `8123`, `4999`, `31` — stored in typed columns, one column
  per `(template, argument position)`.

Everything else follows from that split. A column holds one kind of thing, so it
can be encoded as that thing rather than as text.

## Write path

### 1. Getting the structure

Two ways in, and they differ only in where the template comes from.

**From an SDK** (`push_templated`): the app already told us the template, so
there is nothing to infer. The first call at a site sends the template text once
and caches the id; every later call sends `(site_id, typed values)`. No string is
ever formatted on the caller's thread — that is what keeps the call at ~75 ns.

**From raw text** (`push`): no SDK, just lines. `mask.rs` runs a regex pre-pass
replacing obvious variables (numbers, UUIDs, IPs, paths, quoted strings) with a
marker, then `drain.rs` mines templates with a fixed-depth parse tree — an
implementation of Drain. Two markers exist and both are escapable: `<*>` for a
masked span and `<#>` for a Drain wildcard.

Templates are immutable and versioned. When a cluster generalises, a *new*
template id is minted and the old one is superseded, so a block written last week
still decodes against the template it named.

### 2. Buffering, durably

`listener.rs` accepts a connection per client and hands frames to a single writer
thread. Before a batch is applied it is appended to a write-ahead log
(`wal.rs`); a 100 ms tick fsyncs once and acknowledges every batch that became
durable in that sync. This is group commit: one fsync amortised across every
client connected to the host.

The ACK is the client's only durability signal, and it means *fsynced*, not
*received*. Ordering matters and is not incidental — templates, attribute keys
and global-dictionary entries are all persisted **before** the block that
references them, because a crash in between would otherwise leave an undecodable
block.

### 3. Sealing a block

A block seals at 256k events or 5 seconds, whichever comes first. Sealing is
where the compression happens, and it is worth understanding the layout because
**layout alone was measured at 2.19x on identical data**.

Per-event streams stay in **arrival order**:

- `ts` — delta-of-delta, so a repeated timestamp costs one bit
- `sev` — 3 bits against a per-block table of the 7 commonest severities
- `repeat`, `obs`, `kind`, trace/span id presence

Variables are **transposed**: all values of argument 2 of template 7 form one
column. Each column is then encoded by whichever of 14 representations is
cheapest — `CONST`, `DICT`, `RLE`, `INT`, `INT_DELTA`, `INT_FOR`, `DEC`, `UUID`,
`IPV4`, `DUR`, `BOOL`, `HEX`, `FRONT`, `RAW` — chosen by measured cost, not by
type declaration. Every column is finally zstd'd. (Attribute columns use a
further seven `VT_ATTR_*` variants, which is why `column.rs` declares 21
constants rather than 14.)

**The canonical re-render rule** is what makes this lossless. A typed encoding is
only used if re-rendering reproduces the original text byte for byte. `007` is
not stored as the integer 7, because `7` does not render back to `007`. This one
rule is why the codec can be aggressive without ever being lossy.

Strings that recur *across* blocks are promoted into a database-wide dictionary
in `meta.db`, stored once for the life of the store. Promotion requires being
seen in more than one block — an earlier version promoted eagerly and cost 47.6%.

### 4. On disk

```
logpress-data/
  meta.db              templates, attribute keys, global dictionary, zstd dicts
  logs-20260819.db     one file per UTC day: blocks, blooms, stack traces
  logs-20260820.db
```

Split deliberately. Templates are global and must outlive any single day, while
blocks are the bulk and want to age out a whole file at a time — retention should
be `rm logs-20260818.db`, not a `DELETE` that leaves the file the same size. The
global dictionary lives in `meta.db` precisely so deleting a day file can never
orphan a reference.

Each block row carries `ts_min`, `ts_max`, a template bloom filter and a trace-id
bloom filter, so a query can skip a block without decompressing it.

**A day file appears whole or not at all.** It is built under a name no reader
looks at, then linked to `logs-YYYYMMDD.db` in one step. Applying the schema in
place used to leave a window: `PRAGMA auto_vacuum` writes page one, so between
the file appearing and `CREATE TABLE blocks` committing, the path held a valid
SQLite database with no tables in it — and every reader opens day files
read-only and selects from `blocks`. Eight readers watching the file being
created were told a table was missing 810 to 981 times over 200 creations. An
operator met it once a day, at the first block after midnight, and `stats`,
`query` and `facets` all failed on it. Wrapping the schema in a transaction does
not close the window, because `PRAGMA journal_mode=WAL` cannot run inside one.
Linking rather than renaming is also deliberate: a rename would replace a day
file another writer had already created, and every block in it.

### 5. Minute rollups

Human queries are a small share of the load. The rest is the same few hundred
count and rate queries, fired every 15 to 60 seconds by alert rules and
dashboards, forever. Those must never touch a block, so ingest keeps one running
counter in `meta.db`:

```
rollup_1m(bucket_min, service_id, severity)  -> rows
```

One minute is the grain because alert rules evaluate over 5m, 15m and 1h
windows, and a minute is the coarsest grain that answers all three with no edge
error. One second would be sixty times the rows and no alert asks for it.

**There is deliberately no per-minute counter per template**, and that was
decided by measuring one rather than by argument. It cost 6.20M rows and 80.7 MB
on `bench/corpus30` — 19.4% of the whole store against 3.7% for the table above.
It cost no measurable ingest time, which was itself worth knowing: removing 6.2M
of the 7.2M rollup rows left the ingest regression where it was. The explanation
offered at the time — that the cost was the walk over each block's rows rather
than the rows written — has since been measured directly and does not hold; see
below. Nothing cheaper worked either: the rows
are not a rare-template tail, since the busiest 10% of templates are 83% of them,
and a five-minute grain is still 60.5% of them while giving up the edge-free
window arithmetic one minute was chosen for. Template questions are answered from
`block_templates` instead, which is exact for any range that holds whole blocks
and an estimate for shorter ones. What that costs is stated plainly in
[`bench/results/alert-rollups.json`](../bench/results/alert-rollups.json):
minute-scale *template* rates are the one thing this store cannot answer without
reading blocks.

**It lives in `meta.db`, not the day file, and that is the decision with the
real reason.** Retention deletes a day file whole with `unlink`. A counter kept
inside one would die with the raw it summarises — and outliving that raw is the
entire point. `meta.db` is never pruned by retention, so the rollup gets its own
limit, longer than the raw one and enforced by `DELETE` because these rows are
small enough for one.

**The consequence has to be said plainly: a rollup that outlives its raw cannot
be recomputed. It has to be right the first time.** Three rules follow, and none
of them is optional:

- A counter moves exactly once per event, on the path that first makes that
  event durable — `Store::write_block`. Forwarding *is* an arrival at the
  receiving store, and a forwarded block reaches that same path, so a collector
  counts what reaches it once.
- **Compaction does not touch a counter.** A merge is a re-representation of
  events that were counted when they arrived, and `Writer::merge_blocks` refuses
  to commit a merge whose event count changed, so the delta is provably zero. It
  moves the watermark and nothing else.
- A watermark per day file records how far the counters have been folded, in the
  same transaction as the counters themselves. A crash between storing a block
  and counting it is therefore visible, and `Store::rollup_catch_up` repairs it
  before the writer starts. The same watermark is what makes a store written
  before the rollup existed detectable instead of silently answering zero.

**The counts come from the seal, not from reading the block back.**
`Store::write_block` used to decode every sealed block again and bucket its rows
a second time, because the counts the rollup needed were not in the sealed block.
The codec now produces them in the pass it already makes over those rows, as
`SealedBlock::minutes`, so the write path reads no payload and takes no id tables
at all. Timed over every block of a thirty-day store, that walk was 186 ns an
event — 2.6% of what an event costs to ingest, and about a third of the 6.82%
above rather than the bulk of it. [`bench/results/red-rollups.json`](../bench/results/red-rollups.json)
has both numbers and says plainly that the rest of that 6.82% is unattributed.

The walk was doing a second job as well: it proved the block just sealed could be
decoded before the day file was touched. Restoring it in full costs 2.4% of what
an event costs to ingest, against the 2.6% deleting it gained, so it has not been
restored. What runs on every seal instead is two cheap checks: the seal's own two
summaries of the same rows must agree, and the payload's directory must parse and
state the same time range the block is being indexed under — 1.6 ns an event,
0.02%, because a directory is sized by the block's structure rather than by its
rows. [`bench/results/day-file-atomicity.json`](../bench/results/day-file-atomicity.json)
has both numbers.

What that leaves uncovered is a block whose columns do not decode. It is still
stored, and still found afterwards by `logpress verify`, which reads every block
in a range back, or by `logpress reindex`, which reads them all.

**Rate and error rate per service come out of the same table**, grouped by
service instead of by minute — `logpress rate`, `Store::red_query`. One statement
over one index range, no block read, agreeing with a full scan service by service
on a hundred random windows, and well under a millisecond at p99 for "every
service, last hour" on a thirty-day store. **Duration, the third thing a dashboard usually wants, is not
there**, and no column was invented to make the name fit: a span is stored as one
event whose timestamp is its start and whose observed time is its end, so the
subtraction exists per row, but nothing summarised at seal time carries it,
nothing marks a row as a span, and a route is a span attribute rather than a
column. [`bench/red-rollups/README.md`](../bench/red-rollups/README.md) states
what each of those would cost.

A query over a range whose raw is gone is answered from the rollup and says so:
the answer carries the range the rollup covers and the earliest day raw still
exists for, because "no errors last March" and "no data last March" are
different answers.

`reindex` rebuilds the counters from surviving blocks — but only for the minutes
those blocks still account for every event of. Older rows keep what ingest wrote,
which are the correct ones.

What it costs is a direct function of event rate, and
[`bench/results/alert-rollups.json`](../bench/results/alert-rollups.json) has the
measurement: a bucket holding ten thousand events is a summary, and a bucket
holding four is a copy of the log with extra steps.

### 6. Compaction

A block that seals on its **age** trigger rather than its count pays a full
block's fixed cost — header, column directory, block dictionary, one zstd frame
per column — over a fraction of the events. That is the price of freshness, and
it is why the `realtime` profile costs 32% at 10,000 events/sec and nothing at
262,144.

Compaction takes it back afterwards. On a timer, on the writer thread,
`Writer::maybe_compact` picks one day file with at least two small blocks,
decodes them, pushes their events back through the same repack path a forwarded
block takes, seals one block, and swaps it for the originals in a single SQLite
transaction (`Store::replace_blocks`). One transaction, because a crash between
the insert and the deletes would either duplicate every event or lose them.

It is deliberately unhurried — one day file and one merge per pass — because the
pass runs on the writer thread and its cost is therefore ingest latency. On by
default; `[compaction]` in [`CONFIGURATION.md`](CONFIGURATION.md) has the knobs.

On 3,000,000 lines of Loghub Spark it recovers the whole of the freshness
penalty: 10,000-event blocks store 31.5% more on disk than 262,144-event ones,
and after compaction the same store is 0.2% above a full-block ingest, with
every line still rendering byte for byte.
[`bench/results/compaction.json`](../bench/results/compaction.json) has the
method and the two bugs the first measurement found.
`crates/agent/tests/compaction.rs` asserts the direction and, first, that not one
event or body byte changes.

## Fleet topology

This section is the mechanism. [`TOPOLOGY.md`](TOPOLOGY.md) is the choice: what
to deploy, how much disk it needs, and which of the obvious shapes are wrong.

One agent per host is the base case and needs nothing else. Setting
`forward.upstream` adds a second hop: the agent keeps everything it already kept,
and additionally offers each sealed block to a central instance running
`logpress collector`.

```
  host A                                    central
 ┌─────────────────────────────┐           ┌────────────────────────────────┐
 │ SDK ──► agent ──► meta.db   │           │ collector                      │
 │            │      logs-*.db │  sealed   │   decode with the SENDER's     │
 │            └─── block ──────┼──────────►│   tables, re-encode into       │
 └─────────────────────────────┘   TCP     │   ITS OWN id space             │
                                           │             │                  │
  host B                                   │             ▼                  │
 ┌─────────────────────────────┐           │   one block, many hosts,       │
 │ SDK ──► agent ──► meta.db   │  sealed   │   one shared dictionary        │
 │            │      logs-*.db │  block    │                                │
 │            └────────────────┼──────────►│   meta.db  logs-*.db           │
 └─────────────────────────────┘           └────────────────────────────────┘
```

`logpress collector` is the *same server* as `logpress run` — same listener, same
writer, same store — with its own default socket and data directory so the two
can share a host without colliding on the data-directory lock, and normally bound
to TCP rather than a socket file. It still accepts direct SDK connections.

Three properties are worth stating because each one is a decision:

- **The local store is never bypassed.** A block is sealed and written locally
  *before* it is offered upstream. A collector that acknowledged a block the
  agent then lost would leave the only copy on a machine that never had it.
- **Forwarding cannot stall ingest.** The forwarder is a separate task with a
  queue that drops its oldest entry rather than waiting. A collector that is
  down, slow or refusing has no effect on the SDK clients connected to the agent.
- **It is shipping, not replication.** A block reaches the queue once, at seal
  time. Nothing reads blocks back out of local storage to retry them, so a
  dropped, oversized or permanently refused block is simply not on the collector.
  The events are still in the agent's own store. [`WIRE.md`](WIRE.md) records
  where the protocol is specified to do better than this build does.

### The invariant the whole hop rests on

**Every id in a sealed block is scoped to the instance that minted it.**

A sealed block is self-describing about its own layout but is *not*
self-contained. It names templates, attribute keys and dictionary strings by
number, and those numbers are positions in tables owned by the store that wrote
it. Template id 7 is one line on one host and a different line on the next.

Read a foreign block against local tables and every id is still in range. Nothing
fails a bounds check, nothing raises an error — the block decodes cleanly into
the wrong logs: one host's line rendered with another host's template, a user
identifier substituted for a different user's, an attribute filed under someone
else's key name. This is the failure mode that makes forwarding hard, and it is
silent.

So the collector never carries a sender's number into a stored block. Every id is
**resolved to a string and re-interned**:

| the sender's… | travels as | the collector does |
|---|---|---|
| template id | `TEMPLATE_SYNC`: id, service, severity, text | `Miner::intern_template`, getting its own id |
| dynamic attribute key id (≥ 65,536) | `KEY_SYNC`: id, name | looks the name up in its own `KeyDict` |
| global dictionary id | `GDICT_SYNC`: id, text | hands the text to its own `DictBuilder` |
| static attribute key id (1..=915) | nothing — both ends compile the table | resolves locally, **only** because the two builds' `ATTR_TABLE_VERSION` matched at handshake |
| stack frame hash | the block frame's stack section | its own side table |
| block-local resource, scope and context indices | the block itself | re-interns each one; the indices mean nothing here |

Those tables are **per connection**, and deliberately so: the same number means
something different on the next one, so they must not outlive it. A reconnect
starts empty and every cited id travels again.

An id the block cites and the sender never synced is refused — the block is
rejected rather than decoded against anything local. The one exception is a
dynamic attribute key, where the *value* is in the block and only the *name* is
missing: that key is minted locally as `logpress.unresolved_key.<id>`, because
dropping the attribute would lose data silently where a synthetic name keeps it
and makes the gap visible in a query.

`Writer::repack` is the single place that translation happens, for both the
resealed-from-a-peer case and the compaction case, over a `Repack` enum with
exactly two variants. Compaction is the easier of the two — template and key ids
read out of our own store are already ours — but the block-local resource, scope
and context indices are *not*, and are re-interned on both paths. An enum rather
than a trait so the compiler forces every translation site to handle both, which
is what stops resealing and compacting coming to disagree about it.

`crates/agent/tests/forward.rs::colliding_ids_from_two_forwarders_do_not_merge`
is the test: two agents that mint identical template, key and dictionary ids,
forwarding into one collector, with every line asserted to come back rendered by
its own host's template and attributed to its own host.

### What the collector gains by resealing

Reseal is a full decode plus a full encode. It buys correctness, as above, and it
should also compress better than any
one sender: a collector merges many hosts' events into one block with one shared
block dictionary, one shared global dictionary, and templates it has already seen
from other hosts. More events per seal is the lever this format responds to most.

The magnitude of that gain is unmeasured. Everything in `bench/results/` is
single-stream, so nothing in the tree says what merging N hosts into one block is
worth. The direction is not in doubt — the same lever is measured at −30.8% for
256k-event blocks over 64k ones — but the number is not ours to quote yet.

That first sentence used to call reseal "the most expensive thing a collector
does", and the superlative is deleted rather than corrected.
[`forward.json`](../bench/results/forward.json) measures resealing *faster* per
event than the same binary ingesting the same events over OTLP, which refutes it
— but that run flags itself as predating the forwarding handshake and records a
1-minute load average of 14.65 on a 12-core machine, so it cannot support a
replacement figure either. `docs/WIRE.md` lost the same sentence in `16fdc6c` for
the same reason. What reseal does is a full decode plus a full encode; that is
true, it is what the paragraph is for, and it needs no superlative.

## Read path

`query.rs` prunes in three stages, cheapest first: the SQL range index on
`(ts_min, ts_max)`, then the service list and — for `--trace-id` only — the
per-block trace-id bloom, then the predicates against decoded events.

Between the first two stages and the block read sits the **result cache**
(`query_cache.rs`), which can remove the read entirely. What it stores is one
sealed block's contribution to one question, keyed on the block. That is what
makes a hit provably the same answer rather than a fresh-enough one — a sealed
block never changes — and it is also what makes a *moving* window hit: two asks
of "the last fifteen minutes", thirty seconds apart, differ only in the one
block the lower edge cuts through. It is disk-backed under
`<data_dir>/query-cache/`, bounded by eviction, and counted apart from the
store. See [`CONFIGURATION.md`](CONFIGURATION.md#the-result-cache).

> **Corrected.** This paragraph used to say the blooms were consulted at stage
> two. They were not: both filters were built on every seal and written to
> every row, and `Bloom::contains` had no caller outside its own tests. Worse,
> the trace-id filter was sized on the number of *events carrying* a trace
> rather than distinct traces, and clamped to 32,768 bits, which gave a full
> 262,144-event block 0.125 bits per item and a false-positive rate near 63% —
> so even once read it would have pruned almost nothing. Both are fixed, and
> the filter is now read only when there is a `--trace-id` to test against it,
> because it is ~40 KiB of BLOB that every other query has no use for.

The trace-id bloom is the only index that can skip a block **without reading
its payload**: `Store::scan_blocks_for_trace` selects the filters in one pass
and fetches payloads only for the blocks that survive. Sized for a 1%
false-positive rate and measured at 1.00% over 8.8 million block decisions on
the thirty-day corpus, which is a median of one block read per trace lookup —
the one that holds it — and a median of none for a trace the store does not
hold. It costs 0.42% of stored block bytes.
A false positive costs one wasted block decode; a false *negative* would
silently return fewer lines than the store holds, so
`the_trace_bloom_never_gives_a_false_negative` checks that exhaustively at the
codec level and `every_line_of_every_trace_comes_back` checks it end to end.

> **Corrected again.** The 3.75% this used to quote, and the +1.24% storage
> beside it, were measured on a four-block, 7 MB store. Neither survived the
> thirty-day corpus. The filter as shipped measured **5.04%** there — it was
> doing exactly what a 5% target asks for — which admitted a median of two
> blocks holding nothing on top of the one that did, and it cost **0.28%** of
> stored block bytes, not 1.24%. The ceiling was not the problem: the largest
> filter used 81% of it. The target was. Retuning to 1% moves storage from
> 0.28% to 0.42% and the median lookup from three blocks decoded to one, and it
> needed the ceiling raised as well, because 1% does not fit under 262,144 bits
> for the ~34,000 distinct traces a full block holds. Both numbers, and the
> curve between them, are in `bench/results/codec-bloom-minutes.json`.

### How the trace filter scales with the store

**1% is a tuning parameter, not a constant, and it was tuned against 44 blocks.**

A trace lives in one block, so every other block the filter admits is a decode
that returns nothing. What that costs is the rate times the number of blocks a
lookup considers — and the second half grows with the store while the rate
stays where it was set.

Nine points were measured on the thirty-day corpus, which holds 44 blocks
([`../bench/results/codec-bloom-minutes.json`](../bench/results/codec-bloom-minutes.json)):

| target | ceiling, bits | modelled rate | filter, % of blocks | empty blocks per lookup |
|---:|---:|---:|---:|---:|
| 5% | 262,144 | 5.03% | 0.28% | 2.162 |
| 3% | 262,144 | 3.00% | 0.32% | 1.290 |
| 2% | 262,144 | 2.45% | 0.34% | 1.054 |
| 2% | 524,288 | 2.01% | 0.36% | 0.864 |
| 1% | 262,144 | 2.43% | 0.34% | 1.044 |
| **1%** | **524,288** | **1.00%** | **0.42%** | **0.432** |
| 0.5% | 524,288 | 0.50% | 0.49% | 0.216 |
| 0.2% | 524,288 | 0.21% | 0.57% | 0.088 |
| 0.1% | 524,288 | 0.11% | 0.64% | 0.047 |

Two of the nine rates were also measured directly, over 8.8 million block
decisions each: 5.04% for the old target and 1.00% for the shipped one. The
other seven are modelled from the sizing, and the last column is derived —
it is the rate times the 43 blocks that do not hold the trace.

The two rows at 262,144 bits are the ceiling doing the deciding rather than the
target: a full block holds ~34,000 distinct traces, which does not fit under 1%
in that many bits, so 1% and 2% land in the same place.

The last column is the one that moves with the store, because the block count is
half of it. At the shipped 1%, a store of about **215 blocks** is back where 44
blocks were at 5%, and a 500-block store — `storage-5gb.json` reached 412 —
admits about 5 empty blocks a lookup, more than twice what the old target cost at
44. Each one is a block decoded and thrown away: 9.2 MiB decompressed and 9.38 ms
of the lookup.

The target is `TRACE_BLOOM_FP` in `crates/codec/src/block/build/seal.rs`. It is a
compile-time constant with no setting behind it, so lowering it is a rebuild and
a reseal, not a configuration change. Filters already written keep the rate they
were built with.

The template bloom is still built, still stored, and still read by nothing —
there is no `--template` flag for it to serve. It is ~1 KiB per block and is
left in place because the flag is plausible; if it is still unread when the
query surface next changes, it should go.

`--host` is deliberately in the third stage and not the second. A collector's
blocks *mix origins* — resealing many forwarders' events into one block is the
whole point of the hop — so there is nothing block-level to prune on. The filter
reads `host.name` out of each event's resource entry, which is resolved once per
block rather than once per event because the resource table has a handful of
entries and an event only names an index into it. It does not ask where the
resource came from: an event ingested by this agent matches whenever its own
resource names the host, which any OTLP exporter with a host detector sets.

Blocks are independent, so they decode on several threads and are consumed in
timestamp order. The first block is decoded alone, because a `--limit 10` is
usually answered by it and decoding a whole batch for ten lines would be slower
than not parallelising at all.

**Decoding is 96% of a query** — 1,608 ms against 23 ms of predicate work on a
3M-event scan. Every optimisation worth making is therefore about decoding less,
not filtering faster. What is still slow is recorded in
[`../bench/results/query-baseline.json`](../bench/results/query-baseline.json):
a one-second window still decodes a whole 256k-event block, and a substring query
still renders every body.

## Why the SDK matters to the format

Owning the client is not a convenience, it changes what can be stored:

- **The template arrives for free.** No mining, no heuristic, no misparse.
- **Types survive.** An integer arrives as an integer instead of being recovered
  from text by a regex that might be wrong.
- **Identifiers can be chosen.** A random trace id costs 2.090 bytes/event; a
  counter-derived one costs 0.027 — a 77x difference, because a random id in a
  fixed-width column is incompressible by construction. This only applies to
  traces the SDK actually roots; adopted W3C ids are whatever the caller sent.

## Deliberate non-goals

Recorded so the shape is not mistaken for an oversight: no clustering, no
multi-tenancy or RBAC, no query language yet.

**OTLP ingest used to be on this list and is not any more.** It moved because a
measurement moved it: `bench/results/sdk-wire-value.json` held the storage
engine constant and varied only the wire format, and found the SDK worth 1.02x
on stored bytes across three real corpora — 0.91x on OpenStack, where it was
*worse*. The compression is the columnar block format's, and it needs nothing
from the application. That makes "point your existing OpenTelemetry pipeline at
it" the adoption path, not a concession. `server.otlp_listen` turns it on;
`docs/DEFERRED.md` records the parts of OTLP still outstanding.

**Forwarding is not replication and does not make this a cluster.** Every
instance is an independent store that answers queries for what it holds. There
is no consensus, no leader, no sharding, no failover, and no guarantee that a
collector's copy is complete — a block reaches the forwarder's queue once, at
seal time, and is not retried from local storage.

**A forwarder authenticates. An SDK client on the same port is refused.** Since
`b44dc72` a sender proves its identity before a collector accepts a block —
`Conn::peer` stays `None` until a proof verifies, and there is no opt-out. That
credential gates the *forwarding* frames only, and for a while nothing gated the
others: `T_LOG_BATCH` reached `apply_batch` with no check at all, so anything
that could reach a collector's TCP port wrote records directly, declaring any
service and host it liked. `ca673cd` closed that door rather than adding a second
lock to it. `net/listener.rs` refuses `T_LOG_BATCH`, `T_TEMPLATE_REG` and
`T_KEY_REG` on a network endpoint — the three frames only an SDK ever sends — and
closes the connection, which is the only refusal this protocol can express.

An agent's Unix socket keeps all three. It is unauthenticated by design and
assumes a trusted host, and that assumption is the one thing that ever kept the
SDK door defensible; it does not survive being moved to TCP. So an SDK writes to
the agent on its own machine and that agent forwards, which is the one shape
where a record's origin is better than a claim. `SECURITY.md` has the position
and `docs/TOPOLOGY.md` has the deployment.

## Invariants a contributor must not break

- `decode(encode(x)) == x`, byte for byte. Enforced by property tests, golden
  snapshots of four Loghub corpora, and a 500k-line round-trip per full corpus.
- A block is decodable using only itself plus `meta.db`.
- Anything a block references is persisted before that block.
- **Ids in a sealed block belong to the store that minted them.** A block from
  anywhere else is decoded against *that* sender's tables and re-interned; no
  sender-assigned number is ever carried into a stored block. Getting this wrong
  does not raise an error — it stores the wrong logs. Every id-space translation
  goes through `Writer::repack` so there is one place to get it right.
- **The same records store the same bytes, on both write paths.** `ingest-file`
  has held this since it was written, pinned by `bench/ingest-parallel/digest.py`
  over two full corpora. The live OTLP path did *not*, and nothing noticed for a
  long time because no test reached `apply_export` at all: span renumbering
  evicted traces on `Instant::now()`, so how long a run took decided which log
  lines kept a real span id and which got a number — `Bytes` where the other run
  wrote `Int`. Eviction now reads the newest event timestamp instead, which is
  also what makes a WAL replay reproduce what the original run stored rather
  than what replaying hours in seconds would produce. `span_id_ttl_secs` keeps
  its meaning and measures it in the logs' clock; the capacity bound beside it
  is what caps memory and is untouched, so a producer with a skewed clock can
  shift eviction timing and never blow the table. Measured in
  `bench/results/otlp-determinism.json`.

  **The one deliberate exception, and it is the wall clock too.** A block seals
  when it fills *or* when it reaches `storage.block_max_age_ms`, and a live
  agent on a slow feed hits the age trigger — so its block boundaries follow
  real time, and two agents fed the same records at different rates store the
  same events in different blocks. That is not a defect: an agent that only
  sealed on fill would hold a half-empty block open for as long as its input was
  quiet, which is the opposite of what a log store is for. It does not arise in
  a benchmark or a replay, where the input arrives as fast as it can be read and
  blocks fill long before they age. `[capture]`'s trace hold/follow table was
  checked for the same class of defect and is clean: it is bounded by
  `trace_context_hold_lines` and a first-seen queue, with no clock in it.
- A block is durable locally before it is offered to anything else.
- Compaction replaces blocks in one transaction and refuses to do so if the event
  count changed.
- **A block id, inside a living day file, is never handed out twice.** The
  result cache depends on it: an answer names the block it is about, and an id
  reused by a different block would make that answer a lie. `blocks.id` is
  `AUTOINCREMENT` for this reason. The one way to break it is to unlink a day
  file and write that stamp again, which is why `Store::enforce_retention`
  throws the cache away when it deletes one, and why `Store::expire_rollup`
  clears that day's watermark.
- **A minute-rollup counter moves exactly once per event, on the path that first
  makes it durable, and never again.** Compaction, reindex and retention may move
  the watermark or delete whole rows; none of them may add to one twice. A
  rollup can outlive the raw that would prove it wrong.
- Format constants — `FORMAT_VERSION`, `BLOCK_MAGIC`, the `ROLE_*`, `VT_*`,
  `KIND_*` and `GK_*` values, `SEV_TABLE_MAX` — are on-disk contract. Adding a
  new `VT_*` requires a `FORMAT_VERSION` bump, because an older reader must
  refuse the block rather than misparse it.
- Encoding *choices* are free to change at any time. Which representation wins is
  a cost decision made at write time and recorded in the column, so the reader
  never needs to agree with the writer's reasoning.
