# alert-rollups — what a pre-computed minute counter costs, and what it buys

Machine traffic is the bulk of a log store's load: a few hundred count and rate
queries fired every 15 to 60 seconds by alert rules and dashboards, forever.
This directory measures what it takes for those to stop reading blocks.

```bash
git diff -- crates/store/src/lib.rs crates/ingest/src/writer.rs \
            crates/ingest/src/mined.rs > /tmp/rollup.patch
bench/alert-rollups/build-ab.sh /tmp/rollup.patch
python3 bench/alert-rollups/measure.py --corpus bench/data/corpus30
```

The result lands in `bench/results/alert-rollups.json`.

## Why both sides are built from HEAD

`scripts/ab-build.sh` builds the changed side from the working tree. During a
parallel build that tree holds other people's unfinished work, which would end
up in the "new" binary and in the number. `build-ab.sh` here builds both sides
from HEAD and applies one patch to one of them, so the only difference between
the two binaries is the change being measured. It shasums them and refuses to
continue if they come out identical.

## Why this directory has its own `logpress.toml`

Retention, mostly: the corpus is dated in the past on purpose, so the 30-day
default would delete most of it during the load.

Compaction used to be off in it as well, on the grounds that it duplicated
data — 18,246,560 events stored for 11,351,504 posted. That store was real and
the diagnosis was wrong. Two agents were sharing one data directory, which the
directory lock allowed once the directory was deleted underneath a running
agent; compaction never ran at all. It is back to the product default now, and
the switch was measured rather than assumed: with the check interval dropped to
20 seconds so a pass had every chance to fire, the corpus stores 11,351,504
events in 44 blocks with compaction on, identical to off, with no pass in the
agent's log. It cannot fire here — a block is a candidate only below
`storage.block_events / 8`, or 32,768 events, and this load seals blocks of
roughly 258,000.

## Why the denominator is the agent's own CPU

The loader is a Python loop posting OTLP over HTTP, and it costs about as much
per event as the agent does. Wall-clock throughput would therefore hide part of
any regression behind the sender. The harness measures the agent process's own
user+sys CPU with `getrusage(RUSAGE_CHILDREN)` and reports wall time beside it.

## The one thing to read before quoting a number

**How much a one-minute bucket aggregates is a function of event rate, not of
the code.** A bucket that holds ten thousand events is a real summary; a bucket
that holds four is a copy of the log with extra steps. `bench/corpus30` runs at
400,000 records a day — 4.6 a second — which is the pessimistic end, so the
costs here are close to the worst case and the benefits close to the smallest.

The result file carries the same counters re-grouped at 10 and 60 minutes,
which is the population a deployment 10x and 60x busier would produce at
one-minute grain. That is a proxy, and it is the only thing measured: a second
corpus generated at a higher daily rate would settle it directly, and has not
been run. `alert-rollups.json` holds `at_10x_the_rate` and `at_60x_the_rate`
and nothing else.

## The half that was built and then removed

The first version kept a second counter, `rollup_1m_template(bucket_min,
template_id) -> rows`. It was measured and taken out. The numbers, from the same
thirty days of `bench/corpus30`:

| | rollup_1m | rollup_1m_template |
| --- | --- | --- |
| rows | 1,045,835 | 6,200,098 |
| bytes | 15,437,824 | 80,728,064 |
| share of the store's block bytes | 3.7% | 19.4% |

It cost **no measurable ingest time**, which was not what the first estimate
said. Removing 6.2M of the 7.2M rollup rows moved the ingest regression from
6.41% to 6.82% — that is, not at all. The ingest cost of this feature is the walk
over each block's rows, which happens either way; the SQLite upserts are noise
beside it. So this was a storage decision, not a throughput one, and an earlier
attribution that inferred the upsert cost by subtracting from a noisy total was
simply wrong.

Three things were checked before dropping it, because "it costs a lot" is not on
its own a reason:

**Is it a rare-template tail that a cap would remove?** No. The busiest 10% of
the 6,749 templates account for 83% of the rows, because a busy template
genuinely fires in every one of the 43,200 minutes. Cutting every template under
100 events/day removes 21% of the rows and loses 12.5% of the events.

**Would a coarser grain rescue it?** Barely, and not without giving up what the
grain was for. Five-minute buckets are still 60.5% of the rows, fifteen-minute
36.6%, hourly 15.6% — and an hourly counter cannot answer a five-minute alert
window at all.

**Does `block_templates` already answer the question?** For ranges that hold
whole blocks, yes, exactly and for free — `logpress diff` counts templates across
this whole store in 47.5 ms reading no blocks. For a five-minute window, no.
Compaction is on by default and merges blocks up to `storage.block_events`, so a
steady-state block spans `block_events / rate`, which is 17.9 hours here. Asked
200 five-minute questions about a template on this store, proportional
attribution from `block_templates` was exactly right 36 times, with a median
relative error of 43.5%, p90 150.6% and worst 454.6%.

So it is not redundant, and it was still not worth 19.4% of the store for a
question no gate here asks: every gate this work exists for is met by `rollup_1m`
alone, and dropping the template half cost nothing on ingest. What the store gives up is
stated rather than hidden — minute-scale *template* rates are the one thing it
cannot answer without reading blocks.

`bench/alert-rollups/redundancy.py` is the script behind the third measurement.
