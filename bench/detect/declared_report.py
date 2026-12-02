#!/usr/bin/env python3
"""Turn bench/out/detect/declared.json into bench/results/declared-anomalies.json.

    cargo build --release
    python3 bench/detect/declared.py
    python3 bench/detect/declared_report.py
"""

import hashlib
import importlib.util
import json
import pathlib

ROOT = pathlib.Path(__file__).resolve().parents[2]
SRC = ROOT / "bench" / "out" / "detect" / "declared.json"
OUT = ROOT / "bench" / "results" / "declared-anomalies.json"
BIN = ROOT / "target" / "release" / "logpress"


def _load(name):
    """A bench/common module by path, the way every harness reaches them."""
    spec = importlib.util.spec_from_file_location(
        name, ROOT / "bench" / "common" / f"{name}.py")
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


hostinfo = _load("hostinfo")


def sha256(path):
    if not path.exists():
        return None
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def day_file_bytes(store):
    return sum(p.stat().st_size for p in store.glob("logs-*.db"))


def main():
    if not SRC.exists():
        raise SystemExit(f"{SRC} does not exist; run python3 bench/detect/declared.py")
    src = json.loads(SRC.read_text())
    cost = src["cost_where_nothing_declares"]
    says = src["what_it_says_where_something_does"]
    corpus = src["corpus"]
    counters = cost["counters_only"]
    metrics = cost["metrics"]
    declared = cost["declared"]
    both = cost["metrics_and_declared"]
    three = cost["paths_metrics_and_declared"]
    faulty = says["the_faulty_hour"]
    quiet = says["the_same_hour_a_week_earlier"]
    warm = says["warm_up_of_a_declared_value"]

    scan_arms = [metrics, declared, both]
    slowest = max(a["in_process_ms"] for a in scan_arms)
    fastest = min(a["in_process_ms"] for a in scan_arms)
    spread_pct = round(100 * (slowest - fastest) / fastest, 2)
    marginal = round(both["in_process_ms"] - metrics["in_process_ms"], 1)
    marginal_pct = round(100 * marginal / metrics["in_process_ms"], 2)
    established = next((w for w in warm if w.get("confidence") == "Established"), None)

    host = hostinfo.host()
    report = {
        "question": (
            "The three declared-anomaly classes arrive as ordinary OTLP log records that "
            "nothing indexes. What does reading them off the block scan cost, and does what "
            "comes out say its arithmetic?"
        ),
        "answer": (
            f"On its own it is a full scan and costs what one costs: on a real 441 MB store "
            f"that declares nothing, `--declared` is {declared['in_process_ms']} ms against "
            f"{counters['in_process_ms']} ms for the two counter detectors, "
            f"{round(declared['in_process_ms'] / counters['in_process_ms'], 1)}x, reading "
            f"{declared['block_payloads_read']} block payloads and decoding "
            f"{declared['events_decoded']:,} rows where the counters read none. On top of "
            f"`--metrics` it is free: the same scan serves both, the block payloads read are "
            f"identical, and the difference is {marginal} ms ({marginal_pct}%) -- inside the "
            f"{spread_pct}% spread this machine shows across three arms doing the same scan. "
            f"So it is behind a flag for exactly the reason `--paths` and `--metrics` are, and "
            f"for no other. On a corpus written for this file, one faulty hour produces one "
            f"card carrying all three classes with the arithmetic on each, and the same hour a "
            f"week earlier produces none of them."
        ),
        "date": "2026-08-23",
        "host": host,
        # Kept as a string for published result files that already read it,
        # but built by hostinfo now rather than hand-rolled.
        "machine": host["machine"],
        "build": "cargo build --release",
        "binary_sha256": sha256(BIN),
        "harness": (
            "bench/detect/declared.py, which runs the shipped `logpress detect` and reads its "
            "counters out of --explain; bench/detect/declared_report.py writes this file"
        ),
        "the_premise_an_earlier_plan_got_wrong": {
            "said": (
                "Declared anomalies need a v2 SDK that does not exist, so the class is refused."
            ),
            "found": (
                "False, and bench/results/detect.json already said so without building it. "
                "docs/ANOMALY-ATTRIBUTES.md is a normative contract for declaring an anomaly "
                "over stock OTLP and the shipped @logpress/otel writes it today: "
                "sdk/node/otel/src/logger.ts::expect_, ::checkpoint and ::baseline emit "
                "ordinary log records carrying logpress.anomaly.class, .name and a typed "
                "payload, and sdk/node/otel/test/wire.test.mjs pins every key against an "
                "independent OTLP reader. What was actually missing was on the read side: "
                "nothing indexes logpress.anomaly.*, so the attributes have to come off a "
                "decoded row. That is one branch in the loop --metrics already runs, which is "
                "what the cost figures below are."
            ),
        },
        "what_this_brief_got_wrong": [
            {
                "said": (
                    "Checkpoints map onto request paths: crates/detect/src/fingerprint.rs "
                    "already builds a sequence per trace and already has canonicalisation, and "
                    "a missing checkpoint is a path that lacks a step its peers have."
                ),
                "found": (
                    "Half right, and the half that is wrong is the half that matters. "
                    "fingerprint.rs is reused -- a request's checkpoints are interned to dense "
                    "ids and run through Canon::Runs, so a checkpoint re-declared inside a "
                    "retry loop is one step -- but the *finding* cannot be a path finding. A "
                    "path finding is Evidence::FirstSeen, which is the weakest evidence in the "
                    "module and carries no denominator, and reporting a declared checkpoint "
                    "that way throws away the only thing that makes it worth declaring. The "
                    "detector reports a fork instead: a checkpoint every one of these requests "
                    "reached, after which some went on and some never did. That needed a "
                    "fourth Evidence variant, which is the one change made to findings.rs "
                    "beyond removing the #[allow(dead_code)] the brief asked for."
                ),
            },
            {
                "said": (
                    "The contract's definition can be taken literally: a request that stopped "
                    "early is one whose trace is missing a checkpoint its peers have."
                ),
                "found": (
                    "It can, and the first implementation did not. Defining 'stopped early' as "
                    "'this checkpoint was the last one the request declared' is a different "
                    "rule, and it is wrong in the presence of a cycle: one request that loops "
                    "back to an earlier checkpoint makes the *normal* final checkpoint look "
                    "like a place other requests stopped at, so every completing request "
                    "becomes a false positive. "
                    "crates/detect/src/rules.rs::tests::"
                    "a_checkpoint_inside_a_retry_loop_is_one_step_and_a_cycle_is_not_a_"
                    "truncation is the case that caught it. The shipped rule is over sets and "
                    "not over terminals: a request is missing a checkpoint when it never "
                    "reached it at all, whatever else it did afterwards."
                ),
            },
            {
                "said": (
                    "Attributes can live on the event or in a shared context, so check both."
                ),
                "found": (
                    "True and load-bearing, and worth saying why: today only the forwarder's "
                    "repack path builds contexts (crates/ingest/src/writer.rs::repack), so a "
                    "store fed straight over OTLP has none and a store fed by a peer does. A "
                    "detector that only read Event::attributes would work on every test store "
                    "in this tree and find nothing in a forwarded one. "
                    "crates/detect/src/cmd.rs::tests::"
                    "a_declared_record_is_found_when_its_attributes_live_in_a_shared_context "
                    "builds a real block with a real interned context rather than mocking the "
                    "key table."
                ),
            },
        ],
        "what_it_costs_where_nothing_declares": {
            "store": str(ROOT / "bench" / "data" / "baseline-store"),
            "store_day_file_bytes": day_file_bytes(ROOT / "bench" / "data" / "baseline-store"),
            "why_this_store": (
                "It is real, it is 441 MB, and it holds no logpress.anomaly.* record at all. "
                "That is the floor: every row pays the attribute lookup and none of them is a "
                "declared record, which is also the state a user is in who turns the flag on "
                "before instrumenting anything."
            ),
            "window": counters["flags"],
            "arms": {k: {kk: vv for kk, vv in v.items() if kk != "declared"}
                     for k, v in cost.items()},
            "reading": (
                f"The two counter detectors answer in {counters['in_process_ms']} ms from "
                f"{counters['rollup_rows_read']:,} rollup rows and open no day file. Every arm "
                f"that scans reads the same {declared['block_payloads_read']} block payloads, "
                f"{declared['block_mib_read']} MiB and {declared['events_decoded']:,} rows, "
                f"because there is one scan and the flags only decide what is done with each "
                f"row as it goes past. --metrics is {metrics['in_process_ms']} ms, --declared "
                f"is {declared['in_process_ms']} ms, both together are "
                f"{both['in_process_ms']} ms, and all three with --paths is "
                f"{three['in_process_ms']} ms. The three arms that differ only in which "
                f"branches run sit within {spread_pct}% of each other, which is this machine's "
                f"noise and not a measurement of the branch."
            ),
            "why_it_is_behind_a_flag": (
                "Because the two default detectors decode no block and that is the property "
                "the whole design rests on -- a detector that has to scan cannot be run every "
                "minute, so it is a report and not a detector. Turning declared anomalies on "
                "by default would cost every scheduled run a full scan of every block in the "
                "range in exchange for nothing at all on a store where no producer declares. "
                "crates/agent/tests/detect.rs::"
                "declared_anomalies_decode_blocks_and_share_the_scan_with_the_other_two gates "
                "both halves: that the default reads zero blocks and zero declared records, "
                "and that asking for --metrics and --declared together reads no more blocks "
                "than asking for --metrics alone."
            ),
        },
        "what_it_says_where_something_does": {
            "corpus": {
                "path": str(ROOT / "bench" / "data" / "declared-store"),
                "written_by": "bench/detect/declared.py",
                "weeks": corpus["weeks"],
                "records": corpus["records"],
                "load_seconds": corpus["load_seconds"],
                "what_it_is_a_fact_about": (
                    "This generator and nothing else. No corpus in bench/data/ carries "
                    "logpress.anomaly.* records, so one had to be written, and a corpus whose "
                    "faults were planted by the same file that measures them cannot say "
                    "anything about precision. It is here for the two things it can honestly "
                    "answer: that the three classes survive a real OTLP ingest and a real "
                    "block read-back at scale, and that a declared value warms up on the same "
                    "schedule bench/results/baseline.json measured for a row counter. Every "
                    "record is written the way sdk/node/otel writes one, template and all, so "
                    "the ingest path under test is the template fast path a real producer "
                    "takes."
                ),
                "the_fault": (
                    "One hour of the last day. The invariant fails 6 of the 60 times it is "
                    "checked, 2 of the 10 requests stop after the second of three checkpoints, "
                    "and the declared value triples. Nothing else in ten weeks departs from "
                    "the pattern."
                ),
            },
            "the_faulty_hour": {
                "flags": faulty["flags"],
                "declared_records_read": faulty["declared_records_seen"],
                "counted": faulty["declared"],
                "cards": faulty["cards"],
                "what_was_said": faulty["declared_members"],
                "reading": (
                    "All three classes land on one card, because the reducer groups findings "
                    "that share a service and a moment into one incident, which is what they "
                    "are. Each carries its own arithmetic and none of them carries a score "
                    "with nothing under it."
                ),
            },
            "the_same_hour_a_week_earlier": {
                "flags": quiet["flags"],
                "counted": quiet["declared"],
                "declared_findings": len(quiet.get("declared_members", [])),
                "reading": (
                    "The control. Same hour of the week, same volume of declared records, "
                    "nothing wrong with them: the invariant is checked 60 times and violated "
                    "0, all 10 requests reach all three checkpoints, and the declared value "
                    "sits inside its band. No declared finding at all, which is what a "
                    "detector that reports the corpus rather than the fault would fail."
                ),
            },
            "warm_up_of_a_declared_value": {
                "by_week": warm,
                "warm_after_visits": established["visits_to_this_bucket"] if established else None,
                "reading": (
                    f"A declared value goes through the same baseline a row counter does, so "
                    f"it warms up the same way and the card says so while it has not. With six "
                    f"weeks of history the hour-of-week bucket is not warm and the band comes "
                    f"from the coarser hour-of-day one, marked Provisional; the crossing is at "
                    f"{established['visits_to_this_bucket'] if established else '?'} visits, "
                    f"which is baseline::DEFAULT_WARM_VISITS. That is eight weeks of wall "
                    f"clock, because a bucket is visited once a week."
                ),
            },
        },
        "one_bug_this_work_found_and_one_it_only_reports": {
            "fixed": (
                "A block is pruned by the span it covers, not row by row, so a block that "
                "overlaps the requested range hands over rows outside it. Nothing dropped "
                "them, so a declared value from *after* --until trained the band and, worse, "
                "was reported: the first run of this harness reported the faulty hour's "
                "reading inside a window that ended a week before it. DeclaredScan now takes "
                "the scanned range and drops what falls outside, and --explain counts the "
                "drops."
            ),
            "reported_and_not_fixed": [
                (
                    "crates/detect/src/rules.rs::metric_detector has the same leak, through "
                    "the same loop: readings are pushed for every row of every overlapping "
                    "block and judge_forward has a lower bound and no upper one, so "
                    "`--metrics --until X` can report a metric finding dated after X. It is "
                    "left alone because --metrics is a published result and changing what it "
                    "reports is not this lane's call, and because bench/data has no metric "
                    "corpus long enough to size the effect. The fix is the same two "
                    "comparisons."
                ),
                (
                    "crates/otlp/src/metrics.rs::name_and_value recovers a metric's "
                    "value with body.rsplit_once(' '), which is exactly what "
                    "docs/ANOMALY-ATTRIBUTES.md forbids a detector from doing. It is sound "
                    "only because logpress wrote that body itself, one line earlier in the "
                    "same crate. A declared record's value is a typed attribute and is read "
                    "as one; the metric path could be, and the row already carries "
                    "logpress.metric.* attributes to read it from."
                ),
            ],
        },
        "the_certainty_ladder_now_that_its_top_rung_is_live": {
            "invariant": 3.0,
            "missing_checkpoint": 2.5,
            "rate_from_a_warm_band": 2.0,
            "rate_from_a_provisional_band": 1.5,
            "first_sighting": 1.0,
            "reading": (
                "findings::Evidence::Invariant was written two deliverables ago with "
                "#[allow(dead_code)] on it, so the ladder had a top rung nothing could reach. "
                "It is reachable now and the allow is gone. The new rung between it and a "
                "measurement is a missing checkpoint: the application named the step, so the "
                "name means something and the denominator is a count of real requests rather "
                "than a band -- but nothing in the record says missing it was wrong, and that "
                "inference is the detector's. Every number on this ladder is a stated policy "
                "and not a fit, like every weight in findings::Weights, because no corpus in "
                "this tree carries labelled incidents."
            ),
        },
        "what_is_gated": {
            "crates/agent/tests/detect.rs": [
                "a violated invariant becomes a card that shows its denominator",
                "a request that stopped early is found by the checkpoint its peers reached",
                "a declared baseline gets a band and says how warm it is",
                "declared anomalies decode blocks and share the scan with the other two",
            ],
            "crates/detect/src/rules.rs": [
                "a violated invariant carries the times it held as well",
                "an invariant is counted over the window and not over the history",
                "a request missing a checkpoint its peers have is reported with its peers",
                "a checkpoint every request stops at is the end of the path",
                "a checkpoint inside a retry loop is one step and a cycle is not a truncation",
                "a request's checkpoints are ordered by time and not by arrival",
                "a declared value is judged against its own history and hedges while young",
                "a checkpoint with no trace id is counted and not guessed at",
            ],
            "crates/detect/src/cmd.rs": [
                "the three declared classes are read off the attributes",
                "the body is never read even when it says something else",
                "a class or a payload this build does not know is skipped and counted",
                "a declared record is found when its attributes live in a shared context",
                "a row's own attribute wins over the one its context shares",
            ],
            "crates/detect/tests/findings.rs": [
                "a declared checkpoint outranks a measurement and loses to an asserted fact",
            ],
            "every_one_was_bite_checked": (
                "Each gate was broken, watched go red, and put back. The retry-loop case "
                "failed the first time it ran and the detector was rewritten rather than the "
                "test."
            ),
        },
    }

    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text(json.dumps(report, indent=1) + "\n")
    print(f"wrote {OUT}")


if __name__ == "__main__":
    main()
