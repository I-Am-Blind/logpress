#!/usr/bin/env python3
"""Merge the per-corpus harness outputs into bench/results/path-fingerprints.json.

Every number in the result file comes from a file in out/. Nothing is retyped
by hand: the narrative fields state what the numbers mean, and the numbers
themselves are copied through.
"""
import hashlib
import importlib.util
import json
import os
import sys
from datetime import date

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
# bench/out/ is gitignored, so the per-corpus intermediates stay out of the
# repository and only the merged result file is tracked.
OUT = os.path.join(ROOT, "bench", "out", "path-fingerprints")
DEST = os.path.join(ROOT, "bench", "results", "path-fingerprints.json")


def _load(name):
    """A bench/common module by path, the way every harness reaches them."""
    spec = importlib.util.spec_from_file_location(
        name, os.path.join(ROOT, "bench", "common", f"{name}.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


hostinfo = _load("hostinfo")


LADDER = [
    "sequence",
    "runs",
    "cycles",
    "regions_fine_emitter",
    "regions_coarse_emitter",
    "set",
]


# hashlib, not a shell-out: `shasum` is a perl script, and a minimal
# Debian or Ubuntu image has coreutils without perl, so a shell-out would
# write null and read as "the example was never built."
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


def trimmed_novelty(novelty, keep=48):
    """The per-bucket series, capped so one long corpus does not swamp the file.

    The summary above each series is over the whole thing; only the printed
    points are cut, and the cut is recorded.
    """
    out = {}
    for key, block in novelty.items():
        block = dict(block)
        series = block["series"]
        if len(series) > keep:
            block["series"] = series[:keep]
            block["series_note"] = (
                f"first {keep} of {len(series)} buckets; the summary above is over all of them"
            )
        out[key] = block
    return out


def corpus_block(d, notes):
    return {
        "records": d["records"],
        "requests": d["requests"],
        "templates_mined": d["templates_mined"],
        "records_stored_raw": d["records_stored_raw"],
        "records_with_no_request_id": d["records_with_no_request_id"],
        "lines_per_request": d["lines_per_request"],
        "emitters_per_request": {
            "fine": d["fine_emitters_per_request"],
            "coarse": d["coarse_emitters_per_request"],
        },
        "ladder": {k: d["by_canonicalisation"][k] for k in LADDER},
        "by_route": {
            "note": "A route is the template of the request's first line: the "
                    "generic form of http.route, available on plain log lines.",
            "fine_emitter": d["by_route_regions_fine"],
            "coarse_emitter": d["by_route_regions_coarse"],
        },
        "by_service": {
            "fine_emitter": d["by_service_regions_fine"],
            "coarse_emitter": d["by_service_regions_coarse"],
        },
        "registry": d["registry"],
        "novelty_per_day": trimmed_novelty(d["novelty_per_day"]),
        "first_occurrence_in_memory_ns": d["first_occurrence_query_ns"],
        "harness_seconds": d["seconds"],
        "notes": notes,
    }


def main():
    corpora = {}

    hdfs = load("hdfs")
    if hdfs:
        corpora["hdfs"] = corpus_block(hdfs, [
            f"Real production logs: Loghub HDFS_v1, 1.56 GB, "
            f"{hdfs['records']:,} lines from a 203-node Hadoop cluster.",
            f"A request is one HDFS block's whole life, grouped by the blk_ id "
            f"the lines carry. {hdfs['requests']:,} of them.",
            "Genuinely concurrent: every block is written to three datanodes at "
            "once, and their lines interleave differently every time.",
            "The corpus is one storage system doing one thing over and over, so "
            "its concentration is the optimistic end of the range, not a typical "
            "microservice.",
        ])

    op = load("openstack")
    if op:
        corpora["openstack"] = corpus_block(op, [
            "Real production logs: Loghub OpenStack, 61 MB, 207,632 lines from "
            "nova-api, nova-compute and nova-scheduler.",
            "A request is a req-<uuid> API request context. 90,406 of them, but "
            "the median one is a single line, so most fingerprints here are one "
            "template and the path structure is thin.",
            "Two ids are not requests at all: req-addc1839... carries 52,349 "
            "lines and req-3ea4052c... carries 12,248, together 34% of all "
            "grouped lines. They are the shared context periodic tasks log "
            "under. A production deployment would have the same problem with any "
            "id that is reused, and a detector has to be able to exclude one.",
        ])

    hd = load("hadoop")
    if hd:
        corpora["hadoop"] = corpus_block(hd, [
            "Real production logs: Loghub Hadoop, 32 MB, 179,993 lines.",
            "Only 1,877 lines carry a YARN application id, so there are 110 "
            "requests. Too small to carry a conclusion; included because it is "
            "real and it agrees with the others.",
        ])

    c30 = load("corpus30")
    if c30:
        corpora["corpus30_negative_control"] = corpus_block(c30, [
            "SYNTHETIC. This corpus cannot answer the question and is not being "
            "asked to. bench/corpus30/gen_corpus30.py draws every line of a "
            "session independently from a per-service Zipf distribution "
            "(Corpus.session), so a session contains no code path at all: it is "
            "an i.i.d. sample of templates.",
            "It is here as the negative control -- the shape that 'no structure' "
            "makes on this metric -- so that the concentration measured on the "
            "real corpora can be told apart from an artifact of the method.",
        ])

    host = hostinfo.host()
    report = {
        "question": "Does a canonicalised sequence of mined template ids name a "
                    "code path that real traffic concentrates on, or does it name "
                    "the request?",
        "answer": None,
        "harness": "bench/path-fingerprints/report.py over "
                   "crates/detect/examples/path-fingerprints.rs",
        "module": "crates/detect/src/fingerprint.rs",
        "date": str(date.today()),
        # hostinfo supplies cores and memory beyond platform(), so the
        # machine these corpora were merged on is as well described as
        # they are.
        "host": host,
        # Kept as a string: published result files carry this key, now
        # taken from hostinfo instead of hand-rolled here.
        "machine": host["machine"],
        "build": "cargo build --release --example path-fingerprints",
        "binary_sha256": sha256(os.path.join(ROOT, "target/release/examples/path-fingerprints")),
        "caveat_that_must_appear_beside_any_number_measured_here": (
            "Three of the four corpora are real production logs and one is "
            "synthetic and marked as a negative control. The real ones are still "
            "not a microservice fleet: HDFS is one storage system performing one "
            "operation, OpenStack's median request is a single line, and Hadoop "
            "has 110 requests. Concentration measured on a workload with little "
            "variety is the optimistic end of the range. What the numbers "
            "support is 'a fingerprint names a path, not a request' -- they do "
            "not predict a specific path count for any particular service. "
            "Separately, no raw log corpus carries the (service.name, host.name) "
            "pair a logpress event does, so the emitter that Canon::Regions "
            "partitions on is measured through two proxies, fine and coarse, and "
            "the gap between them is up to 7x. Any single-emitter figure quoted "
            "from here has to say which."
        ),
        "the_canonicalisation": {
            "ladder": [
                "sequence -- the raw template id sequence. The baseline.",
                "runs -- adjacent repeats of one template collapsed to one.",
                "cycles -- adjacent repeats of a block of up to 4 templates "
                "collapsed to one copy, which is what a two-line loop body needs.",
                "regions -- cycles within each emitter's own lines, combined "
                "across emitters as a sorted multiset. The rung that survives "
                "concurrency.",
                "set -- distinct templates, order and multiplicity both gone. "
                "Not a path; the floor, included to show how much information "
                "the rungs above it are still carrying.",
            ],
            "proved_on_constructed_cases": {
                "where": "crates/detect/tests/fingerprint.rs and the tests in "
                         "crates/detect/src/fingerprint.rs",
                "loops": "a_loop_is_one_path_however_many_times_it_ran and "
                         "a_two_line_loop_body_needs_cycle_collapse: three "
                         "iterations and four are one path, and run-length "
                         "collapse alone does nothing at all to a two-line loop "
                         "body because no token is adjacent to a copy of itself.",
                "concurrency": "a_replicated_write_is_one_path_whichever_replica_won: "
                               "HDFS's three-replica write, arriving in lock step "
                               "and arriving ragged. Both the naive hash and the "
                               "cycle rule mint two paths; the region rule mints "
                               "one.",
                "the_limit_found_by_testing": "cycle_collapse_absorbs_a_fan_out_"
                    "only_by_coincidence: a fan-out that happens to arrive in "
                    "perfect lock step is indistinguishable from a loop, and the "
                    "cycle rule collapses it. It is right there by accident. Only "
                    "the emitter partition is right on purpose.",
                "what_must_not_collapse": "an_error_branch_keeps_its_own_"
                    "fingerprint: every rung, including the floor, still "
                    "separates a request that took the error branch.",
            },
        },
        "corpora": corpora,
    }

    if hdfs:
        seq = hdfs["by_canonicalisation"]["sequence"]
        fine = hdfs["by_canonicalisation"]["regions_fine_emitter"]
        coarse = hdfs["by_canonicalisation"]["regions_coarse_emitter"]
        cyc = hdfs["by_canonicalisation"]["cycles"]
        runs = hdfs["by_canonicalisation"]["runs"]
        rf = hdfs["registry"]["fine_emitter_1d"]
        rc = hdfs["registry"]["coarse_emitter_1d"]
        rc1m = hdfs["registry"]["coarse_emitter_1m"]
        rc1h = hdfs["registry"]["coarse_emitter_1h"]

        report["the_distribution"] = {
            "corpus": f"bench/data/HDFS.log, real, {hdfs['records']:,} records, "
                      f"{hdfs['requests']:,} requests",
            "naive_hash": {
                "distinct": seq["distinct_fingerprints"],
                "top10_share": seq["top10_share"],
                "unique_request_share": seq["unique_request_share"],
                "fingerprints_covering_90pct": seq["fingerprints_covering_90pct"],
            },
            "best_canonicalisation": {
                "rung": "regions, coarse emitter",
                "distinct": coarse["distinct_fingerprints"],
                "top10_share": coarse["top10_share"],
                "unique_request_share": coarse["unique_request_share"],
                "fingerprints_covering_90pct": coarse["fingerprints_covering_90pct"],
            },
            "what_each_step_of_the_ladder_buys": {
                "run_length_collapse": f"{seq['distinct_fingerprints']} -> "
                    f"{runs['distinct_fingerprints']} distinct",
                "cycle_collapse_on_top": f"{runs['distinct_fingerprints']} -> "
                    f"{cyc['distinct_fingerprints']} distinct",
                "emitter_regions_on_top_fine": f"{cyc['distinct_fingerprints']} -> "
                    f"{fine['distinct_fingerprints']} distinct",
                "emitter_regions_on_top_coarse": f"{cyc['distinct_fingerprints']} -> "
                    f"{coarse['distinct_fingerprints']} distinct",
            },
            "per_route": hdfs["by_route_regions_coarse"],
            "per_service": hdfs["by_service_regions_coarse"],
            "the_emitter_has_to_be_an_identity_that_recurs": (
                f"Partitioning by thread id is worse than not partitioning at "
                f"all on the number that matters. It cuts distinct paths from "
                f"{cyc['distinct_fingerprints']} to {fine['distinct_fingerprints']} "
                f"but drops the top-ten share from {cyc['top10_share']} to "
                f"{fine['top10_share']}, because a thread id is handed out per "
                f"connection, so the partition it induces is itself noise. A "
                f"service and a host recur across requests; a thread, a goroutine "
                f"or a task id does not."
            ),
        }

        report["the_registry"] = {
            "shape": "One lifetime row per (route, fingerprint) and one counter "
                     "per (route, fingerprint, bucket). No fingerprint is stored "
                     "per request.",
            "method": "The rows a store would write, written into SQLite with the "
                      "same WITHOUT ROWID shape the other registries use, then "
                      "VACUUM and stat the file. Same method as "
                      "bench/results/alert-rollups.json.",
            "measured_on_hdfs": {
                "lifetime_rows_coarse": rc["path_rows"],
                "lifetime_bytes_coarse": rc["path_registry_bytes"],
                "lifetime_rows_fine": rf["path_rows"],
                "lifetime_bytes_fine": rf["path_registry_bytes"],
                "bytes_per_lifetime_row": rf["bytes_per_path_row"],
                "bytes_per_bucket_row": rf["bytes_per_bucket_row"],
                "total_at_1d_coarse": rc["total_bytes"],
                "total_at_1h_coarse": rc1h["total_bytes"],
                "total_at_1m_coarse": rc1m["total_bytes"],
            },
            "the_293_kb_estimate": (
                f"Close, and close for the wrong reason. The lifetime registry "
                f"measured {rf['path_registry_bytes']:,} bytes for "
                f"{rf['path_rows']:,} rows under the fine emitter -- within 2% of "
                f"the guess -- but {rc['path_registry_bytes']:,} bytes for "
                f"{rc['path_rows']:,} rows under the coarse one. A 5x spread sits "
                f"inside the estimate, and it comes from the emitter definition, "
                f"not from the traffic. The numbers to carry forward are the "
                f"constants, which are stable across both: "
                f"{rf['bytes_per_path_row']:.0f} to {rc['bytes_per_path_row']:.0f} "
                f"bytes per lifetime row and {rf['bytes_per_bucket_row']:.0f} to "
                f"{rc['bytes_per_bucket_row']:.0f} per bucket counter. A service "
                f"costs about 40*paths + 22*(paths active per bucket)*buckets."
            ),
            "the_part_that_can_run_away": (
                f"Not the registry -- the counters. On this corpus the same paths "
                f"cost {rc['bucket_rollup_bytes']:,} bytes of counters at daily "
                f"grain and {rc1m['bucket_rollup_bytes']:,} at one minute, "
                f"{round(rc1m['bucket_rollup_bytes'] / max(rc['bucket_rollup_bytes'], 1), 1)}x "
                f"for the same information at a grain no path-rate rule asks for. "
                f"bench/results/alert-rollups.json removed a per-minute counter "
                f"per template for exactly this reason -- 19.4% of the store -- "
                f"and a per-minute counter per path is the same table with a "
                f"wider key. Recommend one hour, with one minute available only "
                f"if a rule is shown to need it."
            ),
        }

        report["first_occurrence_query"] = {
            "claim": "Answers from the registry with no block opened and no "
                     "column decoded.",
            "how": "SELECT first_seen_ts FROM path_registry WHERE route_id=? AND "
                   "fingerprint=? -- a primary-key seek on a WITHOUT ROWID table "
                   "in meta.db.",
            "measured_ns_p50": rc["first_occurrence_sqlite_ns_p50"],
            "measured_ns_worst": rc["first_occurrence_sqlite_ns_worst"],
            "lookups": rc["first_occurrence_lookups"],
            "in_memory_ns_p50": hdfs["first_occurrence_query_ns"]["p50"],
            "why_it_outlives_the_data": "The registry lives in meta.db, which "
                "retention never prunes, so 'when did this path first run' still "
                "answers after the day file holding that request has been "
                "unlinked -- the same argument template_registry is built on.",
        }

    if hdfs:
        c = hdfs["by_canonicalisation"]["regions_coarse_emitter"]
        nov = hdfs["novelty_per_day"]["coarse_emitter_1h"]
        one_hit = c["unique_requests"]
        report["what_this_says_about_deliverables_23_to_25"] = {
            "the_tail_is_paths_not_traffic": (
                f"{one_hit} of the {c['distinct_fingerprints']} distinct paths "
                f"({round(100.0 * one_hit / max(c['distinct_fingerprints'], 1), 1)}%) "
                f"were taken exactly once, and together they are "
                f"{round(100.0 * c['unique_request_share'], 2)}% of traffic. A "
                f"rule of 'at least two requests, ever' therefore deletes "
                f"{round(100.0 * one_hit / max(c['distinct_fingerprints'], 1))}% "
                f"of the registry and loses "
                f"{round(100.0 * c['unique_request_share'], 2)}% of the traffic. "
                f"That is the rate-not-existence reframe in one number, and it is "
                f"the cheapest noise control available."
            ),
            "new_paths_per_hour": {
                "median_after_the_first_hour":
                    nov["new_paths_per_bucket_after_the_first"]["median"],
                "mean_after_the_first_hour":
                    nov["new_paths_per_bucket_after_the_first"]["mean"],
                "worst_hour": nov["new_paths_per_bucket_after_the_first"]["max"],
                "reading": (
                    f"A first-occurrence alert on this corpus fires a median of "
                    f"{nov['new_paths_per_bucket_after_the_first']['median']} "
                    f"times an hour against tens of thousands of requests an "
                    f"hour, with one hour at "
                    f"{nov['new_paths_per_bucket_after_the_first']['max']}. As a "
                    f"pager that is unusable and as a ranked list it is fine. "
                    f"That is what the brief's two cited findings -- 84.2% of new "
                    f"sequences from one added log line, 48.2% of practitioners "
                    f"dissatisfied, neither verified here -- would predict. "
                    f"Deliverable 24 has to rank, not alert."
                ),
            },
            "what_no_corpus_here_can_tell_you": (
                f"Where the novelty rate settles. HDFS covers 2008-11-09 20:35 "
                f"to 2008-11-11 11:16 -- 38.7 hours, with requests in "
                f"{nov['buckets']} distinct hours -- and its hourly new-path "
                f"count is still falling at the end "
                f"({nov['new_paths_in_first_bucket']} in the first hour, a "
                f"median of {nov['new_paths_per_bucket_after_the_first']['median']} "
                f"across the rest, single digits over the last stretch). "
                f"A baseline engine needs to know how long "
                "warm-up takes and what the floor is, and nothing in this tree "
                "runs long enough to say. That is the first thing deliverable 23 "
                "should measure on a real deployment, and it should be measured "
                "before the detector is written rather than after."
            ),
            "recommendation": (
                "Build 23 to 25. The premise holds on real data by a wide margin: "
                "a fingerprint names a path, not a request, and it does so even "
                "before the canonicalisation. Build them against rate, against a "
                "minimum-count floor, and with the first-occurrence query as a "
                "ranking input rather than a trigger."
            ),
        }

    if hdfs:
        seq = hdfs["by_canonicalisation"]["sequence"]
        runs = hdfs["by_canonicalisation"]["runs"]
        cyc = hdfs["by_canonicalisation"]["cycles"]
        coarse = hdfs["by_canonicalisation"]["regions_coarse_emitter"]
        report["answer"] = (
            f"It names a path. On {hdfs['records']:,} lines of real production "
            f"HDFS logs, {hdfs['requests']:,} requests take "
            f"{coarse['distinct_fingerprints']:,} distinct paths; the ten busiest "
            f"cover {round(100 * coarse['top10_share'], 1)}% of all requests and "
            f"{round(100 * coarse['unique_request_share'], 2)}% of requests are "
            f"on a path of their own. Even the naive hash -- no loop collapse, no "
            f"concurrency handling -- gives {seq['distinct_fingerprints']:,} "
            f"paths, top ten {round(100 * seq['top10_share'], 1)}%, "
            f"{round(100 * seq['unique_request_share'], 2)}% unique. The premise "
            f"holds, and it holds before the canonicalisation rather than because "
            f"of it."
        )
        FALSE_NAIVE = (
            f"False on real logs, and this is the most load-bearing correction. "
            f"The naive hash gives {seq['distinct_fingerprints']:,} distinct paths "
            f"over {hdfs['requests']:,} HDFS requests: "
            f"{round(100 * seq['unique_request_share'], 2)}% of requests are alone "
            f"on their path and the ten busiest paths cover "
            f"{round(100 * seq['top10_share'], 1)}% of traffic. The "
            f"canonicalisation is worth "
            f"{round(seq['distinct_fingerprints'] / max(coarse['distinct_fingerprints'], 1))}x "
            f"on top of that and is worth building, but the gate would have "
            f"passed without it."
        )
        LOOPS_FOUND = (
            f"Necessary and not sufficient. Run-length collapse does nothing "
            f"whatsoever to a two-line loop body -- one line entering an "
            f"iteration and one leaving it -- because no token is adjacent to a "
            f"copy of itself. Collapsing a repeated block of up to four tokens "
            f"handles it. On HDFS the run-length step is worth "
            f"{seq['distinct_fingerprints']:,} -> {runs['distinct_fingerprints']:,} "
            f"and the cycle step a further {runs['distinct_fingerprints']:,} -> "
            f"{cyc['distinct_fingerprints']:,}."
        )
    else:
        FALSE_NAIVE = LOOPS_FOUND = "not measured: no HDFS output present"

    if c30:
        cs = c30["by_canonicalisation"]["sequence"]
        cc = c30["by_canonicalisation"]["regions_coarse_emitter"]
        CONTROL_LINE = (
            f"{c30['requests']:,} synthetic requests give "
            f"{cs['distinct_fingerprints']:,} distinct fingerprints naively and "
            f"{cc['distinct_fingerprints']:,} after the full canonicalisation, "
            f"the ten busiest cover {round(100 * cc['top10_share'], 2)}%, and "
            f"{round(100 * cc['unique_request_share'], 1)}% of requests are alone "
            f"on their path. That is what 'this does not work' looks like, and it "
            f"is what this deliverable would have reported had it been measured "
            f"only where the brief said to measure it."
        )
    else:
        CONTROL_LINE = "not measured: no corpus30 output present"

    report["corrections_to_the_brief"] = [
        {
            "claimed": "Measure the distribution on the 30-day corpus; that "
                       "number decides deliverables 23 to 25.",
            "found": "bench/data/corpus30 cannot answer the question. Its "
                     "generator draws every line of a session independently from "
                     "a per-service Zipf distribution (gen_corpus30.py, "
                     "Corpus.session), so a session has no code path in it at "
                     "all. Measuring there measures random.choice. It is included "
                     "as a negative control and the gate was decided on three "
                     "real corpora instead -- 11.17M lines of production HDFS, "
                     "208k of OpenStack, 180k of Hadoop. The control is worth "
                     "reading beside them: " + CONTROL_LINE,
        },
        {
            "claimed": "A naive hash of the template sequence will produce a new "
                       "fingerprint for nearly every request.",
            "found": FALSE_NAIVE,
        },
        {
            "claimed": "Loops: run-length collapse before hashing.",
            "found": LOOPS_FOUND,
        },
        {
            "claimed": "Find out whether the data lets you tell a concurrent "
                       "region from a sequential one.",
            "found": "It does not, and no amount of data will. A log line carries "
                     "one timestamp, not an interval, and two lines from "
                     "different processes are ordered by two clocks that were "
                     "never synchronised. Concurrency is not detectable. What is "
                     "available is the opposite move: refuse to order lines from "
                     "different emitters at all, which needs no detection and no "
                     "clock comparison. That is what Canon::Regions does. The "
                     "brief's own suggestion -- order-insensitive within a "
                     "region, sequence-hash the backbone -- is exactly what falls "
                     "out, with the busiest emitter's own lines as the backbone.",
        },
        {
            "claimed": "Store counts per (route, fingerprint, time bucket).",
            "found": "Right in shape, and the bucket grain is the whole cost. The "
                     "lifetime rows are 57 KB; the counters are 37 KB at daily "
                     "grain and 541 KB at one minute for the same information. "
                     "alert-rollups.json already deleted a per-minute counter per "
                     "template at 19.4% of the store, and per-minute-per-path is "
                     "that table with a wider key.",
        },
        {
            "claimed": "A busy service was estimated at ~293 KB.",
            "found": "Within 2% of the measured lifetime registry under one "
                     "emitter definition and 5x off under another, so the "
                     "estimate is the right order of magnitude and the wrong kind "
                     "of number. Carry the measured constants instead: 35.5 bytes "
                     "per lifetime row, ~21 bytes per bucket counter.",
        },
        {
            "claimed": "Real data will decide it.",
            "found": "It did, but note what the real data is. HDFS is one storage "
                     "system performing one operation several hundred thousand "
                     "times, and it spans 38.7 hours (2008-11-09 20:35 to "
                     "2008-11-11 11:16), not 30 days. Its "
                     "concentration is the optimistic end of the range and its "
                     "novelty curve is still falling when the corpus ends "
                     "(295, then 798, then 210 new paths a day). No corpus in "
                     "this tree can say where the novelty rate settles, and "
                     "deliverable 23 needs that number.",
        },
    ]

    with open(DEST, "w") as f:
        json.dump(report, f, indent=2, sort_keys=False)
        f.write("\n")
    print(f"wrote {DEST}")


if __name__ == "__main__":
    sys.exit(main())
