# Reproducing the benchmarks

How to re-derive each number in the README and on this page, and which numbers
cannot be re-derived from this repository alone.

**The machine.** Unless a section names another, a number here was measured on
the bench VM: an Azure `Standard_E8pds_v5` (Ampere Altra, Neoverse-N1 cores,
aarch64), 8 vCPU, 64 GB, local NVMe, Ubuntu 24.04. A number measured elsewhere
names its machine beside it. Bytes on disk do not depend on the machine; times
do. The logpress build behind a number is the `binary.version` its results file
records.

Results live in [`../bench/results/`](../bench/results/) as JSON, one file per
question. Several carry `CORRECTION` or `caveat` fields that qualify their own
numbers; read those with the numbers.

```bash
export PATH="$HOME/.cargo/bin:$PATH"   # cargo is not always on PATH
cargo build --release
```

---

## 0. What the compression ratio divides

Defined here once; the rest of this page points at it.

**The published ratio is the ingested file's bytes over the whole data
directory**: the sealed block files plus `meta.db`, which holds the templates
and the database-wide dictionary. Quoting only the block files would understate
storage.

Both halves are printed by the shipped binary:

```bash
DATA=bench/out/lp-spark      # a real disk, not tmpfs: see bench/README.md
rm -rf $DATA
./target/release/logpress --data $DATA \
    ingest-file bench/data/lh2_Spark/Spark/Spark_full.log
#   ingested 16075117 records (1629352119 raw bytes) into 62 blocks   <- numerator
./target/release/logpress --data $DATA stats
#   on disk        ...                                                <- denominator
```

On the bench VM the denominator for Spark is 25,571,328 bytes, and the ratio
63.72x ([`storage.json`](../bench/results/storage.json), whose harness runs
these commands in a fixed order).

`ingest-file`'s **raw bytes** is the file: every record's text plus one
terminator each, which equals the file's size on all five corpora below and
overcounts by one byte only on a file that does not end in a newline. `stats`'s
**on disk** is every file in the data directory, not only the `.db` ones, which
is the same set this page's helper sums:

```bash
lp_bytes() { python3 -c 'import os, sys; print(sum(os.path.getsize(os.path.join(r, f)) for r, _, fs in os.walk(sys.argv[1]) for f in fs))' "$1"; }
```

Three other numbers describe the same store and are **not** this one:

| where | numerator | denominator | Spark |
|---|---|---|---:|
| **published, this page** | the ingested file | whole data directory | **63.72x** |
| `logpress stats`, `ratio` | unpacked events | block payload | 82.41x |
| `logpress stats`, `ratio on disk` | unpacked events | whole data directory | 78.18x |
| `logpress advise`, `ratio_vs_raw` | the sample it read | block payload | 67.17x |

`stats` prices an event unpacked (body, severity text, attributes and a flat 24
bytes of envelope) and does not count the newline, which reads 1,999,079,810
against Spark's 1,629,352,119-byte file. That is a fair answer to "what did the
encoder compress" and the wrong answer to "how much smaller is this than my log
file", which is what the tables on this page ask.

The numerator is the same for every way in. `ingest-file`, an OTLP record
carrying `{OriginalFormat}` and the SDK's ingest socket all price an event the
same way, and a compaction, which decodes a block and re-pushes its rows, does
not change it. So `logpress stats` on an OTLP- or SDK-fed store reads on the
same basis as one fed with `ingest-file`, with `ingest.otlp_templates` on or
off.

`advise` counts its numerator exactly as `ingest-file` does, and a test pins the
two together, so its basis holds over whatever it read: the first 128 MiB unless
`--sample-bytes 0` says otherwise. Over the whole Spark corpus:

```bash
./target/release/logpress advise bench/data/lh2_Spark/Spark/Spark_full.log \
    --sample-bytes 0 --block-sizes 262144 --zstd-levels 7 --json
#   baseline.stored_bytes 24257056, ratio_vs_raw 67.170
```

which is `payload_bytes` in [`storage.json`](../bench/results/storage.json)
to the byte, on all 16,075,117 records: the advisor's in-memory pipeline and
a real `ingest-file` produce the same payload at corpus scale. The fourth row
is the same basis as the first with a different denominator, and the gap
between 63.72x and 67.17x is the store around the blocks.

### The denominator is not a codec measurement

Beyond the block payloads the data directory holds each block's summaries and
filters beside it in the day file (the byte-pair map alone is 8 KiB a block),
SQLite's page rounding, `meta.db`, and the `-wal`/`-shm` files SQLite opens
beside each database.
On the smallest corpus that is a large share of what is being divided into:
Hadoop is 1,163,264 bytes on disk, of which 876,952 are block payload, so
**25% of the published denominator is not encoded data at all**. It is 5.1% on
Spark. That is why §1 carries the payload column beside the ratio: without it
the same table reports a corpus whose figure is almost entirely the codec and
one whose figure is a quarter store overhead, in the same units. Two
consequences:

* **Reading a store makes it bigger.** A `-shm` is 32 KiB per open database and
  survives a read-only connection closing, so a single `logpress stats` takes a
  one-line store from 139,264 bytes to 204,800, 47% more. Use
  [`bench/storage/measure.py`](../bench/storage/measure.py), which fixes the
  order the commands run in. A hand-rolled `lp_bytes` depends on what else has
  opened the store, and cannot say so.
* **The ratio falls when the schema grows.** A table or an index added to
  `meta.db` adds the same pages to every store, to a 31 MB corpus and to a
  2.5 GB one alike, and on this basis that reads as a lower ratio with no
  encoded byte changed. A ratio on this basis charges schema growth to
  compression.

So quote `payload_bytes` from the result file when the question is about the
encoder, and the ratio when the question is what an operator pays for a disk.
The two are 67.17x and 63.72x on Spark, and the gap between them is the store,
not rounding.

---

## 1. Storage on real corpora

The five Loghub-2.0 corpora, 5.8 GB, from [Zenodo record
8275861](https://zenodo.org/records/8275861). They are not vendored: they are
14 GB unpacked and `bench/data/` is gitignored.

```bash
mkdir -p bench/data && cd bench/data
# fetch and unpack Spark, Thunderbird, HDFS, OpenStack, Hadoop from the record
cd ../..

python3 bench/storage/measure.py --out bench/out/storage.json
```

One command for all five, because the figure depends on the order the commands
run in (§0). It also runs the `gzip -6` and `zstd -3` baselines for the
comparison columns, and refuses to write anything if Spark's or Thunderbird's
payload SHA-256 differs from the one recorded in it.

Expected, from [`storage.json`](../bench/results/storage.json), measured
2026-10-22 on the bench VM with build `93bff88`. **The table is generated
from that file, not typed**: `make figures` rewrites it, `make verify` fails if
it has drifted from the file, and the check reports it unverified (the nightly
fails on that) once a commit after the build the file names touches the codec,
the store or the ingest path:

<!-- figure: storage-table -->
| corpus | raw | logpress | ratio | of which payload | gzip -6 | zstd -3 |
|---|---:|---:|---:|---:|---:|---:|
| Hadoop | 31,887,283 | 1,163,264 | 27.41x | 876,952 | 2,319,335 | 1,819,062 |
| OpenStack | 61,407,564 | 3,125,248 | 19.65x | 2,773,179 | 5,386,892 | 5,030,271 |
| HDFS | 1,565,682,217 | 72,896,512 | 21.48x | 66,813,944 | 155,296,858 | 152,003,832 |
| Spark | 1,629,352,119 | 25,571,328 | 63.72x | 24,257,056 | 94,445,598 | 99,230,219 |
| Thunderbird | 2,516,177,713 | 73,269,248 | 34.34x | 69,029,003 | 167,282,275 | 141,759,943 |
| **total** | **5,804,506,896** | **176,025,600** | **32.98x** | **163,750,134** | **424,730,958** | **399,843,327** |
<!-- /figure -->

The `logpress` column is the whole data directory and the `ratio` is against it;
`of which payload` is the encoder's own output, and the two answer the different
questions §0 separates. Read Hadoop's pair together: 27.41x on disk against
36.36x on payload, and everything between them is `meta.db` and the day file's
tables beside the payload, on a corpus too small to amortise them.

Ingest is deterministic: the same corpus and the same build produce the same
bytes. The harness holds Spark and Thunderbird to recorded payload digests, and
both match on this build: the token filter and the other day-file tables sit
beside the block payloads and do not change them.

## 1b. Ingest throughput

`ingest-file` on the same five corpora, with the built-in defaults, two timed
runs each after one discarded warm-up, wall time from the harness, CPU from
`RUSAGE_CHILDREN` and peak RSS from `/usr/bin/time`, all three of the same run:

```bash
python3 bench/ingest/measure.py --out bench/results/ingest.json
```

[`ingest.json`](../bench/results/ingest.json), measured 2026-10-22 on the bench
VM with build `93bff88`:

<!-- figure: ingest-table -->
| corpus | records | raw | wall, each run | records/s | MB/s | cores | peak RSS |
|---|---:|---:|---:|---:|---:|---:|---:|
| Hadoop | 179,993 | 31,887,283 | 1.2 s / 1.2 s | 148,878–149,620 | 26.4–26.5 | 1.95–1.96 | 155 MiB |
| OpenStack | 207,632 | 61,407,564 | 2.8 s / 2.8 s | 74,049–75,120 | 21.9–22.2 | 2.50–2.53 | 254 MiB |
| HDFS | 11,167,740 | 1,565,682,217 | 77.3 s / 79.3 s | 140,843–144,448 | 19.7–20.3 | 2.21 | 339 MiB |
| Spark | 16,075,117 | 1,629,352,119 | 78.4 s / 78.1 s | 205,019–205,875 | 20.8–20.9 | 2.03–2.04 | 230 MiB |
| Thunderbird | 16,601,745 | 2,516,177,713 | 170.8 s / 167.4 s | 97,219–99,178 | 14.7–15.0 | 2.07–2.09 | 365 MiB |
<!-- /figure -->

`cores` is CPU seconds over wall seconds: `prepare` runs on several threads and
template mining on one (`docs/DEFERRED.md`, *Template mining is sequential*),
and every corpus here uses about two cores. What separates the rates is mining:
Thunderbird, whose lines mine to 11,800 templates, spends 37.1% of its wall
time in it and ingests about 98,000 records/s, while Spark, with 416 templates,
spends 20.0% and ingests about 205,000 (the phase split, `phases_run`, comes
from a separate untimed run, because its timers cost time). The harness also
times each corpus with `[capture] min_severity = "warn"`, which drops most lines
before they are mined and stores a fraction of them, so those rows are not
comparable to these.

Over OTLP, the stock OpenTelemetry JavaScript SDK sends 500,000 Spark lines to
an agent on the same machine, one fresh agent and store per exporter:

```bash
cd bench/otlp-node && npm install
COUNT=500000 OUT=../results/otlp-node-sdk.json ./run.sh
```

[`otlp-node-sdk.json`](../bench/results/otlp-node-sdk.json), measured
2026-10-22 on the bench VM with build `93bff88`:

| exporter | events/sec | stored | of which payload | templates | vs raw |
|---|---:|---:|---:|---:|---:|
| OTLP/JSON | 88,861 | 1,216,516 | 930,154 | 285 | 44.6x |
| OTLP/protobuf | 102,104 | 1,216,516 | 930,080 | 285 | 44.6x |
| OTLP/gRPC | 97,650 | 1,216,516 | 930,079 | 285 | 44.6x |

The harness's `null` arm exports to a sink that discards, so it measures the
SDK's own emit rate: 704,066 events/sec. The three transports run well below
it, so their rates are what the agent sustains with the Node process beside it
on the same 8 vCPU, not the SDK's limit. `stored` is the whole data directory
(§0), `of which payload` the block payloads.

## 2. Against SigNoz

The SigNoz side runs SigNoz's own `logs_v2` schema on ClickHouse 25.5.6 in
Docker. What makes it trustworthy is
[`bench/signoz-baseline/check_schema.py`](../bench/signoz-baseline/check_schema.py):
it re-parses SigNoz's authoritative Go migration and fails on any drift in a
column, codec, skip index, expression or granularity. Run it before believing
anything else in this section.

```bash
cd bench/signoz-baseline
python3 check_schema.py            # re-parses SigNoz's Go migration; prints the
                                   # number of checks and exits non-zero on drift
./apply_schema.sh
./measure_corpus.sh ../data/lh2_Spark/Spark/Spark_full.log spark
```

Both stores receive the same bytes.
[`signoz-real-corpus.json`](../bench/results/signoz-real-corpus.json) holds one
pair, measured together on 2026-08-19 on the development Mac:

| | bytes | vs raw |
|---|---:|---:|
| SigNoz `logs_v2`, stock | 337,156,693 | 4.83x |
| logpress, the build of 2026-08-19 | 24,629,248 | 66.16x |

**The SigNoz side has not been re-run on the bench VM**: the ClickHouse
container its harness drives is not set up there. With build `93bff88` on the
bench VM, logpress stores the same corpus in 25,571,328 bytes (§1); against the
2026-08-19 SigNoz figure that is 13.18x, a pair from two days and two logpress
builds. Bytes on disk do not depend on the machine.

**Read the caveat with the number.** This is *stock* SigNoz. Twelve variants,
the stock baseline and eleven tuned ones, are defined in
[`variants_run.py`](../bench/signoz-baseline/variants_run.py): dropping the
per-row ULID, raising ZSTD, moving the sort key. A self-tuned SigNoz closes a
large part of the gap. Their results, on two corpora, are in
[`signoz-sort-variants.json`](../bench/results/signoz-sort-variants.json),
measured on 2026-08-19 against ClickHouse 25.5.6.14 (the file does not name the
machine): `v11_best` (no ULID + `GRANULARITY 4` + ZSTD(9)) stores 99,631,957
bytes against stock's 150,431,580 on the synthetic 3M corpus, a 34% saving with
no schema change SigNoz could not make today.

The same file measures what adding `template_id` to `ORDER BY` does to the
`CODEC(DoubleDelta, LZ4)` timestamp columns: it inflates them, and the control
is in the file, since carrying `template_id` as a column *without* sorting by
it leaves those columns byte-identical to stock. The size of the effect depends
on the corpus: 3.99x on the synthetic corpus (2,426,161 → 9,677,141 bytes) and
40.96x on Loghub Hadoop (7,349 → 301,031). On Hadoop the table total moves only
+4.9%, so the effect is invisible unless `system.parts_columns` is grouped by
column.

## 2b. Against OpenObserve

OpenObserve v0.92.2, pinned by image digest, at its own defaults, verified by
reading its `src/config/src/config.rs` at that tag rather than its docs. Both
stores are given the same records on the bench VM, an ARM machine like the
Graviton `r7gd.2xlarge` OpenObserve used for their own published benchmark.
Harness and full methodology: [`bench/openobserve/`](../bench/openobserve/README.md).

```bash
cd bench/openobserve && cp .env.example .env
python3 measure_all.py --out ../out/oo-loghub-stock.json
python3 report.py ../out/oo-loghub-stock.json
```

Expected, from
[`openobserve-real-corpus.json`](../bench/results/openobserve-real-corpus.json),
both stores measured in one sitting on 2026-10-23 with logpress build `93bff88`:

<!-- figure: openobserve-storage-table -->
| corpus | raw | OpenObserve | B/event | of which index | logpress | B/event | smaller |
|---|---:|---:|---:|---:|---:|---:|---:|
| openstack | 61,407,564 | 11,654,817 | 56.13 | 6,989,434 | 3,059,712 | 14.74 | 3.81x |
| hadoop | 31,887,283 | 5,791,801 | 32.18 | 3,669,978 | 1,097,728 | 6.10 | 5.28x |
| hdfs | 1,565,682,217 | 336,175,116 | 30.10 | 174,691,790 | 72,798,208 | 6.52 | 4.62x |
| spark | 1,629,352,119 | 277,136,599 | 17.24 | 172,039,665 | 25,468,928 | 1.58 | 10.88x |
| thunderbird | 2,516,177,713 | 400,124,870 | 24.10 | 246,109,978 | 73,232,384 | 4.41 | 5.46x |
| **total** | **5,804,506,896** | **1,030,883,203** | **23.31** | **603,500,845** | **175,656,960** | **3.97** | **5.87x** |
<!-- /figure -->

The logpress column is the whole data directory, ingested in the same sitting
with `ingest-file --service <corpus>`. It differs from §1's by the service name
and by the store around the blocks (§0); a paired comparison is only worth
having when both halves come from one sitting.

**Read the next paragraph before quoting 5.87x.** 58.5% of what OpenObserve
stores here is a tantivy full-text index that logpress does not build, 52–63%
per corpus: 603,500,845 bytes against 427,382,358 bytes of parquet. Compared on
data alone, logpress is **2.43x** smaller, not 5.87x.

Those bytes are not waste, and
[`openobserve-query.json`](../bench/results/openobserve-query.json) prices
them. Both stores are asked the same questions over the whole Spark corpus,
16,075,117 records, with both result caches off: OpenObserve over its HTTP API,
logpress through `query-server` on a unix socket and as a new CLI process each
time. Each cell is the median of ten timings taken in counterbalanced blocks
after ten discarded, needle `TaskSetManager`, logpress built from `1eb6d69`,
on 2026-10-23:

```bash
python3 bench/openobserve/measure_query.py --stream spark --lp-data bench/out/lp-spark \
    --span-ms 16075117 --needle TaskSetManager --no-cache \
    --out bench/results/openobserve-query.json
```

<!-- figure: openobserve-query-table -->
| shape | OpenObserve | logpress `query-server` | logpress CLI, a new process each time |
|---|---:|---:|---:|
| `window_tail_100_desc` | 17.4 ms | 28.3 ms | 30.8 ms |
| `severity_floor_error` | 23.7 ms | 55.4 ms | 58.2 ms |
| `substring_case_sensitive` | 347.9 ms | 113.7 ms | 117.1 ms |
| `substring_indexed_match_all` | 18.3 ms | 113.4 ms | 117.0 ms |
| `histogram_1m` | 30.9 ms | 3.2 ms | 6.0 ms |
| `group_by_severity` | 46.4 ms | 3.0 ms | 4.8 ms |
| `count_window` | 25.1 ms | not asked | 3.2 ms |
<!-- /figure -->

OpenObserve answers the newest page 1.6x faster than `query-server` and the
first 100 errors 2.3x faster, and its indexed `match_all` 6.2x faster than
logpress's `--contains`, which skips 13 blocks on the byte-pair map and decodes
the first block that holds the needle. logpress answers the unindexed
substring 3.1x faster than OpenObserve's own scan, `str_match`, which reads all
16,075,117 records; the histogram and the group-by 9.7x and 15x faster through
`query-server`; and the count 7.7x faster from a new CLI process, because the
minute counters and block summaries answer all three without decoding a block.

The two substring rows are not the same operation. Indexed `match_all` is an
AND of tokenised terms against one combined field; the unindexed `str_match`
path is an OR of `LIKE '%literal%'` across every full-text column. They can
return different rows for the same argument, so the gap between them prices an
index *and* a semantic difference (`docs/private/OPENOBSERVE-INTERNALS.md`, read
at v0.93.0).

And `str_match` is not always a scan. It is pushed into the index whenever its
column is a *secondary index* field, which `body` is not by default, `body`
being a full-text field. So the `str_match` row is what their scan costs when
the pushdown does not fire, not a fixed property of the function.

Two traps, both documented in the harness README. OpenObserve's `wal/` holds
about 1 GB of *pre-allocated* write-ahead files that are the same size for one
record as for a billion, so the headline counts `stream/` and reports `wal/`
beside it. And its storage is not final until the stock 600 s
`ZO_MAX_FILE_RETENTION_TIME` has rolled: staged files then move into `stream/`
and are indexed, and the total can rise. The harness waits at least 900 s, and
until the total stops moving, before it measures.

### 2c. Their own benchmark

OpenObserve publish
[o2-vs-elasticsearch-benchmark](https://github.com/openobserve/o2-vs-elasticsearch-benchmark).
Their `generator/k8s_gen.py`, run to 100 GiB, gave both stores the identical
file on the bench VM.
[`openobserve-k8s-corpus.json`](../bench/results/openobserve-k8s-corpus.json):

| | stored | B/record | vs raw |
|---|---:|---:|---:|
| logpress | 3,755,835,392 | 25.61 | **28.59x** |
| OpenObserve v0.92.2 | 7,191,482,223 | 49.04 | **14.93x** |

146,645,104 records, 107,374,180,244 raw bytes, every row verified readable on
both sides. logpress is **1.91x** smaller, or **1.52x** against their parquet
alone; their tantivy index is 20.8% of what they store here. **This pair was
measured on 2026-08-23 with that day's logpress build and has not been
re-measured on the current one**: the 100 GiB corpus is not kept on the VM, and
regenerating it and ingesting it takes hours.

**Their generator needs one fix before it measures anything.** `k8s_gen.py`
calls `random.seed(42)` at module scope, and their README recommends running
copies in parallel for throughput, so every process emits the identical stream.
`bench/openobserve/patches/02-k8s-gen-seed.patch` changes that one line and
nothing else; `bench/openobserve/fetch-k8s-gen.sh` fetches their generator at a
pinned sha256, applies it, and refuses to continue unless two seeds produce
different streams. Their file is not vendored here: it has a canonical home,
and a copy in this tree would be a second copy to keep in sync. `gen2.sh` drives
the six parallel parts, and the harness aborts unless they hash differently.

**Their measured ratio is not their published one.** They publish 9.5x; on the
same generator, measured here, they store 14.93x. This page uses the measured
figure; against the published one logpress would read about 3x smaller instead
of 1.91x.

**And this corpus suits them.** logpress is 5.87x smaller on real Loghub
logs and 1.91x here, because their generator emits 14 structured fields from
tiny fixed pools plus one message: near-optimal for dictionary-encoded parquet,
with one text field for template mining to work on. The more of a record is
free text, the larger logpress's advantage.

## 3. The SDK path

10M events through the wire protocol, so logpress receives `(template, typed
args)` while SigNoz receives the rendered line, which is what an OTel logging
pipeline ships.

```bash
DATA=bench/out/lp-sdk
rm -rf $DATA
# The socket path must be short: a long one exceeds SUN_LEN and bind fails.
./target/release/logpress --data $DATA run --socket /tmp/lp.sock &

./target/release/examples/loadgen \
    --socket /tmp/lp.sock --events 10000000 --emit-raw bench/out/raw.log
#   rendered raw  1161903520 bytes

kill -TERM %1        # seals and flushes; do not SIGKILL or the last block is lost
lp_bytes $DATA
```

The workload is `examples/loadgen.rs`: 7 call sites and 21 templates, where the
Loghub corpora in §1 mine 65 to 11,800, so what it stores is a fact about that
generator rather than about the SDK, and a comparison against another store's
rendered lines changes the storage engine and the wire format at once.
[`sdk-wire-value.json`](../bench/results/sdk-wire-value.json) holds the engine
constant on real logs and finds the wire format worth 1.02x.

This is measured with the **Rust reference client**, not end to end through the
Node SDK. `loadgen.rs` emits the same frames the SDK does; the SDK is covered end
to end against a real agent by `sdk/node/test/agent-integration.test.mjs`, and is
not benchmarked at this scale.
[`storage-sdk-path.json`](../bench/results/storage-sdk-path.json) records
54,460,420 bytes for the store, taken on 2026-08-19, and
[`compression-improvements.json`](../bench/results/compression-improvements.json)
1,095,843 events/s to fsync, taken on 2026-08-18. **Neither file records its
machine or build, both were taken on the development Mac, and neither has been
re-measured on the bench VM**: no harness writes either file, and the commands
above are the whole recipe. Throughput is sensitive to what else is running:
`storage-sdk-path.json` also records 999,607 events/s for the same recipe while
two builds ran beside it.

## 4. Query

```bash
DATA=bench/out/lp-q
rm -rf $DATA
head -3000000 bench/data/lh2_Spark/Spark/Spark_full.log > bench/out/spark3m.log
./target/release/logpress --data $DATA ingest-file bench/out/spark3m.log

./target/release/logpress --data $DATA query --since 2000-01-01T00:00:00Z \
    --contains "Finished task 500" --limit 10000000 --explain
```

`--explain` prints the scan counters and the decode phases.

The harness measures seven shapes on the same 3M-line Spark corpus, with the
result cache off, as the median of five runs after three discarded:

```bash
python3 bench/query/measure.py --out bench/results/query-shapes.json
```

Expected, from [`query-shapes.json`](../bench/results/query-shapes.json),
measured 2026-10-23 on the bench VM with build `1eb6d69`. The text store holds
3,000,000 events in 12 blocks, 4,574,050 bytes of block payload and 327
templates. The rare needle is `mesos-slave-28:47083`, chosen by the harness from
the corpus for having 200 occurrences.

<!-- figure: query-shapes-table -->
| shape | lines returned | blocks decoded | first line | last line |
|---|---:|---:|---:|---:|
| the newest 20 lines | 20 | 1 | 31.2 ms | 31.5 ms |
| every line of one trace | 8 | 1 | 89.6 ms | 90.3 ms |
| a ten-second window | 10,001 | 1 | 85.7 ms | 93.3 ms |
| `--min-severity 17` | 1,694 | 12 | 55.5 ms | 177.7 ms |
| `--contains`, a rare needle | 200 | 12 | 108.1 ms | 310.8 ms |
| `--contains`, a needle in no line | 0 | 0 | none | 1.1 ms |
| every line | 3,000,000 | 12 | 380.8 ms | 3,309.9 ms |
<!-- /figure -->

The trace pivot runs on a second store of 1,000,000 events generated by
`examples/loadgen.rs` with trace ids, because no corpus in `bench/data/` carries
them; read it as a fact about that generator.
[`query-surface.json`](../bench/results/query-surface.json) covers every query
flag and command on corpus30 and the 16M-line Spark store, and
[`contains-probe.json`](../bench/results/contains-probe.json) what the
`--contains` pre-filters rule out; both were measured on 2026-10-15 on an Apple
M4 Pro laptop, with a build that has no token filter, and are not re-run on the
bench VM. `query-baseline.json` describes an older binary and is not quoted.

### What is slow

The shapes above are the fast ones on a corpus that suits the filters. These
are the slow ones, measured on the bench VM:

| shape | store | median | blocks decoded |
|---|---|---:|---:|
| `--contains zzqqxxabsent --limit 100`, in no line | corpus30, 262,144 events a block | 4.4 s | 44 of 44 |
| `--contains 19.90.216.45 --limit 100`, in one line | corpus30, 262,144 events a block | 4.5 s | 44 of 44 |
| `--contains /api/v1/search --limit 100`, the first page | corpus30, 262,144 events a block | 479 ms | 1 |
| every line | Spark, 3M lines | 3,310 ms | 12 |

The first two are the worst case for `--contains`. corpus30's lines carry
payload dumps of random base64, so every block holds nearly every byte pair
and the byte-pair map rules nothing out; the token filter tests only a needle's
UUIDs and hex runs, and neither needle has one. `--limit` stops once the page
is full, so a needle in one line, or in none, reads every block. A needle with
a byte pair no block holds is ruled out without a decode:
`zzzz-no-such-string-zzzz` costs 3.8 ms on the same store, and on Spark both
absent needles cost under 4 ms.
[ADR 0013](adr/0013-an-ngram-filter-for-contains.md) measures what a per-block
n-gram filter would rule out for such needles; it is not built. The first page
of a common needle decodes one whole block, which is the cost §4c weighs. The
last row is the completion-time floor: most of it is building 3M events.
[`block-size.json`](../bench/results/block-size.json),
[`query-shapes.json`](../bench/results/query-shapes.json)

### 4b. The result cache

```bash
python3 bench/query-cache/measure.py --out bench/results/query-cache.json
```

Three questions, and the third decides whether the design is right rather than
merely fast: what does a repeat cost, is the answer the same byte for byte, and
does a window that has *moved* still hit? A dashboard asking for "the last 15
minutes" never asks the same question twice, which is why logpress keys the
cache on the sealed block rather than on the query text.

The harness copies the corpus to a scratch directory first, so the shared
fixture in `bench/data/` never gains a cache directory.
[`query-cache.json`](../bench/results/query-cache.json), measured on 2026-10-15
on an Apple M4 Pro laptop and not re-run on the bench VM: every warm answer
byte-identical to a cold run; repeat latency 16-98x lower on the five shapes
that open blocks, and no change on the three the block summaries answer without
opening one (absent substring, group-by severity, group-by service); and 83-100%
of blocks served from the cache on three of the four moving windows. Read
`does_not_improve` and `what_this_does_not_fix` with it: the fourth, the newest
page of a window with both edges moving, gets 0% from the cache, and the file
says why.

### 4c. Block size

`storage.block_events` is 262,144 events. A block is the unit a query decodes,
so a query that needs a few rows answers sooner from smaller blocks, a query
that reads every block pays a fixed cost per block, and larger blocks compress
better. Changing the default is the owner's decision (`docs/DEFERRED.md`,
*Block size*); this is what it would cost and buy.

```bash
cat bench/data/corpus30/text/*.log > bench/out/corpus30-all-days.log
python3 bench/block-size/measure.py --bin target/release/logpress \
    --corpus spark=bench/data/lh2_Spark/Spark/Spark_full.log \
    --corpus corpus30=bench/out/corpus30-all-days.log \
    --scratch bench/out --out bench/results/block-size.json
```

Each corpus is ingested once per size into a fresh store with `ingest-file`,
and each store is asked the same questions with the result cache removed before
every run: the median of seven rounds, store order rotated every round.
[`block-size.json`](../bench/results/block-size.json), measured 2026-10-23 on the
bench VM with build `1eb6d69`. A query cell is the median time and, in brackets,
the blocks the query decoded. Every `--contains` is asked with `--limit 100`.
The rare needles are `OutOfMemoryError` on Spark and a shipment URL ending in a
UUID on corpus30; the common ones `BlockManager` and `/api/v1/search`. The rare
value with no UUID or hex run is `19.90.216.45`, which one corpus30 line holds.
Both corpora are asked for two needles no line holds: `zzzz-no-such-string-zzzz`,
which has byte pairs no block holds, and `zzqqxxabsent`, whose byte pairs all
occur in every corpus30 block.

<!-- figure: block-size-table -->
**spark** (`Spark_full.log`)

| events per block | 262,144 | 131,072 | 65,536 |
|---|---:|---:|---:|
| blocks | 62 | 123 | 246 |
| stored bytes | 25,468,928 | 26,423,296 | 28,344,320 |
| stored, against the first column | 1.000x | 1.037x | 1.113x |
| `ingest-file`, one run | 76.0 s | 73.7 s | 71.4 s |
| `--order desc --limit 100` | 30.1 ms (1 block) | 30.7 ms (1 block) | 13.4 ms (1 block) |
| `--min-severity 17 --limit 100` | 58.0 ms (1 block) | 31.6 ms (1 block) | 19.1 ms (1 block) |
| `--histogram 1m` | 4.2 ms (0 blocks) | 4.2 ms (0 blocks) | 4.1 ms (0 blocks) |
| `--group-by severity` | 4.0 ms (0 blocks) | 4.1 ms (0 blocks) | 4.1 ms (0 blocks) |
| `--contains`, a common needle | 110.8 ms (1 block) | 60.2 ms (1 block) | 35.9 ms (1 block) |
| `--contains`, a rare needle | 198.1 ms (3 blocks) | 110.4 ms (3 blocks) | 67.3 ms (3 blocks) |
| `--contains`, a needle in no line | 3.8 ms (0 blocks) | 4.5 ms (0 blocks) | 5.6 ms (0 blocks) |
| `--contains`, a needle in no line whose byte pairs all occur | 3.9 ms (0 blocks) | 4.5 ms (0 blocks) | 5.6 ms (0 blocks) |

**corpus30** (`corpus30-all-days.log`)

| events per block | 262,144 | 131,072 | 65,536 |
|---|---:|---:|---:|
| blocks | 44 | 87 | 174 |
| stored bytes | 567,427,072 | 598,020,096 | 688,070,656 |
| stored, against the first column | 1.000x | 1.054x | 1.213x |
| `ingest-file`, one run | 169.1 s | 162.2 s | 159.0 s |
| `--order desc --limit 100` | 125.8 ms (1 block) | 137.9 ms (1 block) | 65.8 ms (1 block) |
| `--min-severity 17 --limit 100` | 212.9 ms (1 block) | 123.7 ms (1 block) | 73.0 ms (1 block) |
| `--histogram 1m` | 4.9 ms (0 blocks) | 4.8 ms (0 blocks) | 5.1 ms (0 blocks) |
| `--group-by severity` | 4.8 ms (0 blocks) | 5.0 ms (0 blocks) | 5.0 ms (0 blocks) |
| `--contains`, a common needle | 478.6 ms (1 block) | 258.1 ms (1 block) | 178.7 ms (1 block) |
| `--contains`, a rare needle | 438.1 ms (1 block) | 247.7 ms (1 block) | 388.4 ms (4 blocks) |
| `--contains`, a rare value with no UUID or hex run | 4,451.6 ms (44 blocks) | 4,252.2 ms (87 blocks) | 4,887.6 ms (174 blocks) |
| `--contains`, a needle in no line | 3.8 ms (0 blocks) | 4.3 ms (0 blocks) | 5.2 ms (0 blocks) |
| `--contains`, a needle in no line whose byte pairs all occur | 4,417.7 ms (44 blocks) | 4,246.7 ms (87 blocks) | 4,896.4 ms (174 blocks) |
<!-- /figure -->

`docs/DEFERRED.md`, *Block size*, reads the table and lists what else bears on
the default.

## 5. SDK call overhead

```bash
cd sdk/node && npm ci && npm run build && node bench/call.mjs
```

[`sdk/node/README.md`](../sdk/node/README.md) records ~69–76 ns per
`log.info`, ~13M calls/s and ~0 bytes of heap growth, measured on an Apple M4 Pro
laptop with Node 22; it is not re-measured on the bench VM. For scale on the
same machine, `performance.now()` alone is ~27 ns and `JSON.stringify` of two
fields is ~85 ns.

## 6. Compaction, memory and binary size

```bash
# What compaction recovers of the freshness penalty. Three stores over the
# same input: full blocks, realtime-sized blocks, and the latter compacted.
head -3000000 bench/data/lh2_Spark/Spark/Spark_full.log > bench/out/spark3m.log
LOGPRESS_BLOCK_EVENTS=262144 ./target/release/logpress --data bench/out/a ingest-file bench/out/spark3m.log
LOGPRESS_BLOCK_EVENTS=10000  ./target/release/logpress --data bench/out/b ingest-file bench/out/spark3m.log
printf '[retention]\nmax_age_days = 0\n[compaction]\ncheck_interval_secs = 1\nmax_blocks_per_pass = 64\n' > bench/out/c.toml
LOGPRESS_BLOCK_EVENTS=262144 ./target/release/logpress --config bench/out/c.toml --data bench/out/b run --socket /tmp/c.sock
# ...until `logpress --data bench/out/b stats` stops losing blocks, then SIGTERM.
```

[`compaction.json`](../bench/results/compaction.json), measured on 2026-08-19
on an arm64 Mac with that day's build and not re-run on the current one: 4,726,784
bytes for full blocks, 6,217,728 for realtime blocks (+31.5%), 4,734,980 after
compaction (+0.2%). `max_age_days = 0` is not optional: `ingest-file` stamps a
synthetic 2023 base (README, *Quickstart*), and retention would delete the store
as years old.

Memory:

```bash
python3 bench/memory/measure.py --out bench/out/memory.json
```

Two quantities, and which one you want depends on the question.
[`memory.json`](../bench/results/memory.json)'s rows are **live heap**, from the
macOS allocator's own accounting, measured on 2026-08-19 on an arm64 Mac, and
answer "what is the agent holding"; for that, `ps -o rss`
overstates this workload by 3–6x. Its `linux_rss` block is **peak RSS**, from
`/usr/bin/time`, and answers the question an operator asks: how much to give it
before it is killed, because a cgroup's `memory.max` and the OOM killer read RSS
and nothing reads live heap. The harness above measures the second and *fails*
rather than recording `null` when it cannot get a reading. Neither has been
re-measured on the current build.

Binary size:

```bash
cargo build --release
python3 bench/binary-size/measure.py --out bench/out/binary-size.json
```

**No number is quoted here.** `wc -c < target/release/logpress` on the binary you
just built is a complete answer and cannot be out of date.
[`binary-size.json`](../bench/results/binary-size.json) records what that
command cannot: which reductions were tried, which were rejected, and the
deployable sizes on both Linux ISAs, which are roughly twice the darwin figure.
Its `superseded_note` says which of its fields describe an older build.

## 7. Losslessness

The claim that carries all the others. Three independent checks:

```bash
cargo test --workspace                       # proptest + golden snapshots

LOGPRESS_ROUNDTRIP_FILE=$PWD/bench/data/lh2_Spark/Spark/Spark_full.log \
LOGPRESS_ROUNDTRIP_LINES=500000 \
  cargo test -p logpress-codec --test roundtrip -- --ignored --nocapture a_large
```

and end to end through the store, which is the one that proves durability rather
than just codec symmetry, on §4's store:

```bash
./target/release/logpress --data bench/out/lp-q query --since 2000-01-01T00:00:00Z \
    --limit 100000000 --json | python3 -c "
import sys, json
for l in sys.stdin: print(json.loads(l)['body'])" > bench/out/out.txt
diff <(grep . bench/out/spark3m.log) bench/out/out.txt && echo "byte-for-byte"
```

---

## What cannot be reproduced from this repository

- **The per-column analysis in `COMPRESSION-IDEAS.md`** comes from two
  read-only scratch harnesses that are not in the tree. Its conclusions are
  re-derived through `logpress advise`, which is, but its encoding and layout
  tables cannot be regenerated by a command here. Its opening **composition**
  table can: `logpress stats --columns --json` prints `by_role_vtype` over any
  store, and that document carries the command beside the table.
- **`real-datasets.json` is superseded and is not quoted.** No script writes
  it. Its five template counts and five store sizes describe an older build;
  [`storage.json`](../bench/results/storage.json), written by
  `bench/storage/measure.py`, replaces both, and `docs/WIRE.md`'s template
  counts are generated from it. The properties of the *corpora* in it (line
  counts, raw bytes) still match.
- **The substring probe's default rests on a store that is not here.**
  `LOGPRESS_QUERY_PROBE` (`crates/query/src/scan/flags.rs`) is off by default
  on figures commit `71e0bea` quotes, measured on `bench/data/corpus3-store`.
  Neither that store nor the corpus it was built from is on the bench VM, and
  nothing in the tree builds them, so the figures behind a shipped default
  cannot be re-derived. [`contains-probe.json`](../bench/results/contains-probe.json)
  measures the probe on four other stores.
- **`bench/data/corpus30-store` carries trace filters no current binary
  writes.** Its 44 blocks have 5% trace-id filters (k=4) where a current binary
  writes 1% (k=7): they were sealed before `dbc353b` changed `TRACE_BLOOM_FP`.
  `waterfall.json` was measured on it. `python3 bench/common/storecheck.py
  bench/data/corpus30-store` reports the defect and its cure, a re-ingest:
  `logpress reindex` rebuilds the summaries and the minute rollup and never
  re-seals a block. `bench/data/baseline-store`, the store
  `bench/contains-probe/measure.py` measures as corpus30, passes the same check.
- **`storage-5gb.json` and `storage-567mb.json`** record that their synthetic
  corpus was deleted after measurement. It regenerates deterministically,
  `python3 bench/gen_synthetic.py -n 27000000 --seed 777 -o corpus.log`, so the
  measurement is repeatable without the bytes.

The synthetic corpus **understates this codec**: its generator emits no
monotone integers, so successive differences move exactly zero bytes on it while
moving 36% on real Spark logs. That is why the README quotes Loghub rather than
the synthetic corpus's 2.46x; a generator is a poor substitute for real data.

## House rules for adding a benchmark

- Measure before claiming, and put the JSON in `bench/results/`.
- Record negative results with their numbers, so nobody spends a day
  rediscovering them.
- **Never let one side always run second.** Alternating is not enough on its
  own: the later half of a pair carries whatever the machine did during the
  first half, and running base first every round hands all of it to new. Run
  four to a block, base new new base, so each side takes each position, as
  `corpus30.ab_blocks` does.
  [`ab-harness-bias.json`](../bench/results/ab-harness-bias.json) measures the
  bias of the other order and names the result files taken with it.
- **Say what the run could have resolved**, next to any gate it is compared
  with. A gate of 1% read by a harness that cannot see below 1% is missed, not
  met. Anything smaller needs a timer inside the process.
- **Warm the machine, then measure, and discard the first runs.** An idle CPU
  is a slow one, and a low load average does not show it: the first runs of a
  batch pay the wake-up. `bench/common/runctx.py` probes whether the CPU was
  warm and samples the load for the whole run, and a cold or loaded run is
  marked provisional, which `make bench-check` keeps out of `bench/results/`.
- Prefer bytes/event to ratios. A ratio moves when the numerator does: adding
  constant attributes to every event makes the ratio read 76x without compressing
  anything, and [`levers.json`](../bench/results/levers.json) forbids quoting
  that as a compression ratio.
- Say what is still slow. Every results file here has a section naming what it
  does not fix, and this page lists the slow query shapes beside the fast ones.
- **Cite the file, never copy the number**, and know what that does not buy.
  Matching a quoted figure against the file it cites catches *copy-drift*: a
  number that does not match its file. It cannot catch *source-drift*, where
  the document quotes a result file faithfully and the file itself is out of
  date; a substring check passes that every time.
  [`real-datasets.json`](../bench/results/real-datasets.json) is such a file:
  its template counts and store sizes describe an older build, and a citation of
  it passes every check a substring can make. A citation says where a figure
  came from, not that it is true. Only re-running says that, so a result file
  that has been overtaken says so in a `CORRECTION` field, and a harness stamps
  every file it writes with a date and a build.
- **Better than citing: do not write the figure down.** `scripts/figures.py`
  renders a block between `<!-- figure: -->` markers out of its result file, so
  the digits in it are never typed; `make figures` rewrites them and `make
  verify` fails on any difference. Each generated figure names the paths whose
  change could move it, and the check reports the figure **unverified** when a
  commit after the build the file was measured with has touched one of them.
  Unverified, not wrong: the check cannot tell the two apart and does not
  pretend to. `FIGURES` in that script lists every generated figure. The check
  needs no corpus, no store and no build, which is what lets it sit in `verify`.
- **Write the file through `bench/common/stamp.py`, never `json.dump`.**
  `stamp.write(path, doc, binary=<the binary you measured>)` fills in the date
  and the build stamp and **refuses to write** without them. The files in
  `bench/results/` that carry neither are listed by name in
  `scripts/bench-check.py` and cannot be re-dated; every other file is gated.
  `make bench-check` is the gate and it takes milliseconds.
- **A new harness must say whether it can still be proved to run.** Every
  `bench/*/measure.py` is listed in `scripts/bench-check.py`, with either a
  `--smoke` flag or one sentence saying what stops it, and a harness in neither
  state fails `make verify`. A smoke run is not a measurement: it is one minimal
  end-to-end pass, over data the harness synthesises itself, proving the binary
  starts and a result comes out. `bench/common/tinyotlp.py` is how a
  corpus-reading harness stops needing its corpus. `make bench-smoke` runs the
  harnesses that have one, and the nightly enforces it. A Docker harness cannot
  have one, and two harnesses in the tree cannot run *at all* because the code
  they drive is not in this repository.
- **Assert the store before measuring on it, and say so in the output.**
  `bench/common/storecheck.py` reads a store's trace-filter sizing and its
  minute rollup out of SQLite in milliseconds, without leaving a `-shm` behind
  to inflate the thing it just checked. `assert_healthy(store)` refuses;
  `health(store)` returns a verdict to record beside the numbers, which is what
  `bench/waterfall/measure.py` does, so a reader can tell when figures came from
  a store no current binary would produce.
- **A number with a one-line command should be the command.** §6 quotes no binary
  size, because `stat` on the binary you just built is a complete answer and
  cannot go stale. Where generating a figure and deleting it are both possible,
  deleting it is better.
