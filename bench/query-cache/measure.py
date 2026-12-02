#!/usr/bin/env python3
"""What does keeping a sealed block's answer buy, and what does it cost?

Three questions, and the third decides whether the design is right, not
just fast.

  1. Repeat latency: the same question asked twice. The easy half; an
     exact-match cache would do it.
  2. Is the answer the same? Byte for byte on the rendered rows, cold
     against warm, over every shape. A shape that fails this reports
     `identical: false`, not a speedup.
  3. A window that moves: a dashboard asking for "the last N" on a timer
     never asks the same question twice, since the range shifts on every
     call. logpress keys on block ids, not a time range, so a shifted
     window over the same sealed blocks is a hit by construction. This
     measures the hit rate across a window that moves by a non-multiple
     of a block on every step.

Also recorded: the cost a cache adds to a cold query, and the shapes it
does not help.

    python3 bench/query-cache/measure.py --out bench/results/query-cache.json
"""

import argparse
import importlib.util
import json
import os
import shutil
import statistics
import subprocess
import sys
import time
import contextlib

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BIN = os.path.join(ROOT, "target", "release", "logpress")


def _load(name):
    spec = importlib.util.spec_from_file_location(
        name, os.path.join(ROOT, "bench", "common", f"{name}.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


hostinfo = _load("hostinfo")
scratch = _load("scratch")

# The whole corpus, so a shape's own predicate decides what it reads.
SINCE = "2000-01-01T00:00:00Z"

# One hour, aligned to the epoch. A histogram whose `--since` does not
# fall on a bucket boundary is not cached; see `crates/query/src/cache.rs`.
HOUR = "1h"


def clean_env(**extra):
    """No inherited LOGPRESS_* setting may reach a measured process.

    The same rule `crates/agent/tests/common/mod.rs` enforces, for the same
    reason: a contributor with one exported would measure a different store
    than the one described here and have no way to know.
    """
    env = {k: v for k, v in os.environ.items() if not k.startswith("LOGPRESS_")}
    env["LOGPRESS_LOG"] = "error"
    env.update(extra)
    return env


def query(data, args, cache=True):
    """One query. Returns (stdout, QUERYSTATS dict)."""
    env = clean_env(LOGPRESS_QUERY_STATS_JSON="1")
    if not cache:
        env["LOGPRESS_QUERY_CACHE"] = "0"
    # UTF-8 explicitly, and `split("\n")` below, not `splitlines()`: a body
    # carrying `\u0085` or `\u2028` is a line `splitlines()` would split in
    # two, reporting a corrupt answer the store never gave.
    t = time.perf_counter()
    p = subprocess.run([BIN, "--data", data, "query"] + args,
                       capture_output=True, text=True, env=env,
                       encoding="utf-8", errors="strict", check=False)
    wall = (time.perf_counter() - t) * 1000
    if p.returncode != 0:
        sys.exit(f"query {args} failed: {p.stderr[:500]}")
    line = next((l for l in p.stderr.split("\n") if l.startswith("QUERYSTATS ")), None)
    if line is None:
        sys.exit("no QUERYSTATS line; is this binary current?")
    st = json.loads(line[len("QUERYSTATS "):])
    st["wall_ms"] = wall
    return p.stdout, st


def repeat(data, args, n, cache=True):
    """`n` runs, medians of every statistic. Median rather than mean: the first
    run pays page-cache misses no later run does."""
    outs, stats = [], []
    for _ in range(n):
        o, s = query(data, args, cache=cache)
        outs.append(o)
        stats.append(s)
    med = {}
    for k in stats[0]:
        vals = [s[k] for s in stats if s[k] is not None]
        med[k] = round(statistics.median(vals), 3) if vals else None
    return outs, med


def drop_cache(data):
    shutil.rmtree(os.path.join(data, "query-cache"), ignore_errors=True)


def cache_bytes(data):
    d = os.path.join(data, "query-cache")
    if not os.path.isdir(d):
        return 0
    return sum(os.path.getsize(os.path.join(d, f)) for f in os.listdir(d))


SHAPES = {
    "window_tail_100_desc": {
        "asks": "the newest 100 rows; what a log UI opens with",
        "args": ["--since", SINCE, "--order", "desc", "--limit", "100", "--json"],
    },
    "severity_floor_error": {
        "asks": "every ERROR-or-worse row, first page",
        "args": ["--since", SINCE, "--min-severity", "17", "--limit", "100", "--json"],
    },
    "substring_case_sensitive": {
        "asks": "rows whose body contains a literal string; the 131x shape",
        "args": ["--since", SINCE, "--contains", "timeout", "--limit", "100", "--json"],
    },
    "substring_no_match": {
        "asks": "the same, matching nothing, which cannot short-circuit",
        "args": ["--since", SINCE, "--contains", "zzz-no-such-token",
                 "--limit", "100", "--json"],
    },
    "histogram_1h_filtered": {
        "asks": "a count per hour of rows containing a needle. The minute "
                "counters cannot answer this one, so it is a real scan",
        "args": ["--since", SINCE, "--contains", "timeout", "--histogram", HOUR,
                 "--limit", "0", "--json"],
    },
    "group_by_severity": {
        "asks": "row count per severity over the whole store",
        "args": ["--since", SINCE, "--group-by", "severity", "--limit", "0", "--json"],
    },
    "group_by_service": {
        "asks": "row count per service; the group key is a name, not a global id",
        "args": ["--since", SINCE, "--group-by", "service", "--limit", "0", "--json"],
    },
    "group_by_template": {
        "asks": "row count per mined template; the one axis whose labels still "
                "need the template table on a full hit",
        "args": ["--since", SINCE, "--group-by", "template", "--limit", "0", "--json"],
    },
}


def rows_of(stdout):
    """The answer, with the diagnostics taken out.

    `_summary` carries `elapsed_ms` and `blocks_decoded`, which describe the
    work rather than the answer and are expected to differ between a hit and a
    cold run. Everything else in it is the answer and is compared.
    """
    rows, summary = [], None
    for line in stdout.split("\n"):
        if not line.strip():
            continue
        v = json.loads(line)
        if "_summary" in v:
            summary = dict(v["_summary"])
            for k in ("elapsed_ms", "first_result_ms", "scanned",
                      "blocks_decoded", "blocks_from_cache", "blocks_pruned"):
                summary.pop(k, None)
        else:
            rows.append(line)
    return rows, summary


def measure_shapes(data, runs):
    out = {}
    for name, shape in SHAPES.items():
        drop_cache(data)
        cold_outs, cold = repeat(data, shape["args"], runs, cache=False)
        # What the first ask of a question costs with the cache on and empty:
        # the price of every entry nothing ever reads again. The cache is
        # dropped before each run, or only the first would be a first ask.
        fills = []
        for _ in range(runs):
            drop_cache(data)
            _, f = query(data, shape["args"])
            fills.append(f["elapsed_ms"])
        warm_outs, warm = repeat(data, shape["args"], runs)

        cold_rows, cold_sum = rows_of(cold_outs[0])
        warm_rows, warm_sum = rows_of(warm_outs[0])
        identical = cold_rows == warm_rows and cold_sum == warm_sum
        out[name] = {
            "asks": shape["asks"],
            "identical": identical,
            "rows": len(cold_rows),
            "cold_ms": cold["elapsed_ms"],
            "warm_ms": warm["elapsed_ms"],
            "speedup": round(cold["elapsed_ms"] / warm["elapsed_ms"], 1)
            if warm["elapsed_ms"] else None,
            "cold_wall_ms": round(cold["wall_ms"], 1),
            "warm_wall_ms": round(warm["wall_ms"], 1),
            "blocks_decoded_cold": cold["blocks_decoded"],
            "blocks_decoded_warm": warm["blocks_decoded"],
            "blocks_from_cache_warm": warm["blocks_from_cache"],
            "bytes_decoded_cold": cold["bytes_decoded"],
            "bytes_decoded_warm": warm["bytes_decoded"],
            # What filling the cache cost over running cold, on the very first
            # ask. The price of every entry that is never read again.
            "first_ask_ms": round(statistics.median(fills), 1),
            "first_ask_overhead_ms": round(
                statistics.median(fills) - cold["elapsed_ms"], 1),
            "cache_bytes_after": cache_bytes(data),
        }
        if not identical:
            out[name]["disagreement"] = {
                "cold_rows": len(cold_rows), "warm_rows": len(warm_rows),
                "cold_summary": cold_sum, "warm_summary": warm_sum,
            }
    return out


def shifting_window(data, span_ns, width_ns, step_ns, steps, extra, label):
    """A window of fixed width, moved by `step_ns` each time.

    The step is not a whole number of blocks: a cache that only hit when
    the window landed on a block boundary would be measuring its own test
    harness.
    """
    drop_cache(data)
    lo0 = span_ns[0]
    seen = []
    for i in range(steps):
        since = lo0 + i * step_ns
        until = since + width_ns
        args = ["--since", iso(since), "--until", iso(until)] + extra
        _, st = query(data, args)
        served = st["blocks_from_cache"]
        read = st["blocks_decoded"]
        seen.append({"step": i, "from_cache": served, "decoded": read})
    # The first pass is all misses by construction; the hit rate that matters
    # is the steady state after the window has been round once.
    warm = seen[1:]
    served = sum(s["from_cache"] for s in warm)
    read = sum(s["decoded"] for s in warm)
    return {
        "label": label,
        "width_s": width_ns / 1e9,
        "step_s": step_ns / 1e9,
        "steps": steps,
        "blocks_served_from_cache": served,
        "blocks_read": read,
        "hit_rate": round(served / (served + read), 4) if served + read else None,
        "per_step": seen,
    }


def iso(ns):
    import datetime
    t = datetime.datetime.fromtimestamp(ns / 1e9, datetime.timezone.utc)
    return t.strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"


def span_of(data):
    """The store's first and last event timestamp, read from the day files."""
    import glob
    import sqlite3
    lo, hi = None, None
    for f in sorted(glob.glob(os.path.join(data, "logs-*.db"))):
        c = sqlite3.connect("file:" + f + "?mode=ro", uri=True)
        a, b = c.execute("SELECT min(ts_min), max(ts_max) FROM blocks").fetchone()
        c.close()
        lo = a if lo is None else min(lo, a)
        hi = b if hi is None else max(hi, b)
    return lo, hi


def block_count(data):
    import glob
    import sqlite3
    n = 0
    for f in sorted(glob.glob(os.path.join(data, "logs-*.db"))):
        c = sqlite3.connect("file:" + f + "?mode=ro", uri=True)
        n += c.execute("SELECT count(*) FROM blocks").fetchone()[0]
        c.close()
    return n


def build_dashboard_store(data, events, block_events):
    """A store with many small blocks, so a moving window covers many of them.

    The thirty-day corpus in `bench/data` seals a block roughly every
    twenty hours, so any dashboard-sized window lands inside one or two
    blocks: a useless test of overlap. This one seals every `block_events`
    records so the window has something to overlap.
    """
    shutil.rmtree(data, ignore_errors=True)
    # Not /tmp: on systemd >= 256 and any host with `tmpfs /tmp` in fstab,
    # that is RAM, which would time both the write and the ingest against
    # memory instead of disk.
    src = os.path.join(scratch.scratch("query-cache-corpus"), "corpus.log")
    with open(src, "w") as f:
        for i in range(events):
            sev = ["INFO", "INFO", "WARN", "ERROR", "DEBUG"][i % 5]
            f.write(f"{sev} svc.api [req-{i:08x}] handled request {i} "
                    f"for tenant {i % 37} in {i % 211}ms\n")
    p = subprocess.run([BIN, "--data", data, "ingest-file", src],
                       capture_output=True, text=True,
                       env=clean_env(LOGPRESS_BLOCK_EVENTS=str(block_events)), check=False)
    if p.returncode != 0:
        sys.exit(f"ingest-file failed: {p.stderr[:500]}")


def not_improved(data, rollup_store, runs):
    """Shapes the cache is expected to leave exactly where they were.

    A benchmark that only measures what improved is an advertisement. Each of
    these is a deliberate refusal or an existing fast path, and each is measured
    so that a change which quietly started caching one of them shows up here as
    a speedup that should not exist.
    """
    out = {}

    # `logpress count` answers from the minute counters and never enters the
    # block scan, so there is nothing here for a block cache to save. Measured
    # on the freshly built store, because the thirty-day fixture predates the
    # counters and refuses the question outright.
    cmd = [BIN, "--data", rollup_store, "count", "--since", SINCE]
    cold, warm = [], []
    for env in (clean_env(LOGPRESS_QUERY_CACHE="0"), clean_env()):
        into = cold if env.get("LOGPRESS_QUERY_CACHE") == "0" else warm
        for _ in range(runs):
            t = time.perf_counter()
            p = subprocess.run(cmd, capture_output=True, env=env, check=False)
            into.append((time.perf_counter() - t) * 1000)
        if p.returncode != 0:
            break
    out["count_from_the_minute_counters"] = {
        "why": "`logpress count` reads the rollup and opens no block, so there "
               "is nothing for a block cache to save",
        "cold_wall_ms": round(statistics.median(cold), 2),
        "warm_wall_ms": round(statistics.median(warm), 2) if warm else None,
    }

    # Two shapes the cache refuses by design, measured through the query
    # path so the refusal is observable, not asserted.
    for name, args, why in [
        ("histogram_with_an_unaligned_since",
         ["--since", "2026-07-01T00:00:00.001Z", "--contains", "timeout",
          "--histogram", "1m", "--limit", "0", "--json"],
         "counts are stored on the absolute bucket grid, and a `--since` that "
         "is not a whole number of buckets from the epoch cannot be re-gridded "
         "exactly, so nothing is stored"),
        ("export_sized_page",
         ["--since", SINCE, "--contains", "timeout", "--limit", "50000", "--json"],
         "a page above --limit 10000 is an export asked once, and would fill "
         "the cache with an entry per block that nothing reads twice"),
    ]:
        drop_cache(data)
        _, first = query(data, args)
        _, second = query(data, args)
        out[name] = {
            "why": why,
            "first_ms": first["elapsed_ms"],
            "second_ms": second["elapsed_ms"],
            "blocks_cached": second["blocks_cached"],
            "blocks_from_cache": second["blocks_from_cache"],
        }
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--store", default=os.path.join(ROOT, "bench", "data", "corpus30-store"))
    ap.add_argument("--work", default=None,
                    help="where the copied store and the dashboard store go; "
                         "default is bench/out/scratch, which is checked for "
                         "being a real filesystem")
    ap.add_argument("--runs", type=int, default=5)
    ap.add_argument("--out", default=None)
    a = ap.parse_args()

    if not os.path.exists(BIN):
        sys.exit("build the release binary first: cargo build --release")

    # Every store this harness builds and every query it times lives under
    # here, never /tmp: on systemd >= 256, Fedora, Arch and any fstab with
    # it, that is tmpfs, which would time a cold query against the memory
    # the cache is supposed to be saving over. A --work given on the
    # command line gets the same check.
    a.work = a.work or scratch.scratch("query-cache")
    scratch.check(a.work)

    # A copy, so the shared fixture never gains a cache directory or loses one.
    work = os.path.join(a.work, "store")
    shutil.rmtree(a.work, ignore_errors=True)
    os.makedirs(a.work, exist_ok=True)
    shutil.copytree(a.store, work)
    for f in ("lock",):
        with contextlib.suppress(FileNotFoundError):
            os.unlink(os.path.join(work, f))

    stats = json.loads(subprocess.run([BIN, "--data", work, "stats", "--json"],
                                      capture_output=True, text=True,
                                      env=clean_env(), check=False).stdout)

    host = hostinfo.host()
    result = {
        "question": "What does caching a sealed block's answer buy, and what "
                    "does it cost?",
        "corpus": f"{a.store}: {stats['events']} events in {stats['blocks']} "
                  f"blocks over {stats['day_files']} day files",
        # hostinfo supplies cores and memory that `os.uname()` alone does
        # not, so two result files from the same host describe it the same
        # way.
        "host": host,
        "scratch": scratch.describe(),
        # Kept as a string: published result files carry this key, now
        # taken from hostinfo instead of hand-rolled here.
        "hardware": host["machine"],
        "binary": subprocess.run([BIN, "--version"], capture_output=True,
                                 text=True, env=clean_env(), check=False).stdout.strip(),
        "runs_per_shape": a.runs,
        "shapes": measure_shapes(work, a.runs),
    }

    # The moving window, on a store whose blocks are small enough for a window
    # to cover many of them.
    dash = os.path.join(a.work, "dashboard")
    build_dashboard_store(dash, 200_000, 2_000)
    lo, hi = span_of(dash)
    result["dashboard_store"] = {
        "events": 200_000,
        "blocks": block_count(dash),
        "span_s": round((hi - lo) / 1e9, 3),
    }
    width = int((hi - lo) * 0.30)
    step = int(width * 0.12)
    result["shifting_window"] = [
        shifting_window(dash, (lo, hi), width, step, 16,
                        ["--group-by", "severity", "--limit", "0", "--json"],
                        "count per severity over a window that moves"),
        shifting_window(dash, (lo, hi), width, step, 16,
                        ["--order", "desc", "--limit", "100", "--json"],
                        "the newest 100 rows of a window that moves"),
    ]
    # The same with no upper bound, which is what a dashboard actually asks:
    # `--until` defaults to now and no sealed block reaches past it, so only
    # the lower edge can cut a block.
    result["shifting_window_open_ended"] = [
        shifting_window(dash, (lo, hi), (hi - lo), step, 16,
                        ["--group-by", "severity", "--limit", "0", "--json"],
                        "count per severity from a lower bound that moves"),
        shifting_window(dash, (lo, hi), (hi - lo), step, 16,
                        ["--order", "desc", "--limit", "100", "--json"],
                        "the newest 100 rows from a lower bound that moves"),
    ]

    result["does_not_improve"] = not_improved(work, dash, a.runs)

    # What the whole shape list costs to keep, in one cache, not the
    # one-shape-at-a-time caches the timings above use.
    drop_cache(work)
    for shape in SHAPES.values():
        query(work, shape["args"])
    result["cache_bytes"] = {
        "corpus30_every_shape_in_one_cache": cache_bytes(work),
        "corpus30_stored_bytes": stats["stored_bytes"],
        "dashboard_after_every_window": cache_bytes(dash),
    }

    speedups = [v["speedup"] for v in result["shapes"].values()]
    same = all(v["identical"] for v in result["shapes"].values())
    moving = result["shifting_window"] + result["shifting_window_open_ended"]
    result["headline"] = (
        f"Repeat latency falls {min(speedups)}-{max(speedups)}x over "
        f"{len(speedups)} shapes on a {stats['blocks']}-block, "
        f"{stats['events'] / 1e6:.1f}M-event store, and "
        + ("every warm answer is byte-identical to a cold one. "
           if same else "NOT every warm answer matches its cold one. ")
        + "Blocks served from cache on a moving window: "
        + ", ".join(f"{w['hit_rate']:.1%} for {w['label']}" for w in moving)
        + "."
    )
    result["what_this_does_not_fix"] = {
        "a_question_asked_once": "A cold query is exactly as slow as it was, and "
            "pays a little more to fill the cache. Nothing here makes a NEW "
            "question faster; that is what the tiered text resolver in "
            "bench/openobserve/LESSONS.md section 5 is for.",
        "a_page_over_a_window_with_both_edges": "Measured at a 0% hit rate. With "
            "--until set inside the data and --order desc, the newest block is the "
            "one the window cuts, and it alone fills the page -- so the scan never "
            "reaches a block whose answer could have been stored. The same query "
            "with no --until, which is what a dashboard sends, hits 100%.",
        "an_unaligned_histogram": "Not cached at all; see does_not_improve.",
        "an_export": "A page above --limit 10000 is not cached; see does_not_improve.",
        "storage": "Nothing here moves a stored byte. Ingest, compression and "
            "compaction are untouched, and the cache is counted apart from the "
            "store in `logpress stats`.",
        "a_store_being_written": "A block still being filled is not visible to a "
            "query at all -- a query reads sealed blocks only -- so there is no "
            "open-block path to cache or to invalidate. A newly sealed block is a "
            "new id, which is a miss, which is computed and stored.",
    }

    text = json.dumps(result, indent=1)
    if a.out:
        with open(a.out, "w") as f:
            f.write(text + "\n")
        print(f"wrote {a.out}")
    else:
        print(text)


if __name__ == "__main__":
    main()
