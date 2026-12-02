# trace-capture — what keeping a failed request's other lines costs

`[capture] min_severity` deletes most of a stream. `capture.trace_context` puts
some of it back: when a line that survives the minimum says a request failed,
the other lines of that request are stored too. This directory measures the
four things that decide whether that is a good trade.

```bash
/tmp/lp-tc-ab/build.sh                 # base and new, one shared profile
python3 bench/trace-capture/measure.py \
  --baseline-bin /tmp/lp-tc-ab/base-logpress \
  --bin /tmp/lp-tc-ab/new-logpress \
  --loadgen /tmp/lp-tc-ab/loadgen
```

It writes `bench/results/trace-capture.json` and exits non-zero if a gate
fails.

## The four measurements

| measurement | what it answers |
| --- | --- |
| `reduction` | What the filter still saves once context is put back, swept against trace coverage. Four stores per point: nothing on, the filter alone, the filter with context at the shipped governor, and the same with the governor out of reach. |
| `completeness` | Does every line of every failed request come back, and come back identical to what an unfiltered store holds. |
| `storm` | Every request failing. Does the governor hold its bound, and does a whole request of each distinct error shape still survive. |
| `throughput` | With the feature off, is ingest unchanged; with it on, what it costs. |

## Why the completeness run turns the governor off

The two gates are opposite requirements. Completeness says *keep every failed
request whole*; the governor says *keep only a few of them*. Measured together,
the completeness number is a measurement of the quota and nothing else.

So the completeness run puts the quota out of reach and measures the hold, and
`storm` is where the quota is measured. An operator running the shipped default
gets whole requests up to the quota and error lines beyond it, which is the
point of the setting rather than a shortfall in it.

## Why the throughput clock starts at the generator and stops at the agent

The generator writes into a 64 MB ingest queue and finishes long before the
writer has applied what is in it. At small event counts its own rate is
therefore a fact about the socket: 1.9 million events a second, which the
writer never sees. Two consequences, and both are in the harness:

- the clock runs from the generator's first byte to the **agent's exit**, which
  happens only after every queued frame has been applied and the block sealed;
- runs are large enough that the queue actually fills, so the generator is
  throttled to the writer and the number is the writer's.

## The negative control

`resolution_floor` is the base binary measured **against itself**: same
program, same settings, same work, alternated with the other arms run by run.
Any difference it shows was produced entirely by the method — three other
processes were on this machine — and a delta no further from 1.0 than that says
nothing about the change.

The gates are one-sided, because a regression is only ever slower. A reading
above 1.0 is a quiet minute, not a speed-up.

## What this cannot tell you

**Trace coverage is an assumption, not a measurement.** No corpus in `bench/`
has trace ids at all, so the sweep exists precisely so that nobody has to take
one number on faith. A deployment sits at one point on that axis and finding
out which requires running the coverage counter on real traffic;
`docs/CONFIGURATION.md` says where to read it.

**The workload is generated.** `loadgen.rs` has nine call sites and near-perfect
correlation, so it compresses far better than real traffic. Ratios are the
trustworthy part; absolute bytes per event are a fact about the generator.

**One machine, one request shape.** Eight lines a request, one error line in a
failing one, the error two thirds of the way through. How far back a real
request needs its context to reach is the number that decides
`trace_context_hold_lines`, and it is a property of the service rather than of
this harness.
