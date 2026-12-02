# Baseline engine

What a signal normally does, so a detector can say what it is not.
Result: [`bench/results/baseline.json`](../results/baseline.json).
Code: [`crates/detect/src/baseline.rs`](../../crates/detect/src/baseline.rs).

## Reproduce

```sh
cargo build --release --example baseline
cargo build --release                     # only needed for the store

python3 bench/baseline/load.py            # ~90s, makes bench/data/baseline-store

./target/release/examples/baseline --log bench/data/BGL.log  --format bgl \
    --label bgl  --out bench/out/baseline/bgl.json
./target/release/examples/baseline --log bench/data/HDFS.log --format hdfs \
    --label hdfs --out bench/out/baseline/hdfs.json
./target/release/examples/baseline --store bench/data/baseline-store \
    --label corpus30 --out bench/out/baseline/corpus30.json

python3 bench/baseline/report.py
```

`load.py` reuses `bench/corpus30/measure.py::load` and
`bench/alert-rollups/logpress.toml`, so the store it builds has the same block
layout the 3.72% storage figure in `bench/results/alert-rollups.json` was
measured on. That is what makes the two percentages comparable.

## The question

How long is warm-up? A baseline that needs six weeks before it says anything is
a feature nobody experiences, and the three detectors behind this need the
number before they are written.

## The answer

**Eight weeks on real data. Two weeks on the synthetic corpus, and the gap is
the finding.**

An hour-of-week bucket is visited once a week. Evidence arrives at one hour per
bucket per week and no amount of cleverness changes that arithmetic.

| corpus | real? | span | warm after |
|---|---|---|---|
| `bench/data/BGL.log` | yes | 214.7 days | **8 visits = 56 days** |
| `bench/data/corpus30` | no | 30 days | 2 visits = 14 days |
| `bench/data/HDFS.log` | yes | 38.7 hours | **cannot be measured** |

The warm rule is stated rather than eyeballed: the fewest completed prior visits
at which the out-of-band rate reaches five times the design rate of 0.2% and
never exceeds it again. On BGL it first touches that ceiling after six visits
and drifts back above it until eight; some of those excursions are real
incidents in a supercomputer log rather than an immature band, so both numbers
are published and the conservative one is the default.

### Method

Walk the minutes in order. **Freeze the band at the top of each hour**, judge
all sixty of that hour's minutes against it, then fold them in. Tally the
out-of-band rate against how many complete earlier visits the band rested on.

Freezing is the load-bearing part. The first version folded each minute in as it
went, so minute 40 was judged against a band that already contained minutes 1 to
39 of the very hour under test. That measures how self-consistent an hour is,
which is not the question, and it made BGL look warm after two visits instead of
eight.

## Two of the three corpora cannot answer the question

The brief named `HDFS.log` and the 30-day corpus. Neither works.

`HDFS.log` spans 38.7 hours. It touches 39 of the 168 hour-of-week buckets and
**revisits none of them** — the most any bucket is seen is once, so no band ever
gets a second observation to be judged against. Warm-up on it is not long, it is
undefined. The harness says so in its own output rather than producing a number.

`corpus30` reaches 5 visits per bucket when the answer is 8, so it stops before
the curve settles; and its diurnal profile is a stationary sinusoid with Poisson
noise, so there is little to settle to. It warms four times faster than reality.

`bench/data/BGL.log` was already in the tree. It is a real 214.7-day
supercomputer RAS log — 30.7 weeks, 4,747,963 records — and it is the only
corpus here that can answer the question. It is not a web service, though:
91.1% of its minutes are empty against 4.5% of corpus30's, so it is the
pessimistic end and a busy HTTP service will sit between the two.

## What the brief asked for that the measurement rejected

**Exponential weighting within a bucket.** Swept on BGL:

| decay | half-life | warm after | out of band overall |
|---|---|---|---|
| 0.5 | 1.0 visits | 30 visits | 1.298% |
| 0.7 | 1.9 visits | 22 visits | 0.959% |
| 0.9 | 6.6 visits | 13 visits | 0.766% |
| 1.0 | never | **8 visits** | **0.762%** |

Forgetting costs five weeks of warm-up and buys no steady-state accuracy. The
scarce resource in a bucket visited once a week is evidence, not freshness.

The other half of the trade was measured too, because a baseline that cannot
forget is its own kind of wrong. Stepping every count in the second half of BGL
up threefold — a deploy that permanently changes a service's volume — every
setting admits the new level on the same visit, and 1.0 spends 298 minutes still
alarming against 240 for 0.9 and 677 for 0.5. Fifty-eight minutes once a deploy
against five weeks every time a bucket is new: the default is 1.0, and the knob
stays for deployments that change shape often.

**Comparing sealed block metadata.** The intent holds and is met — nothing
decodes a block. The named source does not work: a block holds
`storage.block_events` events, making the median block on corpus30 17.9 hours
wide and the widest 21.0, for 44 blocks over 30 days. Per-block counts cannot
resolve hour-of-day, never mind hour-of-week. `rollup_1m` is the only thing in
the store with the grain this needs, and reading it decodes nothing.

## Why quantiles and not mean plus or minus three sigma

Measured against it at every age on both corpora. **The sigma band loses at
every one.** On BGL: 9.08% of minutes outside against 7.45% with one week of
history, 1.09% against 0.34% with eight, 0.35% against 0.07% with twenty.

Log counts are bursty and heavy-tailed, so σ is set by the rare huge minute and
the band is wide in the wrong places. A quantile band gets the same job done
with one property a sigma band cannot offer: **the false-alarm rate is a
setting, not an outcome.** Ask for 0.998 coverage and about two minutes in a
thousand fall outside, by construction, and a detector can budget for it.

## Cost

| | measured | the line it is compared to |
|---|---|---|
| storage | **0.135%** of stored block bytes | alert counters 3.72%, deleted template table 19.4% |
| ingest | **0.035%** of agent CPU per event | gate was 2% |
| blocks decoded | **0** | 44 blocks, 433,930,032 bytes left untouched |

586,720 bytes of baseline against 433,930,032 bytes of blocks: 28 times cheaper
than the counters that shipped and 144 times cheaper than the table that was
removed for being too expensive. It is small because a baseline is per bucket,
never per minute and never per event — ten services at three levels is
10 × (168 + 24 + 1) buckets, and a bucket is a fixed row of 76 counters however
many minutes went into it. The store grows with traffic; this does not.

**There is no update at seal time, and there does not need to be.** `rollup_1m`
is already written on the seal path and already paid for, and a whole 30-day
baseline derives from it in 170 ms. The gate is answered anyway by timing the
fold a seal-time update would do: 2.52 ns/event against ingest's 7,306 ns/event.
The block timed is the last in the corpus and is partial, which makes the
per-event figure conservative.

## What a cold baseline does

Wide bands that tighten, not silence — but the width is not the signal. The
baseline answers from the coarsest bucket that has evidence and puts the level
and a `Confidence` in the output, so the caller reads which question was
actually answered rather than inferring it from a band that happens to be wide.

| | means |
|---|---|
| `Unknown` | no history at all; there is no band and no opinion |
| `Provisional` | answered from a coarser level; the band is real but it is not this hour's band |
| `Established` | the hour-of-week bucket has been visited enough times to speak for itself |

Pinned by `crates/detect/tests/baseline.rs::a_caller_can_always_tell_i_do_not_know_yet_from_this_is_normal`.
