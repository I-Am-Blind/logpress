#!/usr/bin/env python3
"""Load bench/data/corpus30 into a store that has the minute counters.

    python3 bench/baseline/load.py

Reuses bench/corpus30/measure.py::load and bench/alert-rollups/logpress.toml
so the store has the same block layout other alert-rollups figures use.

Writes bench/out/baseline/load.json; report.py reads it for the ingest
denominator the seal-time gate is measured against.
"""
import json
import os
import resource
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, os.path.join(ROOT, "bench", "corpus30"))
import measure as corpus30

corpus30.BIN = os.path.join(ROOT, "target", "release", "logpress")
corpus30.CONFIG = os.path.join(ROOT, "bench", "alert-rollups", "logpress.toml")

DATA = os.path.join(ROOT, "bench", "data", "baseline-store")
OUT = os.path.join(ROOT, "bench", "out", "baseline", "load.json")


def main():
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    started = time.time()
    corpus30.load(os.path.join(ROOT, "bench", "data", "corpus30"), DATA, 19833)
    after = resource.getrusage(resource.RUSAGE_CHILDREN)

    import sqlite3
    meta = sqlite3.connect(f"file:{DATA}/meta.db?mode=ro", uri=True)
    rollup_rows = meta.execute("SELECT count(*) FROM rollup_1m").fetchone()[0]
    events = 0
    blocks = 0
    for name in sorted(os.listdir(DATA)):
        if name.startswith("logs-") and name.endswith(".db"):
            day = sqlite3.connect(f"file:{DATA}/{name}?mode=ro", uri=True)
            n, e = day.execute(
                "SELECT count(*), coalesce(sum(n_events), 0) FROM blocks").fetchone()
            blocks += n
            events += e

    result = {
        "store": DATA,
        "config": corpus30.CONFIG,
        "wall_seconds": round(time.time() - started, 2),
        "agent_cpu_seconds": round(
            (after.ru_utime - before.ru_utime) + (after.ru_stime - before.ru_stime), 2),
        "events": events,
        "blocks": blocks,
        "rollup_1m_rows": rollup_rows,
    }
    os.makedirs(os.path.dirname(OUT), exist_ok=True)
    with open(OUT, "w") as handle:
        json.dump(result, handle, indent=1)
        handle.write("\n")
    print(json.dumps(result, indent=1))


if __name__ == "__main__":
    main()
