#!/usr/bin/env python3
"""Assemble bench/results/openobserve-k8s-corpus.json.

This is the one result file in bench/ that puts a vendor's own published figures
next to ours, so it is also the one that has to be most careful about which is
which. Every field sourced from OpenObserve's repository is prefixed
`published_` and carries its URL; every field we measured is prefixed
`measured_`. Nothing is silently mixed.

    python3 k8s_report.py measured.json
"""
import json
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))

# From results/storage_benchmark_results.md at
# github.com/openobserve/o2-vs-elasticsearch-benchmark, read 2026-08-23.
# NOT from their README, which disagrees with it -- the README claims 28.5x and
# 35.42 GB where the results file says 9.5x and 118 GB. Quoting the more
# favourable of a vendor's two numbers would be as bad as quoting the less
# favourable one.
PUBLISHED = {
    "source": "https://github.com/openobserve/o2-vs-elasticsearch-benchmark"
              "/blob/main/results/storage_benchmark_results.md",
    "read_on": "2026-08-23",
    "dated": "May 25-28, 2026",
    # Their hardware, quoted from the results file `source` names and sitting
    # with their numbers. Measuring the host this script happens to run on and
    # writing it here would put our machine under a vendor's published
    # figures, which is a misquote and not a portability fix.
    "hardware":  # portability-ok: OpenObserve's own, quoted rather than taken
        "AWS r7gd.2xlarge, 8 vCPU / 64 GB / 474 GB NVMe, ARM Graviton",
    "openobserve_version": "v0.90",
    "raw_bytes_sent": 1122 * 1000**3,
    "docs_accepted": 1_270_000_000,
    "stored_on_disk_bytes": 118 * 1000**3,
    "disk_used_actual_bytes": 211 * 1000**3,
    "compression_ratio_claimed": 9.5,
    "ram_post_ingest_bytes": int(1.9 * 1000**3),
    "ingest_docs_per_sec": 94900,
    "readme_disagrees": "Their README claims 28.5x and 35.42 GB. The results "
                        "file claims 9.5x and 118 GB, and also reports 211 GB "
                        "'disk used (actual)'. We compare against the whole "
                        "data directory, so 211 GB is the comparable figure.",
}


def main():
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    m = json.load(open(sys.argv[1]))

    recs = m["records"]
    raw = m["raw_bytes"]
    oo = m["openobserve"]["stored_bytes"]
    lp = m["logpress"]["data_dir_bytes"]

    out = {
        "question": "On OpenObserve's own benchmark corpus, how many bytes does "
                    "each store keep for the same records?",
        "measured_utc": m["measured_utc"],
        "corpus": {
            "generator": "generator/k8s_gen.py from "
                         "github.com/openobserve/o2-vs-elasticsearch-benchmark, "
                         "unmodified, seed 42",
            "records": recs,
            "raw_bytes": raw,
            "bytes_per_record_raw": round(raw / recs, 1),
            "records_dropped_torn": m.get("records_dropped_torn"),
            "one_deviation": "_timestamp rewritten to the synthetic "
                             "1_700_000_000_000_000_000 ns base + 1 ms/record "
                             "used everywhere else here, because their "
                             "generator stamps wall-clock at production time "
                             "and six parallel generators interleave. No other "
                             "field is touched.",
        },
        # The rented VM the measured_ figures below were taken on, in a run
        # that cannot be re-run. This script only re-assembles JSON someone
        # else's run produced -- anything it measured about the machine
        # running it would describe a laptop and quietly reattribute those
        # numbers to it. A record, not a thing to measure now.
        "hardware":  # portability-ok: a record of the VM that run happened on
                    "Azure Standard_E8pds_v5, 8 vCPU / 64 GB / 300 GB local "
                    "NVMe, ARM Ampere. Chosen to match the ARM Graviton "
                    "r7gd.2xlarge (8 vCPU / 64 GB) they used.",
        "measured_openobserve": {
            "version": "v0.92.2",
            "image_digest": "sha256:88fb692ac791d3eaff69653a4a4686f1c7eceb9e105"
                            "491d58d29ac2739560b3b",
            "stored_bytes": oo,
            "ratio_vs_raw": round(raw / oo, 2),
            "bytes_per_record": round(oo / recs, 2),
            "rows_readable": m["openobserve"].get("rows_readable"),
            "breakdown": m["openobserve"].get("bytes_by_dir"),
        },
        "measured_logpress": {
            "stored_bytes": lp,
            "ratio_vs_raw": round(raw / lp, 2),
            "bytes_per_record": round(lp / recs, 2),
            "templates": m["logpress"].get("templates"),
        },
        "measured_delta": {
            "logpress_smaller_by": round(oo / lp, 2),
            "bytes_saved": oo - lp,
        },
        "published_by_openobserve": PUBLISHED,
        "caveat": "THIS CORPUS FLATTERS logpress AND THAT BELONGS WITH THE "
                  "NUMBER. OpenObserve's own disclaimer says it: the generator "
                  "draws from 20 log templates and fills the placeholders "
                  "randomly on every record, so the `log` field has effectively "
                  "unbounded cardinality over a tiny set of shapes. That is "
                  "exactly the structure logpress mines, and a good result here "
                  "is a fact about a generator. The five Loghub-2.0 corpora in "
                  "openobserve-real-corpus.json are the real-log answer.",
        "not_measured": "Ingest throughput is NOT compared. OpenObserve is fed "
                        "over its HTTP API from a second VM; logpress reads a "
                        "local file through `ingest-file`. Both are the bulk "
                        "path each store offers, but they are not the same "
                        "path, and a ratio between them would not mean "
                        "anything. Each side's rate is recorded, unpaired.",
    }
    if m.get("logpress", {}).get("ingest_seconds"):
        out["measured_logpress"]["ingest_seconds"] = m["logpress"]["ingest_seconds"]
    if m.get("openobserve", {}).get("ingest_seconds"):
        out["measured_openobserve"]["ingest_seconds"] = m["openobserve"]["ingest_seconds"]

    path = os.path.join(ROOT, "bench", "results", "openobserve-k8s-corpus.json")
    json.dump(out, open(path, "w"), indent=2)
    print(json.dumps({k: out[k] for k in
                      ("measured_openobserve", "measured_logpress",
                       "measured_delta")}, indent=2))
    print("wrote %s" % path, file=sys.stderr)


if __name__ == "__main__":
    main()
