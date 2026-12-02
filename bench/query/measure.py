#!/usr/bin/env python3
"""How fast is a query, by the shape of the query?

A single "query speed" number hides that these shapes have almost nothing
in common:

  needle by trace id   the identifier pivot: look up everything tied to
                       one trace or request id.
  needle by substring  a rare token; tens to low thousands of matching
                       lines, and the user wants all of them.
  substring, no match  the empty result: a large share of real query
                       traffic, and the one case that cannot short-circuit.
  tail                 the last N lines; every log UI defaults to it.
  narrow time window   blocks hold 262,144 events, so a ten-second window
                       in a long store still decodes a whole block.
  severity only        no index exists for it; recorded so the gap has a
                       number.
  full scan            the completion-time floor.

Two numbers per shape, and the first matters more: `first_result_ms` is
what an interactive query is judged on, since a query that streams its
first line in 40 ms and finishes in 4 s is a better tool than one that
shows nothing for 900 ms and finishes in 1 s.

A shape the binary cannot express yet is recorded as `unsupported`, with
the flag it is waiting on, so the gap is visible and the speedup is
measurable once it lands.
"""

import argparse
import importlib.util
import json
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)),
                                "..", "common"))
import runctx  # noqa: E402  (after the path insert, like every harness here)
import stamp  # noqa: E402
import contextlib

# Timings discarded before any are kept, since an idle CPU warms up and
# runs slower at first.
REPEAT_DISCARD = 3

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BIN = os.path.join(ROOT, "target", "release", "logpress")


def _load(name):
    spec = importlib.util.spec_from_file_location(
        name, os.path.join(ROOT, "bench", "common", f"{name}.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


scratch = _load("scratch")


def clean_env():
    """No inherited LOGPRESS_* setting may reach a measured process.

    The same rule `crates/agent/tests/common/mod.rs` enforces, for the same
    reason: a contributor with LOGPRESS_BLOCK_EVENTS exported would measure a
    different store than the one described here and have no way to know.
    """
    return {k: v for k, v in os.environ.items() if not k.startswith("LOGPRESS_")}


def run_query(data, args, repeat):
    """Run one query `repeat` times and return the median of each statistic.

    Median, not mean: the first run pays page-cache misses that no later run
    does, and a mean lets that one run set the number.

    Every run is cold (`LOGPRESS_QUERY_CACHE=0`): the result cache answers a
    repeated query outright, so a warm run is no work at all, not warm page
    cache, and would turn the median into a cache hit.
    """
    env = clean_env()
    env["LOGPRESS_QUERY_STATS_JSON"] = "1"
    env["LOGPRESS_LOG"] = "error"
    env["LOGPRESS_QUERY_CACHE"] = "0"
    runs = []
    # The first REPEAT_DISCARD runs are thrown away, as the run context says.
    for i in range(REPEAT_DISCARD + repeat):
        p = subprocess.run(
            [BIN, "--data", data, "query"] + args,
            capture_output=True, text=True, env=env, check=False,
        )
        if p.returncode != 0:
            return {"error": p.stderr.strip()[:400] or f"exit {p.returncode}"}
        line = next(
            (l for l in p.stderr.splitlines() if l.startswith("QUERYSTATS ")), None
        )
        if line is None:
            return {"error": "no QUERYSTATS line; is this binary current?"}
        if i >= REPEAT_DISCARD:
            runs.append(json.loads(line[len("QUERYSTATS "):]))

    out = {}
    for k in runs[0]:
        vals = [r[k] for r in runs if r[k] is not None]
        out[k] = round(statistics.median(vals), 3) if vals else None
    out["runs"] = repeat
    return out


def supports(flag):
    """Is this flag in the binary's own help?

    Asked, not assumed, so a shape waiting on unwritten work reports that
    it is waiting instead of an error that looks like a bug.
    """
    p = subprocess.run([BIN, "query", "--help"], capture_output=True, text=True,
                       env=clean_env(), check=False)
    return flag in p.stdout


def rare_needle(path, target_lo=1, target_hi=200):
    """A substring that really is rare in THIS corpus.

    A hardcoded needle can silently match nothing at a smaller corpus size
    and report as a very fast query. Deriving it keeps the shape a
    needle-in-a-haystack at every corpus size.
    """
    from collections import Counter
    counts = Counter()
    with open(path, "r", errors="replace") as f:
        for line in f:
            for tok in line.split():
                if len(tok) >= 8:
                    counts[tok] += 1
    def id_shaped(t):
        # What people actually paste into a search box: a block id, a job
        # id, a request id, not a bare timestamp fragment.
        return any(c.isdigit() for c in t) and any(c.isalpha() for c in t)

    # Token frequency is not substring frequency: `broadcast_1` is a prefix
    # of broadcast_10..broadcast_1234, so it occurs far more often as a
    # substring than as a token. Verified by substring count, the way the
    # query will use it.
    text = open(path, "r", errors="replace").read()
    ranked = sorted(counts.items(), key=lambda kv: -kv[1])
    for want_id_shape in (True, False):
        for tok, n in ranked:
            if not (target_lo <= n <= target_hi):
                continue
            if id_shaped(tok) != want_id_shape:
                continue
            actual = text.count(tok)
            if target_lo <= actual <= target_hi:
                return tok, actual
    return None, 0


def build_text_store(corpus, lines, data, src):
    """Trim `corpus` to `lines` into `src`, then ingest `src` into `data`.

    `src` is a parameter, not hardcoded here, because main() reads the same
    file back to pick the rare needle; two spellings of one path is how a
    needle ends up derived from text the store was not built from.
    """
    shutil.rmtree(data, ignore_errors=True)
    with open(corpus, "rb") as f, open(src, "wb") as o:
        for i, line in enumerate(f):
            if i >= lines:
                break
            o.write(line)
    p = subprocess.run([BIN, "--data", data, "ingest-file", src],
                       capture_output=True, text=True, env=clean_env(), check=False)
    if p.returncode != 0:
        sys.exit(f"ingest-file failed: {p.stderr[:400]}")
    return json.loads(
        subprocess.run([BIN, "--data", data, "stats", "--json"],
                       capture_output=True, text=True, env=clean_env(), check=False).stdout
    )


def build_trace_store(events, data):
    """A correlated workload carrying real trace ids, via examples/loadgen.rs.

    Generated, so it is a fact about the generator, not an absolute: no
    real corpus in `bench/data/` has trace ids, and the identifier pivot is
    too important a shape to skip measuring.
    """
    shutil.rmtree(data, ignore_errors=True)
    # loadgen's socket, in the system temp dir, not under the scratch
    # directory `data` lives in: nothing timed or counted here crosses it.
    # `sun_path` is capped at 104 bytes on macOS, 108 on Linux, which a deep
    # repo-relative scratch path can exceed. The pid keeps two runs from
    # colliding.
    sock = os.path.join(tempfile.gettempdir(), f"lp-qbench-{os.getpid()}.sock")
    for p in (sock,):
        with contextlib.suppress(FileNotFoundError):
            os.unlink(p)
    env = clean_env()
    env["LOGPRESS_LOG"] = "error"
    agent = subprocess.Popen([BIN, "--data", data, "run", "--socket", sock],
                             env=env, stdout=subprocess.DEVNULL,
                             stderr=subprocess.DEVNULL)
    for _ in range(400):
        if os.path.exists(sock):
            break
        time.sleep(0.05)
    time.sleep(0.3)
    gen = subprocess.run(
        ["cargo", "run", "--release", "--quiet", "--example", "loadgen", "--",
         "--socket", sock, "--events", str(events), "--correlated",
         # `--trace-field` alone is a no-op: loadgen.rs:299 only sets the
         # record's trace-id field when `--trace-attr` is also non-"none".
         "--trace-attr", "all", "--trace-field", "--zipf"],
        cwd=ROOT, capture_output=True, text=True, env=env, check=False,
    )
    time.sleep(2)
    agent.terminate()
    agent.wait(timeout=120)
    if gen.returncode != 0:
        return None, gen.stderr.strip()[:400]
    st = json.loads(
        subprocess.run([BIN, "--data", data, "stats", "--json"],
                       capture_output=True, text=True, env=clean_env(), check=False).stdout
    )
    return st, None


def a_trace_id(data):
    """Pull a real trace id out of the store, so the pivot looks for something
    that is actually in there. A synthetic id would measure the miss path."""
    p = subprocess.run(
        [BIN, "--data", data, "query", "--since", "2000-01-01T00:00:00Z",
         "--limit", "200", "--json"],
        capture_output=True, text=True, env=clean_env(), check=False,
    )
    for line in p.stdout.splitlines():
        try:
            ev = json.loads(line)
        except ValueError:
            continue
        if ev.get("trace_id"):
            return ev["trace_id"]
    return None


def main():
    # Started before anything is measured, so the warmth probe describes
    # the state the run began in, not the state the run created.
    ctx = runctx.Run(warmup=REPEAT_DISCARD).start()
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--corpus", default="bench/data/lh2_Spark/Spark/Spark_full.log")
    ap.add_argument("--lines", type=int, default=3_000_000)
    ap.add_argument("--trace-events", type=int, default=1_000_000)
    ap.add_argument("--repeat", type=int, default=5)
    ap.add_argument("--out", default="")
    ap.add_argument("--skip-traces", action="store_true")
    a = ap.parse_args()

    corpus = a.corpus if os.path.isabs(a.corpus) else os.path.join(ROOT, a.corpus)
    if not os.path.exists(corpus):
        sys.exit(f"corpus not found: {corpus}\nSee docs/BENCHMARKS.md for how to fetch it.")
    if not os.path.exists(BIN):
        sys.exit("build first: cargo build --release")

    ALL = "2000-01-01T00:00:00Z"
    # Both stores and the trimmed corpus live here, never /tmp: on systemd
    # >= 256, Fedora, Arch and any fstab with `tmpfs /tmp`, that is RAM,
    # which would answer every latency here out of memory, not disk.
    # scratch() refuses a memory-backed base.
    work = scratch.scratch("query")
    # Written by build_text_store, read back by rare_needle below. One name, so
    # the store and the needle cannot come from different files.
    text_src = os.path.join(work, "corpus.log")
    text_data = os.path.join(work, "text")
    print(f"building the text store: {a.lines:,} lines", file=sys.stderr)
    text_stats = build_text_store(corpus, a.lines, text_data, text_src)
    print(f"  {text_stats['events']:,} events, {text_stats['blocks']} blocks, "
          f"{text_stats['templates']} templates", file=sys.stderr)

    shapes = {}

    def shape(name, data, args, note, expect_matches=True):
        print(f"  {name}", file=sys.stderr)
        r = run_query(data, args, a.repeat)
        r["query"] = " ".join(args)
        r["note"] = note
        # A shape that matched nothing when it was supposed to match
        # something is a broken measurement reporting itself as a fast one.
        if expect_matches and r.get("events_matched") == 0:
            r["MEASUREMENT_INVALID"] = (
                "expected matches and got none; this number is not a speed, it "
                "is a query that selected nothing"
            )
            print(f"    WARNING: {name} matched nothing", file=sys.stderr)
        shapes[name] = r

    print("measuring text shapes", file=sys.stderr)
    needle, n_expected = rare_needle(text_src)
    if needle:
        shape("substring_rare", text_data,
              ["--since", ALL, "--contains", needle, "--limit", "1000000"],
              f"a needle that exists, derived from this corpus: {n_expected} "
              f"occurrences in {a.lines:,} lines. CLP's id-lookup analogue, "
              f"which returned 51 and 4,261 results on their corpus.")
        shapes["substring_rare"]["needle"] = needle
        shapes["substring_rare"]["needle_occurrences_in_corpus"] = n_expected
    else:
        shapes["substring_rare"] = {"skipped": "no suitably rare token found"}
    shape("substring_absent", text_data,
          ["--since", ALL, "--contains", "zzzz-no-such-string-zzzz", "--limit", "1000000"],
          "50% of the bytes in Grafana's 280 PB telemetry matched nothing. "
          "Cannot short-circuit, so this is the honest worst case.",
          expect_matches=False)
    shape("full_scan", text_data,
          ["--since", ALL, "--limit", "100000000"],
          "the completion-time floor.")
    shape("severity_only", text_data,
          ["--since", ALL, "--min-severity", "17", "--limit", "1000000"],
          "no index exists for severity; recorded so the gap has a number.")

    # The narrow window is expressed against the store's own span, so it stays
    # a narrow window whatever --lines was.
    span = subprocess.run(
        [BIN, "--data", text_data, "query", "--since", ALL, "--limit", "1", "--json"],
        capture_output=True, text=True, env=clean_env(), check=False)
    first_ts = json.loads(span.stdout.splitlines()[0])["time"] if span.stdout.strip() else None
    if first_ts:
        # ingest-file stamps +1 ms per record from a fixed base, so ten
        # seconds is ten thousand events regardless of corpus size. Computed
        # with real date arithmetic, not string slicing.
        import datetime as _dt
        t0 = _dt.datetime.strptime(first_ts, "%Y-%m-%dT%H:%M:%S.%fZ")
        t1 = t0 + _dt.timedelta(seconds=10)
        until = t1.strftime("%Y-%m-%dT%H:%M:%S.") + f"{t1.microsecond // 1000:03d}Z"
        shape("narrow_window", text_data,
              ["--since", first_ts, "--until", until, "--limit", "1000000"],
              "a ten-second window. Pruning is per block (262,144 events), so "
              "this decodes a whole block for a fraction of it.")

    if supports("--order"):
        shape("tail_newest", text_data,
              ["--since", ALL, "--order", "desc", "--limit", "20"],
              "the browse case.")
    else:
        shapes["tail_newest"] = {
            "unsupported": "--order desc does not exist yet",
            "note": "`--limit N` returns the OLDEST N. Getting the newest lines "
                    "requires a full scan, so the most common operation in any "
                    "log tool is currently the most expensive one.",
            "waiting_on": "--order",
        }
        print("  tail_newest: unsupported (--order)", file=sys.stderr)

    # The identifier pivot.
    if a.skip_traces:
        shapes["trace_pivot"] = {"skipped": "--skip-traces"}
    else:
        print(f"building the trace store: {a.trace_events:,} events via loadgen",
              file=sys.stderr)
        # Beside the text store, under the same checked scratch base.
        trace_data = os.path.join(work, "trace")
        trace_stats, err = build_trace_store(a.trace_events, trace_data)
        if err:
            shapes["trace_pivot"] = {"skipped": f"loadgen failed: {err}"}
            print(f"  skipped: {err}", file=sys.stderr)
        else:
            tid = a_trace_id(trace_data)
            if not tid:
                shapes["trace_pivot"] = {"skipped": "no trace id found in the store"}
            elif supports("--trace-id"):
                print("  trace_pivot", file=sys.stderr)
                r = run_query(trace_data,
                              ["--since", ALL, "--trace-id", tid, "--limit", "10000"],
                              a.repeat)
                r["trace_id"] = tid
                r["note"] = ("the highest-value shape found in the research. A "
                             "single-trace lookup should skip almost every block "
                             "without decompressing a byte.")
                shapes["trace_pivot"] = r
            else:
                shapes["trace_pivot"] = {
                    "unsupported": "--trace-id does not exist yet",
                    "note": "the block format already carries a per-block trace-id "
                            "bloom filter, built and stored, that nothing reads. "
                            "There is no flag that could use it.",
                    "waiting_on": "--trace-id",
                    "trace_id_available": tid,
                    "store": {k: trace_stats[k] for k in
                              ("events", "blocks", "templates")},
                }
                print("  trace_pivot: unsupported (--trace-id)", file=sys.stderr)

    rec = {
        "question": "How fast is a query, by the shape of the query?",
        "harness": "bench/query/measure.py",
        "repeat": a.repeat,
        "statistic": "median of the runs",
        "text_corpus": {
            "path": os.path.relpath(corpus, ROOT),
            "lines": a.lines,
            **{k: text_stats[k] for k in
               ("events", "blocks", "stored_bytes", "templates")},
        },
        "metric_note": (
            "first_result_ms is the metric that matters for an interactive query "
            "and is what CLP reports instead of completion time. elapsed_ms is "
            "kept because an export or a pivot wants all of the results."
        ),
        "phase_timings_are_summed_cpu": (
            "decompress_ms, columns_ms and materialise_ms are summed across the "
            "decode threads, so they are CPU time and their total exceeds "
            "decode_ms, which is wall. Compare them to each other, not to "
            "decode_ms."
        ),
        "decode_note": (
            "decompress_ms / columns_ms / materialise_ms sum to decode_ms and "
            "split it three ways, because 'decode is 96%' does not say which fix "
            "to reach for. materialise_ms is building the Vec<Event>, which is "
            "where template substitution and the per-attribute String "
            "allocations live."
        ),
        "shapes": shapes,
    }
    # What the machine was doing while the numbers above were taken. An idle
    # CPU can still be a low-power CPU, which `uptime` cannot see.
    # `bench-check.py` refuses to publish a run marked provisional.
    rec["run_context"] = ctx.finish()
    if ctx.provisional:
        rec["PROVISIONAL"] = ctx.why_provisional

    # The date and the build the numbers came from, which `scripts/figures.py`
    # and `scripts/bench-check.py` read.
    stamp.stamp(rec, BIN)
    print(json.dumps(rec, indent=2))
    if a.out:
        out = a.out if os.path.isabs(a.out) else os.path.join(ROOT, a.out)
        stamp.write(out, rec, binary=BIN, indent=2)
        print(f"\nwrote {out}", file=sys.stderr)


if __name__ == "__main__":
    main()
