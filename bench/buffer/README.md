# Would trace-keyed capture pay for itself?

This is a gate, not a benchmark. It asks whether a proposed feature can work at
all, before any of it is built, and it is allowed to come back with no.

## The proposal

Hold incoming logs briefly, keyed by trace id. When any line in a trace is an
error, store that trace's whole set of lines across every service. Otherwise
drop them. The claim attached to it is roughly 100x less stored volume, with
every failed request still complete.

## The arithmetic that decides it

The saving is not `1 / error_rate`. Only a line that has a trace id can be
grouped with the rest of its trace, and a line that cannot be grouped cannot be
dropped, so it is stored whatever happens:

    reduction = 1 / (untraced_fraction + traced_fraction * keep_rate)

The untraced term is a ceiling. No implementation quality moves it. If 60% of
lines have no trace id, the best possible result is 1.65x, and the rest of the
design does not matter.

There is a second cost that is easy to miss. The survivors of a 100x cut arrive
100x more slowly, and how many events a block holds is what sets bytes/event —
[`realtime-profiles.json`](../results/realtime-profiles.json) measured 1.57
bytes/event at 50,000 events/sec, 2.43 at 1,000 and 7.54 at 100. Thinning a
stream makes what is left compress worse, so the saving in bytes is always
smaller than the saving in lines. Ingesting the survivors as one bulk file hides
this completely, which is why every run here is paced through the real socket at
the rate the stream would really arrive at.

## What is real and what is simulated

The buffer does not exist, so the decision is simulated. `loadgen
--drop-clean-traces` generates the whole stream and transmits only the lines the
buffer would have committed. Everything after that point is real: the real
agent, the real block sealing, the real bytes on disk.

Completeness is then checked against an unbuffered ingest of the same stream,
read back through the query path — not against the simulation's own bookkeeping.
Three ways it could be wrong are counted separately: a missing line from an
errored trace, a missing line that had no trace id, and a line from a clean trace
that survived when it should not have.

## The number that is not measured

**Trace coverage is an assumption.** No corpus in `bench/data/` carries trace
ids, so nothing in this repo can say what fraction of a real fleet's lines have
one. It is the axis the answer turns on, and it is swept from 0 to 1 rather than
picked, so that nobody has to take a single value on faith. But a real deployment
sits at one point on that axis, and finding out which one requires instrumenting
a real fleet first.

Read the row for the coverage you can demonstrate. Never the best row.

## Running it

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo build --release && cargo build --release --example loadgen
python3 bench/buffer/measure.py
```

About an hour: 15 grid points, three ingests each, plus the mitigation runs. It
writes [`bench/results/buffer-ceiling.json`](../results/buffer-ceiling.json).

Useful flags:

| flag | default | what it does |
|---|---|---|
| `--rate` | `10000` | events/sec the unbuffered service produces |
| `--seconds` | `45` | wall-clock length of every paced run |
| `--coverage` | `0,0.25,0.5,0.75,1.0` | fraction of requests carrying a trace id |
| `--error-rate` | `0.002,0.01,0.05` | fraction of requests containing an error line |
| `--skip-mitigations` | off | skip the block-age sweep and the compaction pass |

A quick shape check, about four minutes:

```bash
python3 bench/buffer/measure.py --rate 2000 --seconds 10 \
    --coverage 0,0.5,1.0 --error-rate 0.01 --skip-mitigations
```

## The generator side

The workload comes from `crates/agent/examples/loadgen.rs`, which gained the
flags this needs:

- `--error-rate` — fraction of **requests** containing at least one ERROR line.
  Not lines: a failure in a real service produces a burst of correlated lines
  inside one request. Two ERROR call sites were added for it; before this there
  was no ERROR site at all and the feature could not be exercised.
- `--trace-coverage` — fraction of requests carrying a trace id at all.
- `--rate` — paces generation and spaces record timestamps to match.
- `--drop-clean-traces` — transmit only what the buffer would have committed.

One trap worth knowing about, since it silently produced a stream with no trace
ids in it: **`--trace-field` on its own does nothing.** It only chooses where the
id goes; `--trace-attr` is the master switch and defaults to `none`. The
combination is now refused rather than obeyed.

## What the run found

Byte reduction (stored bytes), measured on a paced ingest with compaction off.
The ceiling is `1 / untraced_fraction`, which no error rate can beat.

| trace coverage | ceiling | err 0.002 | err 0.01 | err 0.05 |
|---|---:|---:|---:|---:|
| 0% | 1.00x | 1x | 1x | 1x |
| 25% | 1.33x | 1.372x | 1.366x | 1.344x |
| 50% | 2.00x | 2.028x | 2.008x | 1.922x |
| 75% | 4.00x | 3.636x | 3.542x | 3.166x |
| 100% | unbounded | 121.94x | 37.512x | 10.753x |

Below full coverage the error rate barely moves anything: the untraced lines are
still there and they are most of the store. **At 50% coverage the whole feature
is worth 2x.** At 25% it is worth 1.37x.

At full coverage the line saving and the byte saving come apart, which is the
rate penalty:

| error rate | lines | stored bytes | bytes/event | survivors arrive at |
|---:|---:|---:|---:|---:|
| 0.002 | 497.788x | 121.94x | 29 vs 7.104 (4.082x) | 20.1/sec |
| 0.01 | 95.99x | 37.512x | 18.192 vs 7.109 (2.559x) | 104.2/sec |
| 0.05 | 19.926x | 10.753x | 13.21 vs 7.129 (1.853x) | 501.9/sec |

A 96x cut in lines is a 37.5x cut in bytes. The survivors of a 1% error rate
arrive at 104 events/sec and fill 521 events per block against the baseline's
50,000, so each one costs 18.2 bytes instead of 7.1.

### Compaction changes the answer at full coverage

Compaction ships on by default and merges undersized blocks, which is exactly
what a thinned stream makes. Run on both sides, it leaves the unbuffered
baseline where it was (7.109 to 7.109 bytes/event) and pulls the kept store
back:

| error rate | stored bytes | bytes/event vs baseline | clears the gate |
|---:|---:|---:|---|
| 0.002 | 206.767x | 2.408x | no |
| 0.01 | 49.061x | 1.957x | yes |
| 0.05 | 13.538x | 1.472x | no |

### The verdict

> CONDITIONAL GO, and the condition is trace coverage. With compaction on -- the shipped default, which the surface above deliberately leaves out -- the gate is cleared at 100% coverage: 49.061x fewer stored bytes at a 0.01 error rate, costing 1.957x the bytes per surviving event. It is cleared nowhere else. Partial instrumentation is what decides it: 25% coverage caps it at 1.372x, 50% coverage caps it at 2.028x, 75% coverage caps it at 3.636x. Recommend this is not built until trace coverage is measured on a real fleet; at anything short of near-total coverage the untraced lines make the whole feature worth a few per cent.

Completeness passed at all 15 grid points: 8,829 errored traces, 70,632 lines
inside them, zero missing, zero untraced lines lost, and zero lines kept from a
clean trace.

Every number above carries the same caveat, and it is not a small one. The
trace-coverage column is assumed, not measured — see [The number that is not
measured](#the-number-that-is-not-measured). The workload is generated, so the
ratios are the trustworthy part and the absolute bytes/event is a fact about the
generator. And the buffer itself is simulated, so this is the ceiling a perfect
one reaches: a real buffer also has to hold a trace window in memory, decide
about traces that outlive it, and cope with lines arriving after their trace was
already committed or dropped. Each of those can only make the result worse.

## Reading the result

`surface` is the grid, one row per (coverage, error rate). Per row:

- `line_reduction` — how much less there is to store, in events.
- `byte_reduction_stored` — how much less was actually stored. Always smaller
  than the line reduction, and the gap is the compression penalty.
- `kept_bytes_per_event_ratio` — what each surviving event cost, against the
  unbuffered baseline. Above 1 means the survivors compressed worse.
- `kept_bytes_per_event_if_bulk_ingested` — the same rows with the rate penalty
  removed. A control, not a result: it separates "these rows compress worse" from
  "these rows arrived too slowly to fill a block".
- `completeness` — must pass at every point or nothing else in the row means
  anything.

`ceiling_by_trace_coverage` is the summary that matters. `mitigations` asks
whether the compression penalty can be bought back by sealing blocks later or by
compacting afterwards, and what that costs in how long a line takes to become
queryable.

Every section carries its own caveat, and every row carries one too. They are
there to be read, not skipped.
