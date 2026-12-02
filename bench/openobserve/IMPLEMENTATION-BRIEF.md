# Implementation brief: what the OpenObserve comparison says to build

Hand this to the implementing agent. Everything below has a measurement behind
it, recorded in `bench/results/openobserve-real-corpus.json`,
`bench/results/openobserve-query-spark.json` and `bench/openobserve/LESSONS.md`.
Read `LESSONS.md` first — it also lists three claims that were withdrawn after
measurement, and you should not resurrect them.

---

## The one invariant you must not break

**Ingest is deterministic: the same corpus and the same build produce
byte-identical output.** `docs/BENCHMARKS.md` says so explicitly, the
`VT_INT_DELTA` result was confirmed by two independent runs agreeing exactly,
and `crates/agent/tests/advise.rs::baseline_bytes_match_a_real_ingest_file_run`
pins the advisor's in-memory ingest against a real `ingest_file` run.

This is the hard constraint on task 1. Template ids are assigned in the order
records are first seen, so any scheme that mines records concurrently will
produce different template ids depending on thread scheduling, and every
recorded byte figure in `bench/results/` becomes unreproducible. **If you cannot
keep determinism, stop and report rather than trading it away.**

---

## Task 1 — Multi-core ingest (~~highest priority~~ largely done, 2026-08-26)

> **This task has been partly built since the brief was written. Read this box
> before the section under it, which is preserved as the original brief.**
>
> `std::thread::scope` is now in the ingest path —
> `crates/agent/src/ingest/mined.rs:115` inside `map_in_order`, reached via
> `prepare_batch` (`mined.rs:130`) from `ingest/writer.rs:1406` and
> `ingest/writer.rs:3731`. The Linux campaign at commit `9e865d7` measures
> **1.82-2.92 cores** on the gated ingest configuration across five
> corpora and both ISAs (`../out/campaign-aarch64/ingest.json`,
> `../out/campaign-x86_64/ingest.json`). Two of the three approaches sketched
> below landed and both preserved byte identity: parallel `prepare`
> (`../results/ingest-parallel-prepare.json`) and the parallel seal.
>
> What it bought, digests unchanged: Thunderbird **51,716 → 243,465 rec/s**,
> 4.66x cumulative; Spark 1.54x. Half of that is not threading at all but a
> 64-bit per-template word fingerprint that removed the work rather than
> spreading it (`../results/drain-fingerprint.json`, 2.64x on Thunderbird alone).
>
> **The claim below that ingest is single-threaded is dead. Do not resurrect
> it.** What survives is that *mining* is ordered and stays ordered — see
> "The approach that preserves determinism", which is still the right shape and
> is what the remaining sequential half is.

### The measurement (as recorded 2026-08-23, now superseded)

`ingest.rs` and `mined.rs` contained no threading. Confirmed during a 100 GB run:
**load average exactly 1.00**, with the OpenObserve container beside it at 0.22%
CPU, so this was genuinely single-threaded rather than contended. That reading
was true of that binary. It is not true of this one, and the 0.22% container
figure is the only part of it still worth quoting.

Single-core rates, one machine, same binary — **pre-parallel-ingest**:

| corpus | templates | rec/s | MB/s |
|---|---:|---:|---:|
| Spark | 285 → 373 | 342,159 → 334,441 | ~35 |
| Thunderbird | 5,726 | 66,135 | 10.39 |
| Thunderbird | 11,372 | 52,504 | 7.90 |

Current rates, on eight Linux cores at `9e865d7`, are in
`bench/openobserve/LESSONS.md` §6b: Spark 213,133 rec/s (aarch64) and 319,375
(x86_64); Thunderbird at 11,800 templates 107,691 and 158,890.

OpenObserve auto-sizes every pool to the machine — `ZO_QUERY_THREAD_NUM`,
`ZO_HTTP_WORKER_NUM`, `ZO_GRPC_RUNTIME_WORKER_NUM`, `ZO_JOB_RUNTIME_WORKER_NUM`,
`ZO_FILE_MERGE_THREAD_NUM` all default to `0` = all cores — and accepted
260,000-380,000 rec/s on 8 vCPU. **No ingest-rate comparison against OpenObserve
may be quoted without stating logpress's core count**, which is now two to three
rather than one. The two numbers are still not like-for-like: theirs is their
K8s corpus over HTTP from a second VM, ours is Loghub read from a local file.

### Where to start

**Profile before parallelising.** Do not assume the cost is in Drain. The
`advise` output shows every column encoding candidate being *really compressed*
at zstd 7 to choose between them, which is a lot of compression work per sealed
block. Get a flamegraph of `ingest_file` on Loghub Spark and on Thunderbird —
they will likely disagree, because Spark has 416 templates and Thunderbird
11,800 — and let that pick the approach.

### The approach that preserves determinism

Pipeline parallelism, not data parallelism:

- **Stage 1, sequential and unchanged**: read, fold records (`Records`), mine the
  template (`MinedIngest::push`, `crates/agent/src/ingest/mined.rs:264`), assign the
  template id. Keeping this single-threaded is what keeps template ids
  deterministic. It is also the cheap half if the profile says compression
  dominates.
- **Stage 2+, on a pool**: once a block is full (`Pushed::BlockFull`), sealing it
  is independent of the next block's mining. Column selection, candidate
  compression and the zstd encode of a sealed block can run on a worker while
  stage 1 fills the next block. Blocks must still be *written* in order, because
  `flush()` in `ingest.rs` writes templates and global-dict entries before the
  block that cites them.
- **Within a sealed block**: the per-column encoding sweep is embarrassingly
  parallel across columns and is a strong candidate for `std::thread::scope`.

`crates/agent/src/query/scan.rs:708` already uses `std::thread::scope` to decode
blocks in parallel and is the pattern to copy — measured at **7.4-8.3 cores** on
a 12-core machine, so the query side already does this well.

### Acceptance

1. `cargo test` passes, including `advise.rs`.
2. **Byte-identical output**: ingest Loghub Spark and Thunderbird before and
   after; the data directories must match byte for byte, and Spark must still be
   24,883,200 bytes with 416 templates.
3. A new `bench/results/` entry recording rec/s and MB/s per core count (1, 2,
   4, 8) on at least Spark and Thunderbird, following the house rules in
   `docs/BENCHMARKS.md`.
4. Report the speedup honestly, including where it is sublinear and why.

---

## Task 1b — Two things that are already stored and never read (do these first)

Cheapest work on this page. No new storage, no new format, no algorithm — both
are metadata logpress already writes on every seal and then ignores at query
time. Found on the 146.6 M-record corpus; see
`bench/results/openobserve-query-k8s.json`.

### Severity pruning never fires

`--min-severity 17` against a corpus that is 100% INFO:

```
blocks_total 560   blocks_decoded 560   events_scanned 146,630,256
events_matched 0   bytes_decoded 3,744,433,908   elapsed 14,641 ms
```

`block_meta.max_severity` is written on every seal, and its schema comment in
`store.rs` states the intent verbatim: *"Highest severity any row carries. A
query for warnings and above rules a block out on this one integer, with no join
and no payload read."* All 560 blocks have `max_severity` 9, the query asked for
17, and all 560 were decoded regardless. There is no `blocks_pruned_severity`
counter in the query stats at all, which suggests this was never wired rather
than that it regressed.

Expected after the fix: 560 blocks pruned, zero bytes decoded, answer in
milliseconds instead of 14.6 seconds. Add the counter alongside
`blocks_pruned_service` and `blocks_pruned_bloom` so it is visible in
`--explain`.

### `--histogram` ignores the rollups that `count` already uses

| | time | blocks decoded |
|---|---:|---:|
| `logpress count` | **2 ms** | none |
| `--histogram 1m` | **13,605 ms** | 560 |

`rollup_1m(bucket_min, service_id, severity, n)` holds **2,445 rows** for this
corpus, and the histogram returns **2,445 buckets**. The per-minute counts are
already materialised; the histogram path decodes every block instead. Same
question, same table, 6,800x apart.

`logpress verify` already exists to check the counters against a full scan, so
correctness has a ready-made test: the rollup-served histogram must equal the
scanned one.

---

## Task 2 — A result cache

### The measurement

The single largest gap found. Spark substring search:

| | latency |
|---|---:|
| OpenObserve, result cache on | **2.85 ms** |
| OpenObserve, result cache off | 373.32 ms |
| logpress | 598.63 ms |

**131x.** logpress has no cache at any level — confirmed by grep, there is no
`result_cache`, `query_cache` or `response_cache` anywhere in
`crates/agent/src/`.

### Copy the shape, from their `config.rs` at v0.92.2

| setting | their default | note |
|---|---|---|
| `ZO_RESULT_CACHE_ENABLED` | **true** | query → result, **disk**-backed |
| `ZO_RESULT_CACHE_SELECTION_STRATEGY` | `overlap` | serve from a *partially overlapping* cached range |
| `ZO_DISK_CACHE_ENABLED` | **true** | `time_lru` eviction |
| `ZO_DISK_CACHE_GC_SIZE` / `_INTERVAL` | 100 MB / 60 s | bounded by eviction, not by refusing to cache |
| `ZO_MEMORY_CACHE_ENABLED` | **false** | memory caching is off by default |

Two design points, both important:

**`overlap` is the whole trick.** A dashboard asking for "the last 15 minutes"
every 30 seconds shifts its window on every call, so an exact-match cache never
hits — which is why naive result caches disappoint. An overlap-aware cache
serves the 14.5 minutes it already holds and computes only the 30-second delta.

**logpress can make a stronger guarantee than OpenObserve.** A sealed block is
immutable. Key the cache on the set of sealed block ids a query covered, and a
hit is *provably* identical to recomputing — not merely probably fresh. Only the
open block needs recomputation. OpenObserve has no such guarantee and has to
expose `result_cache_ratio` so callers can judge; we can be exact.

Bound it on disk under the data directory with LRU eviction, not in memory, and
make it configurable under `[query]` in `logpress.toml` per
`docs/CONFIGURATION.md`.

### Acceptance

A benchmark showing repeat-query latency with and without the cache, on the
shapes in `bench/openobserve/measure_query.py`, plus a test proving a cache hit
returns exactly what a cold run returns.

---

## Task 3 — Resolve `--contains` against stored strings, not rows

### The measurement

`--contains` today tests every row against the template's own text
(`crates/codec/src/drain.rs`, `TemplateMatcher::matches`). It does not render
the body -- the walk is shared with `render`, so the two cannot disagree -- but
it is still per row. On Loghub Spark, 16,075,117 records, every case decoded
**62 of 62 blocks with 0 pruned**:

| needle | `--limit 100` | count all | matched |
|---|---:|---:|---:|
| BlockManager | 206 ms | 1,546 ms | 2,773,022 |
| TaskSetManager | 221 ms | 1,744 ms | 47,889 |
| **OutOfMemoryError** | **1,773 ms** | 1,759 ms | **4** |
| absent token | 1,600 ms | 1,586 ms | 0 |

**The inversion is the point: the rarer the needle, the slower the query.** A
common needle stops early because `--limit 100` is satisfied in the first block.
A rare one cannot stop. Searching for something rare is what an operator does
during an incident, and today it is the slowest query in the system.

### What to build

The strings are already deduplicated on disk. For Spark:

| | bytes |
|---|---:|
| template literal text (`meta.db`.`templates.text`) | 39,349 |
| global dictionary (`meta.db`.`global_dict`, 84,266 entries) | 117,509 |
| **total searchable** | **156,858** |
| OpenObserve's tantivy index over the same corpus | 172,022,236 |

A tiered resolver:

1. needle in template literal → every row of that template is a hit
2. needle in the global dictionary → every row citing that entry is a hit
3. needle in a block's column dictionary → hits within that block
4. otherwise → today's per-row `TemplateMatcher`, on surviving blocks only

**Do not implement tier 1 alone.** Measured: template literals contain
`TaskSetManager` in 28 of 416 templates but account for only **3,203 of 47,889
matches (6.7%)**. The rest arrive as `<#>` markers — values promoted into the
global dictionary. Tier 1 alone would return a confidently wrong count.

`block_templates(block_id, template_id, n)` already exists with an index on
`(template_id, block_id)`, in each per-day `logs-YYYYMMDD.db` (not `meta.db`).
It is exact rather than probabilistic and carries a row count, so **a count of a
substring needs no block read at all**.

Measured lookup cost via `bench/openobserve/template_prefilter_probe.py`:

| needle | lookup | templates | blocks | prunable |
|---|---:|---:|---|---:|
| OutOfMemoryError | 0.145 ms | 1 | 2 of 62 | **96.8%** |
| aborting job | 0.084 ms | 2 | 9 of 62 | 85.5% |
| TaskSetManager | 0.213 ms | 28 | 16 of 62 | 74.2% |

### Correctness traps

- **Zero template matches is not proof of absence.** The dictionaries must be
  checked before answering "no results".
- **A needle can straddle a literal/wildcard join** — `stage 3` where `stage ` is
  template text and `3` is a param value. Neither half contains it. Treat such
  templates as "may match" and fall through to tier 4; never exclude on tier 1
  evidence alone.
- `TemplateMatcher` is already correct and carries a
  `TemplateMatcher == render().contains()` equivalence test, including a
  proptest over generated templates and needles. Keep it as the fallback and
  keep that test. (It superseded `render_contains`, which walked the pieces
  again for every row; that function is gone.)

---

## Task 3b — Index the dictionary, not the data (the strongest idea here)

An inverted index answers "where does this word appear" and costs a new file
proportional to the number of *rows*. logpress already deduplicates every
distinct string, so there is a far smaller thing to index. Measured:

| | Loghub Spark | their 100 GB K8s corpus |
|---|---:|---:|
| records | 16,075,117 | 146,630,256 |
| template literal text | 39,349 B | 4,586 B |
| global dictionary | 117,509 B | 987,126 B |
| **all distinct text** | **156,858 B** | **991,712 B** |
| OpenObserve's tantivy index | 172,022,236 B | 1,492,531,718 B |
| **ratio** | **1,097x** | **1,505x** |

**One megabyte of distinct strings covers a hundred gigabytes of logs.** A real
substring index — suffix array or FM-index — over 1 MB costs perhaps 4-5 MB and
answers substring queries **exactly**, with no false positives and no per-row
work. Resolve needle → dictionary ids and template ids, then map those to blocks
through `block_templates` and the block dictionaries.

This is the thing to build. It is not a cheaper approximation of an inverted
index; it is an exact index over a set 1,500x smaller.

## Task 3c — Per-block token/trigram bloom, for what the dictionary misses

A value too rare to be promoted into the global dictionary lives only in a
block's own columns. For those, prune blocks with a bloom.

**The machinery already exists and is already used.** `crates/codec/src/bloom.rs`
has `Bloom::with_capacity_max(n, fp, max_bits)` clamped to 65,536 bits; the
`blocks` table already stores `traceid_bloom` and `template_bloom` as BLOBs; and
`query.rs` already reports `blocks_pruned_bloom` and prunes via
`scan_blocks_for_trace`. Adding a text bloom is the same pattern with a
different input, not a new subsystem.

At the existing 8 KiB ceiling: **560 blocks x 8 KiB = 4.6 MB** for the 100 GB
corpus, against OpenObserve's 1,492,531,718 B — **325x smaller**. That line is
arithmetic on a ceiling, not a measurement; no such bloom has been built.
False positives cost a scan; false negatives are impossible, so correctness is
preserved.

Use trigrams rather than whole tokens: `--contains` is a substring match, so a
token bloom would miss `askSetMan` inside `TaskSetManager`. Size the filter from
the block's *distinct strings*, not its rows — that is what makes it fit.

## Task 3d — Build all of it in the background, never on the ingest path

The user's instinct here is right and OpenObserve confirms it:
`ZO_COMPACT_TANTIVY_BUILDER_THREAD_NUM = 2` — **their inverted index is built by
the compactor, not the ingester.**

logpress ingest measured 10,172 rec/s on this corpus on 2026-08-23, before the
parallel work.
It is no longer single-core-bound — 1.82-2.92 cores at `9e865d7` — but the half
that is still sequential is template mining, and mining is exactly the half
index construction would have to run beside, so the conclusion is unchanged:
adding index construction to the ingest path would make the worse problem worse.
Build the dictionary index and the block blooms during compaction, and let a
query fall back to today's scan for blocks not yet processed. A structure that
is merely *usually* present is still worth almost all of its speedup, and it
keeps the write path clean.

## Task 3e — Two cheap wins already sitting in the encoding

- **Constant columns.** `logpress advise` on Spark reports **459 columns encoded
  `const`** — every row in the block shares one value. A predicate on such a
  column is decided for the whole block by a single comparison, with no decode.
  Check whether the query path exploits this; if not, it is nearly free.
- **Normalisation is affordable here and nowhere else.** Case-folding so `ERROR`
  matches `error` means storing a second form of every distinct string. Over
  1 MB of dictionary that is trivial; over 100 GB of rendered rows it would be
  absurd. Deduplication is what makes normalisation cheap — the same property
  that makes the index cheap.

## Task 4 — Query stats on by default

`--explain` / `LOGPRESS_QUERY_STATS_JSON` carry more than OpenObserve's
`took_detail` — `blocks_pruned_bloom`, `blocks_pruned_service`, per-phase decode
timings — but are opt-in, so nobody has them when they need them. OpenObserve
returns `took_detail`, `scan_size`, `scan_records`, `idx_scan_size` and
`result_cache_ratio` on **every** response, unasked. Return a small always-on
summary and keep the detailed form behind the flag.

---

## House rules

From `docs/BENCHMARKS.md`, and they are why these numbers are trustworthy:

- Every claim gets a `bench/results/*.json` file, one per question.
- Nothing is quoted from a vendor; measure it or do not claim it.
- Record what a change does **not** improve, and any figure a later measurement
  overturns, as a `CORRECTION` or `caveat` field.
- Latency needs a quiet machine — see `bench/results/ab-harness-bias.json`, which
  caught this machine's own throughput wandering 11.6% over an afternoon.
