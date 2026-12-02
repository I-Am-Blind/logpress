# OpenObserve — storage comparison

What OpenObserve stores for the same records logpress is given, measured on the
same machine, in the same session, with both stores' whole data directories
counted.

This is the same question `../signoz-baseline` asks of SigNoz, against a store
that competes on compression rather than on being a ClickHouse front end.

## Provenance: this is OpenObserve at its own defaults

| | |
|---|---|
| image | `public.ecr.aws/zinclabs/openobserve` |
| digest | `sha256:88fb692ac791d3eaff69653a4a4686f1c7eceb9e105491d58d29ac2739560b3b` |
| version | `v0.92.2`, released 2026-08-17 |
| resolved | `latest` on 2026-08-23, and the newest tag on both public.ecr.aws and Docker Hub |

Pinned by **digest**, not by tag: a tag can be re-pushed, a digest cannot.

Every setting that governs storage is left alone, verified by reading
OpenObserve's own `src/config/src/config.rs` at tag `v0.92.2` rather than its
documentation:

| setting | default, and left at it |
|---|---|
| `ZO_FILE_FORMAT` | `parquet` |
| `ZO_PARQUET_COMPRESSION` | `zstd` |
| `ZO_ENABLE_INVERTED_INDEX` | `true` — the tantivy `.ttv` index is **on** |
| `ZO_BLOOM_FILTER_ENABLED` | `true` |
| `ZO_FEATURE_DEFAULT_INDEX_FIELDS_ENABLED` | `true` |
| `ZO_MAX_FILE_RETENTION_TIME` | `600` seconds |
| `ZO_COMPACT_ENABLED` / `ZO_COMPACT_INTERVAL` | `true` / `10` seconds |
| `ZO_COMPACT_DATA_RETENTION_DAYS` | `3650` days — so a 2023-dated corpus is not aged out mid-run |

`body` is in OpenObserve's built-in full-text-index field list
(`_DEFAULT_SQL_FULL_TEXT_SEARCH_FIELDS`, alongside `log`, `message`, `msg`,
`content`, `data`, `json`, `error`), and `service_name` is in both the default
secondary-index and distinct-value lists. So the log line and the service name
get exactly the indexing a real user's would. Nothing was renamed to dodge an
index.

### The three deviations, all deliberate

1. **`ZO_INGEST_ALLOWED_UPTO=87600`** (default 5 hours). The corpus is stamped
   from a fixed `1_700_000_000_000_000_000` ns base — the same base
   `crates/agent/src/ingest/mined.rs` and `../signoz-baseline/load.py` use, so that
   ingesting a corpus twice produces identical bytes. At the default, every
   record is rejected as too old. This is an **acceptance window, not a storage
   setting**: it changes which records are admitted, not what an admitted
   record costs.
2. **Ports moved to 35080/35081, bound to loopback**, so this coexists with the
   SigNoz stack.
3. **`ZO_ENABLE_INVERTED_INDEX` / `ZO_BLOOM_FILTER_ENABLED`** are variables
   rather than literals. They default to OpenObserve's own `true`, so the stock
   run is stock; the `noindex` variant flips both, the way
   `../signoz-baseline/variants_run.py` tunes SigNoz, so the writeup can
   separate "logpress is smaller" from "logpress does not build a full-text
   index".

## Both stores get the same records

`load.py` reproduces what `logpress ingest-file` does to a file before either
store sees it, and nothing else — three rules, all mirrored from
`crates/agent/src/{ingest,mined}.rs`:

1. **Folding.** A line beginning with a space or tab continues the record above
   it, so a Java stack trace is one record in both stores.
2. **Timestamps.** Synthetic and monotonic: base plus 1 ms per record. A log
   file's own timestamps stay inside the body, so neither store gets an
   advantage from parsing them.
3. **Severity.** First level word in the first 80 characters, in the order
   TRACE, DEBUG, INFO, WARN, ERROR, FATAL, defaulting to INFO/9.

This is checkable rather than asserted. On Loghub Hadoop it yields 179,993
records / 31,887,283 bytes and on OpenStack 207,632 / 61,407,564 — which is
exactly what `../results/storage.json` records for the same files. That pointer
used to name `real-datasets.json`, which agrees on these four figures and is
superseded on everything store-side; a corpus's line count does not drift, and
what it is stored in does.

## Three things that will bite anyone repeating this

**`wal/` is not a write-ahead log, and nothing you do makes it drain early.**
OpenObserve converts the Arrow WAL into parquet *in place* under
`wal/files/<org>/logs/<stream>/…`, and a background job then moves those files
into `stream/files/`. That move is governed by the stock 600 s
`ZO_MAX_FILE_RETENTION_TIME` and, as far as this harness could determine,
by nothing else — restarting the node does **not** bring it forward, it only
restarts the clock.

Measured on the five-corpus run: `wal/` held a flat 46,056,009 bytes from
t+180 s to t+500 s, then drained to 0 between t+600 s and t+620 s, and the data
directory total went **up** from 2,193,151,862 to 2,251,311,861 as those files
landed in `stream/` and were indexed. Quoting the earlier figure would have
understated OpenObserve by 2.6%.

So the gate in `measure.py` waits for the *total* to stop moving with a 900 s
floor. The floor is the load-bearing part; the restart before it is a
convenience that the evidence says does not help.

**The number is not final when the last HTTP 200 comes back.** On Loghub Hadoop
the data directory went 1,088 MB → 23.6 MB → 88.4 MB before holding. Any of
those three could have been quoted; only the last is OpenObserve's storage.

**Most of `wal/` is empty space, and counting it would libel OpenObserve.**
`ZO_MAX_FILE_SIZE_ON_DISK` is 512 MB stock, and the write-ahead files are
pre-allocated at that full size. A settled node sits on two of them:

```
wal      1,090,200,993   two pre-allocated 512 MiB .wal files, essentially empty
stream   1,030,760,451   the actual stored corpus: parquet + tantivy + metadata
mmdb        77,186,183   GeoLite2, downloaded at first start
db           5,590,592   sqlite metastore
```

That 1.02 GB is the same whether the store holds one record or a billion. A
naive whole-directory rule would have **nearly doubled** OpenObserve's footprint
on the 5.8 GB Loghub corpus. So the headline for OpenObserve is `stream/`, and
the fixed overheads are reported beside it by name rather than folded in or
silently dropped. The check that this is not a convenient choice: the five
per-stream figures sum to exactly the `stream/` total, 1,030,760,451, and the
run asserts it.

This cuts against the instinct to count everything. The rule that is fair to
logpress — count the whole data directory, since its overheads are a few hundred
KB of `meta.db` — is not fair to a store whose fixed overhead is a gigabyte.

## What is counted, and what is held out

For **logpress**, bytes are every regular file under its data directory — sealed
block files plus `meta.db` — which is the rule `../../docs/BENCHMARKS.md` states
and which is fair because its fixed overhead is a few hundred KB.

For **OpenObserve** the same rule is not fair, for the reason above: it would
charge the corpus ~1 GB of pre-allocated, empty write-ahead file. So the headline
is everything under `stream/` — parquet, the tantivy inverted index, and the
metadata streams — and the three fixed overheads are reported beside it, by
name, rather than folded in or silently dropped:

| held out | why |
|---|---|
| `wal/` ≈ 1.09 GB | pre-allocated at `ZO_MAX_FILE_SIZE_ON_DISK`; identical for one record or a billion |
| `mmdb/` ≈ 77 MB | a GeoLite2 City database fetched at first start — third-party GeoIP data, not stored logs |
| `db/` ≈ 5.6 MB | the sqlite metastore; the empty-store baseline is recorded so this is visible |

Being explicit about this matters more than the choice itself: **counting
everything would have made logpress look roughly twice as good as it is**, and
that is the direction an author is least likely to check. Every raw total is in
the output too, so a reader who disagrees can compute the other reading.

## Running it

```bash
cd bench/openobserve
cp .env.example .env

# all five Loghub corpora, one OpenObserve instance, one settle
python3 measure_all.py --out ../out/oo-loghub-stock.json

# the same, with OpenObserve's two index layers off
python3 measure_all.py --variant noindex --out ../out/oo-loghub-noindex.json

# one corpus at a time, if you want per-corpus isolation instead
python3 measure.py ../data/lh2_Spark/Spark/Spark_full.log --name spark
```

`measure_all.py` loads the five corpora as five streams into one instance and
settles once, because a per-corpus run pays the 600 s retention wait five times
for no extra information. The price is attribution — the sqlite metastore and
the GeoLite2 asset are shared — so it attributes bytes per stream from the
directory tree and then **checks the accounting closes**: per-stream plus shared
plus ambiguous must equal the total, and the shared remainder is reported rather
than quietly divided up.

### Verification built into the run

- **Row count.** `SELECT count(*)` per stream must equal records sent. A
  partial load that looks like excellent compression is the main way this goes
  wrong, and the run exits non-zero if any stream disagrees.
- **Ingest failures are fatal.** OpenObserve answers `200` with a per-stream
  `failed` count; `load.py` treats any non-zero count as a hard error rather
  than a warning.
- **Attribution closes**, as above.

## Scripts

| file | what it does |
|---|---|
| `compose.yaml`, `up.sh`, `down.sh` | the pinned single node; hard-scoped to project `logpress-openobserve`, no `prune` anywhere |
| `load.py` | one corpus → one stream, records built to logpress's rules |
| `measure.py` | one corpus, both stores, settle gate and breakdown helpers |
| `measure_all.py` | all five corpora in one pass, with per-stream attribution |
| `k8s_prepare.py`, `k8s_load.py` | OpenObserve's own synthetic Kubernetes corpus (see below) |
| `report.py` | combines per-corpus runs into `../results/openobserve-real-corpus.json` |

## What they do better

A comparison that can only tell you what you win is not worth running.
[`LESSONS.md`](LESSONS.md) records what OpenObserve does better and what is
worth taking, measured rather than asserted. The short version: their result
cache is worth 131x on a repeated query and logpress has nothing like it at any
level; their inverted index is worth its 59% and is one env var to switch off;
and the lesson is *not* to copy the index, because the text worth searching is
1,007,161 bytes against their 636,238,049 and is already on disk.

**That last clause used to end "logpress's own template table does the same
job", and it does not.** Measured in
[`openobserve-query-fixes-proven.json`](../results/openobserve-query-fixes-proven.json),
`correction_to_the_index_theory`: template literals alone find 6.7% of
`TaskSetManager`'s matches, the other 93.3% arrive through the global
dictionary, and there is **no block-to-dictionary mapping** in a day file — so a
dictionary hit proves the needle exists and cannot say which blocks cite it.
Turning the 1 MB into a block list needs metadata that does not exist yet.
`LESSONS.md` §5 carries the long version.

## OpenObserve's own published benchmark

They publish
[o2-vs-elasticsearch-benchmark](https://github.com/openobserve/o2-vs-elasticsearch-benchmark),
against Elasticsearch, May 2026. `k8s_prepare.py` and `k8s_load.py` reproduce it
with logpress in place of Elasticsearch, using their `generator/k8s_gen.py`
unmodified.

Read their `results/storage_benchmark_results.md`, not their README — the two
disagree, and the results file is the one to hold them to:

| | Elasticsearch | OpenObserve |
|---|---:|---:|
| raw sent | 1,122 GB | 1,122 GB |
| stored on disk | 375 GB | 118 GB |
| compression | 1.14x | **9.5x** |
| disk used (actual) | 375 GB | **211 GB** |

Their report gives **two different storage numbers** — "stored on disk 118 GB"
and "disk used (actual) 211 GB". This harness counts the whole data directory,
so the comparable figure is 211 GB, and the writeup says so rather than quietly
comparing against the smaller one.

**Their corpus flatters logpress, and that has to be said with the number.**
Their own disclaimer is unusually honest about it: the generator draws from 20
log templates and fills the placeholders randomly on every record, so the `log`
field has effectively unbounded cardinality over a tiny set of shapes. That is
precisely the structure logpress mines. A good result here is a fact about a
generator, not a general claim — the Loghub corpora above are the real-log
answer.

One deviation from their generator, and only one: `_timestamp` is rewritten to
the same synthetic base-plus-1 ms sequence used everywhere else here. Their
generator stamps the wall clock at production time, which is right for their
live dual-write setup and useless for replaying one file into two stores at
different times from six interleaved producers. No other field is touched.
