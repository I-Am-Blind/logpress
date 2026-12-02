# corpus30 — a 30-day, multi-service corpus that does not flatter us

Every other result in `bench/results/` was measured on one corpus, one day and
one service. This directory builds the harder thing: thirty days of wall clock,
ten services with one of them at 40% of volume, trace ids on two thirds of the
lines, a power law over templates, Kubernetes instance churn, 5% broken lines,
and error storms that emit runs of byte-identical lines.

**It is synthetic.** Read [what that costs you](#what-synthetic-means-here)
before quoting any number measured on it.

```bash
./bench/corpus30/build.sh          # the whole thing: ~8 minutes, ~11 GB peak / ~6 GB after
./bench/corpus30/build.sh 3        # a three-day slice while working on the harness
```

That generates the corpus, regenerates it a second time and compares the bytes,
builds a small A/B pair, loads the corpus into a store over OTLP, and writes
`bench/results/corpus30.json`.

## What the defaults actually produce

Measured, not requested — these come out of `bench/results/corpus30.json`,
which reports what was generated rather than what was asked for.

| | |
| --- | --- |
| span | 2026-07-01 to 2026-07-30, **30 day files** in the store |
| records | 11,351,504 in 11,610,333 text lines (stack traces are one record, several lines) |
| on disk | 2.43 GB text, 2.48 GB OTLP; the store keeps 427 MB of blocks, 3.41x |
| busiest service | `checkout-api` at **39.89%** of records |
| trace ids | 65.5% of records, 1,470,084 distinct traces, 5.06 records each |
| templates | all 1,200 used; top one 7.6%, top ten 28.5%, top hundred 63.5%, quietest half 8.9% |
| errors | 3.12% at ERROR or above — 2% baseline plus the storms |
| malformed | 4.92% |
| instances | 15,278 distinct pod ids from 120 alive at a time, across 413 redeploys |
| storms | 90 of them, 180,000 records, **16,544 runs of byte-identical rows** covering 161,637 rows, longest run 96, mean 10.8 |
| build time | 161 s to generate, 79 s to load |

That 3.41x is the number the ugly distribution costs. It is meant to be lower
than the ratios elsewhere in `bench/results/`, and comparing it to them is the
point of having it.

## What is here

| file | what it does |
| --- | --- |
| `gen_corpus30.py` | writes the corpus: text lines, OTLP, `manifest.json`, `SHA256SUMS` |
| `measure.py` | loads it into a store, checks five gates, writes the result |
| `build.sh` | runs both, plus the reproducibility check and the A/B |
| `logpress.toml` | the store settings the corpus is loaded with |

The corpus itself is **not** checked in. It lands in `bench/data/corpus30/`,
which `.gitignore` already covers. What is checked in is the generator, the
seed, the parameters, and `bench/results/corpus30.json` — which carries the
whole manifest, so the corpus can be rebuilt exactly without it.

## Two output formats, and they are not interchangeable

```
bench/data/corpus30/
  text/YYYYMMDD.log         one record per line
  otlp/YYYYMMDD.otlpstream  length-prefixed OTLP ExportLogsServiceRequest bodies
  manifest.json             every parameter, and every measured property
  SHA256SUMS                one digest per generated file
```

Both describe the same records. They do not produce the same store:

- **`ingest-file` cannot make a 30-day store.** It assigns its own timestamps,
  one millisecond apart from a fixed base (`crates/ingest/src/mined.rs`), and
  stores the whole line as the body. A text ingest of this corpus is one day
  long whatever the lines say. The text form exists for storage comparisons
  against other engines, which is what `ingest-file` is documented for.
- **The OTLP form is the one that makes the store.** It keeps the corpus's own
  timestamps, puts the service and pod in resource attributes, and carries the
  trace and span ids as record fields.
- **`no_prefix` malformed lines have no timestamp, level or service in the text
  form.** That is what the kind means. The text path reads them as INFO from an
  unknown service; the OTLP path keeps both.

Neither form carries record-level attributes. The parameters live in the
message in both, so the two files stay one corpus described twice.

### Reading the OTLP stream

```
[4-byte big-endian length][that many bytes of ExportLogsServiceRequest] ...
```

`measure.py::frames` is fifteen lines of it. Each request is about 4 MiB by
default (`--batch-bytes`), which is well inside the receiver's 16 MiB limit,
and no request is ever cut in the middle of a request's lines or a repeat run.

Each frame is a complete `ExportLogsServiceRequest`, so it is equally the body
the **gRPC** receiver takes — the gRPC wire form is the same message behind a
five-byte length prefix. `measure.py` posts over HTTP only, because that needs
no HTTP/2 implementation and the corpus, not the transport, is what is being
built here. `bench/otlp-collector/` is the fixture that exercises the receivers
against a stock Collector.

### Reading the text lines

Split on `b"\n"`. **Do not use Python's `str.splitlines()`.** The mojibake
lines contain U+0085: a double-encoded `Å` is `Ã` followed by NEL, which
Unicode calls a line break and `\n` does not. Rust's `read_line` splits on
`\n` alone, so the corpus is framed correctly and the store's record count
matches the manifest — but `splitlines()` will silently split those lines in
two and miscount. This is a real hazard in real log data; it is here on
purpose, and it already caught a bug in this directory's own harness.

Stack traces are one record spread over several lines: an indented line folds
into the record above it, which is what a collector's multiline rule does and
what `crates/ingest/src/mined.rs::Records` implements. `manifest.json` reports
`records` and `text_lines` separately for that reason.

## The properties, and the flag that controls each

Every one is a parameter, so anyone who thinks a property is unfair can turn it
off and measure the difference rather than argue about it. Defaults shown.

| property | flag | default | why |
| --- | --- | --- | --- |
| span | `--days`, `--start` | 30, `2026-07-01` | a fixed start date, not "today", or the corpus would be a different corpus tomorrow |
| volume | `--events-per-day` | 400,000 | see [the day-file arithmetic](#the-day-file-arithmetic) |
| one dominant service | `--dominant-share` | 0.40 | `docs/workload_research.md`: "one service emitting 40% of all volume" |
| service count and tail | `--services`, `--service-zipf` | 10, 1.1 | |
| template inventory | `--templates`, `--template-zipf` | 1,200, 1.1 | real corpora run 65 to 11,800 templates ([`storage.json`](../results/storage.json)) |
| trace ids | `--trace-fraction`, `--trace-lines-min/max` | 0.65, 2–8 | a request's lines share one id and arrive adjacently, which is what lets the trace column run-length encode |
| errors | `--error-rate`, `--stack-fraction` | 0.02, 0.35 | clustered into requests, not sprinkled |
| diurnal rhythm | `--diurnal-amplitude`, `--peak-hour` | 0.6, 15:00 UTC | peak minute is about 4x the quietest |
| weekly rhythm | `--weekend-factor` | 0.72 | |
| malformed lines | `--malformed-rate`, `--overlong-max-bytes` | 0.05, 16 KiB | truncated 40%, mojibake 25%, no prefix 25%, overlong 10% |
| instance churn | `--instances-per-service`, `--instance-lifetime-hours`, `--redeploys-per-day` | 12, 6, 1.5 | the cardinality villain the workload research names |
| error storms | `--storms-per-day`, `--storm-minutes`, `--storm-multiplier`, `--storm-rate-floor-per-min` | 3, 5, 100x, 400 | |
| byte-identical runs | `--storm-repeat-fraction` | 0.9 | mean run length is `1/(1-f)`, so 0.9 means runs of ten |

Two of these deserve their own paragraph.

**`--storm-rate-floor-per-min` is not a fudge hidden in a constant.** A storm is
defined as a template firing at `--storm-multiplier` times its baseline. In a
corpus where errors are 2% of volume and a service owns hundreds of templates,
one error template's baseline is well under a line a minute — so a hundred
times it is still not a storm. The floor is what makes a storm look like one.
It is a flag so you can see exactly what it did, and set it to 0 to get the
multiplier alone.

**`--storm-repeat-fraction 0` is a controlled A/B, not a different corpus.** The
repeat coin comes from its own random stream, and the line's parameters are
drawn whether or not the line ends up repeating. Both settings therefore consume
the same random sequence in the same order and produce the same number of
records; the only difference is whether a storm line is byte-identical to the
line above it. `build.sh` generates the pair and `measure.py` reports what the
store did with each.

## Why the repeat runs matter

The block builder collapses a row that differs from its predecessor only in its
timestamps into a single REPEAT bit
(`crates/codec/src/block/build.rs`, `Event::same_except_time`). A corpus with no
byte-identical consecutive rows cannot exercise that path at all, which is why
the error storms emit them.

Every line in a run shares one millisecond. That is deliberate: the text form
puts the timestamp in the body, so without it no run in the text corpus would
ever be byte-identical and the text path would never take the REPEAT branch.
Real storms do emit many lines inside one millisecond, so this costs nothing in
realism.

`manifest.json` reports `repeat_runs`, `repeat_rows` and `longest_repeat_run`.
`measure.py` reads storm windows back out of the store and counts the runs that
survived, so the number is verified rather than declared.

## Two template counts, and they do not match

`--templates` is how many distinct message shapes the generator wrote.
`stats --json` reports a much larger number of mined templates. That is not a
discrepancy to reconcile: Drain splits one shape into several when its slot
values differ in token count, and every malformed line is a shape of its own.

It is worth having in a result, because a corpus with a *known* inventory lets
the miner be measured against ground truth, and a real corpus cannot offer that.

## The day-file arithmetic

The store keeps one SQLite file per UTC day, chosen by each block's earliest
timestamp. A block holds `storage.block_events` records — 262,144 by default —
so if a day holds fewer records than that, a block can span the whole day
without starting inside it and the day gets no file. Thirty days of corpus would
then produce fewer than thirty day files.

So `--events-per-day` times `--weekend-factor` must stay above
`storage.block_events`. The generator checks this before writing anything and
refuses with the arithmetic rather than producing a corpus that fails the gate
later. If you want a smaller corpus, lower `storage.block_events` in
`logpress.toml` to match and say so beside the numbers.

## The gates

`measure.py` writes `bench/results/corpus30.json` and exits non-zero if any of
these fail:

- **`day_files`** — the store holds at least one day file per corpus day.
- **`record_count`** — `stats --json` events equals the manifest's record count.
  A mismatch is reported as `INGEST_MISMATCH` and left in the result, the way
  `bench/metrics-baseline/measure.sh` does, rather than divided away.
- **`repeat_runs`** — runs of byte-identical consecutive rows survive the round
  trip.
- **`trace_lookup`** — a trace id the manifest names returns the number of lines
  the manifest says it has. `bench/query/measure.py` records that no corpus in
  `bench/data/` has trace ids at all, so this is the first time the identifier
  pivot can be pointed at a corpus rather than at a generator's live output.
- **`text_record_framing`** — one day of the text form ingests as exactly as
  many records as the manifest declares for that day, so the two output formats
  really are the same corpus.

The manifest names every storm — day, service, start minute, template, pod — so
the repeat check asks for the exact windows instead of hunting for them, and
asks for them **unfiltered**. A predicate would hide the rows between two
matches and make them look adjacent when they are not, which would overstate
every run.

## Reproducibility

Nothing the generator writes depends on the clock, the host, the process, or
even the output path — which is why the output directory is deliberately absent
from the parameters recorded in `manifest.json`, so two runs into two different
directories can be compared byte for byte.

`build.sh` does exactly that: it generates the corpus twice and compares
`SHA256SUMS` and `manifest.json`. Set `SKIP_VERIFY=1` to skip it, which halves
the build time and drops the proof.

To rebuild a published corpus, take `command` out of
`bench/results/corpus30.json` and run it.

## What synthetic means here

The distributions are **chosen from published descriptions** of real corpora.
They are **not fitted** to a real corpus, because no month-scale public log
corpus exists to fit to — `docs/private/BENCHMARK-PLAN.md` records that the
largest real contiguous log is Loghub Thunderbird at 29.6 GiB, and the plan's
Layer 2 calls for fitting against Thunderbird, BGL, Spark and SEC EDGAR. That
fitting has **not** been done; this corpus is the scaffolding it would slot
into, not the finished Layer 2.

So:

- Absolute throughput, absolute latency and absolute compression measured here
  are facts about `gen_corpus30.py`.
- Deltas and rankings are the numbers worth quoting, and only with the caveat
  text from `bench/results/corpus30.json` beside them.
- Every query measured on this corpus must be reported with its match count and
  its selectivity, because an index's advantage over a scan is a direct function
  of selectivity, and selectivity here is partly an artifact of the generator.

The corpus is ugly on purpose, and it is still a generator. Those are both true
at once.
