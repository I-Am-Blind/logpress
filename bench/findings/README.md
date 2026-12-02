# Noise control: the measurement

The question, asked before anything was built on top of it:

> `bench/results/path-fingerprints.json` measured a first-occurrence signal on
> real Hadoop logs. It fires a median of 11 times an hour and once at 432,
> against roughly 19,000 requests an hour, and its conclusion was that a
> detector built on it must produce **a ranked list, not a pager**.
>
> **How many cards an hour does that pile reduce to?**

If the answer is "about 400 in the worst hour" then the reducer does nothing and
the detectors have to be redesigned. If it is a handful, the detectors can be
written against a thing that already refuses to spam.

## What it does

`crates/detect/examples/findings-hdfs.rs`:

1. Mines `bench/data/HDFS.log` with this store's own miner
   (`logpress_codec::drain`), two passes, exactly as
   `bench/path-fingerprints/README.md` describes. The second pass reads the
   settled miner, which is what `Miner::parse_again` does on the real ingest
   path.
2. Groups lines into requests by the block id HDFS itself groups work by, and
   fingerprints each request with `Canon::Regions` over the coarse emitter.
3. Emits one candidate finding per path taken for the first time. **This is the
   same pile**: 580,406 requests, 71 templates, 1,303 findings, a median of 11
   an hour after the first and 432 in the worst. Those five numbers are the
   check that this harness is reducing the pile the other one measured, and the
   parsing here is character for character the parsing there so that they
   agree.
4. Reads the corpus's own change events and hands them over beside the
   findings.
5. Runs `crates/detect/src/findings.rs` once per hour, which is the digest a
   person would be handed, and reports how many cards came out.
6. Times the reducer over a thousand findings and over the whole pile.

## The change events

HDFS.log records **no deploys, no config flips, no scaling events and no
migrations**. That was checked rather than assumed: there are no datanode
registrations, no decommissions, no heartbeat losses and no process starts in
the whole 1.6 GB.

What it does record is MapReduce job launches — 25 of them, roughly one every
72 minutes. A job launch is a real change to what the cluster is being asked to
do, it arrives as an ordinary log line, and it is the only such event the corpus
has. It is used as this corpus's stand-in for a deploy, and the report says so
next to every number that depends on it.

**What that proves and does not prove.** It proves the stamping works end to end
on real timestamps, and it measures what fraction of cards land close enough to
a change to be stamped. It does not prove that the stamp is *useful*, because a
job launch does not cause the new code paths the way a deploy causes new log
lines. On this corpus the stamp fires on most cards, which is the failure mode
the module's own documentation warns about: a stamp that always fires carries no
information. That is a property of a corpus with a change every 72 minutes and a
one-hour lookback, not of the mechanism, and it is the reason the lookback is a
setting.

## Running it

```sh
cargo build --release --example findings-hdfs
./target/release/examples/findings-hdfs \
    --input bench/data/HDFS.log --out bench/out/findings/hdfs.json
python3 bench/findings/report.py
```

The full corpus takes about 95 seconds, almost all of it mining. `--limit N`
stops after N records, for a smoke test.

`bench/out/` is gitignored; `report.py` turns the intermediate into the one
tracked file, `bench/results/findings.json`.

## What it found

432 findings in the worst hour become **3 cards**. The median hour becomes 4.
The full ladder, the ranked lists for the worst and a typical hour, and what
each reduction step contributed are in `bench/results/findings.json`.

The result that matters most is not the ratio. It is that the output is nearly
flat: an hour with 7 findings and an hour with 432 both produce a single-digit
list, because what a card counts is things that happened, not times something
was noticed.

The result that matters second is which step did the work. On this pile
**deduplication removes nothing** — a first-occurrence finding fires once per
path by construction, so there is nothing to fold. All of the reduction is
incident grouping. Deduplication is there for the storm case, which this corpus
does not contain, and it is gated by a test rather than by a measurement.
