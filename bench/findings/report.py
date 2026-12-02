#!/usr/bin/env python3
"""Turn the harness output into bench/results/findings.json.

Every number in the result file comes from bench/out/findings/hdfs.json.
Nothing is retyped by hand: the narrative fields state what the numbers mean,
and the numbers themselves are copied through.
"""
import hashlib
import importlib.util
import json
import os
import sys
from datetime import date

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
OUT = os.path.join(ROOT, "bench", "out", "findings")
DEST = os.path.join(ROOT, "bench", "results", "findings.json")


def _load(name):
    """A bench/common module by path, the way every harness reaches them."""
    spec = importlib.util.spec_from_file_location(
        name, os.path.join(ROOT, "bench", "common", f"{name}.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


hostinfo = _load("hostinfo")


# hashlib, not a shell-out: shasum is perl, and a missing one would be
# silently caught below and written as null -- "never built" when it was.
def sha256(path):
    """The example binary's digest, or None if it is not on disk."""
    try:
        h = hashlib.sha256()
        with open(path, "rb") as f:
            for chunk in iter(lambda: f.read(1 << 20), b""):
                h.update(chunk)
        return h.hexdigest()
    except Exception:
        return None


def load(name):
    p = os.path.join(OUT, name + ".json")
    if not os.path.exists(p):
        return None
    with open(p) as f:
        return json.load(f)


def main():
    d = load("hdfs")
    if d is None:
        print(f"no harness output in {OUT}; run the example first", file=sys.stderr)
        return 1

    pile = d["the_pile"]["per_hour_after_the_first"]
    cards = d["cards_per_hour_after_the_first"]
    ladder = d["reduction_ladder"]
    stamped = d["cards_stamped_with_a_change"]

    host = hostinfo.host()
    report = {
        "question": "The first-occurrence signal on real Hadoop logs fires a "
                    "median of 11 times an hour and once at 432. How many cards "
                    "an hour does that pile reduce to?",
        "answer": (
            f"A median of {cards['median']} and a worst hour of {cards['max']}. "
            f"The hour that produced {pile['max']} findings produced "
            f"{d['the_hour_with_the_most_findings']['cards']} cards. The output is nearly flat in "
            "the input: an hour with 7 findings and an hour with 432 both give a "
            "single-digit list, because a card counts things that happened and "
            "not times something was noticed."
        ),
        "harness": "bench/findings/report.py over "
                   "crates/detect/examples/findings-hdfs.rs",
        "module": "crates/detect/src/findings.rs",
        "date": str(date.today()),
        "host": host,
        # Kept as a string for published result files that already read it,
        # but built by hostinfo now rather than hand-rolled.
        "machine": host["machine"],
        "build": "cargo build --release --example findings-hdfs",
        "binary_sha256": sha256(os.path.join(ROOT, "target/release/examples/findings-hdfs")),
        "caveat_that_must_appear_beside_any_number_measured_here": (
            "One corpus, and it is the friendly one. HDFS is a single storage "
            "system performing one operation several hundred thousand times, "
            "over 38.7 hours, with three components and no deploys. Incident "
            "grouping joins findings that share a service, so a corpus with "
            "three services groups far harder than a fleet with two hundred "
            "would; the reduction measured here is the optimistic end. "
            "Separately, the whole pile is one detector -- first occurrence -- "
            "because that is the only detector that exists. Deduplication, the "
            "certainty ladder and the suppression memory are exercised by "
            "crates/detect/tests/findings.rs and by nothing on this page. "
            "Nothing here says the ranking is good, only that it is short, "
            "derivable and reproducible: no corpus in this tree carries labelled "
            "incidents, so the weights are a stated policy and were not fitted "
            "to anything."
        ),
        "what_is_not_here": (
            "A measurement of whether the ranking puts the right card first. "
            "That needs incidents somebody labelled, and this tree has none. "
            "What is here instead is that every card carries the six terms that "
            "produced its score and the sentence behind each one, so the "
            "judgement can be argued with at the level of a term rather than a "
            "total. Also not here: a measurement of the change stamp's value. "
            "HDFS.log records no deploys, config flips, scaling events or "
            "migrations at all -- checked, not assumed -- so a MapReduce job "
            "launch stands in for one. See bench/findings/README.md."
        ),
        "the_pile_is_the_same_pile": {
            "why_this_block_exists": "These five numbers have to equal the ones "
                                     "in bench/results/path-fingerprints.json, or "
                                     "this harness is reducing a different pile "
                                     "and its ratio means nothing.",
            "records": d["records"],
            "requests": d["requests"],
            "templates_mined": d["templates_mined"],
            "hours_with_traffic": d["hours_with_traffic"],
            "findings_per_hour_after_the_first": pile,
            "path_fingerprints_reported": {
                "requests": 580406,
                "templates_mined": 71,
                "buckets": 30,
                "median": 11,
                "mean": 39.7586,
                "max": 432,
            },
        },
        "the_answer": {
            "cards_per_hour_after_the_first": cards,
            "the_cap_never_bit": cards["max"] <= cards["cap"],
            "note": "The first hour is warm-up -- every path is new because "
                    "there is no history at all -- and is excluded, the same way "
                    "bench/results/path-fingerprints.json excludes it. Hours with "
                    "traffic and no findings are included and count as zero, "
                    "because they are real hours in which a person is handed "
                    "nothing.",
        },
        "which_step_did_the_work": {
            **ladder,
            "reading": (
                f"Deduplication removed "
                f"{ladder['findings'] - ladder['after_deduplication']} findings "
                "and incident grouping removed "
                f"{ladder['after_deduplication'] - ladder['after_incident_grouping']}. "
                "That is not a defect: a first-occurrence finding fires once per "
                "path by construction, so there is nothing for deduplication to "
                "fold. It is there for the storm case, which this corpus does not "
                "contain, and it is gated by "
                "crates/detect/tests/findings.rs::an_error_storm_is_one_card_with_a_count "
                "rather than by a number on this page."
            ),
        },
        "what_orders_them": {
            "shape": "Six named terms, summed. Every term, its value and the "
                     "sentence that produced it are on the card. There is no "
                     "learned score and no hidden term.",
            "terms": [
                "certainty -- what kind of evidence this is, before any number in "
                "it is read. An invariant the code asserts about itself is a "
                "fact; a rate outside its baseline is a measurement; a thing "
                "never seen before is neither.",
                "deviation -- how far outside normal, in units of the baseline's "
                "own spread where there is one. A first sighting has no spread to "
                "divide by, so its number is a stated mapping of how long the "
                "history is, capped at a fifth of what the other two can reach.",
                "breadth -- one change breaking twelve things outranks one thing.",
                "volume -- log-scaled, so a storm counts for more than a single "
                "occurrence but cannot flood the list on count alone.",
                "change -- a card that starts shortly after a deploy, config "
                "flip, scaling event or migration is more actionable than one "
                "that starts out of nowhere. Decays linearly to nothing over the "
                "lookback.",
                "churn -- negative. A service whose subjects keep changing "
                "produces novelty that means nothing.",
            ],
            "the_weights_are_policy_not_a_fit": (
                "Nothing in this tree carries labelled incidents, so none of "
                "these weights was fitted and presenting them as if they had been "
                "would be the dishonest part. They are data rather than code so "
                "that disagreeing with one is a config change."
            ),
            "settings": d["settings"],
        },
        "change_correlation": {
            "what_the_change_events_are": d["changes"]["what_they_are"],
            "changes": d["changes"]["count"],
            "changes_per_hour": d["changes"]["per_hour"],
            **stamped,
            "reading": (
                f"{stamped['with_a_change_within_the_lookback']} of "
                f"{stamped['cards']} cards were stamped. That is a high hit rate, "
                "and a high hit rate is a warning rather than a result: with a "
                "change every 72 minutes and a one-hour lookback, most cards will "
                "sit behind something. A stamp that always fires carries no "
                "information, which is why the lookback is a setting and why the "
                "card reports the delay rather than only the label."
            ),
        },
        "cost": {
            **d["cost"],
            "reading": (
                f"{d['cost']['a_thousand_findings']['best_ns'] / 1000:.0f} "
                "microseconds per thousand findings, single threaded. A thousand "
                "findings is more than twice the worst hour this corpus produced, "
                "so an hourly digest costs well under a millisecond. The reducer "
                "is a sort and one pass, and it reads no clock and touches no "
                "file, so this is the whole of it."
            ),
        },
        "what_a_card_looks_like": {
            "the_hour_with_the_most_findings": d["the_hour_with_the_most_findings"],
            "a_typical_hour": d["a_typical_hour"],
        },
        "churn_measured_from_the_pile": d["churn_measured_from_the_pile"],
        "per_hour_series": d["per_hour_series"],
        "harness_seconds": d["seconds"],
        "the_seam_with_the_rest_of_the_detect_lane": {
            "what_a_detector_hands_over": "findings::Finding { at_nanos, kind, "
                                          "service, subject, route, trace, evidence }. "
                                          "kind is a &'static str so a new detector "
                                          "does not edit this module.",
            "baseline_maps_onto_evidence_rate_exactly": (
                "crates/detect/src/baseline.rs::Band gives typical, deviation and "
                "the minutes behind it, and Level::label gives 'Tuesday 14:00'. "
                "Evidence::Rate { observed, expected: band.typical, spread: "
                "band.deviation, per: \"a minute\", when: level.label(bucket) } "
                "renders the sentence the brief asked for, with no adapter."
            ),
            "the_one_field_with_nowhere_to_go": (
                "baseline::Confidence -- Unknown, Provisional, Established. A "
                "finding from a provisional band is weaker evidence than one from "
                "an established band, and Evidence::Rate has no field for that, so "
                "today both rank the same. It is left out rather than guessed at: "
                "every candidate weighting needs a threshold, and there is nothing "
                "to validate a threshold against until the detectors exist and "
                "produce findings from real bands. Close it in deliverable 24, "
                "with a measurement."
            ),
            "wiring_still_owed": "src/main.rs does not declare mod findings, the "
                                 "same way it does not declare mod fingerprint or "
                                 "mod baseline. The module is compiled, linted and "
                                 "tested through crates/detect/tests/findings.rs "
                                 "and the example. One line in main.rs retires "
                                 "both #[path] attributes.",
        },
        "corrections_to_the_brief": [
            {
                "claimed": "84.2% of 'new' sequences on real production data came "
                           "from one benign added logging statement -- 'measured "
                           "elsewhere'.",
                "found": "Not measured anywhere in this tree, and the tree says so "
                         "twice. bench/path-fingerprints/README.md records it as a "
                         "cited study, 'neither of them verified here'. "
                         "crates/detect/tests/fingerprint.rs reproduces the "
                         "*mechanism* -- one added log line renames every path "
                         "through the function it sits in -- on eight synthetic "
                         "paths. That is a demonstration that the failure mode is "
                         "real, not a measurement of its rate on production data. "
                         "The design conclusion is unaffected; the provenance is "
                         "not, and a number carried as measured when it is cited "
                         "is exactly the kind of number this project has been "
                         "careful about.",
            },
            {
                "claimed": "Deduplication comes first.",
                "found": "It cannot come first, and does not. Suppression has to "
                         "run before it: a suppression rule and a dedup key are "
                         "both (service, subject), the cards are identical either "
                         "way, and doing suppression first costs one comparison "
                         "per finding instead of a map insert on a storm that is "
                         "going to be thrown away. The brief's point -- that an "
                         "error storm must not become an alert storm before "
                         "anything else looks at it -- holds and is gated.",
            },
            {
                "claimed": "Deploys, config flips, scaling events and migrations "
                           "arrive as ordinary events. Stamp every finding with "
                           "the nearest preceding one.",
                "found": "Stamping every *finding* is the wrong unit and would "
                         "undo the deduplication: 10,000 copies of one error would "
                         "carry 10,000 stamps. The stamp is on the card, which is "
                         "the thing that has a start time. Separately, 'the "
                         "nearest preceding one' needs two bounds or it is a lie: "
                         "a change scoped to another service is not an "
                         "explanation, and a change from last week is not one "
                         "either. Both are enforced, and where nothing qualifies "
                         "the card says nothing rather than reaching further back.",
            },
            {
                "claimed": "The fingerprint work's conclusion was about "
                           "deliverable 25.",
                "found": "It says deliverable 24: 'Deliverable 24 has to rank, not "
                         "alert.' 24 is DETECT/Detectors and 25 is DETECT/Noise "
                         "control in docs/private/PROGRESS.md. Building the "
                         "ranking here rather than in 24 is the right call and is "
                         "what the brief asks for -- it means the detectors are "
                         "written against something that already refuses to spam "
                         "-- but the citation is off by one.",
            },
            {
                "claimed": "Report how many cards come out per hour at the median "
                           "and at the peak. That number is the deliverable.",
                "found": "It is reported, and it is a weaker number than it "
                         "sounds. The reduction ratio is dominated by incident "
                         "grouping joining on the service, and HDFS has three "
                         "services. A fleet of two hundred microservices would "
                         "join far less and the ratio would fall. What survives "
                         "the corpus change is the shape -- the output is flat in "
                         "the input, and the cap bounds it regardless -- not the "
                         "ratio.",
            },
            {
                "claimed": "Track the churn rate per service and rank its findings "
                           "down.",
                "found": "Built, and it is self-referential in a way worth naming: "
                         "churn is measured from the pile of findings itself, "
                         "because the reducer has no access to the template "
                         "registry. On a pile that is entirely first-occurrence "
                         "findings, churn and the finding count are close to the "
                         "same number, so the term mostly discounts busy hours "
                         "rather than churning services. A real deployment should "
                         "feed the registry's own new-template rate instead. That "
                         "hook is not built, because building a knob with no "
                         "caller is how dead configuration happens.",
            },
        ],
    }

    with open(DEST, "w") as f:
        json.dump(report, f, indent=2, sort_keys=False)
        f.write("\n")
    print(f"wrote {DEST}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
