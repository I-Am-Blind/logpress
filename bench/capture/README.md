# capture — what a severity filter at ingest saves, costs, and takes away

`[capture]` drops log lines below a severity as they arrive. This directory
measures the three things that decide whether that is a good idea:

- how much it saves,
- whether the lines it keeps are unchanged,
- what the counting of what it deleted costs.

```bash
make bench-build                       # both sides must be the same profile
python3 bench/capture/measure.py \
  --baseline-bin <logpress built without the filter> \
  --bin target/release/logpress
```

It writes `bench/results/capture-filter.json` and exits non-zero if a gate
fails.

## The five gates

| gate | what it proves |
| --- | --- |
| `identical` | With `[capture]` unset the store is byte for byte what the previous build produced, and ingest is within 1%. |
| `overhead` | The filter and the trace counter together cost at most 2%, measured with the filter set to admit every line so it can only cost. |
| `lossless` | Every line at or above the minimum comes back exactly as an unfiltered ingest returns it. |
| `counted` | The drop counts equal the corpus's declared severity mix, exactly. |
| `coverage` | The trace-coverage counter equals the manifest's `records_with_trace_id`. |

`lossless` is the one that matters most, and it is deliberately not checked
against the drop counters. A counter is the one thing that would still look
right if the filter had corrupted the lines it kept, so the check diffs the
actual query output of two stores built from the same bytes.

## Why two binaries

The `identical` gate is a comparison with the code as it was, not with the new
code told to do nothing. `--baseline-bin` is a `logpress` built from the same
tree with the filter's three files reverted, so the only difference between the
two binaries is the change under test.

Both sides must be built with the same cargo profile. `make build` and
`make bench-build` optimise differently, and a rate from one may not be quoted
against the other.

## Two corpus formats, for two different measurements

`bench/corpus30` publishes the same records twice.

**Storage, drops and coverage are measured on the OTLP form**, because it is the
only one that carries a severity number and a trace id from the producer — which
is exactly what the filter reads and what the coverage counter counts.

**Throughput is measured on the text form through `ingest-file`**, because that
is the ingest pipeline with no network, no protobuf and no HTTP round trip in
front of it. The OTLP loader posts one request at a time over one connection, so
its wall time is a fact about the loader rather than about the writer.

The text path is also where the new-template floor is expensive, because a
line's shape is only known after the regex mask has run. That is the cost the
floor's separate switch exists for, and it is measured rather than assumed.

## The negative control, and what it is for

The `identical` and `overhead` gates are about 1% and 2%. Before believing a
number that small, the harness measures the **baseline binary against itself**:
a second entry in the same rounds, same program, same settings, same work. Any
delta it shows was produced entirely by the method.

That number is `resolution_floor`, and it is the smallest difference this
machine can honestly resolve. When a gate does not pass, compare
`gap_from_control` against it:

- gap inside the floor → the measurement cannot resolve the limit. The reading
  is "too noisy to certify", not "slower".
- gap outside the floor → a real difference, worth chasing.

`passed` stays strict either way: the 95% interval has to sit inside the limit,
and nothing here relaxes that. Two separately compiled binaries also differ by a
percent or so purely from code layout, which is why the control exists rather
than a claim that a sub-1% reading means anything on its own.

Rounds are shuffled from a fixed seed, so no setting is always the one meeting a
cold cache.

## Why CPU seconds and not wall seconds

The gates are about 1% and 2%. Wall-clock time on a shared machine cannot
resolve that: identical runs here vary by tens of percent depending on what else
is building. CPU time is what the ingest path actually spent, it is where a
regression on the writer thread would appear, and it barely moves under load.

Both are reported. So is every individual run, and the spread between the
fastest and slowest — a result whose spread is larger than its effect should be
read with that in mind.

Runs are interleaved (one round of every setting, then the next round) rather
than grouped, because otherwise whichever setting went first would be the one
paying for a cold page cache. The first round is discarded for the same reason,
and the best run of each setting is reported, since a slow run is interference
and not a property of the code.

## What the corpus can and cannot tell you

Everything about *how much* the filter saves is a fact about `bench/corpus30`'s
severity mix, which is synthetic and was chosen from published descriptions
rather than fitted to a real corpus. The caveat travels inside the result file.

What does transfer:

- the filter removes whatever share of your volume sits below the line you draw;
- lines above the line are unchanged;
- the counting is exact;
- the overheads are independent of the mix.

The way to find your own number is to run without the filter for a day and read
the severity mix out of your own store.
