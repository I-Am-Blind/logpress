#!/usr/bin/env python3
"""What each query shape READS against what it actually USES.

`crates/codec/src/block/decode.rs` decompresses every column of every block
it opens, unconditionally, before any predicate runs. This measures whether
the query needed them.

An aggregate never renders a row. A histogram reads timestamps;
`--group-by severity` reads severity and timestamps. Neither touches a
variable column, though variable columns make up most of a store's bytes.

The evidence is `vars_ms` beside `bytes_decoded`: a shape spending
single-digit milliseconds in the values phase while decompressing hundreds
of megabytes is reading columns it ignores.

    python3 bench/query-projection/measure.py --store bench/data/q0-store

Every run is cold (`LOGPRESS_QUERY_CACHE=0`): a warm number measures the
cache. Rollups are disabled by default so the scan path is what gets
measured; pass `--rollups` to see what the counters already answer without
reading a block.
"""
import argparse
import json
import os
import statistics
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, os.path.join(ROOT, "bench", "common"))
import hostinfo  # noqa: E402
import stamp  # noqa: E402

BIN = os.path.join(ROOT, "target", "release", "logpress")
SINCE = "2000-01-01T00:00:00Z"
BIG = "100000000"

# `needs` is the claim being tested: the columns this shape could read.
# Decompressing more than that is the finding.
SHAPES = [
    ("histogram_1h", ["--histogram", "1h"], "ts"),
    ("histogram_30s", ["--histogram", "30s"], "ts"),
    ("limit_zero", ["--limit", "0"], "nothing renderable"),
    ("group_by_severity", ["--group-by", "severity"], "sev, ts"),
    ("group_by_service", ["--group-by", "service"], "res, restbl, ts"),
    ("severity_error", ["--min-severity", "17", "--limit", BIG], "sev to filter, then all"),
    ("severity_absent", ["--min-severity", "24", "--limit", BIG], "sev; nothing survives"),
    ("contains_absent", ["--contains", "zzz-no-such-token", "--limit", BIG],
     "body columns; nothing survives"),
    ("contains_common", ["--contains", "quarantined", "--limit", BIG],
     "body columns; cannot be pruned, every block holds it"),
    ("page_newest_20", ["--limit", "20", "--order", "desc"], "all, for 20 rows"),
    ("full_scan", ["--limit", BIG], "all, honestly"),
]


def run(store, args, rollups):
    env = dict(
        os.environ,
        LOGPRESS_QUERY_STATS_JSON="1",
        LOGPRESS_QUERY_CACHE="0",
        LOGPRESS_QUERY_ROLLUP="1" if rollups else "0",
    )
    cmd = [BIN, "query", "--data", store, "--since", SINCE] + args
    t0 = time.time()
    p = subprocess.run(cmd, capture_output=True, text=True, env=env, check=False)
    wall = (time.time() - t0) * 1000
    line = next((l for l in p.stderr.splitlines() if l.startswith("QUERYSTATS ")), None)
    if line is None:
        return wall, None, p.returncode, p.stderr.strip().splitlines()[-1:]
    return wall, json.loads(line.split("QUERYSTATS ", 1)[1]), p.returncode, None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--store", default=os.path.join(ROOT, "bench", "data", "q0-store"))
    ap.add_argument("--rounds", type=int, default=3)
    ap.add_argument("--rollups", action="store_true",
                    help="leave the minute counters on (default: off, to measure the scan)")
    ap.add_argument("--out", default=os.path.join(ROOT, "bench", "results",
                                                  "query-projection.json"))
    a = ap.parse_args()

    if not os.path.exists(BIN):
        sys.exit(f"{BIN} not found -- cargo build --release")

    print(f"{'shape':22} {'wall':>9} {'decomp':>7} {'cols':>7} {'vars':>7} "
          f"{'mat':>8} {'columns':>8} {'MB read':>8} {'blk':>4}")
    print("-" * 92)

    shapes = {}
    for name, args, needs in SHAPES:
        walls, last, rc, err = [], None, 0, None
        for _ in range(a.rounds):
            w, st, rc, err = run(a.store, args, a.rollups)
            if st is None:
                break
            walls.append(w)
            last = st
        if last is None:
            print(f"{name:22} FAILED rc={rc} {err}")
            shapes[name] = {"failed": True, "rc": rc}
            continue
        med = statistics.median(walls)
        print(f"{name:22} {med:8.0f}ms {last['decompress_ms']:6.0f} "
              f"{last['columns_ms']:6.0f} {last['vars_ms']:6.0f} "
              f"{last['materialise_ms']:7.0f} {last['columns']:8} "
              f"{last['bytes_decoded']/1e6:7.0f} {last['blocks_decoded']:4}")
        shapes[name] = {
            "needs": needs,
            "command": " ".join(args),
            "wall_ms_median": round(med, 1),
            "wall_ms_all": [round(w, 1) for w in walls],
            "counters": last,
        }

    out = {
        "question": "What does each query shape read, against what it can possibly use?",
        "harness": "bench/query-projection/measure.py",
        "store": a.store,
        "rollups_enabled": a.rollups,
        "cache": "off on every run",
        # `date`, not `taken_on`: scripts/figures.py reads only `date`.
        # stamp.write() normalises either spelling to this name.
        "date": hostinfo.taken_on(),
        "host": hostinfo.host(),
        "binary": hostinfo.binary_stamp(BIN),
        "how_to_read": (
            "Phase milliseconds are summed across decode threads and are CPU, not wall; "
            "compare them to each other, never to wall_ms_median. `vars_ms` beside "
            "`bytes_decoded` is the finding: a shape spending single digits in the values "
            "phase while decompressing hundreds of megabytes is reading columns it "
            "never looks at."
        ),
        "shapes": shapes,
    }
    stamp.write(a.out, out, binary=BIN)
    print(f"\nwrote {a.out}", file=sys.stderr)


if __name__ == "__main__":
    main()
