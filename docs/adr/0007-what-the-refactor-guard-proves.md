# 7. What the refactor guard proves, and what it does not

**Status:** accepted, 2026-09-10
**Affects:** `scripts/refactor-guard.sh`, `bench/common/probes.py`,
`bench/refactor-cost/measure.py`, `bench/refactor-cost/fixture.py`

## Context

A refactor is allowed to move code and forbidden to move behaviour.
"Forbidden" needs a check or it is a hope, and `make ci` alone is not that
check: it proves the tests still pass, not that the bytes on disk are the same
ones or that a query still takes as long.

Twenty-six commits later the question is worth writing down properly, because
a green line from this script has been quoted in every one of them and it does
not mean what it looks like it means.

## What it proves

Three things, and they are independent:

1. **Behaviour** — `make ci`: the suite, `cargo fmt --check`, clippy at
   `-D warnings`, and `cleanup-check.sh`. `--probes-only` skips it, and the
   verdict then says that behaviour was not checked.
2. **Stored bytes** — the `ingest` probe runs `ingest-file` over one day of a
   generated corpus into an empty directory and hashes everything it wrote:
   the schema, and every row of every table in every database file. That is
   the blocks, the per-block summaries a query prunes on, the stack frames,
   the templates, the attribute keys, the global dictionary and the minute
   counters. The on-disk format is a contract; `SPEC.md` describes it and
   `golden_block` and `determinism` pin it. This hashes a real store as well,
   because a test that fails is easier to ignore than a digest that differs.
3. **Speed** — twelve probes, in three kinds.
   - Six report their own `elapsed_ms` and are compared as a median of 8
     after 4 warm passes, within 1.20x: three `query --contains` shapes,
     `diff`, `facets` and `first-seen`.
   - Three report no time of their own, so their whole `--json` output is
     hashed instead, which pins the answer rather than the cost: `count`,
     `rate` and `detect`.
   - Three report a time and print an answer, and are checked both ways:
     `waterfall`, `advise` and `ingest`. Each is timed like the first six,
     and its answer is hashed with every timing taken out — the rebuilt
     trace, the advice report, and the stored bytes of item 2.

The probes read two fixtures, and the digest of each is part of the baseline.
`bench/data/spark3m-store` is a Spark text corpus with no trace ids; the query,
summary and answer probes read it. `bench/data/guard-traces` is built by
`bench/refactor-cost/fixture.py` from `bench/corpus30/gen_corpus30.py`. It
holds a store of three days of the OTLP form — 324,590 rows in ten blocks over
three day files, a random trace id on most of them — which `waterfall` reads,
and one day of the text form, which `advise` samples and `ingest` stores. The
guard never writes to a fixture, so a fixture's digest moves only when the
fixture is rebuilt or replaced, and then the baseline describes other bytes.

The part that does the real work is not the timing. **Every timed probe also
carries work counters that must match exactly** — `rows_materialised` and
`events_matched` for the query shapes; `day_files_opened`,
`blocks_counted`, `blocks_decoded`, `bytes_decoded`, `bytes_not_read` for the
summaries; the blocks the trace-id bloom let through and ruled out, and the
rows scanned and matched, for `waterfall`; the records sampled, configurations
measured and columns analysed for `advise`; the records, blocks, templates and
leaf scans for `ingest`. A command doing a different amount of work is a
behaviour change wearing a performance costume. `day_files_opened` is the
specific canary: it goes from one per day file to one per block the moment
somebody opens a connection inside a block loop, which is the single most
likely way to make this code slow by accident, and it shows up as a counter
long before it shows up as a ratio.

## What it does not prove

**The agent's receive path is not measured.** `ingest` drives `ingest-file`,
which mines and stores through `MinedIngest` and opens no socket. The paths a
deployment runs — OTLP over HTTP and gRPC, the SDK socket, forwarding — go
through the writer instead, and so does zstd dictionary training. What carries
the weight there is the suite: `tests/forward.rs` and the four `otlp*.rs` files
drive real sockets into a real store. `bench/data/guard-traces/store` was
written by that path, but it is built once, so the guard reads what the path
wrote and does not run it.

**`advise`'s encoding analysis is not timed.** `advise` reports a time for
each configuration it ingests and for nothing else, so the probe's time is
their sum, and the analysis — recompressing every column in every encoding
that could have held it — is pinned by the answer alone.

**Not every command is in the table.** `stats`, `verify`, `reindex`,
`query-server`, `auth` and `profile` have no probe, and `query` is probed
through `--contains` alone: its `--trace-id`, `--group-by` and `--histogram`
shapes are not.

**The timings are not portable.** `make ci`, the digests and the answers are. A
comparison is only meaningful against a baseline recorded on the machine
running it, which is why `bench/out/refactor-baseline.json` is untracked.

## The drift, and the protocol that diagnoses it

An untracked, machine-specific baseline drifts, and the failure mode is that
the guard blames a commit for the machine. This has happened twice and both
times the diagnosis was the same.

The worked example is the `store` extraction. The guard read `facets` at 1.24x,
then on a re-run **every** probe was 1.15x to 1.53x — including `query:miss`,
which that commit did not touch. `ps` showed a Go test binary holding ten cores
at 1042% CPU, with load average 24.

The protocol:

1. `uptime` and `ps aux | awk '$3 > 50'`. Is something else running?
2. `python3 bench/refactor-cost/measure.py --new target/release/logpress
   --out bench/out/refactor-cost-check.json`. This interleaves the current
   binary round by round against one built from `6c514e9`, so load lands on
   both sides equally and the ratio survives a machine that gets busy halfway
   through. On that loaded machine it read `facets` 0.481x, `first-seen`
   0.404x and the query shapes 1.01x to 1.06x: the code was fine.
3. **Do not `--record` while the machine is loaded.** That bakes the load into
   the baseline and every later commit is measured against a lie. Wait, re-run
   the guard quiet, then commit. The same tree read 0.93x to 1.19x at load 3.4.
4. Re-record only if the A/B says ~1.00x *and* an unloaded guard still fails.

The reference is `6c514e9` and not one of the other binaries in `target/ab/`,
and that is deliberate: `254c05d` and `86d1e98` both predate four query-path
optimisations that landed *before* the refactor began, so measuring against
either would credit this refactor with speedups it did not make.

## Why the probe table has one copy

`bench/common/probes.py` holds it, and both callers read it: the guard, which
asks whether THIS COMMIT cost anything, and `bench/refactor-cost/measure.py`,
which asks whether the WHOLE REFACTOR did. Twenty-six commits can each sit
inside a 1.20x tolerance and still add up, so the second question is not the
first one repeated.

A second copy would drift in the direction that matters: a probe added to the
guard and forgotten in the totals would leave the refactor's measured cost
covering less than the per-commit check does, and nothing would say so.
