# red-rollups — rate and errors per service, and what duration would take

Two things are measured here.

**One.** `bench/results/alert-rollups.json` put the minute counters at **+6.82%**
on ingest and said where the cost was: "the ingest cost is the walk over each
block's rows, not the rows written". The store had to decode every block back
after sealing it, because the counts the rollup needed were not in the sealed
block. They are now — the codec counts them in the pass it already makes over
those rows, as `SealedBlock::minutes` — so `Store::write_block` reads no payload
and takes no id tables at all. This measures what that walk was really worth,
against the same corpus, the same config and the same A/B method.

**Two.** Whether one query answers the shape a dashboard opens with — rate and
error rate for every service over the last hour — without touching a block, and
whether it agrees with a full scan exactly.

## The answer to the first one is that the attribution was wrong

Timed directly over every block of a thirty-day store, the walk is **186
nanoseconds an event** — 160 to decode the rows and 26 to bucket them. That is
**2.63%** of what the base binary spends on an event. Deleting it moved the A/B
by **−2.69%**, which is the same figure arrived at from the other side.

So the walk was real and it is gone, and it was about a third of the 6.82%
rather than the bulk of it. What the other two thirds were is not identified
here, and attributing it again without measuring would repeat the mistake this
corrects.

Two cautions on that arithmetic. The run-to-run spread on the *same* binary is 4
to 5%, larger than the effect, so the agreement between −2.69% and 2.63% is
closer than this machine can strictly support — read them as two independent
sizings that landed in the same place, not as one confirming the other. And the
base binary is today's HEAD rather than the one 6.82% was measured against: an
event costs 7,075 ns here against 6,257 then, so the two totals are not directly
comparable.

```bash
git diff -- crates/store/src/lib.rs crates/ingest/src/writer.rs \
            crates/agent/src/main.rs crates/ingest/src/mined.rs \
            crates/agent/tests/capture.rs > /tmp/red.patch
bench/red-rollups/build-ab.sh /tmp/red.patch
python3 bench/red-rollups/measure.py --corpus bench/data/corpus30
```

The result lands in `bench/results/red-rollups.json`.

## Why both sides are built from HEAD

`scripts/ab-build.sh` builds the changed side from the working tree, which
during a parallel build holds other people's unfinished work. `build-ab.sh`
here builds both sides from HEAD and applies one patch to one of them, shasums
them, and refuses to continue if they come out identical. It writes to
`target/red-ab` so a benchmark running in another lane cannot pick up a binary
from this one.

## Why it uses another benchmark's config

`bench/alert-rollups/logpress.toml`, unchanged. The number this file revisits
was measured through that config, and measuring the follow-up through a
different one would make the two incomparable. That config turned compaction
off when this number was measured, and no longer does — its header has the
reason and the correction. The two remain comparable: on this corpus compaction
never runs, and a load with it on stores the same 11,351,504 events in the same
44 blocks.

## What was given up along with the walk

The walk did two jobs. It produced the minute counts, and it proved the block
just sealed could be decoded before the day file was touched — the error said
"refusing to store a block whose minute counters would be wrong". Only the
first job is replaced. What is left at the write path is the check that the
seal's own two summaries of the same rows agree, `SealedBlock::minutes` against
`SealedBlock::n_events`, which is O(minutes) rather than O(rows).

So a block that encodes into a payload nothing can read back is now stored
rather than refused, and found later by `logpress verify` or `logpress reindex`
rather than at the moment it happens. That is the trade: it cost 186 ns an event
on every event ingested, forever, to find a fault nothing has yet produced. It
is written here rather than left implicit because it is a real property that
went away.

## Duration: what can honestly be rolled up and what cannot

RED is rate, errors and duration. Two of the three are here and the third is
not, and no column was invented to make the name fit.

**Rate and errors are exact, per service, per minute.** `rollup_1m` is keyed by
`(bucket_min, service_id, severity)`, so a rate is a sum and an error rate is
the same sum with `severity >= 17`. A span that failed carries ERROR
(`crates/otlp/src/spans.rs`), so a failed span is counted as an error with
no new column and no special case.

**Duration is not, and here is exactly what stands in the way.**

- A span is stored as one event whose timestamp is its start and whose observed
  time is its end, so the subtraction exists per row. Nothing summarises it:
  neither `BlockCounts` nor `SealedBlock::minutes` carries a duration, and
  `rollup_1m` has no column for one. Adding it means the codec accumulating
  sum, count and a bucketed histogram per `(minute, resource)` inside
  `count_rows` — the pass it already makes — and three more columns on a table
  that outlives the raw it summarises. That is a decision about a format and a
  permanent table, not an addition.
- **Nothing says which rows are spans.** A span and a log line are both ordinary
  events and no column distinguishes them, so a duration column would be
  averaging over rows that have no duration. The span rows are identifiable only
  by their attributes.
- **Per route needs more than a column.** A route is a span attribute
  (`http.route`), and attributes are not a rollup key. Counting by route at seal
  time means interning one attribute key the way a service name is interned —
  and the cardinality is not comparable: a service name is bounded by the fleet,
  a route is bounded only if it is a template, and a raw URL path is not bounded
  at all. `bench/results/alert-rollups.json` already measured what an unbounded
  rollup key costs, when a per-template counter turned out to be 19.4% of the
  store. Nothing should be built here before that bound is chosen and measured.

**What answers duration today** is `logpress waterfall`, per request, by reading
the blocks for one trace id. That is the right shape for debugging one request
and the wrong shape for a dashboard, and this file records the gap rather than
closing it.
