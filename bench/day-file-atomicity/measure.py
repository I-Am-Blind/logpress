#!/usr/bin/env python3
"""What making day-file creation atomic costs, and what a decode probe costs.

Two questions.

**One.** A day file is now built under a name no reader looks at and linked
into place whole, rather than created in place and filled in statement by
statement. Creating a day file is rare -- once a day in production, thirty
times over this corpus -- so the question is whether the extra work is
invisible in steady state.

**Two.** `Store::write_block` used to walk every sealed block to prove it
could be read back before the day file was touched. This times three
candidates for putting a check back, over every block of a store built by a
real load: `decode_header` reads the block's directory only, `verify_block`
reads every byte and checks the integrity trailer, and the full walk decodes
every row.

    git diff -- crates/store/src/lib.rs crates/agent/src/main.rs > /tmp/day.patch
    bench/day-file-atomicity/build-ab.sh /tmp/day.patch
    python3 bench/day-file-atomicity/measure.py

One run measures whatever is in target/dayfile-ab/base against whatever is in
target/dayfile-ab/new, and writes it to bench/day-file-atomicity/measured.json.

WHY IT REUSES ANOTHER BENCHMARK'S CORPUS AND CONFIG
-----------------------------------------------------
`bench/data/corpus30` through `bench/alert-rollups/logpress.toml`, unchanged,
so the ingest figures here are comparable with other runs on that corpus.
That corpus is SYNTHETIC; read `bench/corpus30/README.md` before quoting a
number from it. It spans thirty days, so one load creates thirty day files,
which is what makes the first question answerable at all.

WHY A PAIRED DIFFERENCE AND NOT THE BEST RUN
-----------------------------------------------
The machine is shared with other agents and the run-to-run spread on one
binary is far larger than anything measured here. Best-against-best then
reports whichever side happened to get the quietest minute. Only loads close
together in time are compared with each other.

WHY THE ORDER OF THE LOADS IS COUNTERBALANCED
-------------------------------------------------
Running the same side first every round hands it whatever the machine did in
between to the other side, whatever binary that side happens to be. Loads run
four to a block, base new new base, so each side takes each position;
`corpus30.ab_blocks` explains it.

What is left after counterbalancing is scatter, not bias, and it is still
larger than the change this file measures. `ingest.resolution_pct` says how
small an effect the run could have distinguished. Read it before reading the
change: below that figure, "no difference" means "not measured".
"""

import argparse
import hashlib
import importlib.util
import json
import os
import resource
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

CONFIG = os.path.join(ROOT, "bench", "alert-rollups", "logpress.toml")


def load_once(binary, corpus, data, port):
    """One full load, reporting wall time and the agent's own CPU seconds.

    The agent's CPU is the honest denominator: the sender is a Python loop and
    would hide a change if it were the bottleneck.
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
        "day_files": int(result["stats"]["day_files"]),
    }


def spread(runs):
    """Best, worst and the gap between them, so a reader sees the noise."""
    values = sorted(r["agent_ns_per_event"] for r in runs)
    return {
        "best_ns_per_event": values[0],
        "worst_ns_per_event": values[-1],
        "spread_pct": round((values[-1] / values[0] - 1) * 100, 2),
    }


def ignored_test(name, prefix, env_extra=None):
    """Run one `#[ignore]`d measurement in crates/agent and read its line back."""
    env = dict(os.environ)
    env["PATH"] = os.path.expanduser("~/.cargo/bin") + os.pathsep + env.get("PATH", "")
    env.update(env_extra or {})
    p = subprocess.run(
        ["cargo", "test", "--release", "-p", "logpress-agent", "--bin", "logpress",
         "--", "--ignored", "--nocapture", name],
        cwd=ROOT, env=env, capture_output=True, text=True, check=False)
    for line in p.stdout.splitlines():
        if line.startswith(prefix + " "):
            return json.loads(line[len(prefix) + 1:])
    sys.exit(f"{name} printed nothing:\n{p.stdout[-3000:]}\n{p.stderr[-3000:]}")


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
    ap.add_argument("--base", default=os.path.join(ROOT, "target", "dayfile-ab", "base",
                                                   "logpress"))
    ap.add_argument("--new", default=os.path.join(ROOT, "target", "dayfile-ab", "new",
                                                  "logpress"))
    ap.add_argument("--blocks", type=int, default=3,
                    help="blocks of four loads. Two is the fewest that reports a "
                         "resolution; three is about twenty minutes on corpus30.")
    ap.add_argument("--port", type=int, default=19951)
    ap.add_argument("--out", default=os.path.join(os.path.dirname(os.path.abspath(__file__)),
                                                  "measured.json"))
    args = ap.parse_args()

    binaries = {"base": args.base, "new": args.new}
    for path in binaries.values():
        if not os.path.exists(path):
            sys.exit(f"{path} is missing; run bench/day-file-atomicity/build-ab.sh first")
    digests = {side: sha256(path) for side, path in binaries.items()}
    if digests["base"] == digests["new"]:
        sys.exit("the two binaries are byte-identical; there is nothing to compare")

    # A store per binary, so the store a probe is later pointed at was built
    # by a known binary -- not what the sides are told apart by.
    stores = {side: os.path.join(ROOT, "bench", "data", f"dayfile-ab-{side}")
              for side in binaries}
    runs = {"base": [], "new": []}
    port = args.port
    # Four loads to a block, base new new base, so neither side is always the
    # one that runs second. corpus30.ab_blocks says why that matters.
    for block, sides in enumerate(corpus30.ab_blocks(args.blocks)):
        for step, side in enumerate(sides):
            print(f"block {block + 1} load {step + 1}: {side}", file=sys.stderr, flush=True)
            runs[side].append(load_once(binaries[side], args.corpus, stores[side], port))
            port += 1

    base_ns = [r["agent_ns_per_event"] for r in runs["base"]]
    new_ns = [r["agent_ns_per_event"] for r in runs["new"]]
    pairs = [round((new_ns[i] / base_ns[i] - 1) * 100, 2) for i in range(len(base_ns))]
    changes = corpus30.ab_change_pct(runs)
    resolution = corpus30.ab_resolution_pct(changes)
    medians = {"base": statistics.median(base_ns), "new": statistics.median(new_ns)}
    best = {side: min(runs[side], key=lambda r: r["agent_cpu_seconds"]) for side in runs}

    print("timing day-file creation", file=sys.stderr, flush=True)
    creation = ignored_test("what_creating_a_day_file_costs", "DAY_FILE_CREATION")
    print("timing the decode probes", file=sys.stderr, flush=True)
    probe = ignored_test("what_a_decode_probe_would_cost", "DECODE_PROBE",
                         {"LOGPRESS_PROBE_STORE": stores["new"]})

    host = hostinfo.host()
    measured = {
        "date": time.strftime("%Y-%m-%d"),
        "host": host,
        # Kept as a string for published result files that already read it,
        # but built by hostinfo now rather than hand-rolled.
        "machine": host["machine"],
        "binaries": digests,
        "corpus": args.corpus,
        "ingest": {
            "method": "Four loads to a block, base new new base, so neither side is "
                      "always the second load of a pair. `block_change_pct` is the mean "
                      "of a block's two new loads against the mean of its two base "
                      "loads, one figure per block; `change_pct` is their mean. Nothing "
                      "in one block is compared with anything in another.",
            "runs": runs,
            "best": best,
            "block_change_pct": changes,
            "change_pct": round(statistics.mean(changes), 2) if changes else None,
            "resolution_pct": resolution,
            "read_the_resolution_first": "The half-width of a 95% interval on the change, "
                                         "from the block-to-block scatter. An effect "
                                         "smaller than this was not measured, it was "
                                         "missed.",
            "medians_ns_per_event": medians,
            "median_change_pct": round((medians["new"] / medians["base"] - 1) * 100, 2),
            "pair_change_pct": pairs,
            "median_pair_change_pct": round(statistics.median(pairs), 2),
            "best_against_best_pct": round(
                (best["new"]["agent_ns_per_event"] / best["base"]["agent_ns_per_event"] - 1)
                * 100, 2),
            "why_best_against_best_is_last": "It reports whichever side got the quietest "
                                             "minute. It is here because it was published "
                                             "before, not because it should be read.",
            "spread": {side: spread(runs[side]) for side in runs},
        },
        "creation": creation,
        "probe": probe,
    }
    with open(args.out, "w") as f:
        json.dump(measured, f, indent=1)
    print(json.dumps({k: measured["ingest"][k] for k in
                      ("block_change_pct", "change_pct", "resolution_pct")}, indent=1))
    print(json.dumps({"creation": creation, "probe": probe}, indent=1))


main()
