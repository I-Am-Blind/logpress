#!/usr/bin/env python3
"""How many blocks each `--contains` pre-filter rules out, and what it costs.

Two filters can skip a block before it is decoded:

- the byte-pair map (`blocks_pruned_bigram`), on by default,
  `LOGPRESS_QUERY_BIGRAM=0` turns it off;
- the column probe (`blocks_pruned_contains`, `probe_ms`), off by default,
  `LOGPRESS_QUERY_PROBE=1` turns it on.

Each store is queried for a rare, a common and an absent needle in three arms:
the default, the default plus the probe, and neither filter. Arms are
interleaved round by round, the result cache is removed before every run, and
the statistic is the median of `elapsed_ms` from `LOGPRESS_QUERY_STATS_JSON`.

    python3 bench/contains-probe/measure.py --bin target/release/logpress \
        --out bench/results/contains-probe.json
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
ABSENT = "zzzz-no-such-string-zzzz"
SYNTH = {
    "rare": "/api/v1/shipments/426f2d31-7fb6-fbd9-4b0a-1fedccb65234",
    "common": "/api/v1/search",
    "absent": ABSENT,
}
SPARK = {"rare": "OutOfMemoryError", "common": "BlockManager", "absent": ABSENT}
STORES = {
    "q0": ("bench/data/q0-store", SYNTH),
    "corpus30": ("bench/data/baseline-store", SYNTH),
    "spark3m": ("bench/data/spark3m-store", SPARK),
    "spark16m": ("bench/data/spark-store", SPARK),
}
ARMS = {
    "default": {},
    "probe_on": {"LOGPRESS_QUERY_PROBE": "1"},
    "no_filters": {"LOGPRESS_QUERY_BIGRAM": "0"},
}
KEEP = ("elapsed_ms", "blocks_total", "blocks_decoded", "blocks_pruned_bigram",
        "blocks_pruned_contains", "probe_ms", "events_matched")


def copy_store(src, into):
    if os.path.exists(into):
        shutil.rmtree(into)
    shutil.copytree(src, into)
    for name in os.listdir(into):
        if name.endswith(("-shm", "-wal")) or name in ("lock", "query-cache"):
            path = os.path.join(into, name)
            shutil.rmtree(path) if os.path.isdir(path) else os.remove(path)


def run(binary, store, needle, env_extra):
    cache = os.path.join(store, "query-cache")
    if os.path.isdir(cache):
        shutil.rmtree(cache)
    env = dict(os.environ, LOGPRESS_QUERY_STATS_JSON="1", **env_extra)
    p = subprocess.run(
        [binary, "query", "--data", store, "--since", ALL, "--contains", needle,
         "--limit", "100"],
        env=env, capture_output=True, text=True, check=True)
    for line in p.stderr.splitlines():
        if line.startswith("QUERYSTATS "):
            return json.loads(line[len("QUERYSTATS "):])
    sys.exit(f"no QUERYSTATS line: {p.stderr[:400]}")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True)
    ap.add_argument("--rounds", type=int, default=5)
    ap.add_argument("--pause", type=float, default=1.5,
                    help="seconds idle after each run; every query decodes on all "
                         "cores, and the pause keeps the load average the run "
                         "context reads at what the machine carries between them")
    ap.add_argument("--scratch", required=True, help="a directory for store copies")
    ap.add_argument("--out", default="")
    a = ap.parse_args()
    binary = os.path.abspath(a.bin)

    ctx = runctx.Run(warmup=10).start()
    results = {}
    for label, (src, needles) in STORES.items():
        store = os.path.join(a.scratch, f"contains-probe-{label}")
        copy_store(os.path.join(ROOT, src), store)
        results[label] = {}
        for kind, needle in needles.items():
            runs = {arm: [] for arm in ARMS}
            for arm, env in ARMS.items():
                run(binary, store, needle, env)  # warm the page cache
            for _ in range(a.rounds):
                for arm, env in ARMS.items():
                    runs[arm].append(run(binary, store, needle, env))
                    time.sleep(a.pause)
            row = {"needle": needle}
            for arm, samples in runs.items():
                last = samples[-1]
                row[arm] = {k: last[k] for k in KEEP if k != "elapsed_ms"}
                row[arm]["elapsed_ms"] = round(st.median(s["elapsed_ms"] for s in samples), 2)
            base = row["no_filters"]["elapsed_ms"]
            for arm in ("default", "probe_on"):
                row[arm]["speedup_vs_no_filters"] = round(base / row[arm]["elapsed_ms"], 2)
            results[label][kind] = row
            print(f"{label:9} {kind:7} " + "  ".join(
                f"{arm}={row[arm]['elapsed_ms']}ms "
                f"pruned={row[arm]['blocks_pruned_bigram']}+{row[arm]['blocks_pruned_contains']}"
                f"/{row[arm]['blocks_total']}" for arm in ARMS), file=sys.stderr)
        shutil.rmtree(store)

    doc = {
        "question": "How many blocks do the byte-pair map and the column probe rule "
                    "out for --contains, and what does each cost?",
        "harness": "bench/contains-probe/measure.py",
        "shape": "query --since ALL --contains NEEDLE --limit 100",
        "statistic": f"median elapsed_ms of {a.rounds} interleaved rounds, result cache "
                     f"removed before every run, {a.pause}s idle after each; counts "
                     "from the last round",
        "arms": {k: v or "defaults" for k, v in ARMS.items()},
        "stores": results,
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
