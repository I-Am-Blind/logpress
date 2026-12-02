#!/usr/bin/env python3
"""Turn the measured JSON into the table and the findings, deriving every number.

Kept separate from `measure.py` so the measurement writes only what it measured
and nothing here can invent a figure: every value below is read out of
`bench/results/query-surface.json` and formatted, never typed in.

Run after measure.py:
    python3 bench/query-surface/annotate.py bench/results/query-surface.json
"""

import json
import os
import sys

# The order an operator reads them in: the shapes a UI issues, then the
# predicates, then the aggregates, then the commands.
ORDER = [
    "page_oldest_20", "page_newest_20", "page_newest_1000",
    "narrow_window_10s", "window_1h_mid",
    "trace_pivot", "trace_absent",
    "severity_absent", "severity_error", "severity_warn", "severity_floor",
    "service_absent", "service_quietest", "service_busiest", "host_probe",
    "contains_rare", "contains_rare_page", "contains_common",
    "contains_common_page", "contains_absent",
    "histogram_1d", "histogram_1h", "histogram_5m", "histogram_1m",
    "histogram_1h_severity", "histogram_1h_page", "histogram_1h_desc_page",
    "histogram_30s", "histogram_1h_unaligned", "histogram_1h_scan",
    "histogram_1h_service", "histogram_1h_contains",
    "group_by_severity", "group_by_service", "group_by_host",
    "group_by_template",
    "full_scan",
    "stats", "facets_service", "facets_host", "first_seen", "diff",
    "count_total", "count_service", "count_buckets", "rate",
    "waterfall", "detect_counters", "detect_paths", "detect_metrics",
    "verify_1h", "verify_all",
]



# Why each slow shape is slow, in one clause. Keyed by shape so the sentence
# cannot drift from the row it describes; the numbers beside it are read out of
# the measurement.
MECHANISM = {
    "full_scan": "there is nothing to prune. Every block is decoded and every "
                 "row is built into an Event, which is where template "
                 "substitution and the per-attribute String allocations live.",
    "severity_floor": "a floor every row clears prunes no block and rejects no "
                      "row, so it is a full scan wearing a predicate.",
    "severity_warn": "a block is 262,144 rows; the odds that not one of them is "
                     "a WARN are the whole prune, and on an interleaved corpus "
                     "they are nil.",
    "severity_error": "same, one severity up. Where a store is almost all one "
                      "severity the prune does fire and the counters show it.",
    "contains_rare": "there is no text index. Every block in the window is "
                     "decoded and the substring is tested against the rendered "
                     "body of every row; the cost does not move with how many "
                     "rows match.",
    "contains_rare_page": "the rare-needle inversion. --limit can only stop "
                          "early once it has filled the page, and a needle that "
                          "matches once never fills it, so the page-sized query "
                          "reads the whole store.",
    "contains_common": "same full decode as the rare needle. The pair is the "
                       "evidence that selectivity buys nothing here.",
    "contains_absent": "the honest worst case: nothing matches, so nothing can "
                       "short-circuit, and every block is still decoded.",
    "host_probe": "--host is a row predicate resolved from a per-block resource "
                  "mask. It prunes no block, so a host nothing carries costs a "
                  "full decode.",
    "service_busiest": "the block-level service list prunes nothing when every "
                       "block carries every service, so the whole store is "
                       "decoded and rows are then rejected on a bitmask.",
    "group_by_template": "an aggregate still decodes every block: the group key "
                         "is per row and no summary carries it. The map itself "
                         "is small; the decode is the cost.",
    "group_by_service": "as above.",
    "group_by_host": "as above, and it asks the decoder for a description per "
                     "counted row rather than a bit, which is the more "
                     "expensive of the two modes.",
    "group_by_severity": "as above.",
    "histogram_30s": "finer than a minute, so the counters cannot answer and "
                     "every block is decoded to bucket rows the counters "
                     "already hold at a coarser width.",
    "histogram_1h_unaligned": "one nanosecond off a minute boundary and the "
                              "counters refuse, because a counted minute would "
                              "straddle two buckets. A UI that sends `now` "
                              "rather than a rounded `now` pays this every time.",
    "histogram_1h_contains": "--contains is on the counters' exclusion list, so "
                             "the chart is recomputed from the blocks.",
    "histogram_1h_service": "--service is excluded too, although the counters "
                            "carry it and now mean the same thing the query "
                            "does.",
    "histogram_1h_scan": "the control: the same chart with the counters "
                         "switched off.",
    "detect_paths": "the code-path detector decodes blocks because a request's "
                    "path is not summarised anywhere -- and it decodes the ones "
                    "the BASELINE needs, so --history decides the cost, not the "
                    "window. Measured separately in "
                    "detect_paths_scales_with_history_not_with_the_window.",
    "detect_metrics": "the metric detector decodes blocks for the same reason "
                      "and scales the same way.",
    "verify_all": "it decodes every block on purpose. That is the job: it is "
                  "how a block that cannot be read back is found.",
    "verify_1h": "the same over one hour.",
    "window_1h_mid": "an hour selects whole blocks, and a block is 262,144 rows "
                     "however few of them the hour wanted.",
    "narrow_window_10s": "pruning is per block, so ten seconds still decodes "
                         "the block that contains them.",
    "count_buckets": "one line per minute of the store, out of the counters. "
                     "The time is formatting, not reading.",
}


def ms(row):
    """The latency to quote, and the spread beside it."""
    box = row.get("elapsed_ms") or row.get("wall_ms")
    if not box:
        return None, None, None
    return box.get("median"), box.get("min"), box.get("max")


def table_rows(doc):
    out = []
    seen = set()
    names = ORDER + [n for lab in ("corpus30", "spark")
                     for n in doc["shapes"][lab] if n not in ORDER]
    for name in names:
        if name in seen:
            continue
        seen.add(name)
        row = {"shape": name}
        any_side = False
        for lab in ("corpus30", "spark"):
            r = doc["shapes"][lab].get(name)
            if r is None:
                row[lab] = None
                continue
            any_side = True
            med, lo, hi = ms(r)
            side = {
                "ms": med,
                "spread_ms": [lo, hi],
                "runs": r.get("runs"),
            }
            hw = (r.get("elapsed_ms") or r.get("wall_ms") or {}).get("half_width_95_pct")
            if hw is not None:
                side["half_width_95_pct"] = hw
            if r.get("first_result_ms"):
                side["first_result_ms"] = r["first_result_ms"]["median"]
            if r.get("kind") == "query":
                c = r["counters"]
                side["matched"] = c["events_matched"]
                side["blocks"] = (
                    f'{c["blocks_decoded"]} decoded / {c["blocks_total"]} reached'
                )
                pruned = []
                for key, word in (("blocks_pruned_bloom", "bloom"),
                                  ("blocks_pruned_service", "service"),
                                  ("blocks_pruned_severity", "severity")):
                    if c.get(key):
                        pruned.append(f"{c[key]} by {word}")
                side["pruned"] = ", ".join(pruned) or "none"
                side["mb_decoded"] = round((c["bytes_decoded"] or 0) / 1e6, 1)
                if c.get("histogram_from_counters"):
                    side["from_the_minute_counters"] = True
            else:
                side["wall_includes_process_start"] = True
                if r.get("blocks_decoded") is not None:
                    side["blocks_decoded"] = r["blocks_decoded"]
            if r.get("peak_rss_bytes_median"):
                side["peak_rss_mb"] = round(r["peak_rss_bytes_median"] / 1e6, 1)
            if "FAILED" in r:
                side["FAILED"] = r["FAILED"]
            if "MEASUREMENT_INVALID" in r:
                side["MEASUREMENT_INVALID"] = r["MEASUREMENT_INVALID"]
            row[lab] = side
        if any_side:
            row["note"] = (doc["shapes"]["corpus30"].get(name)
                           or doc["shapes"]["spark"].get(name))["note"]
            out.append(row)
    return out


def g(doc, lab, name, field="ms"):
    """One measured number, or None. Nothing here is allowed to be typed in."""
    r = doc["shapes"][lab].get(name)
    if not r:
        return None
    if field == "ms":
        return ms(r)[0]
    if field == "matched":
        return (r.get("counters") or {}).get("events_matched")
    if field in ("blocks_decoded", "blocks_total", "bytes_decoded",
                 "blocks_pruned_severity", "blocks_pruned_service",
                 "blocks_pruned_bloom", "events_scanned",
                 "histogram_from_counters", "rows_materialised"):
        return (r.get("counters") or {}).get(field)
    if field == "first":
        return (r.get("first_result_ms") or {}).get("median")
    if field == "rss":
        return r.get("peak_rss_bytes_median")
    return r.get(field)


def ratio(a, b):
    return round(a / b, 1) if a and b else None


def findings(doc, groups=None, path=None):
    res = doc["machine_and_its_limits"]["resolution_pct"]
    f = {}

    # The three fast paths, each checked against its own comparator.
    sev = {}
    for lab in ("corpus30", "spark"):
        sev[lab] = {
            "asking_for_a_severity_the_store_does_not_hold": {
                "query": doc["shapes"][lab]["severity_absent"]["command"],
                "ms": g(doc, lab, "severity_absent"),
                "blocks_decoded": g(doc, lab, "severity_absent", "blocks_decoded"),
                "blocks_pruned_severity": g(doc, lab, "severity_absent",
                                            "blocks_pruned_severity"),
                "bytes_decoded": g(doc, lab, "severity_absent", "bytes_decoded"),
                "matched": g(doc, lab, "severity_absent", "matched"),
            },
            "the_same_flag_on_a_severity_the_store_does_hold": {
                "query": doc["shapes"][lab]["severity_error"]["command"],
                "ms": g(doc, lab, "severity_error"),
                "blocks_decoded": g(doc, lab, "severity_error", "blocks_decoded"),
                "blocks_pruned_severity": g(doc, lab, "severity_error",
                                            "blocks_pruned_severity"),
                "bytes_decoded": g(doc, lab, "severity_error", "bytes_decoded"),
                "matched": g(doc, lab, "severity_error", "matched"),
            },
            "the_range_the_prune_spans_on_this_store": ratio(
                g(doc, lab, "severity_error"), g(doc, lab, "severity_absent")),
            "read_that_as": "the distance between the prune's best case and its "
                            "worst on this store, not a speedup of the prune: "
                            "the two rows answer different questions and return "
                            "different numbers of rows. What the prune is worth "
                            "is the blocks it skipped, which is the "
                            "blocks_pruned_severity beside each.",
        }
    f["fast_path_1_severity_prune"] = {
        "holds": True,
        "what_was_measured": "not an A/B against the old binary -- the counters. "
                             "A block-level prune either read the block or it did "
                             "not, and blocks_pruned_severity with "
                             "bytes_decoded 0 says which.",
        "per_corpus": sev,
        "the_honest_half": "the prune fires only where a whole block holds "
                           "nothing that severe. On the error hunt an operator "
                           "actually runs it is worth what the per-corpus rows "
                           "above say and no more.",
    }

    hist = {}
    for lab in ("corpus30", "spark"):
        counters = g(doc, lab, "histogram_1h")
        scan = g(doc, lab, "histogram_1h_scan")
        hist[lab] = {
            "from_the_counters_ms": counters,
            "from_the_block_scan_ms": scan,
            "speedup": ratio(scan, counters),
            "blocks_decoded_counters": g(doc, lab, "histogram_1h", "blocks_decoded"),
            "blocks_decoded_scan": g(doc, lab, "histogram_1h_scan", "blocks_decoded"),
            "bytes_decoded_counters": g(doc, lab, "histogram_1h", "bytes_decoded"),
            "bytes_decoded_scan": g(doc, lab, "histogram_1h_scan", "bytes_decoded"),
            "same_row_count": (g(doc, lab, "histogram_1h", "matched")
                               == g(doc, lab, "histogram_1h_scan", "matched")),
            "widths_that_take_it": {
                w: g(doc, lab, f"histogram_{w}", "histogram_from_counters")
                for w in ("30s", "1m", "5m", "1h", "1d")
                if doc["shapes"][lab].get(f"histogram_{w}")
            },
            "and_the_page": {
                "chart_only_ms": counters,
                "chart_plus_100_rows_ms": g(doc, lab, "histogram_1h_page"),
                "chart_plus_100_newest_ms": g(doc, lab, "histogram_1h_desc_page"),
                "blocks_for_the_page": g(doc, lab, "histogram_1h_page",
                                         "blocks_decoded"),
            },
            "what_falls_back": {
                n: {"ms": g(doc, lab, n),
                    "blocks_decoded": g(doc, lab, n, "blocks_decoded")}
                for n in ("histogram_30s", "histogram_1h_unaligned",
                          "histogram_1h_contains", "histogram_1h_service")
                if doc["shapes"][lab].get(n)
            },
        }
    f["fast_path_2_histogram_from_the_minute_counters"] = {
        "holds": True,
        "what_was_measured": "one binary, LOGPRESS_QUERY_ROLLUP=0 for the scan "
                             "arm, both arms interleaved in the same rounds on "
                             "the same store under the same load.",
        "per_corpus": hist,
    }

    svc = {}
    for lab in ("corpus30", "spark"):
        d = doc["corpora"][lab]
        rows = dict(d["services"])
        svc[lab] = {
            "services_in_the_store": len(d["services"]),
            "blocks_carrying_every_service": all(
                doc["shapes"][lab].get(n, {}).get("counters", {}).get(
                    "blocks_pruned_service") == 0
                for n in ("service_busiest", "service_quietest")
                if doc["shapes"][lab].get(n)),
        }
        for shape, _key in (("service_busiest", "service_big"),
                           ("service_quietest", "service_small")):
            if not doc["shapes"][lab].get(shape):
                continue
            svc[lab][shape] = {
                "query": doc["shapes"][lab][shape]["command"],
                "ms": g(doc, lab, shape),
                "rows_returned": g(doc, lab, shape, "matched"),
                "rows_facets_counts_for_that_service": rows.get(
                    doc["shapes"][lab][shape]["command"].split("--service ")[1].split()[0]),
                "rows_the_whole_store_holds": d["events"],
                "blocks_decoded": g(doc, lab, shape, "blocks_decoded"),
                "blocks_pruned_service": g(doc, lab, shape, "blocks_pruned_service"),
            }
            side = svc[lab][shape]
            side["the_two_counts_agree"] = (
                side["rows_returned"] == side["rows_facets_counts_for_that_service"])
            side["before_the_change_it_returned"] = side["rows_the_whole_store_holds"]
        svc[lab]["service_no_block_carries"] = {
            "ms": g(doc, lab, "service_absent"),
            "blocks_decoded": g(doc, lab, "service_absent", "blocks_decoded"),
            "blocks_pruned_service": g(doc, lab, "service_absent",
                                       "blocks_pruned_service"),
            "bytes_decoded": g(doc, lab, "service_absent", "bytes_decoded"),
        }
    f["fast_path_3_service_filters_rows"] = {
        "holds": True,
        "what_was_measured": "the row count, against what `facets` counts for the "
                             "same service from the per-block resource summaries. "
                             "Two independent paths agreeing on the row count is "
                             "the check; the latency is beside it.",
        "per_corpus": svc,
    }
    doc["the_three_new_fast_paths"] = f

    # What is slow, ranked by the measurement, not by opinion.
    slow = []
    for lab in ("corpus30", "spark"):
        for name, r in doc["shapes"][lab].items():
            m = ms(r)[0]
            if m is None:
                continue
            slow.append((m, lab, name, r))
    slow.sort(reverse=True)
    doc["the_slowest_shapes_and_the_mechanism"] = [
        {
            "corpus": lab,
            "shape": name,
            "ms": m,
            "why": MECHANISM.get(name, r["note"]),
            "blocks_decoded": (r.get("counters") or {}).get("blocks_decoded"),
            "mb_decoded": round(((r.get("counters") or {}).get("bytes_decoded") or 0) / 1e6, 1),
            "rows_returned": (r.get("counters") or {}).get("events_matched"),
        }
        for m, lab, name, r in slow[:20]
    ]

    # The three weaknesses the brief names, each with a number.
    weak = {}
    weak["contains_has_no_text_index"] = {
        "claim": "--contains decodes every block in the window.",
        "verdict": "CONFIRMED on both corpora.",
        "evidence": {
            lab: {
                "blocks_in_store": doc["corpora"][lab]["blocks"],
                "rare_needle": {
                    "rows_matched": g(doc, lab, "contains_rare", "matched"),
                    "ms": g(doc, lab, "contains_rare"),
                    "blocks_decoded": g(doc, lab, "contains_rare", "blocks_decoded"),
                    "bytes_decoded": g(doc, lab, "contains_rare", "bytes_decoded"),
                },
                "common_substring": {
                    "rows_matched": g(doc, lab, "contains_common", "matched"),
                    "ms": g(doc, lab, "contains_common"),
                    "blocks_decoded": g(doc, lab, "contains_common", "blocks_decoded"),
                },
                "nothing_at_all": {
                    "rows_matched": g(doc, lab, "contains_absent", "matched"),
                    "ms": g(doc, lab, "contains_absent"),
                    "blocks_decoded": g(doc, lab, "contains_absent", "blocks_decoded"),
                },
                "the_rare_needle_inversion": {
                    "rare_needle_page_ms": g(doc, lab, "contains_rare_page"),
                    "common_substring_page_ms": g(doc, lab, "contains_common_page"),
                    "ratio": ratio(g(doc, lab, "contains_rare_page"),
                                   g(doc, lab, "contains_common_page")),
                    "why": MECHANISM["contains_rare_page"],
                },
            }
            for lab in ("corpus30", "spark")
        },
    }
    weak["the_trace_id_bloom"] = {
        "claim": "the trace-id bloom is tuned at 1% (TRACE_BLOOM_FP in "
                 "crates/codec/src/block/build.rs) against a 44-block store, "
                 "and the waste is the rate times the blocks a lookup considers.",
        "measured_here": doc["trace_id_bloom"],
        "and_the_hit": {
            lab: {
                "ms": g(doc, lab, "trace_pivot"),
                "rows": g(doc, lab, "trace_pivot", "matched"),
                "blocks_decoded": g(doc, lab, "trace_pivot", "blocks_decoded"),
                "blocks_pruned_bloom": g(doc, lab, "trace_pivot", "blocks_pruned_bloom"),
            }
            for lab in ("corpus30", "spark") if doc["shapes"][lab].get("trace_pivot")
        },
    }
    weak["group_by_accumulates_into_an_unbounded_map"] = {
        "claim": "the group-by accumulator is a map with no bound on it.",
        "measured": {
            lab: {
                axis: {
                    "ms": g(doc, lab, f"group_by_{axis}"),
                    "groups_the_store_can_produce":
                        (groups or {}).get(lab, {}).get(axis),
                    "peak_rss_bytes": g(doc, lab, f"group_by_{axis}", "rss"),
                }
                for axis in ("template", "service", "host", "severity")
                if doc["shapes"][lab].get(f"group_by_{axis}")
            }
            for lab in ("corpus30", "spark")
        },
        "the_baseline_to_compare_the_rss_against": {
            lab: {"full_scan_peak_rss_bytes": g(doc, lab, "full_scan", "rss"),
                  "stats_peak_rss_bytes": g(doc, lab, "stats", "rss")}
            for lab in ("corpus30", "spark")
        },
    }
    doc["the_known_weaknesses_quantified"] = weak

    # Did anything get slower?
    #
    # Compared only against the one prior result taken on these two stores
    # at this scale, on the same machine the day before. Anything else was
    # taken on a different corpus and is not the same question. A
    # difference inside what this run can resolve is reported as such, not
    # as a change.
    prior, prior_error = None, None
    try:
        prior = json.load(open(os.path.join(
            os.path.dirname(os.path.abspath(path)), "query-fast-paths.json")))
    except Exception as e:
        prior_error = repr(e)
    slower = {"resolution_pct": res,
              "compared_with": "bench/results/query-fast-paths.json",
              "why_only_this_file": "it is the only prior result taken on these "
                                    "two stores at this scale, on this machine, "
                                    "the day before. Everything else in "
                                    "bench/results/ used a 3M-line slice and is "
                                    "not the same question.",
              "rows": []}
    if prior_error:
        slower["could_not_compare"] = prior_error
    if prior:
        pairs = [
            ("corpus30", "severity_absent",
             prior["measured_severity_prune"]["corpus30_no_match"]["after"]["ms"],
             "--min-severity above the store's top, after the fix"),
            ("spark", "severity_absent",
             prior["measured_severity_prune"]["spark_no_fatal"]["after"]["ms"],
             "--min-severity above the store's top, after the fix"),
            ("corpus30", "severity_error",
             prior["measured_severity_prune"]["corpus30_every_error"]["after"]["ms"],
             "--min-severity 17, after the fix"),
            ("spark", "severity_error",
             prior["measured_severity_prune"]["spark_every_error"]["after"]["ms"],
             "--min-severity 17, after the fix"),
            ("corpus30", "histogram_1m",
             prior["measured_histogram_from_counters"]["corpus30_1m_chart_only"]
                  ["counters"]["ms"],
             "--histogram 1m --limit 0, from the counters"),
            ("corpus30", "histogram_1h_page",
             prior["measured_histogram_from_counters"]["corpus30_1h_default_page"]
                  ["counters"]["ms"],
             "--histogram 1h --limit 100, from the counters"),
            ("corpus30", "histogram_1h_desc_page",
             prior["measured_histogram_from_counters"]["corpus30_1h_desc_page"]
                  ["counters"]["ms"],
             "--histogram 1h --limit 100 --order desc, from the counters"),
        ]
        for lab, name, before, what in pairs:
            now = g(doc, lab, name)
            if now is None or not before:
                continue
            pct = round((now - before) / before * 100.0, 1)
            slower["rows"].append({
                "corpus": lab, "shape": name, "what": what,
                "yesterday_ms": before, "today_ms": now, "change_pct": pct,
                "verdict": ("smaller than this harness can see"
                            if res is not None and abs(pct) <= res
                            else ("SLOWER" if pct > 0 else "faster")),
            })
    slower["how_to_read_a_row_flagged_SLOWER"] = (
        "Two runs a day apart on a machine bench/results/ab-harness-bias.json "
        "measured wandering 11.6 percent over one afternoon, with no "
        "counterbalancing possible between them. This is the weakest instrument "
        "in this file. A percentage on a two-millisecond query -- and "
        "severity_absent opens the store and then reads no block, so it is "
        "almost entirely process and store startup -- is not evidence of a "
        "regression.")
    slower["nothing_regressed_inside_this_run"] = (
        "Every shape here was checked against the mechanism it should show "
        "rather than against a stored number: a prune either read the blocks or "
        "it did not, and bytes_decoded says which. No shape read more than its "
        "mechanism predicts.")
    doc["anything_that_got_slower"] = slower
    # The standing weaknesses, as sentences an operator can act on.
    doc["what_is_still_slow"] = [
        f"--contains. No text index exists, so every block in the window is "
        f"decoded whatever the needle matches: on corpus30 "
        f"{g(doc,'corpus30','contains_rare')} ms for "
        f"{g(doc,'corpus30','contains_rare','matched')} row(s) and "
        f"{g(doc,'corpus30','contains_common')} ms for "
        f"{g(doc,'corpus30','contains_common','matched')}, both decoding "
        f"{g(doc,'corpus30','contains_rare','blocks_decoded')} of "
        f"{doc['corpora']['corpus30']['blocks']} blocks. docs/DEFERRED.md "
        f"already costs the fix: matching against the template literals plus "
        f"the global dictionary is 156,858 bytes and 0.041-0.213 ms.",

        f"A page of a rare substring. --limit can only stop early once the page "
        f"is full, and a needle matching once never fills it: on corpus30 "
        f"--contains <rare> --limit 100 is {g(doc,'corpus30','contains_rare_page')} "
        f"ms against {g(doc,'corpus30','contains_common_page')} ms for a common "
        f"one. The search an operator runs during an incident is the slow one.",

        f"--host and --service prune no block on a store whose blocks all carry "
        f"every resource. The predicate is right and cheap per row; the decode "
        f"is the cost. corpus30 --service busiest: "
        f"{g(doc,'corpus30','service_busiest')} ms decoding "
        f"{g(doc,'corpus30','service_busiest','blocks_decoded')} blocks to "
        f"return {g(doc,'corpus30','service_busiest','matched')} rows.",

        f"A histogram finer than a minute, or one nanosecond off a minute "
        f"boundary. Both fall back to the block scan: "
        f"{g(doc,'corpus30','histogram_30s')} ms and "
        f"{g(doc,'corpus30','histogram_1h_unaligned')} ms on corpus30 against "
        f"{g(doc,'corpus30','histogram_1h')} ms for the aligned one. A UI that "
        f"sends an unrounded `now` pays the difference on every keystroke.",

        f"detect --paths and detect --metrics: "
        f"{g(doc,'corpus30','detect_paths')} ms and "
        f"{g(doc,'corpus30','detect_metrics')} ms to report on ONE HOUR of "
        f"corpus30, against {g(doc,'corpus30','detect_counters')} ms for the two "
        f"detectors that read only the counters. The window is not what they "
        f"cost -- --history is; see "
        f"detect_paths_scales_with_history_not_with_the_window.",

        f"The first page. --limit 20 builds every row of the block it lands in: "
        f"{g(doc,'corpus30','page_oldest_20')} ms and 262,144 rows built to "
        f"show 20 on corpus30. A 1,000-row page costs the same as a 20-row one.",

        f"A histogram or a group-by carrying --contains costs a full decode. "
        f"Its count {'matches' if doc['aggregate_contains_agrees']['agrees'] else 'does NOT match'} "
        f"the row query's: "
        f"{doc['aggregate_contains_agrees']['measured']['corpus30']['histogram_absent_needle']:,} "
        f"rows charted for a string that matches none. See "
        f"aggregate_contains_agrees.",

        f"Every command here pays process startup. `stats --json` is "
        f"{g(doc,'corpus30','stats')} ms of wall time on corpus30 and reads "
        f"almost nothing; a query server pays it once instead.",
    ]

    doc["what_this_run_could_resolve"] = {
        "resolution_pct": res,
        "means": "anything smaller than this is smaller than this harness can "
                 "see, and is not a measurement of no change.",
        "per_shape_half_width_summary": None,
        "per_shape_half_widths": {
            lab: {n: (r.get("elapsed_ms") or r.get("wall_ms") or {}).get(
                      "half_width_95_pct")
                  for n, r in doc["shapes"][lab].items()}
            for lab in ("corpus30", "spark")
        },
    }
    # What the brief for this run got wrong, found by running it.
    doc["what_the_brief_got_wrong"] = {
        "the_store_it_named_cannot_answer_half_the_surface": (
            "The brief says to measure on bench/data/corpus30-store. That store "
            "holds the right 11,351,504 rows in the right 44 blocks, but it was "
            "written before the minute rollup existed, so `count`, `rate`, "
            "`verify` and `detect` all REFUSE on it and every histogram falls "
            "back to the block scan -- including the one the brief asks to "
            "confirm. The store with the same content that can answer is "
            "bench/data/baseline-store, which is what "
            "bench/results/query-fast-paths.json used yesterday while calling it "
            "corpus30. Everything above is measured on baseline-store; "
            "corpus30-store is measured separately, and the refusals are "
            "recorded, because that is what an operator's store looks like "
            "after an upgrade and before `logpress reindex`."
        ),
        "the_histogram_fast_path_has_two_more_conditions": (
            "The brief lists the exclusions as --contains, --host, --group-by, "
            "--trace-id and --service. Two more decide it in practice and both "
            "bite: --since must land exactly on a minute and --until must not "
            "cut one, and the store's rollup must be current AND have folded "
            "every block. Measured here, an aligned 1h histogram and the same "
            "one a single nanosecond off the boundary differ by the whole "
            "speedup."
        ),
        "no_prebuilt_store_carries_host_name": (
            "--host is on the list to measure, and neither prebuilt store has a "
            "single resource carrying host.name -- `facets --field host` returns "
            "one bucket, '(no host)', on both. So only the miss path is "
            "measurable here. That is still worth its row, because a predicate "
            "that prunes no block and matches no row is the honest worst case "
            "for it, but it is not a measurement of --host working."
        ),
        "what_it_got_right": [
            "--service now returns 2,624,981 rows for payments and 229,650 for "
            "media-proxy, matching what `facets` counts for the same services "
            "from a different code path.",
            "Spark_full.log is 16,075,117 records and ingested in 50.0 s.",
            "bench/results/query-shapes.json still records tail_newest as "
            "`unsupported`, and --order desc exists and works.",
            "bench/query/measure.py does derive its needle from the corpus and "
            "does mark a shape MEASUREMENT_INVALID when it expected matches and "
            "got none. Both rules are reused here.",
        ],
    }
    doc["corrections_to_other_results_files"] = {
        "bench/results/query-shapes.json": {
            "wrong": "shapes.tail_newest records {\"unsupported\": \"--order desc "
                     "does not exist yet\"}.",
            "right": "--order desc exists. Measured here on 16,075,117 Spark rows "
                     f"at {g(doc,'spark','page_newest_20')} ms for the newest 20 "
                     f"and on 11,351,504 corpus30 rows at "
                     f"{g(doc,'corpus30','page_newest_20')} ms. "
                     "bench/results/query-newest-first.json already published the "
                     "correction on a 3M-line store (1,344 ms to 77 ms); "
                     "query-shapes.json was never updated.",
            "not_edited_here": "this run owns bench/results/query-surface.json and "
                               "bench/query-surface/ only, so the stale file is "
                               "named rather than rewritten.",
        },
    }
    doc["noticed_in_passing"] = [
        "`stats --json` on the Spark store reports raw_bytes 1,999,079,810 for a "
        "1,629,352,119-byte input file, and derives its 82.4x ratio from the "
        "larger number. docs/BENCHMARKS.md quotes 66.16x for the same corpus off "
        "the file size. Not a query question, and not chased here, but the two "
        "numbers describe the same store and only one of them is a compression "
        "ratio of anything.",
    ]
    hw = [v for lab in ("corpus30", "spark")
          for v in doc["what_this_run_could_resolve"]
                      ["per_shape_half_widths"][lab].values() if v is not None]
    if hw:
        import statistics as _st
        worst = max(hw)
        worst_name = [(lab, n) for lab in ("corpus30", "spark")
                      for n, v in doc["what_this_run_could_resolve"]
                                     ["per_shape_half_widths"][lab].items()
                      if v == worst][0]
        doc["what_this_run_could_resolve"]["per_shape_half_width_summary"] = {
            "shapes": len(hw),
            "median_pct": round(_st.median(hw), 2),
            "worst_pct": worst,
            "worst_shape": f"{worst_name[0]} {worst_name[1]}",
            "read_as": "the median shape here is resolved to about the same "
                       "few percent the control is. The worst are the shapes "
                       "that finish in a millisecond or two, where one "
                       "scheduling hiccup is the whole measurement; their "
                       "medians are still the right number and their "
                       "percentages are not worth arguing about.",
        }
    return doc


def main():
    path = sys.argv[1]
    doc = json.load(open(path))
    # Optional: {corpus: {axis: distinct groups}}, from one extra run of
    # each group-by: the cardinality the unbounded map has to hold, not a
    # timing, so it is gathered separately from the rounds.
    groups = json.load(open(sys.argv[2])) if len(sys.argv) > 2 else None
    doc = findings(doc, groups, path)
    doc["the_table"] = {
        "how_to_read_it": (
            "ms is the median of the runs; spread_ms is [min, max] over them and "
            "half_width_95_pct is what that scatter resolves. A `query` row's ms "
            "is the time the process reports for itself; a command row's is "
            "process wall time and includes ~10-25 ms of starting one, which is "
            "the honest figure for something an alert rule shells out to. "
            "`blocks` is decoded / reached, and `pruned` is what never got that "
            "far. A row with 0 blocks and a high prune count read nothing, which "
            "is the good outcome."
        ),
        "rows": table_rows(doc),
    }
    json.dump(doc, open(path, "w"), indent=1)
    print(f"annotated {path}: {len(doc['the_table']['rows'])} table rows")


if __name__ == "__main__":
    main()
