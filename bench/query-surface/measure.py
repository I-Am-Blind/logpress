#!/usr/bin/env python3
"""What does every query shape the product supports cost, and what did it read?

`bench/query/measure.py` measures seven shapes. This measures the whole
surface, every flag of `query` plus `count`, `rate`, `diff`, `first-seen`,
`facets`, `waterfall`, `detect`, `stats` and `verify`, on two corpora at
once, and prints the pruning counters beside every latency. A query that
is fast because it read almost nothing is a good result, and it has to
be visible as one.

The counters are half the answer. `LOGPRESS_QUERY_STATS_JSON=1` gives
`blocks_total`, `blocks_decoded`, `blocks_pruned_bloom`,
`blocks_pruned_service`, `blocks_pruned_severity`, `events_scanned`,
`events_matched`, `bytes_decoded` and the decode phases. `blocks_total`
means "blocks the scan reached": all three prunes are already subtracted
from it, so `blocks_total + pruned` is the number of blocks the time
range let through.

Two corpora, always both: one synthetic (bench/corpus30) and one real
(Loghub Spark). bench/corpus30/README.md says why the synthetic one must
never be quoted alone: its selectivity is an artifact of its generator,
and an index's advantage over a scan is a direct function of
selectivity.

Measurement discipline: this machine's throughput wanders over an
afternoon, so shapes are interleaved, not run one to completion at a
time, and the order reverses on alternate rounds so no shape keeps the
same position. The statistic is the median of the rounds, with the
spread published beside it. The run computes its own resolution from a
control shape repeated in every round and a pure-CPU control that
touches no store at all; no resolution is carried in from another run.
An effect smaller than the resolution is reported as "smaller than this
harness can see", never as "no change".

Cold by default, and warm said separately: every measured process runs
with LOGPRESS_QUERY_CACHE=0, so a latency here is the cost of answering
the query. Each shape is then run again with the cache on and reported
as `wall_ms_warm` beside `wall_ms_cold`.

Two lists, never one average: every shape declares a `realism`, and the
result file emits `shapes_realistic` and `shapes_synthetic` apart. The
realistic ones are what an operator or a log UI asks: a page of the
newest rows, the errors in a window, a rare needle during an incident, a
trace pivot, a chart with a page under it, a group-by. The synthetic
ones are floors, comparators and miss paths: full_scan prints every row
in the store, severity_floor exists only as the comparator for
severity_absent, and the *_absent probes price an answer that does not
exist. Both belong in the file (a floor is what makes a real latency
legible), and a statistic over the two together describes nobody.

Run: python3 bench/query-surface/measure.py --bin PATH --out bench/results/query-surface.json
"""

import argparse
import datetime
import glob
import hashlib
import importlib.util
import json
import os
import random
import shutil
import sqlite3
import statistics
import subprocess
import sys
import time
import contextlib

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
ALL = "2000-01-01T00:00:00Z"
ABSENT = "zzzz-no-such-string-zzzz"
MINUTE_NS = 60_000_000_000


def _load(name):
    spec = importlib.util.spec_from_file_location(
        name, os.path.join(ROOT, "bench", "common", f"{name}.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


hostinfo = _load("hostinfo")


# Plumbing.


def clean_env(extra=None):
    """No inherited LOGPRESS_* setting may reach a measured process.

    The rule crates/agent/tests/common/mod.rs enforces, for the same reason: a
    contributor with LOGPRESS_BLOCK_EVENTS exported would measure a different
    store than the one described here and have no way to know.
    """
    env = {k: v for k, v in os.environ.items() if not k.startswith("LOGPRESS_")}
    env["LOGPRESS_LOG"] = "error"
    # The counters are half the answer, so every measured process emits them.
    # It costs one line on stderr and nothing else; a subcommand that does not
    # produce them simply does not print it.
    env["LOGPRESS_QUERY_STATS_JSON"] = "1"
    if extra:
        env.update(extra)
    return env


#: Looked up once. `()` means "not looked up yet"; `None` means "this machine
#: has no /usr/bin/time that reports peak RSS", which is fatal the first time a
#: row needs one.
_WRAPPER = ()


def rss_wrapper():
    """`/usr/bin/time` and the flag that makes it report peak RSS, or None."""
    global _WRAPPER
    if _WRAPPER == ():
        _WRAPPER = hostinfo.time_wrapper()
    return _WRAPPER


def drop_query_cache(data):
    """Delete a store's result cache. The same directory
    `bench/query-cache/measure.py` drops, by the same name."""
    shutil.rmtree(os.path.join(data, "query-cache"), ignore_errors=True)


def run_once(binary, data, argv, extra_env=None, with_rss=True, capture_out=True,
             cache=False):
    """One process. Returns wall ms, exit code, stdout, stderr and peak RSS.

    Wrapped in `/usr/bin/time` for the RSS, which is how `--group-by`'s
    unbounded accumulator gets a number, not an adjective. The wrapper
    execs the child, so it costs about a millisecond, and the same
    millisecond is in every row.

    The flag and the unit both depend on the platform; hostinfo picks
    the flag and normalises GNU's kilobytes to BSD's bytes, so a Linux
    figure and a macOS figure are the same unit. A null peak RSS is
    fatal: it would read as "this shape used no memory worth reporting",
    not as "nobody measured".

    Cold by default: `cache=False` sets LOGPRESS_QUERY_CACHE=0 in the
    child, which is what a question nobody has asked before costs. The
    warm figure is measured separately and is real too; it is a lie
    only when labelled as the cold one.
    """
    env = dict(extra_env or {})
    if not cache:
        env["LOGPRESS_QUERY_CACHE"] = "0"
    extra_env = env
    cmd = [binary, "--data", data] + argv
    flavour = None
    if with_rss:
        w = rss_wrapper()
        if w is None:
            sys.exit("no /usr/bin/time that reports peak RSS was found, so the "
                     "peak_rss_bytes_median column would be null for every "
                     "shape.\nOn Debian or Ubuntu: apt install time.")
        cmd = [w[0], w[1]] + cmd
        flavour = w[1]
    t0 = time.perf_counter()
    p = subprocess.run(
        cmd, text=True, env=clean_env(extra_env),
        # A full scan can print millions of lines. Piping them back into
        # this process would measure the harness reading them, not the
        # query; /dev/null is what every other bench in this tree gives a
        # row-producing query.
        stdout=subprocess.PIPE if capture_out else subprocess.DEVNULL,
        stderr=subprocess.PIPE, check=False,
    )
    wall = (time.perf_counter() - t0) * 1000.0
    rss = hostinfo.peak_rss_bytes(p.stderr, flavour) if with_rss else None
    if with_rss and rss is None:
        sys.exit(f"{cmd[0]} {flavour} ran but reported no peak RSS for "
                 f"{' '.join(argv[:3])}.\nThat is how this column silently "
                 f"became nulls on Linux, so the run stops instead of writing "
                 f"one.\nOn Debian or Ubuntu: apt install time.\n"
                 f"stderr:\n{p.stderr[-800:]}")
    return {
        "wall_ms": wall,
        "rc": p.returncode,
        "out": p.stdout or "",
        "err": p.stderr,
        "rss": rss,
    }


def querystats(stderr):
    for line in stderr.splitlines():
        if line.startswith("QUERYSTATS "):
            return json.loads(line[len("QUERYSTATS "):])
    return None


def iso_ns(ns):
    t = datetime.datetime.fromtimestamp(ns // 10**9, datetime.timezone.utc)
    return t.strftime("%Y-%m-%dT%H:%M:%S") + f".{ns % 10**9:09d}Z"


def store_blocks(data):
    out = []
    for name in sorted(glob.glob(os.path.join(data, "logs-*.db"))):
        conn = sqlite3.connect(f"file:{name}?mode=ro", uri=True)
        out += list(conn.execute("SELECT ts_min, ts_max, n_events FROM blocks"))
        conn.close()
    return out


def store_fingerprint(data):
    """Enough of the store to tell whether someone else changed it mid-run.

    Other agents are working on this machine and two of these stores live in
    bench/data/, which nothing stops them from rebuilding. Cheaper than hashing
    400 MB, and it moves if a block does.
    """
    rows = []
    for name in sorted(glob.glob(os.path.join(data, "logs-*.db"))):
        st = os.stat(name)
        rows.append((os.path.basename(name), st.st_size, int(st.st_mtime_ns)))
    return hashlib.sha256(json.dumps(rows).encode()).hexdigest()[:16]


# Contexts.


def probe_store(binary, data, label):
    """Everything a shape needs to be pointed at this particular store.

    Derived, never hardcoded. bench/query/measure.py's needle rule, for the
    reason it gives: a hardcoded needle silently matches nothing on a corpus it
    was not chosen for, and the harness then reports that as a very fast query.
    """
    stats = json.loads(
        run_once(binary, data, ["stats", "--json"], with_rss=False)["out"]
    )
    bs = store_blocks(data)
    lo, hi = min(b[0] for b in bs), max(b[1] for b in bs)
    ctx = {
        "label": label,
        "data": data,
        "events": stats["events"],
        "blocks": stats["blocks"],
        "day_files": stats["day_files"],
        "templates": stats["templates"],
        "stored_bytes": stats["stored_bytes"],
        "trace_coverage": stats["trace_coverage"],
        "first_ns": lo,
        "last_ns": hi,
        "first_iso": iso_ns(lo),
        "last_iso": iso_ns(hi),
        "fingerprint": store_fingerprint(data),
    }
    # Minute-aligned at both ends, which is what histogram_from_rollups
    # requires: the width must be whole minutes, --since must land on one, and
    # --until must not cut one. Without this the counters refuse and the
    # harness would report the fast path as absent when it is only unaligned.
    ctx["hist_since"] = iso_ns((lo // MINUTE_NS) * MINUTE_NS)
    ctx["hist_until"] = iso_ns(((hi // MINUTE_NS) + 1) * MINUTE_NS - 1)
    # A ten-second window from the store's own start, so it stays narrow at any
    # corpus size. Pruning is per block, so this decodes a whole block for a
    # sliver of it.
    ctx["narrow_since"] = iso_ns(lo)
    ctx["narrow_until"] = iso_ns(lo + 10_000_000_000)
    # An hour in the middle, the window a dashboard actually opens.
    mid = lo + (hi - lo) // 2
    ctx["mid_since"] = iso_ns((mid // MINUTE_NS) * MINUTE_NS)
    ctx["mid_until"] = iso_ns((mid // MINUTE_NS) * MINUTE_NS + 3600 * 10**9 - 1)

    # Services, from the per-block resource summaries: also the
    # cross-check on `--service` filtering rows, since facets counts rows
    # by the service that wrote them, so a row-filtering --service must
    # agree with it.
    fac = json.loads(
        run_once(binary, data,
                 ["facets", "--since", ALL, "--until", ctx["last_iso"], "--json"],
                 with_rss=False)["out"]
    )
    ctx["services"] = [(r["name"], r["rows"]) for r in fac["rows"]]
    real = [s for s in ctx["services"] if s[0] != "(no service)"]
    ctx["service_big"] = real[0][0] if real else None
    ctx["service_big_rows"] = real[0][1] if real else 0
    ctx["service_small"] = real[-1][0] if len(real) > 1 else None
    ctx["service_small_rows"] = real[-1][1] if len(real) > 1 else 0

    hosts = json.loads(
        run_once(binary, data,
                 ["facets", "--since", ALL, "--until", ctx["last_iso"],
                  "--field", "host", "--json"], with_rss=False)["out"]
    )
    real_hosts = [r["name"] for r in hosts["rows"] if r["name"] != "(no host)"]
    ctx["hosts"] = real_hosts[:5]
    ctx["host_probe"] = real_hosts[0] if real_hosts else "no-such-host.invalid"
    ctx["host_present"] = bool(real_hosts)

    # Severities, so the prune has something true to be asked about.
    err = run_once(binary, data,
                   ["query", "--since", ALL, "--group-by", "severity", "--limit", "0"],
                   with_rss=False)["err"]
    sev = {}
    for line in err.splitlines():
        if "matched across" in line:
            continue
        parts = line.split()
        if len(parts) >= 2 and parts[0].isdigit() and parts[-1].isalpha():
            sev[parts[-1]] = int(parts[0])
    ctx["severities"] = sev
    order = {"TRACE": 1, "DEBUG": 5, "INFO": 9, "WARN": 13, "ERROR": 17, "FATAL": 21}
    top = max((order.get(k, 0) for k in sev), default=9)
    # One above the highest the store holds: the case the block-level severity
    # prune is for, and the only one where it can prune everything.
    ctx["sev_absent"] = top + 1
    ctx["sev_top"] = top

    # A trace id that is really in the store, and one that is really not.
    tid = None
    out = run_once(binary, data,
                   ["query", "--since", ALL, "--limit", "200", "--json"],
                   with_rss=False)["out"]
    for line in out.splitlines():
        try:
            ev = json.loads(line)
        except ValueError:
            continue
        if ev.get("trace_id"):
            tid = ev["trace_id"]
            break
    ctx["trace_id"] = tid
    ctx["trace_absent"] = "0" * 32

    return ctx


def derive_needles(binary, ctx, verbose):
    """A substring that really is rare in THIS store, and one that really is not.

    Sampled from the store's own rows and then verified by running the
    query, so the recorded occurrence count is the one the measured
    query returns, not a token count that substring matching could
    disagree with.
    """
    out = run_once(binary, ctx["data"],
                   ["query", "--since", ALL, "--limit", "4000", "--json"],
                   with_rss=False)["out"]
    bodies = []
    for line in out.splitlines():
        with contextlib.suppress(ValueError, KeyError):
            bodies.append(json.loads(line)["body"])
    from collections import Counter
    counts = Counter()
    for b in bodies:
        for tok in b.split():
            tok = tok.strip(",;:()[]{}\"'")
            if (len(tok) >= 10 and any(c.isdigit() for c in tok)
                    and any(c.isalpha() for c in tok)):
                counts[tok] += 1
    rare_cands = [t for t, n in counts.most_common() if n == 1]
    common_cands = [t for t, n in counts.most_common(40) if n >= 3][:5]
    rng = random.Random(7)
    rng.shuffle(rare_cands)
    rare_cands = rare_cands[:5]

    def matched(tok):
        r = run_once(binary, ctx["data"],
                     ["query", "--since", ALL, "--contains", tok, "--limit", "100000000"],
                     with_rss=False)
        st = querystats(r["err"])
        return st["events_matched"] if st else 0

    ctx["needle_rare"], ctx["needle_rare_rows"] = None, 0
    for tok in rare_cands:
        n = matched(tok)
        if verbose:
            print(f"    needle candidate {tok[:48]!r} -> {n}", file=sys.stderr)
        if 1 <= n <= 200:
            ctx["needle_rare"], ctx["needle_rare_rows"] = tok, n
            break
    ctx["needle_common"], ctx["needle_common_rows"] = None, 0
    # A word every corpus has plenty of is a fine second selectivity: the point
    # of the row is that --contains costs the same whatever it matches, and
    # showing that needs two very different match counts, not two rare ones.
    for tok in common_cands + ["INFO", "for", "in", "e"]:
        n = matched(tok)
        if verbose:
            print(f"    common candidate {tok[:48]!r} -> {n}", file=sys.stderr)
        if n >= 1000:
            ctx["needle_common"], ctx["needle_common_rows"] = tok, n
            break

    # A template text to look `first-seen` up by, taken from the store's own
    # grouping so it cannot miss.
    err = run_once(binary, ctx["data"],
                   ["query", "--since", ALL, "--group-by", "template", "--limit", "0"],
                   with_rss=False)["err"]
    pat = None
    for line in err.splitlines():
        text = line.split("  ")[-1].strip()
        if (len(text) > 12 and not text[0].isdigit() and text[0] != "("
                and "matched across" not in text and "more groups" not in text):
            words = [w for w in text.split() if w.isalpha() and len(w) > 3]
            if len(words) >= 2:
                pat = " ".join(words[:2])
                break
    ctx["first_seen_pattern"] = pat or "the"
    return ctx


# Which shapes are questions an operator or a log UI actually asks, and
# which are floors, controls and miss-path probes. Both are measured: a
# floor is what makes a real latency legible, and a miss path is the
# honest worst case, but they must not be quoted together, so the result
# file emits two lists and no combined statistic over them.
#
# The per-shape `note` is the reason for each placement: a note that says
# "floor", "control", "comparator" or "the miss path" is synthetic, and a
# note that names a thing a person or a dashboard does is realistic.
REALISTIC = frozenset({
    # paging: what a log UI opens with, and the scroll after it
    "page_oldest_20", "page_newest_20", "page_newest_1000",
    # text search, including the rare needle during an incident
    "contains_rare", "contains_common", "contains_rare_page",
    "contains_common_page",
    # severity: the error hunt, and the wider one
    "severity_error", "severity_warn",
    # windows a dashboard and an investigation put on the store
    "narrow_window_10s", "window_1h_mid",
    # resource predicates that name something the store carries
    "service_busiest", "service_quietest", "host_probe",
    # the identifier pivot, the highest-value shape in the research
    "trace_pivot",
    # charts, and chart-plus-page, which is the request a log UI issues
    "histogram_1m", "histogram_5m", "histogram_1h", "histogram_1d",
    "histogram_1h_page", "histogram_1h_desc_page", "histogram_1h_service",
    "histogram_1h_severity",
    # group-by: "which template, service, host or severity is doing this"
    "group_by_template", "group_by_service", "group_by_host",
    "group_by_severity",
    # the commands an alert rule, a dashboard or an autocomplete shells out to
    "count_buckets", "count_service", "rate", "diff", "first_seen",
    "facets_service", "facets_host", "stats", "waterfall",
    "detect_counters", "detect_paths", "detect_metrics", "verify_1h",
})

SYNTHETIC = frozenset({
    # floors: every row decoded on purpose
    "full_scan", "verify_all",
    # comparators: the same predicate where the prune cannot fire
    "severity_floor", "histogram_30s", "histogram_1h_scan",
    # the bare count, with no predicate: the counter path's own floor
    "count_total",
    # miss paths and refusals: nothing matches, or nothing may be answered fast
    "contains_absent", "severity_absent", "service_absent", "trace_absent",
    "histogram_1h_contains", "histogram_1h_unaligned",
})


def shapes_for(ctx):
    """Every shape, for one store. `kind` says how to read the result.

    query   -- parsed from QUERYSTATS: self-reported elapsed, first result, and
               all the pruning counters.
    cmd     -- process wall time, plus the command's own `stats.elapsed_ms`
               where it reports one. `count`, `rate`, `stats`, `verify` and
               `detect` do not, so those rows are wall time and include the
               ~10 ms of starting a process, which is the honest figure for a
               thing an alert rule shells out to every fifteen seconds.
    """
    d, s = ctx, []
    ["--since", ALL, "--until", d["last_iso"]]

    def q(name, args, note, weight="light", expect=None, env=None):
        s.append({"name": name, "kind": "query", "args": ["query"] + args,
                  "note": note, "weight": weight, "expect": expect, "env": env})

    def c(name, args, note, weight="light"):
        s.append({"name": name, "kind": "cmd", "args": args, "note": note,
                  "weight": weight, "expect": None, "env": None})

    # The floor and the browse case.
    q("full_scan", ["--since", ALL, "--limit", "100000000"],
      "the completion-time floor: every row decoded, rendered and printed.",
      weight="heavy", expect=d["events"])
    q("page_oldest_20", ["--since", ALL, "--order", "asc", "--limit", "20"],
      "the first page. One block answers it, so this is startup plus one decode.")
    q("page_newest_20", ["--since", ALL, "--order", "desc", "--limit", "20"],
      "the browse case every log UI opens with. Recorded as `unsupported` in "
      "bench/results/query-shapes.json because --order did not exist then.")
    q("page_newest_1000", ["--since", ALL, "--order", "desc", "--limit", "1000"],
      "a deeper page of the same, to see whether the newest-first path scales "
      "with the page or with the store.")

    # Text.
    if d["needle_rare"]:
        q("contains_rare", ["--since", ALL, "--contains", d["needle_rare"],
                            "--limit", "100000000"],
          f"a needle derived from this store: {d['needle_rare_rows']} row(s) in "
          f"{d['events']:,}. There is no text index, so this is a full decode.",
          weight="heavy", expect=d["needle_rare_rows"])
    if d["needle_common"]:
        q("contains_common", ["--since", ALL, "--contains", d["needle_common"],
                              "--limit", "100000000"],
          f"the same predicate at {d['needle_common_rows']:,} matches. Paired "
          f"with contains_rare to show the cost does not move with selectivity.",
          weight="heavy", expect=d["needle_common_rows"])
    if d["needle_rare"]:
        q("contains_rare_page", ["--since", ALL, "--contains", d["needle_rare"],
                                 "--limit", "100"],
          "the same needle with a page-sized limit. docs/DEFERRED.md calls this "
          "the rare-needle inversion: --limit short-circuits only when hits are "
          "common, so the rare search an operator runs during an incident is the "
          "slow one.", weight="heavy")
    if d["needle_common"]:
        q("contains_common_page", ["--since", ALL, "--contains", d["needle_common"],
                                   "--limit", "100"],
          "the common substring with the same page-sized limit: the case the "
          "limit can stop early on. The other half of the inversion.")
    q("contains_absent", ["--since", ALL, "--contains", ABSENT,
                          "--limit", "100000000"],
      "50% of the bytes in Grafana's 280 PB telemetry matched nothing. Cannot "
      "short-circuit, so this is the honest worst case.",
      weight="heavy", expect=0)

    # Severity.
    q("severity_error", ["--since", ALL, "--min-severity", "17", "--limit", "100000000"],
      "a real error hunt. The block prune fires only where a whole block holds "
      "nothing that severe.", weight="heavy")
    q("severity_warn", ["--since", ALL, "--min-severity", "13", "--limit", "100000000"],
      "wider, so less prunable still.", weight="heavy")
    q("severity_absent", ["--since", ALL, "--min-severity", str(d["sev_absent"]),
                          "--limit", "5"],
      f"one above the highest severity this store holds ({d['sev_top']}). The "
      f"case the block-level severity prune exists for.", expect=0)
    q("severity_floor", ["--since", ALL, "--min-severity", "1", "--limit", "100000000"],
      "the same predicate where the prune cannot fire, as the comparator for "
      "severity_absent within one binary.", weight="heavy", expect=d["events"])

    # Time.
    q("narrow_window_10s", ["--since", d["narrow_since"], "--until", d["narrow_until"],
                            "--limit", "100000000"],
      "ten seconds. Pruning is per block, so a fraction of one block still "
      "decodes the whole block.")
    q("window_1h_mid", ["--since", d["mid_since"], "--until", d["mid_until"],
                        "--limit", "100000000"],
      "an hour in the middle of the store: the window a dashboard opens with.",
      weight="heavy")

    # Resource predicates.
    if d["service_big"]:
        q("service_busiest", ["--since", ALL, "--service", d["service_big"],
                              "--limit", "100000000"],
          f"--service {d['service_big']}, which facets counts at "
          f"{d['service_big_rows']:,} rows. Before f94fac4 this returned every "
          f"row of any block carrying the service.",
          weight="heavy", expect=d["service_big_rows"])
    if d["service_small"]:
        q("service_quietest", ["--since", ALL, "--service", d["service_small"],
                               "--limit", "100000000"],
          f"--service {d['service_small']}, {d['service_small_rows']:,} rows. "
          f"The selective end of the same predicate.",
          weight="heavy", expect=d["service_small_rows"])
    q("service_absent", ["--since", ALL, "--service", "no-such-service",
                         "--limit", "100000000"],
      "a service no block ever carried: the only case the block-level service "
      "list can prune.", expect=0)
    q("host_probe", ["--since", ALL, "--host", d["host_probe"], "--limit", "100000000"],
      ("--host " + d["host_probe"] + ", which this store does carry."
       if d["host_present"] else
       "no resource in this store carries host.name, so this measures the miss "
       "path: a predicate that prunes no block and matches no row."),
      weight="heavy", expect=None if d["host_present"] else 0)

    # The identifier pivot.
    if d["trace_id"]:
        q("trace_pivot", ["--since", ALL, "--trace-id", d["trace_id"], "--limit", "10000"],
          "the highest-value shape in the research: Grafana's telemetry over "
          "280 PB found 65% of scanned bytes returning at most one line per "
          "million. The trace-id bloom is the only predicate that skips a block "
          "unread.")
    q("trace_absent", ["--since", ALL, "--trace-id", d["trace_absent"], "--limit", "10000"],
      "a trace id that is not in the store. Everything the bloom fails to prune "
      "here is a false positive being paid for.", expect=0)

    # Histograms, aligned so the counters can answer.
    for width, name in (("30s", "histogram_30s"), ("1m", "histogram_1m"),
                        ("5m", "histogram_5m"), ("1h", "histogram_1h"),
                        ("1d", "histogram_1d")):
        weight = "heavy" if width == "30s" else "light"
        q(name, ["--since", d["hist_since"], "--until", d["hist_until"],
                 "--histogram", width, "--limit", "0"],
          ("finer than a minute, so the counters cannot answer and this falls "
           "back to the scan. The control for the three rows below."
           if width == "30s" else
           f"{width} buckets over the whole store, chart only."),
          weight=weight)
    q("histogram_1h_scan", ["--since", d["hist_since"], "--until", d["hist_until"],
                            "--histogram", "1h", "--limit", "0"],
      "the same query with LOGPRESS_QUERY_ROLLUP=0: the same build, the same "
      "store and the same load, with the counters switched off.",
      weight="heavy", env={"LOGPRESS_QUERY_ROLLUP": "0"})
    q("histogram_1h_page", ["--since", d["hist_since"], "--until", d["hist_until"],
                            "--histogram", "1h", "--limit", "100"],
      "chart plus a first page, which is the shape a log UI actually issues.")
    q("histogram_1h_desc_page", ["--since", d["hist_since"], "--until", d["hist_until"],
                                 "--histogram", "1h", "--order", "desc", "--limit", "100"],
      "chart plus the newest page.")
    q("histogram_1h_contains", ["--since", d["hist_since"], "--until", d["hist_until"],
                                "--histogram", "1h", "--contains", ABSENT,
                                "--limit", "0"],
      "--contains is on the counters' exclusion list, so this falls back to the "
      "scan. Recorded so the exclusion has a price. Its match count is checked "
      "in aggregate_contains_agrees below.", weight="heavy")
    if d["service_big"]:
        q("histogram_1h_service", ["--since", d["hist_since"], "--until", d["hist_until"],
                                   "--histogram", "1h", "--service", d["service_big"],
                                   "--limit", "0"],
          "--service is excluded too, although the counters do carry it. The "
          "code says routing it would change what a histogram costs before "
          "anything had measured the two paths.", weight="heavy")
    q("histogram_1h_severity", ["--since", d["hist_since"], "--until", d["hist_until"],
                                "--histogram", "1h", "--min-severity", "17",
                                "--limit", "0"],
      "--min-severity is NOT excluded: the counters carry it, so this stays on "
      "the fast path.")
    q("histogram_1h_unaligned",
      ["--since", iso_ns(d["first_ns"] + 1), "--until", d["hist_until"],
       "--histogram", "1h", "--limit", "0"],
      "the same width one nanosecond off a minute boundary. The counters refuse, "
      "because a counted minute has to fall inside exactly one bucket.",
      weight="heavy")

    # Grouping.
    for axis in ("template", "service", "host", "severity"):
        q(f"group_by_{axis}", ["--since", ALL, "--group-by", axis, "--limit", "0"],
          f"count matches per {axis}. The accumulator is a map with no bound on "
          f"it, so peak RSS is reported beside the time.", weight="heavy")

    # The summary commands, which open no payload.
    c("count_total", ["count", "--since", d["hist_since"], "--until", d["hist_until"],
                      "--json"],
      "the shape an alert rule fires every fifteen seconds. Minute counters, no "
      "block read.")
    c("count_buckets", ["count", "--since", d["hist_since"], "--until", d["hist_until"],
                        "--buckets", "--json"],
      "one line per minute over the whole store, from the same counters.")
    if d["service_big"]:
        c("count_service", ["count", "--since", d["hist_since"], "--until", d["hist_until"],
                            "--service", d["service_big"], "--json"],
          "the counters do carry the service, and filter rows by it.")
    c("rate", ["rate", "--since", d["mid_since"], "--until", d["mid_until"], "--json"],
      "rate and error rate per service over an hour: the shape a dashboard "
      "opens with.")
    c("diff", ["diff", "--since", d["mid_since"], "--until", d["mid_until"], "--json"],
      "this hour against the hour before it, template by template, from the "
      "per-block summaries.")
    c("first_seen", ["first-seen", d["first_seen_pattern"], "--json"],
      f"when the templates matching {d['first_seen_pattern']!r} first appeared, "
      f"from template_registry, which retention never prunes.")
    c("facets_service", ["facets", "--since", ALL, "--until", d["last_iso"], "--json"],
      "the shape an autocomplete fires on every keystroke.")
    c("facets_host", ["facets", "--since", ALL, "--until", d["last_iso"],
                      "--field", "host", "--json"],
      "the same on the other axis.")
    c("stats", ["stats", "--json"], "what is in the store, from meta.db.")
    if d["trace_id"]:
        c("waterfall", ["waterfall", "--trace-id", d["trace_id"], "--since", ALL,
                        "--until", d["last_iso"], "--json"],
          "one request put back together from the events it left behind.")
    c("detect_counters", ["detect", "--since", d["mid_since"], "--until", d["mid_until"],
                          "--json"],
      "the two detectors that read only the minute counters.")
    c("detect_paths", ["detect", "--paths", "--since", d["mid_since"],
                       "--until", d["mid_until"], "--json"],
      "adds the code-path detector, which decodes every block in the range.",
      weight="heavy")
    c("detect_metrics", ["detect", "--metrics", "--since", d["mid_since"],
                         "--until", d["mid_until"], "--json"],
      "adds the metric detector, which also decodes every block in the range.",
      weight="heavy")
    c("verify_1h", ["verify", "--since", d["mid_since"], "--until", d["mid_until"]],
      "the counters checked against a full scan of the same hour.", weight="heavy")
    c("verify_all", ["verify", "--since", d["hist_since"], "--until", d["hist_until"]],
      "the same over the whole store: every block decoded on purpose.",
      weight="heavy")

    # Every shape declares which list it belongs in; an unclassified one
    # is fatal, not defaulted, so a shape added later cannot land in the
    # realistic list by default and get quoted as a latency an operator
    # would see.
    for sh in s:
        if sh["name"] in REALISTIC:
            sh["realism"] = "realistic"
        elif sh["name"] in SYNTHETIC:
            sh["realism"] = "synthetic"
        else:
            sys.exit(f"the shape {sh['name']!r} is in neither REALISTIC nor "
                     f"SYNTHETIC in bench/query-surface/measure.py. Classify it "
                     f"there; the result file reports the two apart and will "
                     f"not guess which one a new shape is.")
    # host_probe is whichever this store makes it. Where host.name is
    # present it is a resource filter an operator types; where it is not
    # (Loghub Spark, for one) the same argv prunes no block and matches
    # no row, the miss path, not a question anyone asks twice.
    if not d["host_present"]:
        for sh in s:
            if sh["name"] == "host_probe":
                sh["realism"] = "synthetic"
    return s


# The run.


def cpu_control():
    """A fixed CPU workload that touches no store, timed once per round.

    Shows the machine's own drift during this run, so a reader does not
    have to take the query timings' word for what the machine was doing.
    """
    buf = b"logpress" * 8192
    t0 = time.perf_counter()
    h = hashlib.sha256()
    for _ in range(600):
        h.update(buf)
    h.hexdigest()
    return (time.perf_counter() - t0) * 1000.0


def spread(values):
    if not values:
        return {}
    med = statistics.median(values)
    out = {
        "median": round(med, 3),
        "min": round(min(values), 3),
        "max": round(max(values), 3),
        "n": len(values),
    }
    if len(values) > 1 and med > 0:
        sd = statistics.stdev(values)
        out["sd_pct"] = round(sd / med * 100.0, 2)
        out["half_width_95_pct"] = round(1.96 * sd / (len(values) ** 0.5) / med * 100.0, 2)
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True)
    ap.add_argument("--corpus30", required=True, help="the 11.35M-row store")
    ap.add_argument("--spark", required=True, help="the Loghub Spark store")
    ap.add_argument("--stale-store", default="", help="a store to probe for the "
                    "rollup-less case, measured separately and not in the table")
    ap.add_argument("--rounds", type=int, default=7)
    ap.add_argument("--heavy-rounds", type=int, default=3)
    ap.add_argument("--bloom-probes", type=int, default=200)
    ap.add_argument("--skip-warm", action="store_true",
                    help="measure only the cold arm. Halves the run; the "
                         "result file then carries no wall_ms_warm and says so")
    ap.add_argument("--out", default="")
    a = ap.parse_args()

    binary = os.path.abspath(a.bin)
    print("probing the stores", file=sys.stderr)
    ctxs = {}
    for label, path in (("corpus30", a.corpus30), ("spark", a.spark)):
        ctx = probe_store(binary, os.path.abspath(path), label)
        print(f"  {label}: {ctx['events']:,} rows, {ctx['blocks']} blocks, "
              f"{ctx['day_files']} day files", file=sys.stderr)
        derive_needles(binary, ctx, verbose=True)
        ctxs[label] = ctx

    # One flat task list over both stores, so the two corpora are interleaved
    # with each other as well as the shapes being interleaved with each other.
    tasks = []
    for label, ctx in ctxs.items():
        for sh in shapes_for(ctx):
            tasks.append((label, ctx, sh))

    samples = {}          # (label, name) -> list of per-round COLD records
    warm = {}             # (label, name) -> list of per-round WARM records
    first_ask = {}        # (label, name) -> ms of the run that filled the cache
    control_ms = []       # the logpress control, one per round
    cpu_ms = []           # the pure-CPU control, one per round
    started = time.time()

    # Start from an empty cache on both stores, so the first warm run of
    # every shape is a genuine fill, not a hit left behind by whatever ran
    # here last. Dropped again at the end of the run, so a shared fixture
    # in bench/data is left as it was found.
    for ctx in ctxs.values():
        drop_query_cache(ctx["data"])

    for rnd in range(a.rounds):
        cpu_ms.append(cpu_control())
        # The order reverses on alternate rounds. A shape that always ran last
        # would carry whatever the machine did during the rest of the round,
        # which is the defect ab-harness-bias.json found in the ingest A/Bs.
        order = tasks if rnd % 2 == 0 else list(reversed(tasks))
        print(f"round {rnd + 1}/{a.rounds} ({time.time() - started:.0f}s in)",
              file=sys.stderr)
        for label, ctx, sh in order:
            if sh["weight"] == "heavy" and rnd >= a.heavy_rounds:
                continue
            # The cold arm, and the one every existing field in the result
            # file is built from. LOGPRESS_QUERY_CACHE=0: no entry is read
            # and none is written, so this is what answering the question
            # costs.
            r = run_once(binary, ctx["data"], sh["args"], sh["env"],
                         capture_out=(sh["kind"] != "query"), cache=False)
            rec = {"wall_ms": r["wall_ms"], "rc": r["rc"], "rss": r["rss"],
                   "round": rnd}
            if sh["kind"] == "query":
                st = querystats(r["err"])
                if st is None:
                    rec["error"] = (r["err"].strip().splitlines() or ["no QUERYSTATS"])[-1][:300]
                else:
                    rec.update(st)
            else:
                if r["rc"] != 0:
                    rec["error"] = (r["err"].strip().splitlines() or ["failed"])[-1][:300]
                else:
                    try:
                        doc = json.loads(r["out"])
                        if isinstance(doc, dict) and isinstance(doc.get("stats"), dict):
                            rec["self_elapsed_ms"] = doc["stats"].get("elapsed_ms")
                            for k in ("blocks_counted", "blocks_decoded",
                                      "bytes_decoded", "day_files_opened"):
                                if k in doc["stats"]:
                                    rec[k] = doc["stats"][k]
                    except ValueError:
                        pass
            samples.setdefault((label, sh["name"]), []).append(rec)

            # The warm arm: the same argv with the cache on. In the first
            # round the entry does not exist yet, so that run is the fill,
            # kept as first_ask_ms (what the cache costs a question asked
            # once), and the run after it is the first hit. Later rounds
            # find the entry already there, paired the way
            # bench/query-cache/measure.py pairs them.
            if not a.skip_warm:
                key = (label, sh["name"])
                if key not in warm:
                    f = run_once(binary, ctx["data"], sh["args"], sh["env"],
                                 with_rss=False,
                                 capture_out=(sh["kind"] != "query"), cache=True)
                    fst = querystats(f["err"])
                    first_ask[key] = {"wall_ms": round(f["wall_ms"], 1)}
                    if fst:
                        first_ask[key]["elapsed_ms"] = fst["elapsed_ms"]
                        first_ask[key]["blocks_cached"] = fst["blocks_cached"]
                    warm[key] = []
                w = run_once(binary, ctx["data"], sh["args"], sh["env"],
                             with_rss=False,
                             capture_out=(sh["kind"] != "query"), cache=True)
                wrec = {"wall_ms": w["wall_ms"], "rc": w["rc"], "round": rnd}
                wst = querystats(w["err"])
                if wst:
                    for k in ("elapsed_ms", "first_result_ms", "blocks_decoded",
                              "blocks_from_cache", "blocks_cached",
                              "events_scanned", "events_matched",
                              "bytes_decoded"):
                        if k in wst:
                            wrec[k] = wst[k]
                elif w["rc"] != 0:
                    wrec["error"] = (w["err"].strip().splitlines() or ["failed"])[-1][:300]
                warm[key].append(wrec)
        # The control: a mid-weight real query on the smaller store, run once
        # per round in the same conditions as everything else. Its scatter is
        # what this run could resolve.
        cr = run_once(binary, ctxs["spark"]["data"],
                      ["query", "--since", ALL, "--min-severity", "17",
                       "--limit", "100000000"], with_rss=False, capture_out=False)
        cst = querystats(cr["err"])
        if cst:
            control_ms.append(cst["elapsed_ms"])

    # ---------------------------------------------------------- assemble
    shape_meta = {}
    for label, _ctx, sh in tasks:
        shape_meta[(label, sh["name"])] = sh

    results = {"corpus30": {}, "spark": {}}
    for (label, name), recs in samples.items():
        sh = shape_meta[(label, name)]
        ok = [r for r in recs if "error" not in r]
        row = {"note": sh["note"],
               "command": " ".join(sh["args"]),
               "kind": sh["kind"],
               "realism": sh["realism"],
               "cache": "cold: every figure below except wall_ms_warm and "
                        "warm_cache was measured with LOGPRESS_QUERY_CACHE=0",
               "runs": len(recs)}
        if sh["env"]:
            row["env"] = sh["env"]
        if not ok:
            row["FAILED"] = recs[0].get("error", "unknown")
            results[label][name] = row
            continue
        if sh["kind"] == "query":
            row["elapsed_ms"] = spread([r["elapsed_ms"] for r in ok])
            firsts = [r["first_result_ms"] for r in ok if r.get("first_result_ms") is not None]
            row["first_result_ms"] = spread(firsts) if firsts else None
            row["process_wall_ms_median"] = round(
                statistics.median([r["wall_ms"] for r in ok]), 1)
            counters = {}
            for k in ("blocks_total", "blocks_decoded", "blocks_pruned_bloom",
                      "blocks_pruned_service", "blocks_pruned_severity",
                      "events_scanned", "events_matched", "bytes_decoded",
                      "columns", "rows_materialised", "histogram_from_counters",
                      "blocks_bucketed_by_popcount", "blocks_bucketed_by_scan"):
                vals = {r.get(k) for r in ok}
                counters[k] = ok[0].get(k) if len(vals) == 1 else sorted(
                    v for v in vals if v is not None)
            row["counters"] = counters
            row["phases_ms_median"] = {
                k: round(statistics.median([r[k] for r in ok]), 3)
                for k in ("startup_ms", "decode_ms", "filter_ms", "merge_ms",
                          "decompress_ms", "columns_ms", "predicate_ms",
                          "materialise_ms")
                if k in ok[0]
            }
            exp = sh["expect"]
            got = ok[0].get("events_matched")
            if exp is not None and got != exp:
                row["MEASUREMENT_INVALID"] = (
                    f"expected {exp} matching rows and got {got}; this number is "
                    f"not a speed, it is a query that selected something else")
            if exp is None and got == 0:
                row["matched_nothing"] = (
                    "zero rows matched. The latency is real but it is the cost of "
                    "the miss path, not of returning an answer")
        else:
            row["wall_ms"] = spread([r["wall_ms"] for r in ok])
            selfs = [r["self_elapsed_ms"] for r in ok if r.get("self_elapsed_ms") is not None]
            if selfs:
                row["self_elapsed_ms"] = spread(selfs)
            for k in ("blocks_counted", "blocks_decoded", "bytes_decoded",
                      "day_files_opened"):
                if k in ok[0]:
                    row[k] = ok[0][k]
        rss = [r["rss"] for r in ok if r.get("rss")]
        if rss:
            row["peak_rss_bytes_median"] = int(statistics.median(rss))

        # Cold and warm side by side, and never one number standing for both.
        # `wall_ms_cold` is the process wall clock of the cold arm the rest of
        # this row describes; `wall_ms_warm` is the same argv with the cache
        # on, from the runs after the one that filled it. A reader wanting the
        # cost of a question nobody has asked reads the first; a reader wanting
        # a dashboard refreshing on a timer reads the second.
        row["wall_ms_cold"] = spread([r["wall_ms"] for r in ok])
        wrecs = [r for r in warm.get((label, name), []) if "error" not in r]
        if wrecs:
            row["wall_ms_warm"] = spread([r["wall_ms"] for r in wrecs])
            cache_block = {
                "first_ask": first_ask.get((label, name)),
                "runs": len(wrecs),
            }
            from_cache = sorted({r["blocks_from_cache"] for r in wrecs
                                 if r.get("blocks_from_cache") is not None})
            if from_cache:
                cache_block["blocks_from_cache"] = from_cache
                cache_block["blocks_decoded"] = sorted(
                    {r["blocks_decoded"] for r in wrecs
                     if r.get("blocks_decoded") is not None})
            else:
                # count, rate, facets, stats, verify and detect print no
                # QUERYSTATS line, so there is nothing here that can say
                # whether they touched the cache. Say that, instead of
                # printing an empty list a reader would take for a zero.
                cache_block["cache_counters"] = (
                    "this command emits no QUERYSTATS, so whether it read the "
                    "cache is not observable from here; the two wall clocks "
                    "are still comparable")
            welapsed = [r["elapsed_ms"] for r in wrecs if r.get("elapsed_ms") is not None]
            if welapsed:
                cache_block["elapsed_ms"] = spread(welapsed)
                if sh["kind"] == "query" and row["elapsed_ms"].get("median"):
                    cache_block["speedup_cold_over_warm"] = round(
                        row["elapsed_ms"]["median"]
                        / statistics.median(welapsed), 1) if statistics.median(welapsed) else None
            # A warm run that decoded as many blocks as the cold one is not
            # a hit, and its "speedup" is noise. Say so in the row, instead
            # of leaving the reader to compare two lists of block counts.
            if cache_block.get("blocks_from_cache") == [0]:
                cache_block["not_cached"] = (
                    "no block was served from cache, so this shape is one the "
                    "cache refuses or cannot key; the warm figure is a second "
                    "cold run and any difference is drift")
            row["warm_cache"] = cache_block
        results[label][name] = row

    # The same rows, split. Kept in the order shapes_for built them, not
    # sorted by time, so a reader comparing two runs is comparing line for
    # line. `tasks` is that order.
    shapes_realistic = {"corpus30": [], "spark": []}
    shapes_synthetic = {"corpus30": [], "spark": []}
    for label, _ctx, sh in tasks:
        row = results[label].get(sh["name"])
        if row is None:
            continue    # weight=heavy with --heavy-rounds 0: never sampled
        dest = (shapes_realistic if sh["realism"] == "realistic"
                else shapes_synthetic)
        dest[label].append({"name": sh["name"], **row})

    # The bloom's own number.
    print("probing the trace-id bloom", file=sys.stderr)
    bloom = {}
    rng = random.Random(20260823)
    for label, ctx in ctxs.items():
        reached, decoded, pruned = 0, 0, 0
        for _ in range(a.bloom_probes):
            tid = "%032x" % rng.getrandbits(128)
            r = run_once(binary, ctx["data"],
                         ["query", "--since", ALL, "--trace-id", tid, "--limit", "10"],
                         with_rss=False)
            st = querystats(r["err"])
            if not st:
                continue
            reached += st["blocks_total"]
            decoded += st["blocks_decoded"]
            pruned += st["blocks_pruned_bloom"]
        total = reached + pruned
        bloom[label] = {
            "probes": a.bloom_probes,
            "blocks_in_store": ctx["blocks"],
            "block_lookups": total,
            "blocks_pruned_by_the_bloom": pruned,
            "blocks_the_scan_reached": reached,
            "blocks_decoded": decoded,
            "false_positive_rate": round(reached / total, 5) if total else None,
            "note": "every probe is a trace id drawn at random, so no block "
                    "holds it and every block the scan reaches is a false "
                    "positive being paid for.",
        }
        print(f"  {label}: {reached}/{total} blocks reached "
              f"({(reached / total * 100 if total else 0):.2f}%)", file=sys.stderr)

    # Does an aggregate answer the same question as the row query it
    # summarises?
    #
    # Not a timing. The counters above say what a shape read; this says
    # whether what it read was the right rows. `--contains` is pushed
    # into the decoder, and the decoder's own comment says the filter
    # "may cost a wasted row, it may never drop one": a stacked body or
    # a `Body::Other` is kept untested
    # because the caller renders it. A row query then re-tests every built row
    # in `keep_built_row` and is right. An aggregate counts the row from the
    # decoder's verdict and never re-tests it.
    print("checking aggregates against the rows they summarise", file=sys.stderr)
    agg_check = {}
    for label, ctx in ctxs.items():
        w = ["--since", ctx["hist_since"], "--until", ctx["hist_until"]]
        cases = {
            "rows_absent_needle":
                ["query"] + w + ["--contains", ABSENT, "--limit", "100000000"],
            "histogram_absent_needle":
                ["query"] + w + ["--histogram", "1h", "--contains", ABSENT, "--limit", "0"],
            "group_by_absent_needle":
                ["query"] + w + ["--group-by", "severity", "--contains", ABSENT,
                                 "--limit", "0"],
        }
        out = {}
        for name, argv in cases.items():
            r = run_once(binary, ctx["data"], argv, with_rss=False, capture_out=False)
            st = querystats(r["err"])
            out[name] = st["events_matched"] if st else None
        # The same three with the pushdown switched off, which is the escape
        # hatch query.rs documents for exactly this: same build, same store,
        # same load, predicate applied to built rows instead.
        for name, argv in cases.items():
            r = run_once(binary, ctx["data"], argv, {"LOGPRESS_QUERY_PUSHDOWN": "0"},
                         with_rss=False, capture_out=False)
            st = querystats(r["err"])
            out[name + "_pushdown_off"] = st["events_matched"] if st else None
        if ctx["needle_rare"]:
            for name, argv in (
                ("rows_real_needle",
                 ["query"] + w + ["--contains", ctx["needle_common"] or ctx["needle_rare"],
                                  "--limit", "100000000"]),
                ("histogram_real_needle",
                 ["query"] + w + ["--histogram", "1h", "--contains",
                                  ctx["needle_common"] or ctx["needle_rare"], "--limit", "0"]),
            ):
                r = run_once(binary, ctx["data"], argv, with_rss=False, capture_out=False)
                st = querystats(r["err"])
                out[name] = st["events_matched"] if st else None
        out["overcount_rows"] = (
            (out["histogram_absent_needle"] or 0) - (out["rows_absent_needle"] or 0))
        out["overcount_share_of_store"] = round(
            out["overcount_rows"] / ctx["events"], 6) if ctx["events"] else None
        agg_check[label] = out
        print(f"  {label}: rows={out['rows_absent_needle']} "
              f"histogram={out['histogram_absent_needle']} "
              f"group_by={out['group_by_absent_needle']} "
              f"(pushdown off: {out['histogram_absent_needle_pushdown_off']})",
              file=sys.stderr)

    # What the rollup-less store cannot do.
    stale = {}
    if a.stale_store and os.path.isdir(a.stale_store):
        sd = os.path.abspath(a.stale_store)
        ctx = ctxs["corpus30"]
        probes = [
            ("count_total", ["count", "--since", ctx["hist_since"],
                             "--until", ctx["hist_until"], "--json"]),
            ("rate", ["rate", "--since", ctx["mid_since"],
                      "--until", ctx["mid_until"], "--json"]),
            ("verify_1h", ["verify", "--since", ctx["mid_since"],
                           "--until", ctx["mid_until"]]),
            ("detect_counters", ["detect", "--since", ctx["mid_since"],
                                 "--until", ctx["mid_until"], "--json"]),
            ("histogram_1h", ["query", "--since", ctx["hist_since"],
                              "--until", ctx["hist_until"], "--histogram", "1h",
                              "--limit", "0"]),
            ("full_scan", ["query", "--since", ALL, "--limit", "100000000"]),
            ("page_newest_20", ["query", "--since", ALL, "--order", "desc",
                                "--limit", "20"]),
            ("severity_absent", ["query", "--since", ALL, "--min-severity",
                                 str(ctx["sev_absent"]), "--limit", "5"]),
        ]
        # Best of N, and all N runs are cold: `run_once` defaults to
        # LOGPRESS_QUERY_CACHE=0, so this is three cold runs and the minimum
        # of them. The spread is published beside it so a reader can see
        # how much of the minimum is just noise.
        drop_query_cache(sd)
        probe_runs = 3
        for name, argv in probes:
            best, walls = None, []
            for _ in range(probe_runs):
                r = run_once(binary, sd, argv, with_rss=False)
                st = querystats(r["err"])
                rec = {"wall_ms": round(r["wall_ms"], 1), "rc": r["rc"]}
                if st:
                    rec["elapsed_ms"] = st["elapsed_ms"]
                    rec["blocks_decoded"] = st["blocks_decoded"]
                    rec["bytes_decoded"] = st["bytes_decoded"]
                    rec["histogram_from_counters"] = st["histogram_from_counters"]
                if r["rc"] != 0:
                    rec["refused"] = (r["err"].strip().splitlines() or [""])[-1][:300]
                walls.append(r["wall_ms"])
                if best is None or rec["wall_ms"] < best["wall_ms"]:
                    best = rec
            best["runs"] = probe_runs
            best["statistic"] = "wall_ms is the fastest of the runs; all cold"
            best["wall_ms_spread"] = spread(walls)
            stale[name] = best

    resolution = spread(control_ms)
    host = hostinfo.host()
    rec = {
        "question": "What does every query shape the product supports cost, on "
                    "two corpora, and what did each one actually read?",
        "harness": "bench/query-surface/measure.py",
        "date": datetime.date.today().isoformat(),
        "binary": {
            "path": binary,
            "sha256": hashlib.sha256(open(binary, "rb").read()).hexdigest(),
            "version": subprocess.run([binary, "--version"], capture_output=True,
                                      text=True, check=False).stdout.strip(),
        },
        "machine_and_its_limits": {
            # hostinfo supplies cores, memory and OS, so the host
            # description stays accurate on whatever machine runs this
            # file, not just the one it was written on.
            "host": host,
            "machine": host["machine"],
            "peak_rss_measured_with": " ".join(rss_wrapper() or ["(none)"]),
            "shared": "OTHER AGENTS WERE WORKING ON THIS MACHINE THROUGHOUT THIS "
                      "RUN, including builds and ingests. That is the normal "
                      "condition here and bench/results/ab-harness-bias.json "
                      "measures what it costs: throughput wanders 11.6% over an "
                      "afternoon. Every number below is a ceiling on precision, "
                      "not a point estimate.",
            "schedule": "shapes interleaved across both corpora, order reversed "
                        "on alternate rounds so no shape keeps its position.",
            "statistic": "median of the rounds; min, max, sd and a 95% "
                         "half-width published beside it.",
            "rounds_light": a.rounds,
            "rounds_heavy": a.heavy_rounds,
            "resolution_pct": resolution.get("half_width_95_pct"),
            "resolution_from": "a mid-weight real query (spark --min-severity 17 "
                               "--limit 1000000) run once per round in the same "
                               "conditions as everything else. Computed from THIS "
                               "run; do not carry it to another.",
            "resolution_samples_ms": [round(v, 2) for v in control_ms],
            "cpu_control_ms": [round(v, 2) for v in cpu_ms],
            "cpu_control_note": "a fixed SHA-256 over an in-memory buffer, no "
                                "file and no store, timed once per round. It is "
                                "here so the machine's own drift during the run "
                                "is visible rather than asserted.",
            "read_an_effect_this_way": "anything smaller than resolution_pct is "
                                       "smaller than this harness can see. It is "
                                       "not a measurement of no change.",
        },
        "corpora": {
            label: {k: ctx[k] for k in
                    ("data", "events", "blocks", "day_files", "templates",
                     "stored_bytes", "trace_coverage", "first_iso", "last_iso",
                     "services", "hosts", "severities", "needle_rare",
                     "needle_rare_rows", "needle_common", "needle_common_rows",
                     "trace_id", "first_seen_pattern", "sev_top", "sev_absent",
                     "fingerprint")}
            for label, ctx in ctxs.items()
        },
        "caveat_that_must_travel_with_the_corpus30_numbers": (
            "bench/corpus30 is SYNTHETIC. bench/corpus30/README.md: its "
            "distributions are chosen from published descriptions of real "
            "corpora and fitted to none of them, so absolute latency measured "
            "on it is a fact about gen_corpus30.py. Every query is therefore "
            "reported here with its match count and the Loghub Spark figure "
            "beside it, and neither corpus is quoted alone."
        ),
        "cache_state_and_what_changed": {
            "cold": "EVERY measured process ran with LOGPRESS_QUERY_CACHE=0. "
                    "No cached block answer was read and none was written, so "
                    "elapsed_ms, wall_ms_cold, the counters and the phase "
                    "breakdown are all the cost of answering the query.",
            "warm": "Each shape was ALSO run with the cache on, and reported "
                    "separately as wall_ms_warm and warm_cache. The run that "
                    "filled the entry is warm_cache.first_ask; the figures are "
                    "from the runs after it. Nothing averages the two arms.",
            "what_changed_and_why": (
                "Earlier revisions of this harness ran every process with the "
                "cache ON and did not say so. The result cache arrived in "
                "ceb67f8 and this file predates it: a shape run seven times "
                "had one cold round and six cache hits under the median, and "
                "the rollup-less probes took the MINIMUM of three runs, which "
                "is the cache hit by construction. "
                "bench/results/query-cache.json puts that cache at 24-201x, so "
                "any query latency published from a run before this change "
                "should be read as a warm number that was labelled a cold one, "
                "and may be up to two orders of magnitude below the cost of "
                "answering the query. Nothing else about the method moved."),
            "cache_dropped": "the query-cache directory of every store is "
                             "deleted before the rounds begin and again when "
                             "they end, so a hit left over from another run "
                             "cannot warm this one and a shared fixture in "
                             "bench/data is left as it was found.",
            "warm_arm_measured": not a.skip_warm,
        },
        "counter_note": (
            "blocks_total means the blocks the scan reached. All three prunes "
            "are already subtracted from it, so blocks_total plus the three "
            "pruned counts is what the time range let through. A row where "
            "blocks_total is 0 and a prune count is high read nothing at all, "
            "which is the good outcome and has to be legible as one."
        ),
        "shapes": results,
        "how_to_read_the_two_lists_below": (
            "Every shape appears in exactly one of them, and there is no "
            "statistic over both. `shapes_realistic` is what an operator or a "
            "log UI asks: a page of the newest rows, the errors in a window, "
            "the rare needle during an incident, a trace pivot, a chart with a "
            "page under it, a group-by. `shapes_synthetic` is the floors, the "
            "comparators and the miss paths: full_scan decodes and prints "
            "every row in the store, severity_floor exists only as the "
            "comparator for severity_absent, and contains_absent and the "
            "*_absent probes measure what an answer that does not exist costs. "
            "Both are measured because a floor is what makes a real latency "
            "legible -- but a mean over the two together describes nobody's "
            "afternoon, and quoting only the first hides the worst case. "
            "`shapes` above holds the same rows keyed by name, each carrying "
            "its own `realism`."
        ),
        "shapes_realistic": shapes_realistic,
        "shapes_synthetic": shapes_synthetic,
        "trace_id_bloom": bloom,
        "aggregate_contains_agrees": {
            "what": "`query --histogram W --contains X` and "
                    "`query --group-by A --contains X` must count exactly the rows "
                    "a plain row query with the same predicate and window returns. "
                    "Rows the decoder cannot judge (stacked bodies, Body::Other) "
                    "are where they could differ.",
            "agrees": all(m.get("overcount_rows") == 0 for m in agg_check.values()),
            "measured": agg_check,
        },
        "store_fingerprints_after": {
            label: store_fingerprint(ctx["data"]) for label, ctx in ctxs.items()
        },
    }
    if stale:
        rec["a_store_that_predates_the_minute_rollup"] = {
            "store": os.path.abspath(a.stale_store),
            "what": "bench/data/corpus30-store holds the same 11,351,504 rows in "
                    "the same 44 blocks as the store measured above, but it was "
                    "written before the minute rollup existed. Every command "
                    "that reads the counters refuses on it, and every histogram "
                    "falls back to the block scan. Measured because the brief "
                    "named this store, and because it is what an operator's "
                    "upgraded store looks like until `logpress reindex` is run.",
            "probes": stale,
        }
    # Left as found. The warm arm filled a query-cache directory inside stores
    # that live in bench/data and that other harnesses read; leaving it there
    # would hand the next thing to run a warm store it never asked for, which
    # is the failure this whole change is about.
    for ctx in ctxs.values():
        drop_query_cache(ctx["data"])
    if a.stale_store and os.path.isdir(a.stale_store):
        drop_query_cache(os.path.abspath(a.stale_store))

    text = json.dumps(rec, indent=1)
    print(text)
    if a.out:
        out = a.out if os.path.isabs(a.out) else os.path.join(ROOT, a.out)
        with open(out, "w") as f:
            f.write(text + "\n")
        print(f"\nwrote {out}", file=sys.stderr)


if __name__ == "__main__":
    main()
