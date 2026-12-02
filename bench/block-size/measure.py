#!/usr/bin/env python3
"""What `storage.block_events` costs on disk and buys in query time.

Each corpus is ingested once per block size with `ingest-file` into a fresh
store, and each store is asked the same questions. A block is the unit a query
decodes, so a query that needs a few rows answers sooner from smaller blocks; a
query that reads every block pays a fixed cost per block, and larger blocks
compress better.

Stores are visited in a rotated order every round, the result cache is removed
before every run, and the statistic is the median of `elapsed_ms` from
`LOGPRESS_QUERY_STATS_JSON`. Stored bytes are every file in the store.

    python3 bench/block-size/measure.py --bin target/release/logpress \
        --corpus spark=bench/data/lh2_Spark/Spark/Spark_full.log \
        --corpus corpus30=/path/to/corpus30-all-days.log \
        --scratch /mnt/scratch --out bench/results/block-size.json
"""

import argparse
import json
import os
import shutil
import statistics as st
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, os.path.join(ROOT, "bench", "common"))
import runctx  # noqa: E402
import stamp  # noqa: E402

ALL = "2000-01-01T00:00:00Z"
# `ingest-file` stamps one record a millisecond from TS_BASE_NANOS in
# crates/agent/src/ingest/mined.rs, which is 20 seconds into a minute.
FIRST_ROW = "2023-11-14T22:13:20Z"
ABSENT = "zzzz-no-such-string-zzzz"
# In no line either, but every byte pair of it occurs in every corpus30 block
# and it holds no UUID or hex run, so neither pre-filter can rule a block out
# there (docs/adr/0013-an-ngram-filter-for-contains.md).
ABSENT_PAIRS = "zzqqxxabsent"
NEEDLES = {
    "spark": {"rare": "OutOfMemoryError", "common": "BlockManager"},
    "corpus30": {"rare": "/api/v1/shipments/426f2d31-7fb6-fbd9-4b0a-1fedccb65234",
                 "common": "/api/v1/search",
                 # One line holds it; digits and dots are in every block.
                 "rare_value": "19.90.216.45"},
}


def needles_of(corpus):
    return dict(NEEDLES.get(corpus, {}), absent=ABSENT, absent_pairs=ABSENT_PAIRS)


def shapes(corpus):
    """Every question, as the arguments after `query --data STORE`."""
    needles = needles_of(corpus)
    out = {
        "newest_100": ["--since", ALL, "--order", "desc", "--limit", "100"],
        "errors_100": ["--since", ALL, "--min-severity", "17", "--limit", "100"],
        "histogram_1m": ["--since", FIRST_ROW, "--histogram", "1m", "--limit", "0"],
        "group_by_severity": ["--since", FIRST_ROW, "--group-by", "severity",
                              "--limit", "0"],
    }
    for kind, needle in needles.items():
        out[f"contains_{kind}"] = ["--since", ALL, "--contains", needle, "--limit", "100"]
    return out


def disk_bytes(store):
    total = 0
    for base, _, files in os.walk(store):
        total += sum(os.path.getsize(os.path.join(base, f)) for f in files)
    return total


def ingest(binary, log, store, size):
    if os.path.exists(store):
        shutil.rmtree(store)
    env = dict(os.environ, LOGPRESS_BLOCK_EVENTS=str(size))
    t = time.monotonic()
    subprocess.run([binary, "--data", store, "ingest-file", log, "--service", "bench"],
                   env=env, capture_output=True, check=True)
    return time.monotonic() - t


def run(binary, store, args):
    cache = os.path.join(store, "query-cache")
    if os.path.isdir(cache):
        shutil.rmtree(cache)
    env = dict(os.environ, LOGPRESS_QUERY_STATS_JSON="1")
    p = subprocess.run([binary, "query", "--data", store, *args],
                       env=env, capture_output=True, text=True, check=True)
    for line in p.stderr.splitlines():
        if line.startswith("QUERYSTATS "):
            return json.loads(line[len("QUERYSTATS "):])
    sys.exit(f"no QUERYSTATS line: {p.stderr[:400]}")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True)
    ap.add_argument("--corpus", action="append", required=True,
                    help="NAME=PATH of a plain log file; NAME picks the needles")
    ap.add_argument("--sizes", default="262144,131072,65536")
    ap.add_argument("--rounds", type=int, default=7)
    ap.add_argument("--pause", type=float, default=1.0,
                    help="seconds idle after each run, so the load average the run "
                         "context reads is what the machine carries between them")
    ap.add_argument("--scratch", required=True, help="a directory for the stores")
    ap.add_argument("--out", default="")
    a = ap.parse_args()
    binary = os.path.abspath(a.bin)
    sizes = [int(s) for s in a.sizes.split(",")]

    # One discarded run of each shape on each store, before its timed rounds.
    ctx = runctx.Run(warmup=1).start()
    results = {}
    for spec in a.corpus:
        name, log = spec.split("=", 1)
        stores = {size: os.path.join(a.scratch, f"block-size-{name}-{size}") for size in sizes}
        rows = {size: {"ingest_s": round(ingest(binary, log, stores[size], size), 2)}
                for size in sizes}
        for size in sizes:
            rows[size]["stored_bytes"] = disk_bytes(stores[size])
        for size in sizes:
            # After the bytes are counted: `stats` leaves a -shm beside each
            # database it opens.
            st_json = json.loads(subprocess.run(
                [binary, "--data", stores[size], "stats", "--json"],
                capture_output=True, text=True, check=True).stdout)
            rows[size]["blocks"] = st_json.get("blocks")
            rows[size]["events"] = st_json.get("events")
        samples = {size: {q: [] for q in shapes(name)} for size in sizes}
        for q, args in shapes(name).items():
            for size in sizes:
                run(binary, stores[size], args)  # warm the page cache
            for r in range(a.rounds):
                order = sizes[r % len(sizes):] + sizes[:r % len(sizes)]
                for size in order:
                    samples[size][q].append(run(binary, stores[size], args))
                    time.sleep(a.pause)
        base = sizes[0]
        for size in sizes:
            rows[size]["stored_vs_first"] = round(
                rows[size]["stored_bytes"] / rows[base]["stored_bytes"], 3)
            rows[size]["queries"] = {}
            for q, runs in samples[size].items():
                last = runs[-1]
                rows[size]["queries"][q] = {
                    "elapsed_ms": round(st.median(s["elapsed_ms"] for s in runs), 2),
                    "blocks_total": last.get("blocks_total"),
                    "blocks_decoded": last.get("blocks_decoded"),
                    "events_matched": last.get("events_matched"),
                    # What ruled blocks out before they were decoded.
                    **{k: v for k, v in last.items() if k.startswith("blocks_pruned")},
                }
        for size in sizes:
            for q, row in rows[size]["queries"].items():
                row["speedup_vs_first"] = round(
                    rows[base]["queries"][q]["elapsed_ms"] / row["elapsed_ms"], 2)
            print(f"{name:9} {size:>7} stored={rows[size]['stored_vs_first']}x "
                  f"ingest={rows[size]['ingest_s']}s " + " ".join(
                      f"{q}={r['elapsed_ms']}ms" for q, r in rows[size]["queries"].items()),
                  file=sys.stderr)
        results[name] = {"log": os.path.basename(log),
                         "needles": needles_of(name),
                         "sizes": {str(s): rows[s] for s in sizes}}
        for store in stores.values():
            shutil.rmtree(store)

    doc = {
        "question": "What does each storage.block_events value cost on disk and buy "
                    "in query time, on each corpus?",
        "harness": "bench/block-size/measure.py",
        "statistic": f"median elapsed_ms of {a.rounds} rounds, store order rotated each "
                     f"round, result cache removed before every run, {a.pause}s idle "
                     "after each; block counts from the last round; ingest is one run",
        "corpora": results,
    }
    doc["run_context"] = ctx.finish()
    if ctx.provisional:
        doc["PROVISIONAL"] = ctx.why_provisional
    if a.out:
        stamp.write(a.out, doc, binary)
    else:
        print(json.dumps(doc, indent=1))


if __name__ == "__main__":
    main()
