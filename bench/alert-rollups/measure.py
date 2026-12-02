#!/usr/bin/env python3
"""What pre-computed minute counters cost, and what they buy.

Loads bench/corpus30 into a store with each of two release binaries -- one
without the rollup, one with it -- then measures the bytes the two rollup
tables occupy and runs the correctness and latency gates against the store.

    bench/alert-rollups/build-ab.sh <patch>
    python3 bench/alert-rollups/measure.py --corpus bench/data/corpus30

Measured on a SYNTHETIC corpus; see bench/corpus30/README.md before quoting a
number -- minute-bucket aggregation is a direct function of event rate, which
is the generator's choice.
"""

import argparse
import hashlib
import importlib.util
import json
import os
import resource
import shutil
import sqlite3
import statistics
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, os.path.join(ROOT, "bench", "corpus30"))
import measure as corpus30  # noqa: E402  reuses the existing loader


def _load(name):
    spec = importlib.util.spec_from_file_location(
        name, os.path.join(ROOT, "bench", "common", f"{name}.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


hostinfo = _load("hostinfo")

# Own store settings, not bench/corpus30's: the corpus is dated in the past
# and the default 30-day retention would delete most of it mid-load.
CONFIG = os.path.join(ROOT, "bench", "alert-rollups", "logpress.toml")
ROLLUP_TABLES = ["rollup_1m", "rollup_progress"]


def load_once(binary, corpus, data, port):
    """One full load, reporting wall time and the agent's own CPU seconds.

    Agent CPU, not wall time, is the ingest denominator: the sender is a
    Python loop that would hide a regression in end-to-end wall time.
    """
    corpus30.BIN = binary
    corpus30.CONFIG = CONFIG
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    result = corpus30.load(corpus, data, port, quiet=True)
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    cpu = (after.ru_utime - before.ru_utime) + (after.ru_stime - before.ru_stime)
    events = int(result["stats"]["events"])
    return {
        "wall_seconds": round(result["seconds"], 2),
        "agent_cpu_seconds": round(cpu, 2),
        "events": events,
        "agent_ns_per_event": round(cpu * 1e9 / events, 1),
        "db_bytes": int(result["stats"]["db_bytes"]),
        "blocks": int(result["stats"]["blocks"]),
    }


def vacuumed_bytes(path, drop=()):
    """Bytes a copy of `path` occupies after VACUUM, optionally without tables.

    Copies first since VACUUM rewrites the file in place.
    """
    tmp = path + ".sizing"
    shutil.copyfile(path, tmp)
    try:
        conn = sqlite3.connect(tmp)
        for table in drop:
            conn.execute(f"DROP TABLE IF EXISTS {table}")
        conn.commit()
        conn.execute("VACUUM")
        conn.close()
        return os.path.getsize(tmp)
    finally:
        os.unlink(tmp)


def table_rows(meta_db):
    conn = sqlite3.connect(meta_db)
    out = {}
    for table in ROLLUP_TABLES:
        out[table] = conn.execute(f"SELECT count(*) FROM {table}").fetchone()[0]
    out["rolled_up_events"] = conn.execute(
        "SELECT coalesce(sum(n), 0) FROM rollup_1m"
    ).fetchone()[0]
    conn.close()
    return out


def block_bytes(data):
    """Stored block bytes across every day file, for a like-for-like ratio."""
    total = 0
    for name in sorted(os.listdir(data)):
        if not (name.startswith("logs-") and name.endswith(".db")):
            continue
        conn = sqlite3.connect(os.path.join(data, name))
        total += conn.execute(
            "SELECT coalesce(sum(stored_bytes), 0) FROM blocks"
        ).fetchone()[0]
        conn.close()
    return total


def gates(binary, data):
    """Run the correctness and latency gates, which live with the code."""
    env = dict(os.environ)
    env["LOGPRESS_ROLLUP_STORE"] = data
    env["PATH"] = os.path.expanduser("~/.cargo/bin") + os.pathsep + env.get("PATH", "")
    p = subprocess.run(
        ["cargo", "test", "--release", "-p", "logpress-agent", "--bin", "logpress",
         "--", "--ignored", "--nocapture",
         "a_supplied_store_answers_alerts_without_reading_a_block"],
        cwd=ROOT, env=env, capture_output=True, text=True, check=False)
    for line in p.stdout.splitlines():
        if line.startswith("ROLLUP_GATES "):
            return json.loads(line[len("ROLLUP_GATES "):])
    sys.exit("the gate test printed nothing:\n" + p.stdout[-4000:] + p.stderr[-4000:])
    return None


# Avoids shelling out to shasum -a 256: a slim Linux image may have no perl,
# and an empty digest from both sides would compare equal and hide a bug.
def sha256(path):
    """One binary's digest, from the standard library rather than a command."""
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--corpus", default=os.path.join(ROOT, "bench", "data", "corpus30"))
    ap.add_argument("--base", default=os.path.join(ROOT, "target", "rollup-ab", "base", "logpress"))
    ap.add_argument("--new", default=os.path.join(ROOT, "target", "rollup-ab", "new", "logpress"))
    ap.add_argument("--blocks", type=int, default=2,
                    help="blocks of four loads, base new new base. Two is the "
                         "fewest that reports a resolution.")
    ap.add_argument("--port", type=int, default=19801)
    ap.add_argument("--out", default=os.path.join(ROOT, "bench", "results", "alert-rollups.json"))
    ap.add_argument("--as-secondary", metavar="NAME",
                    help="Splice this run into an existing result under `also_measured.NAME` "
                         "instead of replacing the file. Used for the second, busier corpus: "
                         "the point of that run is the contrast with the first, so the two "
                         "belong in one file.")
    args = ap.parse_args()

    for path in (args.base, args.new):
        if not os.path.exists(path):
            sys.exit(f"{path} is missing; run bench/alert-rollups/build-ab.sh first")
    digests = {side: sha256(path)
               for side, path in (("base", args.base), ("new", args.new))}
    if digests["base"] == digests["new"]:
        sys.exit("the two binaries are byte-identical; there is nothing to compare")

    stores = {"base": os.path.join(ROOT, "bench", "data", "rollup-ab-base"),
              "new": os.path.join(ROOT, "bench", "data", "rollup-ab-new")}
    runs = {"base": [], "new": []}
    binaries = {"base": args.base, "new": args.new}
    port = args.port
    # Four loads per block, base new new base: alternating alone handed one
    # side's quiet start to the other every round.
    for block, sides in enumerate(corpus30.ab_blocks(args.blocks)):
        for step, side in enumerate(sides):
            print(f"block {block + 1} load {step + 1}: the {side} binary", file=sys.stderr)
            runs[side].append(load_once(binaries[side], args.corpus, stores[side], port))
            port += 1

    def best(side):
        return min(runs[side], key=lambda r: r["agent_cpu_seconds"])

    base, new = best("base"), best("new")
    regression = (new["agent_ns_per_event"] / base["agent_ns_per_event"] - 1) * 100
    block_changes = corpus30.ab_change_pct(runs)
    block_mean = round(statistics.mean(block_changes), 2) if block_changes else None
    resolution = corpus30.ab_resolution_pct(block_changes)

    meta_new = os.path.join(stores["new"], "meta.db")
    with_rollup = vacuumed_bytes(meta_new)
    without_rollup = vacuumed_bytes(meta_new, ROLLUP_TABLES)
    rows = table_rows(meta_new)
    blocks = block_bytes(stores["new"])

    print("running the gates", file=sys.stderr)
    measured = gates(args.new, stores["new"])

    host = hostinfo.host()
    result = {
        "question": "What do pre-computed minute counters cost on ingest and on disk, "
                    "and do they answer an alert query without reading a block?",
        "what_is_not_here": "A per-minute counter per TEMPLATE was built, measured and "
                            "removed. It cost 6.20M rows and 80,728,064 bytes on this corpus "
                            "-- 19.4% of the store against 3.7% for the table that shipped -- "
                            "and no measurable ingest time: removing 6.2M of the 7.2M rollup "
                            "rows moved the regression from 6.41% to 6.82%, which is to say it "
                            "did not move it. The ingest cost is the walk over each block's "
                            "rows, not the rows written. Nothing cheaper worked either: the "
                            "busiest 10% of templates are 83% of the rows, and a five-minute "
                            "grain is still 60.5% of them. `block_templates` answers template "
                            "questions at block granularity instead, which is exact for ranges "
                            "holding whole blocks and an estimate for shorter ones -- measured "
                            "median error 43.5% and p90 150.6% on a five-minute window, because "
                            "compaction merges to storage.block_events and a steady-state block "
                            "here spans 17.9 hours. bench/alert-rollups/README.md has the method.",
        "date": time.strftime("%Y-%m-%d"),
        "host": host,
        # Kept as a string for published result files that already read it,
        # but built by hostinfo now rather than hand-rolled.
        "machine": host["machine"],
        "build": "cargo build --release, both sides from HEAD with only this change applied "
                 "to one (bench/alert-rollups/build-ab.sh)",
        "binaries": digests,
        "caveat_that_must_appear_beside_any_number_measured_here":
            "Measured on bench/corpus30, which is SYNTHETIC -- see bench/corpus30/README.md. "
            "How much a one-minute bucket aggregates is a direct function of event rate, and "
            "the rate here is the generator's choice: 400,000 records a day is 4.6 a second, "
            "which is the pessimistic end for a rollup. The 'at_10x_the_rate' and "
            "'at_60x_the_rate' figures re-group the same counters at 10 and 60 minutes, which "
            "is the population a deployment 10x and 60x busier produces at one-minute grain. "
            "The machine was running other work throughout; each side was loaded "
            f"{len(runs['base'])} times in blocks of four, base new new base, so neither "
            "side is always the second load of a pair. `block_change_pct` is the statistic "
            "that ordering buys; the best of each side is reported beside it.",
        "corpus": args.corpus,
        "ingest": {
            "gate": "agent CPU per event no more than 2% above the base binary",
            "why_agent_cpu": "The sender is a Python loop over HTTP. It is close enough to the "
                             "agent's own cost that end-to-end wall time would hide part of a "
                             "regression, so the agent's own user+sys CPU is the denominator. "
                             "Wall time is reported beside it.",
            "base": base,
            "new": new,
            "all_runs": runs,
            "block_change_pct": block_changes,
            "block_mean_change_pct": block_mean,
            "resolution_pct": resolution,
            "read_the_resolution_first": "The half-width of a 95% interval on the change, "
                                         "from the block-to-block scatter. An effect smaller "
                                         "than this was not measured, it was missed.",
            "regression_pct": round(regression, 2),
            "wall_regression_pct": round(
                (new["wall_seconds"] / base["wall_seconds"] - 1) * 100, 2),
        },
        "storage": {
            "method": "Copy meta.db, VACUUM, record the size; copy again, DROP the rollup "
                      "tables, VACUUM, record the size. The difference is the pages the "
                      "tables occupy, not an estimate from row counts.",
            "meta_db_with_rollup_bytes": with_rollup,
            "meta_db_without_rollup_bytes": without_rollup,
            "rollup_bytes": with_rollup - without_rollup,
            "stored_block_bytes": blocks,
            "rollup_pct_of_blocks": round(
                100.0 * (with_rollup - without_rollup) / blocks, 2),
            "rows": rows,
            "bytes_per_row": round(
                (with_rollup - without_rollup) / max(1, rows["rollup_1m"]), 1),
        },
        "measured": measured,
    }
    if args.as_secondary:
        with open(args.out) as f:
            whole = json.load(f)
        whole.setdefault("also_measured", {})[args.as_secondary] = {
            k: result[k] for k in ("corpus", "ingest", "storage", "measured")
        }
        result_to_write = whole
    else:
        result_to_write = result
    with open(args.out, "w") as f:
        json.dump(result_to_write, f, indent=1)
        f.write("\n")
    print(json.dumps(result["ingest"], indent=1))
    print(json.dumps(result["storage"], indent=1))
    print(json.dumps(result["measured"], indent=1))
    print(f"wrote {args.out}", file=sys.stderr)


if __name__ == "__main__":
    main()
