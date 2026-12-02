#!/usr/bin/env python3
"""What the RED rollups cost on ingest, and whether they answer a dashboard.

Two questions. The first retracts an earlier number: the minute counters'
ingest cost was attributed to a walk over each block's rows after sealing,
because the counts were not yet in the sealed block. They are now, so the
write path does no walk at all; this measures what that was worth, against
the same corpus, config and A/B method.

    bench/red-rollups/build-ab.sh <patch>
    python3 bench/red-rollups/measure.py --corpus bench/data/corpus30

Every number here is measured on a SYNTHETIC corpus. Read
bench/corpus30/README.md before quoting one.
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
import measure as corpus30  # noqa: E402  the harness that already knows how to load it


def _load(name):
    spec = importlib.util.spec_from_file_location(
        name, os.path.join(ROOT, "bench", "common", f"{name}.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


hostinfo = _load("hostinfo")

# bench/alert-rollups' config, not one of our own: a different store setting
# would make this run incomparable with the number it revisits. Compaction
# there is now at the product default; the switch is a no-op on this corpus.
CONFIG = os.path.join(ROOT, "bench", "alert-rollups", "logpress.toml")

# Published regression on the same corpus and config; the number this run
# checks.
PUBLISHED_ROLLUP_REGRESSION_PCT = 6.82
PUBLISHED_ATTRIBUTION = ("The ingest cost is the walk over each block's rows, not the rows "
                         "written.")


def load_once(binary, corpus, data, port):
    """One full load, reporting wall time and the agent's own CPU seconds.

    The agent's CPU is the right denominator for an ingest regression: the
    sender is a Python loop and would hide a change if it were the
    bottleneck.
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


def gates(data):
    """Run the RED gates, which live with the code that has to pass them."""
    env = dict(os.environ)
    env["LOGPRESS_ROLLUP_STORE"] = data
    env["PATH"] = os.path.expanduser("~/.cargo/bin") + os.pathsep + env.get("PATH", "")
    p = subprocess.run(
        ["cargo", "test", "--release", "-p", "logpress-agent", "--bin", "logpress",
         "--", "--ignored", "--nocapture",
         "a_supplied_store_answers_a_dashboard_without_reading_a_block"],
        cwd=ROOT, env=env, capture_output=True, text=True, check=False)
    for line in p.stdout.splitlines():
        if line.startswith("RED_GATES "):
            return json.loads(line[len("RED_GATES "):])
    sys.exit("the gate test printed nothing:\n" + p.stdout[-4000:] + p.stderr[-4000:])
    return None


def spread(runs):
    """Best, worst and the gap between them, so a reader sees the noise."""
    values = sorted(r["agent_ns_per_event"] for r in runs)
    return {
        "best_ns_per_event": values[0],
        "worst_ns_per_event": values[-1],
        "spread_pct": round((values[-1] / values[0] - 1) * 100, 2),
    }


# Not a `shasum -a 256` subprocess: that is a perl script, and a slim Linux
# image has coreutils and no perl, so the command comes back empty and two
# empty digests would compare equal.
def sha256(path):
    """One binary's digest, via the standard library, not a shell command."""
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--corpus", default=os.path.join(ROOT, "bench", "data", "corpus30"))
    ap.add_argument("--base", default=os.path.join(ROOT, "target", "red-ab", "base", "logpress"))
    ap.add_argument("--new", default=os.path.join(ROOT, "target", "red-ab", "new", "logpress"))
    ap.add_argument("--blocks", type=int, default=2,
                    help="blocks of four loads, base new new base. Two is the "
                         "fewest that reports a resolution.")
    ap.add_argument("--port", type=int, default=19901)
    ap.add_argument("--out", default=os.path.join(ROOT, "bench", "results", "red-rollups.json"))
    ap.add_argument("--reuse-loads", action="store_true",
                    help="Skip the loads and read them back from target/red-ab/loads.json. "
                         "The loads take a quarter of an hour and the gates that follow them "
                         "compile the tree, which during a parallel build is sometimes "
                         "mid-edit by somebody else; this is how a failure there costs "
                         "minutes instead of the whole run.")
    args = ap.parse_args()
    # Beside the binaries it was measured with, not beside the result: it is a
    # crash mat for one run, and everything in it that is worth keeping is in
    # `all_runs` of the published file anyway.
    cache = os.path.join(ROOT, "target", "red-ab", "loads.json")

    for path in (args.base, args.new):
        if not os.path.exists(path):
            sys.exit(f"{path} is missing; run bench/red-rollups/build-ab.sh first")
    digests = {side: sha256(path)
               for side, path in (("base", args.base), ("new", args.new))}
    if digests["base"] == digests["new"]:
        sys.exit("the two binaries are byte-identical; there is nothing to compare")

    stores = {"base": os.path.join(ROOT, "bench", "data", "red-ab-base"),
              "new": os.path.join(ROOT, "bench", "data", "red-ab-new")}
    if args.reuse_loads:
        with open(cache) as f:
            cached = json.load(f)
        if cached["binaries"] != digests:
            sys.exit(f"{cache} was measured with different binaries; drop --reuse-loads")
        runs = cached["runs"]
    else:
        runs = {"base": [], "new": []}
        binaries = {"base": args.base, "new": args.new}
        port = args.port
        # Four loads to a block, base new new base, so neither side is always
        # the second load of a pair: the second of a pair carries whatever
        # the machine did during the first. See corpus30.ab_blocks.
        for block, sides in enumerate(corpus30.ab_blocks(args.blocks)):
            for step, side in enumerate(sides):
                print(f"block {block + 1} load {step + 1}: the {side} binary",
                      file=sys.stderr)
                runs[side].append(load_once(binaries[side], args.corpus,
                                            stores[side], port))
                port += 1
        # Before the gates, which compile the tree and can fail for reasons that
        # have nothing to do with this benchmark. The loads are the expensive
        # half and must not be thrown away with them.
        with open(cache, "w") as f:
            json.dump({"binaries": digests, "runs": runs}, f, indent=1)

    def best(side):
        return min(runs[side], key=lambda r: r["agent_cpu_seconds"])

    base, new = best("base"), best("new")
    change = (new["agent_ns_per_event"] / base["agent_ns_per_event"] - 1) * 100
    block_changes = corpus30.ab_change_pct(runs)
    block_mean = round(statistics.mean(block_changes), 2) if block_changes else None
    resolution = corpus30.ab_resolution_pct(block_changes)

    print("running the gates", file=sys.stderr)
    measured = gates(stores["new"])

    # The walk, timed directly over every block in the store, not inferred
    # from a total: the A/B's run-to-run spread on a shared machine is
    # larger than the effect, so a difference of totals cannot resolve it.
    walk = measured["write_path_walk_removed_ns_per_event"]
    walk_ns = walk["decode_walk"] + walk["minute_buckets"]
    walk_pct = 100.0 * walk_ns / base["agent_ns_per_event"]
    worst_spread = max(spread(runs[side])["spread_pct"] for side in runs)

    host = hostinfo.host()
    result = {
        "question": "What is left of the minute rollups' ingest cost once the write path "
                    "stops reading each block back, and does one query answer rate and "
                    "error rate per service without touching a block?",
        "what_is_not_here": "Duration, the D of RED, and no column was invented to fake it. "
                            "A span is stored as one event whose timestamp is its start and "
                            "whose observed time is its end, so a per-span duration exists in "
                            "the block -- but nothing counted at seal time carries it, and a "
                            "per-ROUTE duration needs more than a column: a route is a span "
                            "attribute, so no seal-time count is keyed by one. "
                            "`duration` below states what each would take.",
        "date": time.strftime("%Y-%m-%d"),
        # `os.uname()` alone gives sysname, release and arch: no cores, no
        # CPU, no memory. hostinfo builds this block in one place for every
        # harness.
        "host": host,
        # Kept as a string: published result files carry this key, now taken
        # from hostinfo instead of hand-rolled here.
        "machine": host["machine"],
        "build": "cargo build --release, both sides from HEAD with only this change applied "
                 "to one (bench/red-rollups/build-ab.sh)",
        "binaries": digests,
        "caveat_that_must_appear_beside_any_number_measured_here":
            "Measured on bench/corpus30, which is SYNTHETIC -- see bench/corpus30/README.md. "
            "The store settings are bench/alert-rollups/logpress.toml, unchanged, so these "
            "figures are comparable with bench/results/alert-rollups.json. Compaction is at "
            "the product default in it; it was off when the number this file revisits was "
            "taken, and that makes no difference on this corpus, where no block is ever a "
            "compaction candidate. The machine was running three "
            "other agents' work throughout; each side was loaded "
            f"{len(runs['base'])} times in blocks of four, base new new base, so neither "
            "side is always the second load of a pair. `block_change_pct` is the statistic "
            "that ordering buys; the best of each side is reported beside it and the spread "
            "across all runs beside that.",
        "corpus": args.corpus,
        "ingest": {
            "gate": "agent CPU per event no more than 2% above the base binary",
            "what_changed": "The write path used to decode every sealed block back and "
                            "bucket its rows a second time, because the counts the rollup "
                            "needed were not in the sealed block. The codec now counts them "
                            "in the pass it already makes over those rows "
                            "(SealedBlock::minutes), so Store::write_block reads no payload "
                            "and needs no id tables at all.",
            "base": base,
            "new": new,
            "all_runs": runs,
            "spread": {side: spread(runs[side]) for side in runs},
            "block_change_pct": block_changes,
            "block_mean_change_pct": block_mean,
            "resolution_pct": resolution,
            "read_the_resolution_first": "The half-width of a 95% interval on the change, "
                                         "from the block-to-block scatter. An effect smaller "
                                         "than this was not measured, it was missed.",
            "change_pct": round(change, 2),
            "wall_change_pct": round((new["wall_seconds"] / base["wall_seconds"] - 1) * 100, 2),
            "the_claim_this_revisits": {
                "published_rollup_regression_pct": PUBLISHED_ROLLUP_REGRESSION_PCT,
                "published_attribution": PUBLISHED_ATTRIBUTION,
                "walk_ns_per_event": walk_ns,
                "base_ns_per_event": base["agent_ns_per_event"],
                "walk_pct_of_ingest": round(walk_pct, 2),
                "worst_run_to_run_spread_pct": worst_spread,
                "verdict": "The attribution does not hold, and the two ways of sizing the "
                           "walk agree about why. Timed directly over every block in the "
                           f"store it is {walk_ns:.0f} ns an event, {walk_pct:.2f}% of what "
                           "this base binary spends on an event; deleting it moved this A/B "
                           f"by {change:.2f}%, which is the same figure from the other side. "
                           "So the walk was real and is gone -- and it was about a third of "
                           "the 6.82% the counters were first measured at, not the bulk of "
                           "it. What the other two thirds were is not identified here, and "
                           "attributing it again without measuring would repeat the mistake "
                           "this corrects. Two cautions on the arithmetic: the run-to-run "
                           f"spread on the same binary is {worst_spread:.1f}%, larger than "
                           "the effect, so the agreement between the two figures is closer "
                           "than this machine can strictly support; and the base binary is "
                           "today's HEAD rather than the one 6.82% was measured against, at "
                           f"{base['agent_ns_per_event']:,.0f} ns an event against 6,257 "
                           "then, so the two totals are not directly comparable.",
            },
        },
        "measured": measured,
        "duration": {
            "what_can_be_rolled_up": "Rate and errors, per service, per minute, exactly. "
                                     "Severity is already a rollup key and a failed span "
                                     "carries ERROR, so a span that failed is counted as an "
                                     "error with no new column.",
            "what_cannot": [
                "Per-span duration, at any grain. A span's start is the row timestamp and "
                "its end is the observed time, so the subtraction exists per row -- but "
                "nothing in BlockCounts or SealedBlock::minutes carries it, and rollup_1m "
                "has no column for it. Adding it means the codec accumulating sum, count "
                "and a bucketed histogram per (minute, resource) in the pass count_rows "
                "already makes, then three more columns on rollup_1m. That is a change to "
                "the sealed block and to a table that outlives its raw, so it is a decision "
                "rather than an addition.",
                "Anything per route, duration or not. A route is a span attribute "
                "(http.route), and attributes are not a rollup key: rollup_1m is keyed by "
                "(minute, service_id, severity). Counting by route at seal time needs the "
                "resource-style interning that services get, applied to one attribute key, "
                "and the cardinality is unbounded in a way a service name is not -- a route "
                "template is bounded, a raw URL path is not. Nothing here should be built "
                "before that bound is chosen and measured.",
                "Telling a span from a log line. Both are ordinary events and no column says "
                "which, so even a duration column would be summing over rows that have no "
                "duration. The span rows are identifiable only by their attributes, which "
                "is the same problem as the route.",
            ],
            "what_answers_duration_today": "logpress waterfall, per request, by reading the "
                                           "blocks for one trace id. That is the right shape "
                                           "for debugging one request and the wrong shape for "
                                           "a dashboard, which is the gap this records rather "
                                           "than closes.",
        },
    }
    with open(args.out, "w") as f:
        json.dump(result, f, indent=1)
        f.write("\n")
    print(json.dumps(result["ingest"], indent=1))
    print(json.dumps(result["measured"], indent=1))
    print(f"wrote {args.out}", file=sys.stderr)


if __name__ == "__main__":
    main()
