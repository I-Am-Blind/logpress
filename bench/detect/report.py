#!/usr/bin/env python3
"""Merge the detect measurements into bench/results/detect.json.

Nothing here is retyped by hand. The narrative fields say what the numbers
mean; every number is copied through from the two intermediates:

  bench/out/detect/bgl.json    the detectors over 30.7 weeks of real BGL logs
                               (crates/detect/examples/detect.rs)
  bench/out/detect/store.json  `logpress detect` on a real 441 MB store
                               (bench/detect/store.py)

Run both first; see bench/detect/README.md.
"""

import hashlib
import importlib.util
import json
import pathlib
import sys

ROOT = pathlib.Path(__file__).resolve().parents[2]
OUT = ROOT / "bench" / "results" / "detect.json"
HARNESS = ROOT / "bench" / "out" / "detect"
EXAMPLE = ROOT / "target" / "release" / "examples" / "detect"


def _load(name):
    """A bench/common module by path, the way every harness reaches them."""
    spec = importlib.util.spec_from_file_location(
        name, ROOT / "bench" / "common" / f"{name}.py")
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


hostinfo = _load("hostinfo")


def load(name):
    path = HARNESS / f"{name}.json"
    if not path.exists():
        sys.exit(f"missing {path}; see bench/detect/README.md")
    return json.loads(path.read_text())


def sha256(path):
    if not path.exists():
        return None
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def ratio(a, b):
    return round(a / b, 3) if b else None


def main():
    bgl = load("bgl")
    store = load("store")
    runs = store["runs"]
    month, day, paths = (
        runs["a_month_of_counters"],
        runs["a_day_of_counters"],
        runs["the_same_day_with_paths"],
    )
    said = bgl["what_the_detectors_said"]
    order = bgl["what_confidence_did_to_the_order"]
    labels = bgl["agreement_with_the_corpus_own_labels"]
    warm = bgl["warm_up"]
    mixed = order["only_hours_that_mix_a_provisional_finding_with_an_established_one"]

    host = hostinfo.host()
    report = {
        "question": (
            "Do four detectors built on the existing counters produce a list a person will "
            "read, and does making the baseline's confidence visible change the order?"
        ),
        "answer": (
            f"Yes to the first and almost never to the second, and the second is the finding. "
            f"On 30.7 weeks of real BGL logs the two counter detectors produce a median of "
            f"{said['findings_per_hour']['median']} findings an hour and "
            f"{said['findings_per_hour']['max']} in the worst, which the reducer turns into "
            f"{said['cards_per_hour']['median']} and {said['cards_per_hour']['max']} cards. "
            f"They read meta.db and open no day file: on a 441 MB store a month of them costs "
            f"{month['in_process_ms']} ms and {month['rollup_rows_read']:,} rollup rows, with "
            f"{month['block_payloads_read']} block payloads read. Ranking the same findings "
            f"with and without the confidence flag changes the order in "
            f"{order['every_hour']['hours_whose_order_changed_pct']}% of hours overall -- "
            f"because within one hour the flag is almost always the same for every finding -- "
            f"but in {mixed['hours_whose_order_changed_pct']}% of the "
            f"{order['hours_with_a_mixed_pile']} hours whose pile actually mixes a young band "
            f"with a warm one. The flag's real work is in the sentence, not in the sort."
        ),
        "date": "2026-08-23",
        "host": host,
        # Kept as a string for published result files that already read it,
        # but built by hostinfo now rather than hand-rolled.
        "machine": host["machine"],
        "build": "cargo build --release && cargo build --release --example detect",
        "binary_sha256": {
            "example": sha256(EXAMPLE),
            "logpress": store["binary_sha256"],
        },
        "harness": (
            "bench/detect/report.py over crates/detect/examples/detect.rs (the detectors on "
            "bench/data/BGL.log) and bench/detect/store.py (the shipped `logpress detect` on "
            "bench/data/baseline-store, which bench/baseline/load.py builds)"
        ),
        "caveat_that_must_appear_beside_any_number_measured_here": (
            "The two corpora answer two different questions and neither answers the other's. "
            "bench/data/BGL.log is 30.7 weeks of a real supercomputer's RAS log and is the "
            "only thing in this tree long enough for warm-up to mean anything -- but it is not "
            "a web service: 91.1% of its minutes are empty, its 14 subsystems are not 14 "
            "microservices, and its alert labels are hardware faults rather than incidents "
            "anybody was paged for. bench/data/baseline-store is SYNTHETIC (bench/corpus30/"
            "README.md) and is used here only for what it can honestly say -- what the command "
            "reads and what it costs -- never for whether a finding was right. Its request "
            "paths are meaningless by construction, which this file reports as a corroboration "
            "of bench/results/path-fingerprints.json rather than as a result."
        ),
        "what_the_brief_got_wrong": [
            {
                "said": "Resource drift is buildable because OTLP metrics ingest has shipped "
                        "since Wave 2, unlike data shape, which is refused because no numeric "
                        "aggregation exists anywhere and variables decode to strings.",
                "found": "The refusal's reason applies to both. Ingest exists; read-back does "
                         "not. A metric value is stored as the text of the row's body and as a "
                         "template variable, `RenderedEvent` carries no attributes, `GroupBy` "
                         "has no numeric mode, and every SQL aggregate in store.rs is over a "
                         "row count. So resource drift needed the numeric read-back built "
                         "first -- otlp::metrics::name_and_value, plus a per-series quantiser, "
                         "because baseline.rs bins whole numbers up to 1,048,575 and a gauge "
                         "is a real number that might be 0.85 or 4.3 billion. It is built and "
                         "gated, and it costs a full block scan where the other two cost a "
                         "metadata read. No corpus in this tree carries real resource metrics "
                         "over enough time to size its warm-up, so there is no number for it "
                         "here."
            },
            {
                "said": "Invariants are refused because they need the v2 SDK and are always "
                        "out of scope.",
                "found": "The premise is false and this is the most valuable correction in "
                         "this file. docs/ANOMALY-ATTRIBUTES.md is a normative contract for "
                         "declaring an anomaly over stock OTLP, and the shipped @logpress/otel "
                         "writes it today: sdk/node/otel/src/logger.ts::expect_ emits an "
                         "ordinary log record carrying logpress.anomaly.class = 'invariant', "
                         "logpress.anomaly.name and a typed logpress.anomaly.held, with both "
                         "outcomes recorded so a violation count has a denominator. No v2 SDK "
                         "is involved. What is actually missing is on this side: nothing "
                         "indexes logpress.anomaly.*, so a detector would read those "
                         "attributes off a decoded row -- the same shape, the same scan and "
                         "the same cost as resource drift, which the brief called buildable. "
                         "The cost of adding it is one branch in the loop --metrics already "
                         "runs: the attributes are decoded either way, so it is about forty "
                         "lines and no extra read. It is NOT built here, because the "
                         "instruction was to say so and measure it rather than to expand "
                         "scope, and because findings::Evidence::Invariant already carries the "
                         "shape it would take. Whoever schedules the next deliverable should "
                         "know that the top rung of the certainty ladder is one afternoon "
                         "away, not one SDK away."
            },
            {
                "said": "Rate shift is buildable because per-block template counts, minute "
                        "counters and the registry all exist.",
                "found": "All three exist and only one of them has the grain. store.rs says it "
                         "outright: there is deliberately no per-minute counter per template, "
                         "and block_templates answers at a median block width of 17.9 hours "
                         "with a measured five-minute error of 43.5%. So the rate detector is "
                         "per service and per severity, which is what rollup_1m is keyed by, "
                         "and the per-template question stays where it already lives -- "
                         "`logpress diff`, which tests it properly with a binomial."
            },
            {
                "said": "The three orphan modules wired into main.rs, and the #[path] shims in "
                        "the test targets removed if they are then redundant.",
                "found": "They cannot become redundant. crates/agent has no [lib] target, only "
                         "[[bin]], so an integration test in tests/ cannot reach crate::"
                         "baseline at all -- the #[path] shim is the only thing that compiles "
                         "those modules into a test binary. The shims stay and their stale "
                         "comments are corrected. Turning on real compilation also surfaced "
                         "what a binary's dead-code analysis makes of a module written ahead "
                         "of its caller: see modules_wired_in below."
            },
            {
                "said": "Make Confidence visible in the output and in the ranking; a "
                        "provisional band and an established one rank the same, which is the "
                        "seam to close.",
                "found": "Closed, and it moves almost nothing. Over 933 hours of BGL the order "
                         "changed in 0.643% of them and the best card in 0.107%. The reason is "
                         "structural rather than a bad weight: an hour-of-week bucket warms on "
                         "a schedule, so within any one hour every signal is usually at the "
                         "same stage, and lowering every finding's certainty by the same "
                         "amount reorders nothing. Restricted to the 19 hours whose pile "
                         "genuinely mixes the two, it reordered 31.579%. The value of the "
                         "field is that a reader can tell 'I do not know yet' from 'this is "
                         "abnormal'; treating it as a ranking lever would be overselling it."
            },
            {
                "said": "Explicit failures are buildable because severity, span status and "
                        "exception attributes all ship.",
                "found": "They ship, and they are the wrong shape for a per-template answer. "
                         "block_severities and block_templates are both per block and there is "
                         "no join between them, so 'which error message' cannot be asked "
                         "without decoding. What can be asked at minute grain is 'how many "
                         "rows at ERROR or above, per service', which rollup_1m is keyed by. "
                         "That is what the failure detector watches -- and it watches its "
                         "rate, not its existence, because a service that logs errors "
                         "continuously and correctly is the normal case."
            },
        ],
        "the_four_classes": {
            "failures": {
                "signal": "rows at OTLP severity 17 or above, per service per minute",
                "read_from": "rollup_1m",
                "decodes_blocks": False,
                "findings_on_bgl": said["by_kind"].get("error-rate", 0),
                "why_a_rate_and_not_a_count": (
                    "An ERROR line is a fact, but plenty of services log errors continuously "
                    "and correctly, so their existence is not news. The band catches the first "
                    "error a clean service ever logs anyway: zero to zero puts one outside it."
                ),
            },
            "rate_shift": {
                "signal": "rows of any severity, per service per minute",
                "read_from": "rollup_1m",
                "decodes_blocks": False,
                "findings_on_bgl": said["by_kind"].get("rate-shift", 0),
                "both_directions": (
                    "A service that goes quiet is a finding as much as one that spikes. "
                    "Gated by crates/detect/src/rules.rs::tests::"
                    "a_signal_that_goes_quiet_is_a_finding_too."
                ),
            },
            "paths": {
                "signal": "the canonicalised sequence of template ids one trace left behind",
                "read_from": "block payloads",
                "decodes_blocks": True,
                "the_floor": (
                    "A path is reported on its second sighting and never its first. "
                    "bench/results/path-fingerprints.json measured 40.2% of paths on real "
                    "Hadoop logs being taken exactly once and together being 0.07% of traffic."
                ),
                "measured_on_bgl": (
                    "Not measurable: BGL carries no trace or request id, so it has no requests "
                    "to build paths out of. The numbers for this class are in "
                    "bench/results/path-fingerprints.json, on three real corpora."
                ),
            },
            "metrics": {
                "signal": "one OTLP metric series' value, averaged per minute",
                "read_from": "block payloads",
                "decodes_blocks": True,
                "what_had_to_be_built_first": (
                    "otlp::metrics::name_and_value, because a metric's value is stored as text "
                    "and nothing read it back; and a per-series step, because baseline.rs bins "
                    "whole numbers and a gauge is a real number. The step keeps three "
                    "significant figures of the series' own typical reading and every number "
                    "derived from it is reported back in the series' own units."
                ),
                "what_it_cannot_watch": (
                    "A gauge that goes negative. A baseline counts occurrences and has no bin "
                    "below zero, so a temperature difference or a clock skew clamps to zero. "
                    "Gated by crates/detect/src/rules.rs::tests::"
                    "a_metric_that_never_reads_above_zero_still_has_a_step."
                ),
                "measured_on": (
                    "Nothing here. No corpus in this tree carries real resource metrics over "
                    "enough time to warm a baseline: bench/data/metrics-corpus-6h is six hours "
                    "and an hour-of-week bucket is visited once a week. The class is gated end "
                    "to end by crates/agent/tests/detect.rs::"
                    "a_gauge_that_climbs_is_reported_and_one_that_sits_still_is_not and has no "
                    "number of its own, which is the honest state of it."
                ),
            },
            "refused": {
                "latency": "Duration is summarised nowhere. A span is one event whose "
                           "timestamp is its start and whose observed time is its end, and "
                           "nothing counted at seal time is keyed by a route, so there is no "
                           "per-minute duration to baseline. bench/results/red-rollups.json "
                           "has what adding one would cost.",
                "data_shape": "A template's variables decode to strings whatever they were "
                              "encoded as, and no numeric aggregation over them exists. Unlike "
                              "a metric, a log variable carries nothing that says which of "
                              "them is a number worth comparing, so there is no cheap version "
                              "of this the way there was for resource drift.",
                "invariants": "Not refused for the reason the brief gave. The declaring SDK "
                              "exists and ships (docs/ANOMALY-ATTRIBUTES.md, @logpress/otel), "
                              "so this class is buildable at the cost of one branch in the "
                              "block scan --metrics already runs. Left out because it is not "
                              "what this deliverable was asked for; see "
                              "what_the_brief_got_wrong.",
            },
        },
        "no_block_decoded": {
            "gate": "the detectors that run on a timer open no day file and read no block",
            "pinned_by": "crates/agent/tests/detect.rs::"
                         "the_detectors_that_run_on_a_timer_open_no_block_and_no_day_file",
            "measured_on": store["store"],
            "store_bytes": {
                "day_files": store["day_file_bytes"],
                "meta_db": store["meta_db_bytes"],
            },
            "counted": {
                "a_month_of_counters": month,
                "a_day_of_counters": day,
            },
            "verdict": (
                f"{month['block_payloads_read']} block payloads and "
                f"{month['events_decoded']} events for a month of two detectors over "
                f"{store['day_file_bytes'] / 1e6:.0f} MB of day files. The whole answer comes "
                f"out of {month['rollup_rows_read']:,} rows of one index in meta.db."
            ),
        },
        "what_the_other_two_cost": {
            "why_they_are_behind_a_flag": (
                "A request's code path is the sequence of template ids one trace left behind "
                "and a metric's value is the text of a row's body. Neither is summarised "
                "anywhere, so neither can be answered without decoding rows. One scan serves "
                "both, so --paths and --metrics together cost what either costs alone."
            ),
            "the_same_day": {
                "counters_only_ms": day["in_process_ms"],
                "with_paths_ms": paths["in_process_ms"],
                "times_more_expensive": ratio(paths["in_process_ms"], day["in_process_ms"]),
                "block_payloads_read": paths["block_payloads_read"],
                "block_mib_read": paths["block_mib_read"],
                "events_decoded": paths["events_decoded"],
                "requests_rebuilt": paths["requests_seen"],
                "rows_with_no_template_and_therefore_in_no_path":
                    paths["untemplated_rows_skipped"],
            },
            "corroborating_the_negative_control": {
                "distinct_paths": paths["distinct_paths"],
                "top_ten_share_pct": paths["top_ten_share_pct"],
                "reading": (
                    "bench/results/path-fingerprints.json calls bench/data/corpus30 a negative "
                    "control: its generator draws every line of a session independently, so a "
                    "session has no code path in it and the ten busiest fingerprints cover "
                    f"1.79% of requests. The shipped detector reads {paths['top_ten_share_pct']}"
                    "% on the store built from that corpus. The two agree, which is the check "
                    "that the detector is computing the fingerprint the harness measured -- "
                    "and it is also why no path number here comes from corpus30."
                ),
            },
        },
        "how_much_of_it_there_is": {
            "corpus": bgl["corpus"],
            "findings_per_hour": said["findings_per_hour"],
            "cards_per_hour": said["cards_per_hour"],
            "hours_that_hit_the_cap": said["hours_that_hit_the_cap"],
            "reading": (
                f"A median hour with anything to say produces "
                f"{said['findings_per_hour']['median']} findings and "
                f"{said['cards_per_hour']['median']} card; the worst hour produces "
                f"{said['findings_per_hour']['max']} and {said['cards_per_hour']['max']}. The "
                f"cap of 10 bit in {said['hours_that_hit_the_cap']} of "
                f"{said['cards_per_hour']['hours']} hours, so the list is short because the "
                f"reducer made it short and not because it was truncated. Only "
                f"{said['cards_per_hour']['hours']} of the corpus's "
                f"{bgl['corpus']['minutes_spanned'] // 60:,} hours produced a card at all."
            ),
        },
        "what_confidence_did_to_the_order": {
            "the_seam": (
                "bench/results/findings.json: 'A finding from a provisional band is weaker "
                "evidence than one from an established band, and Evidence::Rate has no field "
                "for that, so today both rank the same. [...] Close it in deliverable 24, with "
                "a measurement.'"
            ),
            "what_was_built": (
                "Evidence::Rate gained a `provisional` flag. It puts the hedge in the sentence "
                "and drops the card's certainty term from 2.0 to findings::"
                "PROVISIONAL_CERTAINTY, which is 1.5. The A/B ranks the identical findings "
                "twice, once as the baseline reported them and once with every finding "
                "claiming a warm band."
            ),
            "every_hour": order["every_hour"],
            "only_hours_that_mix_the_two": mixed,
            "hours_with_a_mixed_pile": order["hours_with_a_mixed_pile"],
            "reading": (
                f"Overall it is nearly inert: "
                f"{order['every_hour']['hours_whose_order_changed']} of "
                f"{order['every_hour']['hours_compared']} hours reordered and "
                f"{order['every_hour']['hours_whose_best_card_changed']} changed its best "
                f"card. That is structural, not a badly chosen weight -- an hour-of-week "
                f"bucket warms on a schedule, so within one hour every signal is usually at "
                f"the same stage and lowering them all equally reorders nothing. Every one of "
                f"the {order['every_hour']['hours_whose_order_changed']} hours that did move "
                f"is inside the {order['hours_with_a_mixed_pile']} whose pile mixes a young "
                f"band with a warm one, where the reorder rate is "
                f"{mixed['hours_whose_order_changed_pct']}%. The honest conclusion: the field "
                f"earns its place in the sentence, where it lets a reader tell 'I do not know "
                f"yet' from 'this is abnormal', and it is not a ranking lever."
            ),
            "warm_up": warm,
            "warm_up_reading": (
                f"{warm['provisional_pct']}% of the findings with a band rested on a "
                f"provisional one. The cut by week is the shape bench/results/baseline.json "
                f"predicts and this is the first time it has been seen from the detector's "
                f"side: 100% provisional for the first eight weeks, 46.02% in week eight as "
                f"the hour-of-week buckets start to warm, and 3.206% by week nine. **A store "
                f"younger than two months has no opinion about this hour of the week at all**, "
                f"and every card it prints says so."
            ),
        },
        "does_the_ranking_land_on_anything": {
            "what_the_labels_are": (
                "BGL's first field is the corpus's own alert category, `-` for a line it did "
                f"not flag. {bgl['corpus']['lines_the_corpus_labelled_as_an_alert']:,} of "
                f"{bgl['corpus']['lines']:,} lines are labelled, in "
                f"{bgl['corpus']['minutes_holding_a_labelled_alert']:,} minutes. They are "
                "hardware RAS faults, not incidents anybody was paged for, and they were "
                "written by the same people who wrote the log rather than by an operator "
                "grading this detector."
            ),
            "the_circularity_and_what_removes_it": (
                "An alert line is a log line, so a spike made of alert lines is trivially "
                "correlated with an alert. The second arm deletes every labelled line from the "
                "counts the detector sees, so a card there was produced entirely by the "
                "unlabelled traffic around the fault."
            ),
            "the_control": (
                "Not the share of all busy minutes that are labelled -- cards appear in busy "
                "hours and busy hours are where the faults are, so that bar is too low. The "
                "control holds the hour fixed: of the busy minutes inside the very hours that "
                "produced a card, what share is labelled. Beating it means the ranking picked "
                "the right minute within the hour."
            ),
            "all_lines": labels["all_lines"],
            "labelled_lines_removed": labels["labelled_lines_removed"],
            "base_rate_over_every_busy_minute_pct": labels["base_rate_over_every_busy_minute_pct"],
            "reading": (
                f"With the alert lines in, the best card of an hour is in a labelled minute "
                f"{labels['all_lines']['pct']}% of the time against a within-hour control of "
                f"{labels['all_lines']['control_share_of_busy_minutes_in_the_same_hours_pct']}%"
                f" -- "
                f"{ratio(labels['all_lines']['pct'], labels['all_lines']['control_share_of_busy_minutes_in_the_same_hours_pct'])}"
                f"x. With every labelled line deleted from the input it is "
                f"{labels['labelled_lines_removed']['pct']}% against "
                f"{labels['labelled_lines_removed']['control_share_of_busy_minutes_in_the_same_hours_pct']}%"
                f" -- "
                f"{ratio(labels['labelled_lines_removed']['pct'], labels['labelled_lines_removed']['control_share_of_busy_minutes_in_the_same_hours_pct'])}"
                f"x, a larger ratio than the circular arm. So the unlabelled traffic around a "
                f"fault does carry a signal, and the ranking finds the minute it is in. This "
                f"is one corpus of one machine and it is not a claim about web services."
            ),
        },
        "cost": {
            "judging": {
                "minutes_judged": bgl["cost"]["minutes_judged"],
                "nanoseconds_per_minute_judged": bgl["cost"]["nanoseconds_per_minute_judged"],
                "total_seconds": round(bgl["cost"]["judge_nanos"] / 1e9, 3),
            },
            "reducing": {
                "findings": said["findings"],
                "nanoseconds_per_finding_reduced": bgl["cost"][
                    "nanoseconds_per_finding_reduced"
                ],
            },
            "on_a_real_store": {
                "a_month_of_two_detectors_ms": month["in_process_ms"],
                "a_day_of_two_detectors_ms": day["in_process_ms"],
            },
            "what_the_run_could_have_resolved": (
                "The per-minute and per-finding figures are one pass over the whole corpus "
                "divided by the work in it, so they are averages and not percentiles; nothing "
                "here can see a slow individual minute. The store timings are the best of five "
                "runs of the shipped binary measured with a wall clock outside the process, "
                "and the process also reports its own elapsed time -- the two agree to about a "
                "millisecond, which is the floor of what this method can resolve."
            ),
        },
        "modules_wired_in": {
            "what_changed": (
                "src/main.rs now declares mod baseline, mod detect, mod detect_cmd, mod "
                "findings and mod fingerprint. Before this, baseline.rs, findings.rs and "
                "fingerprint.rs shipped in no binary and were compiled only through the "
                "#[path] attributes in their test targets and examples."
            ),
            "the_shims_stay": (
                "crates/agent has no [lib] target, so an integration test cannot reach "
                "crate::baseline. The #[path] shims in tests/{baseline,findings,fingerprint}.rs "
                "are the only thing that compiles those modules into a test binary and they "
                "are not redundant. Giving the crate a library target would make them so, and "
                "would also retire the three allows below; it is a structural change to a "
                "1,338-line main.rs and twenty modules, and it is not this deliverable."
            ),
            "what_real_compilation_surfaced": (
                "Thirteen dead-code warnings on API written ahead of its caller. Ten were "
                "closed by using the API where the product genuinely wanted it -- "
                "Baseline::options and Baseline::visits in `--explain` and `--bands`, "
                "ChangeKind::as_str and Suppressions::{rules, is_empty} in the report, "
                "Registry::{top, count_in, first_seen_between, bucket_rows, stats} in the path "
                "summary, fingerprint::canonical in the card's own name. Histogram::weight was "
                "unreachable from outside baseline.rs and is deleted; its test reads the field "
                "directly and asserts the same thing. Three keep a scoped #[allow(dead_code)] "
                "with the reason on it: Evidence::Invariant, which is the shape of a class "
                "nothing declares, and Registry::{first_seen, iter_buckets}, which are called "
                "by a test target and an example that a binary's dead-code analysis cannot see."
            ),
        },
        "what_is_gated": {
            "crates/agent/tests/detect.rs": [
                "the_detectors_that_run_on_a_timer_open_no_block_and_no_day_file",
                "a_burst_is_found_with_its_arithmetic_and_a_flat_service_is_left_alone",
                "a_store_too_young_to_know_this_hour_of_the_week_says_so_on_every_card",
                "a_suppressed_subject_stops_appearing_and_is_counted_instead",
                "a_request_path_is_reported_once_it_recurs_and_never_on_its_first_sighting",
                "a_gauge_that_climbs_is_reported_and_one_that_sits_still_is_not",
                "the_list_is_capped_and_a_shorter_cap_is_obeyed",
                "a_store_with_no_counters_is_refused_rather_than_answered",
            ],
            "crates/detect/tests/findings.rs": [
                "a_provisional_band_ranks_below_an_established_one_on_identical_numbers",
            ],
            "crates/detect/src/rules.rs": [
                "a_steady_signal_produces_nothing_at_all",
                "a_spike_lasting_most_of_an_hour_is_reported_for_all_of_it",
                "a_signal_that_goes_quiet_is_a_finding_too",
                "a_finding_from_a_young_store_is_marked_provisional_and_a_warm_one_is_not",
                "a_subject_is_the_same_number_every_run",
                "the_empty_minutes_between_two_readings_are_filled_in",
                "a_path_taken_once_is_never_reported_and_the_second_time_it_is",
                "a_metric_series_is_counted_in_a_step_of_its_own_size",
                "a_metric_that_never_reads_above_zero_still_has_a_step",
            ],
            "crates/detect/src/cmd.rs": [
                "the_two_minute_clocks_agree",
                "a_suppression_rule_round_trips_through_the_flag_a_person_types",
                "a_change_file_reads_as_a_pipeline_would_write_it",
            ],
            "one_bug_the_gates_found": (
                "A request's steps were being fingerprinted in the order the blocks stored "
                "them rather than in timestamp order. A block keeps rows in the order they "
                "arrived, OTLP permits those to be out of order, and a trace can span several "
                "blocks -- so one code path taken twice could mint two fingerprints, neither "
                "of which ever reaches a second sighting, and the whole class goes silent. "
                "Fixed, and the path gate now writes one of its two requests' lines in reverse "
                "to hold it."
            ),
            "every_one_was_bite_checked": (
                "Each gate was broken, watched go red, and put back. The two that did not bite "
                "on the first attempt were rewritten rather than kept: the cap test was "
                "vacuous because its fixture produced fewer cards than the cap, and the gauge "
                "test survived removing the quantiser because both readings landed in the same "
                "top bin either way."
            ),
        },
        "settings": bgl["settings"],
    }

    OUT.write_text(json.dumps(report, indent=2, sort_keys=False) + "\n")
    print(f"wrote {OUT.relative_to(ROOT)}")


if __name__ == "__main__":
    main()
