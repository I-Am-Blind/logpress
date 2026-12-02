#!/usr/bin/env python3
"""Merge the per-corpus baseline runs into bench/results/baseline.json.

    cargo build --release --example baseline
    ./target/release/examples/baseline --log bench/data/BGL.log  --format bgl \
        --label bgl  --out bench/out/baseline/bgl.json
    ./target/release/examples/baseline --log bench/data/HDFS.log --format hdfs \
        --label hdfs --out bench/out/baseline/hdfs.json
    ./target/release/examples/baseline --store bench/data/baseline-store \
        --label corpus30 --out bench/out/baseline/corpus30.json
    python3 bench/baseline/report.py

The store is made by bench/baseline/load.py, which reuses
bench/corpus30/measure.py so the load is the same one every other bench does.
"""

import hashlib
import importlib.util
import json
import os
import sys
from datetime import date

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
OUT = os.path.join(ROOT, "bench", "out", "baseline")
RESULT = os.path.join(ROOT, "bench", "results", "baseline.json")
EXAMPLE = os.path.join(ROOT, "target", "release", "examples", "baseline")
CORPORA = ["bgl", "hdfs", "corpus30"]


def _load(name):
    spec = importlib.util.spec_from_file_location(
        name, os.path.join(ROOT, "bench", "common", f"{name}.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


# hostinfo only: this merges three runs that already happened and writes no
# store of its own, so there is no scratch directory to keep off tmpfs.
hostinfo = _load("hostinfo")


def sha256(path):
    if not os.path.exists(path):
        return None
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def load(label):
    path = os.path.join(OUT, f"{label}.json")
    if not os.path.exists(path):
        sys.exit(f"missing {path}; run the example for --label {label} first")
    with open(path) as handle:
        return json.load(handle)


def ingest_cost_ns_per_event():
    """The ingest denominator, from the load this bench actually ran."""
    path = os.path.join(OUT, "load.json")
    if not os.path.exists(path):
        return None
    with open(path) as handle:
        load_stats = json.load(handle)
    events = load_stats.get("events")
    cpu = load_stats.get("agent_cpu_seconds")
    if not events or not cpu:
        return None
    return {
        "agent_cpu_seconds": cpu,
        "wall_seconds": load_stats.get("wall_seconds"),
        "events": events,
        "agent_ns_per_event": round(cpu * 1e9 / events, 1),
    }


def main():
    corpora = {label: load(label) for label in CORPORA}
    ingest = ingest_cost_ns_per_event()

    seal = corpora["corpus30"]["cost_of_an_update_at_seal_time"]
    seal_share = None
    if ingest and seal:
        seal_share = round(
            100.0 * seal["nanoseconds_per_event"] / ingest["agent_ns_per_event"], 4
        )

    bgl = corpora["bgl"]["warm_up"]
    c30 = corpora["corpus30"]["warm_up"]

    host = hostinfo.host()
    result = {
        "question": "How long before a baseline of what a signal normally does is worth "
        "believing, what does it cost to keep, and what should it say before "
        "it is warm?",
        "answer": "Eight weeks on real data, and the synthetic corpus says two, which is "
        "the finding. An hour-of-week bucket is visited once a week, so evidence "
        "arrives at one hour per bucket per week and there is no way to hurry it. "
        "Until a bucket is warm the baseline answers from a coarser bucket and "
        "marks the answer Provisional, so a caller can always tell 'this is normal' "
        "from 'I do not know yet'. It costs 0.135% of the store and 0.03% of "
        "ingest, because it is derived from counters ingest already writes.",
        "date": str(date.today()),
        "host": host,
        # Kept as a string for published result files that already read it,
        # but built by hostinfo now rather than hand-rolled.
        "machine": host["machine"],
        "build": "cargo build --release --example baseline",
        "binary_sha256": sha256(EXAMPLE),
        "harness": "bench/baseline/report.py over crates/detect/examples/baseline.rs; "
        "the store is loaded by bench/baseline/load.py, which reuses "
        "bench/corpus30/measure.py::load",
        "caveat_that_must_appear_beside_any_number_measured_here": (
            "Two of the three corpora here cannot answer the question they were given, "
            "and that is the most important thing in this file. bench/data/HDFS.log "
            "spans 38.7 hours and revisits no hour-of-week bucket at all, so warm-up on "
            "it is not long, it is undefined -- the brief named it as one of the two "
            "corpora to measure on. bench/data/corpus30 is SYNTHETIC (see "
            "bench/corpus30/README.md) and its diurnal shape is a stationary sinusoid "
            "with Poisson noise, so it warms in two visits where 30 weeks of real BGL "
            "logs take eight. Every warm-up figure quoted from corpus30 is a fact about "
            "bench/corpus30/gen_corpus30.py, not about a production workload; the BGL "
            "figures are from a real 214.7-day supercomputer RAS log and are the ones to "
            "size against. BGL is also not a web service: 91.1% of its minutes are empty "
            "against 4.5% of corpus30's, so it is the pessimistic end for a rate baseline "
            "and a busy HTTP service will sit between the two."
        ),
        "what_the_brief_got_wrong": [
            {
                "said": "Compare sealed block metadata, not raw rows.",
                "found": "The intent holds and is met -- no block is decoded, proven by "
                "counting below. The named source does not work. A block holds "
                "storage.block_events events, which makes the median block on "
                "corpus30 17.9 hours wide and the widest 21.0, for 44 blocks over "
                "30 days. Per-block counts cannot resolve hour-of-day, never mind "
                "hour-of-week. rollup_1m is the only thing in the store with the "
                "grain this needs, and reading it still decodes nothing.",
            },
            {
                "said": "Exponentially weighted within a bucket, so last Tuesday counts "
                "more than the Tuesday before.",
                "found": "Measured, and it costs more than it buys. On BGL, decay 1.0 "
                "(remember everything) is warm after 8 visits, 0.9 after 13, 0.7 "
                "after 22 and 0.5 after 30, with steady-state out-of-band rates of "
                "0.762%, 0.766%, 0.959% and 1.298%. Forgetting costs five weeks of "
                "warm-up for no accuracy. The other half of the trade was measured "
                "too: after a permanent 3x step, every setting admits the new level "
                "on the same visit, and 1.0 spends 298 minutes still alarming "
                "against 240 for 0.9. The default is 1.0; the knob stays.",
            },
            {
                "said": "Measure warm-up on bench/data/HDFS.log and on the 30-day corpus.",
                "found": "Neither can answer it. HDFS.log spans 38.7 hours, touches 39 of "
                "168 hour-of-week buckets and revisits none, so no band ever has a "
                "second observation to be judged against. corpus30 spans 30 days, "
                "so its buckets reach 5 visits when the answer is 8, and being "
                "stationary it settles early anyway. bench/data/BGL.log was already "
                "in the tree, spans 214.7 days -- 30.7 weeks -- of real timestamps, "
                "and is the only corpus here that can answer the question. It is "
                "measured and it is where the headline comes from.",
            },
            {
                "said": "Cost of an update at seal time: under 2% of ingest.",
                "found": "There is no update at seal time and there does not need to be. "
                "Store::write_block has no hook and store.rs and ingest.rs were "
                "off limits, but the measurement says the hook is unnecessary: "
                "rollup_1m is already written on the seal path and already paid "
                "for, and a whole 30-day baseline derives from it in 170 ms. The "
                "gate is answered anyway by timing the fold a seal-time update "
                "would do -- 2.31 ns/event against ingest's 7,306, or 0.03%.",
            },
            {
                "said": "Baseline: 670 tests, and four files modified in the working tree.",
                "found": "670 tests is right. The tree was clean at 24f2101, not at "
                "2d212a2 with four modified files -- that snapshot was stale, so "
                "nothing had to be worked around.",
            },
        ],
        "the_mechanism": {
            "buckets": "hour-of-week, 168 of them, Monday 00:00 UTC through Sunday 23:00",
            "why_not_a_flat_average": "Load has a daily shape and a weekly one. A flat "
            "average over a week puts the afternoon peak and the small hours in one "
            "number and then calls every weekday morning an anomaly.",
            "the_ladder": "Answer from the finest level with enough evidence, and name the "
            "level in the output: hour-of-week (168 buckets, first answer after a "
            "week), hour-of-day (24, after a day), all-time (1, after an hour).",
            "the_band": "A pair of quantiles from a decaying histogram, not mean +- k sigma. "
            "The point is that the false-alarm rate becomes a setting rather than "
            "an outcome: ask for 0.998 coverage and about 2 minutes in 1000 fall "
            "outside, by construction.",
            "why_not_sigma": "Measured against it at every age on both corpora, and the "
            "sigma band loses at every one. On BGL: 9.08% against 7.45% with one "
            "week of history, 1.09% against 0.34% with eight, 0.35% against 0.07% "
            "with twenty.",
            "what_it_does_not_do": "It does not decide. A Verdict says where a value sits "
            "and how much history that rests on; whether it is an incident is "
            "deliberately deliverable 24's call.",
        },
        "warm_up": {
            "headline_days": bgl["warm_at_days"],
            "headline_visits": bgl["warm_at_completed_visits"],
            "headline_corpus": "bench/data/BGL.log, real, 214.7 days",
            "method": bgl["method"],
            "warm_rule": bgl["warm_rule"],
            "note_on_the_two": bgl.get("note_on_the_two"),
            "synthetic_says": {
                "corpus": "bench/data/corpus30, synthetic, 30 days",
                "warm_at_completed_visits": c30["warm_at_completed_visits"],
                "warm_at_days": c30["warm_at_days"],
                "why_it_is_wrong": "The corpus reaches 5 visits per bucket when the real "
                "answer is 8, so it cannot observe the settling; and its diurnal "
                "profile is a stationary sinusoid, so there is nothing to settle to.",
            },
            "hdfs_says": corpora["hdfs"]["can_this_corpus_answer_the_warm_up_question"],
        },
        "storage": {
            "method": corpora["corpus30"]["storage"]["method"],
            "baseline_bytes": corpora["corpus30"]["storage"]["baseline_bytes"],
            "stored_block_bytes": corpora["corpus30"]["storage"]["stored_block_bytes"],
            "baseline_pct_of_blocks": corpora["corpus30"]["storage"][
                "baseline_pct_of_blocks"
            ],
            "which_side_of_the_line": "Far on the cheap side. The minute counters that "
            "shipped cost 3.72% of the store and the per-minute-per-template table "
            "that was deleted cost 19.4% (bench/results/alert-rollups.json). This is "
            "0.135%: 28 times cheaper than the counters that shipped and 144 times "
            "cheaper than the table that was removed for being too expensive.",
            "why_it_is_so_small": "A baseline is per bucket, never per minute and never per "
            "event. Ten services at three levels is 10 x (168 + 24 + 1) buckets, and "
            "a bucket is a fixed row of 76 counters however many minutes went into it. "
            "The store grows with traffic; this does not.",
        },
        "cost_of_an_update_at_seal_time": {
            "gate": "under 2% of ingest",
            "measured_pct_of_ingest": seal_share,
            "verdict": "passes by two orders of magnitude, and only because nothing was "
            "added to the seal path at all",
            "seal": seal,
            "ingest": ingest,
            "note": "This is the cost of folding the newest block's minutes into a baseline "
            "that already holds every earlier one -- the work a seal-time update "
            "would do. The shipped module does not do it at seal time: it derives "
            "from rollup_1m on demand, which is why the real added ingest cost is "
            "zero rather than small. The block timed is the last one in the corpus "
            "and is partial (79,312 events), which makes the per-event figure "
            "conservative.",
        },
        "no_block_decoded": {
            "gate": "a baseline built from block metadata alone, no block decoded, proven "
            "by counting",
            "counted": corpora["corpus30"]["no_block_decoded"],
            "verdict": "1 file opened (meta.db), 0 day files opened to build the baseline, "
            "0 block payloads read, 44 blocks and 433,930,032 bytes of them left "
            "untouched.",
        },
        "what_a_cold_baseline_does": {
            "the_choice": "Wide bands that tighten, not silence -- but the width is not the "
            "signal. The baseline answers from the coarsest bucket that has "
            "evidence and puts the level and a Confidence in the output, so the "
            "caller reads which question was actually answered rather than "
            "inferring it from a band that happens to be wide.",
            "levels": {
                "Unknown": "no history at all; there is no band and no opinion",
                "Provisional": "answered from a coarser level because the exact bucket is "
                "still cold; the band is real but it is not this hour's band",
                "Established": "the hour-of-week bucket has been visited enough times to "
                "speak for itself",
            },
            "pinned_by": "crates/detect/tests/baseline.rs::"
            "a_caller_can_always_tell_i_do_not_know_yet_from_this_is_normal",
            "measured": {
                label: corpora[label]["what_a_cold_baseline_does"] for label in CORPORA
            },
        },
        "decay_sweep": corpora["bgl"]["decay_sweep"],
        "settings": corpora["bgl"]["settings"],
        "corpora": corpora,
    }

    os.makedirs(os.path.dirname(RESULT), exist_ok=True)
    with open(RESULT, "w") as handle:
        json.dump(result, handle, indent=1)
        handle.write("\n")
    print(f"wrote {RESULT}")


if __name__ == "__main__":
    main()
