# What OpenObserve does better, and what to take from it

Written against measurements in `../results/openobserve-real-corpus.json` and
`../results/openobserve-query-spark.json`, on one Azure `Standard_E8pds_v5`.
Nothing here is from their marketing; where a number is theirs it says so.

The storage result is that logpress stores 5.93x less on five real corpora, and
1.91x less on OpenObserve's own benchmark corpus — where OpenObserve turns out
to beat its own published 9.5x by achieving 14.93x. That is the least
interesting thing on this page. A comparison is only worth running
if it can also tell you what you are worse at, and this one did.

---

## 1. A full-text index is worth its bytes, and they let you turn it off

**Measured.** 59% of what OpenObserve stores on these corpora is a tantivy
inverted index — 636,238,049 bytes against 443,691,625 of parquet, 51-63% per
corpus. With its result cache off, that index answers a substring search on
16 M Spark rows in **21.3 ms** against **373.3 ms** for OpenObserve's own
unindexed scan. A 17.5x return.

It is also a single environment variable, `ZO_ENABLE_INVERTED_INDEX`, default
true. An operator who does not search by substring can have the 59% back.

**What to take.** Both halves. The index earns its keep, and making it optional
is the right shape — a storage engine should not decide for the operator that
search is worth 59% of their disk.

**But not by copying the index.** See §5: logpress already stores something that
does this job for a fraction of the bytes, and does not use it.

---

## 2. The result cache is worth more than the index, and we have nothing like it

**Measured**, and this is the largest single gap found:

| Spark, substring search | latency |
|---|---:|
| OpenObserve, result cache on | **2.85 ms** |
| OpenObserve, result cache off | 373.32 ms |
| logpress | 598.63 ms |

**131x**, from caching the result of a query keyed on the query. It is on by
default and their own published benchmark runs with it.

logpress has no result cache at any level. Dashboards and alert rules re-ask
the same question on a timer against a window that is mostly immutable — the
best possible case for one. This is cheap to build and does not touch the
storage format.

### How theirs is actually built, read from `config.rs` at v0.92.2

Worth copying the shape, not just the idea. It is three caches, and the
interesting one is not the memory cache:

| setting | default | what it is |
|---|---|---|
| `ZO_RESULT_CACHE_ENABLED` | **true** | query → result, and it is **disk**-backed |
| `ZO_RESULT_CACHE_SELECTION_STRATEGY` | `overlap` | serve a query from a *partially overlapping* cached range |
| `ZO_DISK_CACHE_ENABLED` | **true** | data files, `time_lru` eviction |
| `ZO_DISK_CACHE_GC_SIZE` / `_INTERVAL` | 100 MB / 60 s | bounded by eviction, not by refusing to cache |
| `ZO_MEMORY_CACHE_ENABLED` | **false** | off by default |

Two things to take from that.

**`overlap` is the whole trick.** A dashboard asking for "the last 15 minutes"
every 30 seconds shifts its window on every call, so an exact-match cache never
hits — which is why naive result caches disappoint. An overlap-aware cache
serves the 14.5 minutes it already has and computes only the 30-second delta.
For logpress this maps unusually cleanly, because a closed block is immutable:
a cached answer over sealed blocks can never go stale, and only the open block
needs recomputing. That is a stronger guarantee than OpenObserve has.

**Bound it on disk, not in memory.** Their memory cache is off by default and
the result cache is on. A log store already owns a data directory; spending
some of it on answers is cheaper than spending RAM, and eviction (`time_lru`,
GC every 60 s) is what bounds it rather than a hard refusal to cache.

**Caveat before copying it**: a result cache over a window that is still being
written is a correctness problem, not a performance feature. OpenObserve's own
response carries `result_cache_ratio` so a caller can see what it got, which is
the right instinct — cache, but tell the truth about it. logpress can do better
here for the reason above: key the cache on sealed block ids, and a hit is
provably identical to a recomputation rather than merely probably fresh.

---

## 3. Every query response says where the time went

Their `_search` response includes, unasked:

```json
"took_detail": {"total": 340, "cache_took": 0, "file_list_took": 0,
                "wait_in_queue": 0, "idx_took": 0, "search_took": 339}
```

plus `scan_size`, `scan_records`, `idx_scan_size`, `result_cache_ratio`.
That is enough to tell a slow query from a queued one from a cache miss without
turning anything on.

logpress has the same information behind `--explain` /
`LOGPRESS_QUERY_STATS_JSON`, and it is richer — `blocks_pruned_bloom`,
`blocks_pruned_service`, per-phase decode timings. **It is off by default**, so
in practice nobody has it when they need it. Consider always returning a small
summary and keeping the detailed form behind the flag.

---

## 4. Schema-less ingest, and it is not a small thing

**Measured.** 44,232,227 records across five corpora with different shapes were
accepted with **zero rejections and zero configuration**. Their whole published
win over Elasticsearch is this: ES dropped 62% of their documents on field type
conflicts, and their report is right that this is a real production failure mode
rather than a benchmark artifact.

logpress's mined path has the same property for the same reason, so this is a
shared strength rather than a lesson — but it is worth knowing it is the thing
they lead with, because it is the thing that bites operators.

---

## 5. The lesson we should take is not to copy them

They spend 636 MB on an inverted index. logpress already stores small tables
that can answer much of the same question — but the first version of this
section overstated it badly, and the correction is the useful part.

**What I claimed first**: the needle `TaskSetManager` appears in the literal text
of 28 of Spark's 416 templates, and the whole template table is 39,349 bytes, so
matching against template text would find every hit for free.

**What measuring it showed**: those 28 templates account for **3,203 of the
47,889 real matches — 6.7%**. The other 93.3% arrive through `<#>` markers, which
are values promoted into the *global dictionary* rather than baked into template
literals. Spark's most common matching template is stored as

```
<*> INFO <#> Starting task <*> in stage <*> (TID <*>, ...)        n=23,709
```

where `TaskSetManager` is the `<#>`. A template-literal scan alone would have
missed 93% of the hits and reported a confidently wrong count.

**The corrected surface** — still small, just not one table:

| | bytes |
|---|---:|
| template literal text | 39,349 |
| global dictionary (84,266 entries, compressed) | 117,509 |
| **searchable global metadata** | **156,858** |
| OpenObserve tantivy index, same corpus | 172,022,236 |

**1,097x smaller**, and already written. Below that sit per-block column
dictionaries for values that never got promoted, and below those a per-row
fallback for genuinely high-cardinality free text.

So the design is a tiered resolver, not a template lookup:

1. needle in template literal → every row of that template is a hit
2. needle in the global dictionary → the needle exists, but **not yet which
   blocks cite it**: no day file holds a block-to-dictionary mapping, so this
   tier proves membership and prunes nothing until one is built
   (`../results/openobserve-query-fixes-proven.json`)
3. needle in a block's column dictionary → hits within that block
4. otherwise → today's per-row `TemplateMatcher`, on the blocks that survive

`block_templates(block_id, template_id, n)`, indexed on `(template_id, block_id)`
and living in each per-day `logs-YYYYMMDD.db`, already turns tier 1 into a block
list. It is exact rather than probabilistic and carries a row count.

**Measured on the local Spark store**, the tier lookups cost **0.04-0.21 ms**
as SQLite queries, and tier 1 alone prunes 74.2% of blocks for a selective
needle — tier 2 prunes nothing yet, for the reason above. Today's
`--contains` over the same corpus, on the same needle, costs **220.7 ms** for
`--limit 100` and **1,743.9 ms** to count every match
(`../results/openobserve-query-spark.json`, `mined_text_search_speed`). The
count case is where this wins hardest, because it needs no block read at all —
and a count of a substring is exactly what an alert rule asks on a timer.

The asymptotics are the real argument. A scan is O(rows). A tantivy index is
O(rows) in size. Template text and the global dictionary are O(distinct values),
which saturates. Thunderbird is the adversarial case at 11,800 templates and its
template text is still 890 KB.

**Where this cannot reach**: a needle that straddles a literal/wildcard join, or
one inside a high-cardinality column that was never dictionary-encoded. That
residue, and only that, is what an optional index would be for.

## 6. Where logpress is ahead, so the comparison is honest in both directions

- **Counting.** `logpress count` answers from minute counters and reads no
  block: **2.03 ms** against OpenObserve's 24.95 ms, a 12x win.
- **Compression, even discounting their index.** 443,691,625 B of parquet
  against 173,735,936 B, 2.55x, before the index is counted at all.
- **A scan is a scan.** Unindexed, logpress is only 1.6x slower — 598.6 ms
  against 373.3 ms. Against `match_all`, which is how OpenObserve would really
  ask it, the gap is **28.0x** (CLI, 597.4 ms against 21.3 ms) or **28.2x**
  (server, 601.2 ms), and it factors cleanly: 1.6x of engine times 17.5x of
  index. Almost all of it is the index and none of the engine is a surprise —
  but state the gap as 28x, not 17.5x. The 17.5x is what the index buys
  *OpenObserve* against its own unindexed scan and is not a logpress-vs-them
  figure; see `CORRECTION` in `../results/openobserve-query-spark.json`.
- **Durability.** logpress's `200` means fsynced. OpenObserve's means accepted
  into a write-ahead log. Not better or worse in the abstract; different
  promises, and only one of them is testable by killing the process.

---

## 6b. Ingest throughput, where logpress was behind — and it is not single-core any more

> **Corrected 2026-08-26.** Every claim this section made about single-core
> ingest was true when it was written and is false now. `std::thread::scope`
> reached the ingest path: `crates/agent/src/ingest/mined.rs:115` inside
> `map_in_order`, called by `prepare_batch` (`mined.rs:130`) and from
> `ingest/writer.rs:1406` and `ingest/writer.rs:3731`. The Linux campaign at
> commit `9e865d7` measures **1.82–2.92 cores** on the gated ingest
> configuration, across five corpora and both ISAs.
> The withdrawn text is kept below rather than deleted, because one of the two
> withdrawals turns out to have been the wrong call and that is worth seeing.

**OpenObserve uses every core, by default, for everything.** Read from
`config.rs` at v0.92.2: `ZO_QUERY_THREAD_NUM`, `ZO_HTTP_WORKER_NUM`,
`ZO_GRPC_RUNTIME_WORKER_NUM`, `ZO_JOB_RUNTIME_WORKER_NUM`,
`ZO_FILE_MERGE_THREAD_NUM` all default to `0`, meaning auto-size to the machine.

logpress now uses some of them, and the honest word is *some*:

| | logpress | OpenObserve | fair? |
|---|---|---|---|
| **query** | **7.4-8.3 cores** measured (`std::thread::scope` per block, `query/scan.rs:1302`, `decode_batch`) | all cores | **yes** |
| **ingest** | **1.82-2.92 cores** measured (parallel `prepare`, `ingest/mined.rs:115`; parallel seal, 8 seal threads) | all cores | **partly** |

Ingest is threaded in two places and ordered in the one that matters most.
`prepare` runs on worker threads because it is a pure function of its arguments;
sealing a block runs on eight threads and is 35-49% of a run. **Mining is still
sequential and largely has to be**: Drain rewrites the tree as it goes, so record
N's template depends on what records 1..N-1 did to it
(`../results/ingest-phases.json`, `why_mining_cannot_be_split`). Two to three
cores of eight is what that shape allows without speculating.

So the ingest comparison is no longer one core against eight. It is two-to-three
against eight, and it should be quoted that way — with the core count attached,
never as "single-threaded".

### What the parallel work bought

Mirrored A/B schedule, every block payload digest identical to the baselines
recorded before the work — SHA-256 over every block in day-file then block-id
order, not an assertion (`../results/ingest-parallel-prepare.json`,
`../results/drain-fingerprint.json`):

| corpus | before | after | cumulative |
|---|---:|---:|---:|
| Spark | 51.7 / 52.3 s | 34.3 / 33.3 s | **1.54x** |
| Thunderbird | 318.3 / 315.7 s — 51,716 rec/s | 68.1 / 67.9 s — **243,465 rec/s** | **4.66x** |

Both runs of both arms are shown because that is what the source file records;
it gives a rec/s only for Thunderbird, so the Spark row is left in seconds rather
than converted here.

Two changes, not one. A 64-bit per-template word fingerprint that skips candidate
clusters without a string comparison — 2.64x on Thunderbird by itself, and on
Spark a few percent, which is how `drain-fingerprint.json` asks to be quoted
because the effect there is barely twice the run-to-run spread. And parallel
`prepare` — 1.76x on Thunderbird, 1.53x on Spark by itself. Those rates are
macOS and both source files say so; the Linux campaign below re-takes the
absolutes.

### Measured rates, Linux campaign, commit `9e865d7`

`capture_off`, the digest-gated configuration; two runs each, both shown.
`cores` is `cpu_seconds / wall_seconds` from the same run as the rate.

aarch64, Azure `Standard_E8pds_v5`, 8 cores, Neoverse-N1:

| corpus | templates | rec/s | MB/s | cores |
|---|---:|---:|---:|---:|
| Spark | 416 | 213,133 / 212,006 | 21.5-21.6 | 2.02 |
| Thunderbird | 11,800 | 107,691 / 107,953 | 16.3-16.4 | 2.17 |
| HDFS | 65 | 152,384 / 152,951 | 21.4 | 2.27-2.29 |
| OpenStack | 74 | 75,806 / 74,903 | 22.2-22.4 | 2.47-2.49 |
| Hadoop | 275 | 144,805 / 147,294 | 25.7-26.1 | 1.82-1.86 |

x86_64, 8 cores, Xeon 6973P-C:

| corpus | templates | rec/s | MB/s | cores |
|---|---:|---:|---:|---:|
| Spark | 416 | 319,375 / 318,635 | 32.3-32.4 | 2.20-2.22 |
| Thunderbird | 11,800 | 158,890 / 160,913 | 24.1-24.4 | 2.36-2.38 |
| HDFS | 65 | 222,115 / 221,657 | 31.1 | 2.43-2.44 |
| OpenStack | 74 | 115,801 / 114,146 | 33.8-34.2 | 2.86-2.92 |
| Hadoop | 275 | 232,850 / 222,214 | 39.4-41.3 | 1.99-2.09 |

Raw: `../out/campaign-aarch64/ingest.json`, `../out/campaign-x86_64/ingest.json`.
Spark and Thunderbird are gated against the recorded digests on both hosts and
both matched, so these rates belong to a store known to be byte-identical to the
one every storage figure on this page was taken from.

### The template-count cost is real, and the reading that dismissed it was wrong

An earlier version of this section said the mined path "falls to 1.5 MB/s" on
Thunderbird and called it "an algorithmic problem" in Drain's template search.
That was withdrawn on a within-Thunderbird curve — flat from 4,564 to 5,726
templates, down 21% at 11,372 — and the drop was called "real, mild, and nothing
like the collapse claimed".

**That withdrawal was the wrong call.** A curve measured across one corpus hides
the effect, because every point on it already has Thunderbird's leaf shape.
Measured across corpora, the same code offers **642 candidates per record on
Thunderbird against Spark's 11 — 55x more work per line in the same code**, and
61.9 billion word comparisons to ingest one corpus against Spark's 0.78 billion
(`../results/ingest-phases.json:86`, `../results/ingest-parallel.json:93`). The
Linux campaign reproduces the candidate counts exactly on both hosts: 642.4 per
line on Thunderbird, 11.1 on Spark. That is an algorithmic cost in the leaf scan,
which is where the withdrawn claim put it, and no number of cores fixes it.

The 1.5 MB/s figure itself was still wrong, for the reason originally given: it
came from the Azure run, on a box ~2.8x slower per core than the machine the
curve was measured on. Withdrawing the number was right; withdrawing the
diagnosis was not.

What fixed it was not threads. The word fingerprint rules out **69.0%** of
Thunderbird's candidates before any string comparison and leaves **0.6%**
reaching one — 4.1 string walks per line where there had been 447.6. The
per-record gap between the two corpora, recorded at **7.84x** in
`../results/ingest-parallel.json`, is now **1.98x** on aarch64 and **2.01x** on
x86_64 — and Thunderbird is carrying *more* templates than when the gap was
measured, 11,800 against 11,372. All three are Spark-over-Thunderbird ratios
taken within one machine, so the comparison survives the move from macOS to
Linux even though none of the absolute rates do.

I also blamed the gap partly on the OpenObserve container stealing CPU during
logpress's ingest. That was speculation, and measuring it refuted it: during the
100 GB run the container sat at **0.22% CPU**. The load average of exactly 1.00
beside it was a true reading of a binary whose ingest path held no threading. It
is not a reading of this one, and it should not be re-quoted as one.

### What is actually left

The open work is no longer "add threads to ingest". It is whether mining can be
speculated ahead against a tree snapshot and replayed in record order — the only
shape `ingest-phases.json` finds that would keep template ids deterministic — and
whether a better leaf index would beat it with no concurrency risk at all.
`ingest-phases.json` argues for trying the index first, and the fingerprint
result is evidence for that: it bought 2.64x on the adversarial corpus by
removing work rather than by spreading it.


## 7. Two operational details worth stealing

- **Pre-allocated WAL.** `ZO_MAX_FILE_SIZE_ON_DISK` is 512 MB and the write-ahead
  files are allocated at full size up front, which avoids allocation stalls
  mid-ingest. It also cost me a wrong number before I noticed (see the README);
  measure around it, but the technique is sound.
- **Compaction that keeps merging.** A 10 s tick merging small files toward a
  2048 MB target. Storage keeps improving after ingest stops, which is why the
  settle gate in this harness exists at all.
