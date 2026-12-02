#!/usr/bin/env python3
"""Query latency and pruning, logpress against OpenObserve, same corpus.

THIS NEEDS A QUIET MACHINE. bench/results/ab-harness-bias.json measured this
machine's own throughput wandering 11.6% over an afternoon, and a query pair is
milliseconds apart where an ingest pair is minutes apart. Every shape is
therefore run in counterbalanced blocks -- A B B A -- so that neither side
always takes the later position, and the harness reports what it could resolve
rather than assuming.

Latency alone is not the result. A query that returns fast because it read
almost nothing is a good result and has to be visible as one, so every shape
reports how much each side read:

  logpress      LOGPRESS_QUERY_STATS_JSON=1 on stderr: blocks_total,
                blocks_decoded, blocks_pruned_service, blocks_pruned_bloom,
                events_scanned, events_matched, bytes_decoded.
  OpenObserve   the _search response: scan_size, scan_records, idx_scan_size,
                took_detail, cached_ratio. Field names are read back from the
                live response rather than assumed, and whatever is absent is
                recorded as absent.

Three timing subjects, because two of them are not like-for-like:

  logpress_cli      a fresh process per query. What a logpress operator runs,
                    and it pays process start-up every time.
  logpress_server   `logpress query-server` over a unix socket, warm.
  openobserve       the HTTP API, warm.

Compare openobserve with logpress_server. logpress_cli is reported beside it
because it is the real user experience, not because it is a fair race.

`--no-cache` turns off *both* result caches, and that is not what it used to do.
It set `use_cache=false` on OpenObserve's search and left `query.result_cache`
on for logpress, so the flag that exists to remove caching from the comparison
was measuring logpress warm against OpenObserve cold -- in logpress's favour,
which is the direction that gets a benchmark believed and then disbelieved. Six
other harnesses in this tree set `LOGPRESS_QUERY_CACHE=0`; this one did not.
What that was worth is in `crates/agent/src/query/cache.rs`: 598 ms against
2.85 ms for the same substring search.
"""
import argparse
import base64
import http.client
import json
import os
import re
import socket
import statistics
import subprocess
import sys
import time
import urllib.error
import urllib.request
import contextlib

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(os.path.dirname(HERE))
BIN = os.path.join(REPO, "target/release/logpress")
sys.path.insert(0, os.path.join(REPO, "bench", "common"))
import hostinfo  # noqa: E402
import runctx  # noqa: E402
import stamp  # noqa: E402
OO_URL = "http://127.0.0.1:35080"
AUTH = base64.b64encode(b"bench@logpress.local:Benchmark#2026").decode()

# The corpus clock: TS_BASE_NANOS in crates/agent/src/ingest/mined.rs, one record a
# millisecond. Both stores were told the same thing, so both are asked the same
# window.
BASE_MS = 1700000000000


USE_CACHE = True


def clean_env():
    """The inherited environment with every `LOGPRESS_*` removed.

    The same rule `bench/query/measure.py` and `crates/agent/tests/common`
    follow: a contributor with a stray `export LOGPRESS_QUERY_PUSHDOWN=0` must
    not silently measure a different engine.
    """
    return {k: v for k, v in os.environ.items() if not k.startswith("LOGPRESS_")}


def lp_env():
    """What both logpress subjects are run with, cache setting included."""
    env = clean_env()
    env["LOGPRESS_QUERY_STATS_JSON"] = "1"
    if not USE_CACHE:
        env["LOGPRESS_QUERY_CACHE"] = "0"
    return env


class _UnixConnection(http.client.HTTPConnection):
    """`http.client` over a unix socket.

    Replaces a `curl` subprocess per timing. That subprocess cost was inside
    `logpress_server_ms`, which is why that column used to come out *larger*
    than `logpress_cli_ms` -- a warm server losing to a cold process start,
    which is not a thing that can happen and was the tell.
    """

    def __init__(self, path, timeout=600):
        super().__init__("localhost", timeout=timeout)
        self._unix_path = path

    def connect(self):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(self.timeout)
        s.connect(self._unix_path)
        self.sock = s


def oo_image_digest():
    """The OpenObserve image the compose file pins, from `.env`."""
    for name in (".env", ".env.example"):
        with contextlib.suppress(OSError), open(os.path.join(HERE, name)) as f:
            for line in f:
                if line.startswith("OO_DIGEST="):
                    return line.split("=", 1)[1].strip()
    return None


def oo_search(sql, start_us, end_us, size=100):
    body = json.dumps({"query": {
        "sql": sql, "start_time": start_us, "end_time": end_us,
        "from": 0, "size": size}}).encode()
    # OpenObserve's result cache is on by default and their own published
    # benchmark runs with use_cache=true, so that is the default here too. But a
    # 2.7 ms answer with result_cache_ratio 100 is a cache hit, not a scan, and
    # reporting it as query performance without saying so would be misleading.
    # --no-cache re-runs every shape with the cache off, which is what separates
    # "their inverted index is fast" from "their cache is warm".
    req = urllib.request.Request(
        "%s/api/default/_search?type=logs&use_cache=%s"
        % (OO_URL, "true" if USE_CACHE else "false"), data=body, method="POST")
    req.add_header("Authorization", "Basic " + AUTH)
    req.add_header("Content-Type", "application/json")
    t0 = time.perf_counter()
    raw = urllib.request.urlopen(req, timeout=600).read()
    wall = (time.perf_counter() - t0) * 1000.0
    d = json.loads(raw)
    stats = {k: d.get(k) for k in (
        "took", "total", "scan_size", "scan_records", "idx_scan_size",
        "file_count", "cached_ratio", "result_cache_ratio", "took_detail",
        "is_partial", "trace_id") if k in d}
    stats["_response_keys"] = sorted(d.keys())
    stats["_hits"] = len(d.get("hits") or [])
    return wall, stats


def lp_cli(args, data):
    env = lp_env()
    t0 = time.perf_counter()
    # `--explain` exists on `query` only; any other command refuses it.
    explain = ["--explain"] if args[:1] == ["query"] else []
    r = subprocess.run([BIN] + args + ["--data", data] + explain,
                       capture_output=True, text=True, env=env, check=False)
    wall = (time.perf_counter() - t0) * 1000.0
    if r.returncode != 0:
        sys.exit("logpress %s exited %d: %s" % (" ".join(args), r.returncode,
                                                r.stderr.strip()[:400]))
    stats = {}
    m = re.search(r"QUERYSTATS (\{.*\})", r.stderr)
    if m:
        try:
            stats = json.loads(m.group(1))
        except Exception:
            stats = {"_parse_failed": m.group(1)[:400]}
    stats["_exit"] = r.returncode
    stats["_stdout_lines"] = len(r.stdout.splitlines())
    return wall, stats


def lp_server(sock, path, payload):
    body = json.dumps(payload).encode()
    conn = _UnixConnection(sock)
    t0 = time.perf_counter()
    conn.request("POST", path, body, {"Content-Type": "application/json"})
    raw = conn.getresponse().read()
    wall = (time.perf_counter() - t0) * 1000.0
    conn.close()
    stats = {}
    try:
        for line in raw.decode().splitlines():
            if '"_summary"' in line:
                stats = json.loads(line)["_summary"]
    except Exception:
        pass
    return wall, stats


def shapes(stream, span_ms, needle, service):
    """The query shapes both stores can be asked, and how each is asked.

    Only shapes expressible on BOTH sides are here. Everything logpress cannot
    express -- regex, case-insensitive match, boolean combination, SUM/AVG,
    percentiles, ORDER BY a non-time field -- is in README.md as a capability
    difference rather than a latency row, because a missing feature is not a
    slow one.
    """
    BASE_MS * 1000
    (BASE_MS + span_ms) * 1000
    lo_rfc = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(BASE_MS / 1000))
    hi_rfc = time.strftime("%Y-%m-%dT%H:%M:%SZ",
                           time.gmtime((BASE_MS + span_ms) / 1000 + 1))
    win = ["--since", lo_rfc, "--until", hi_rfc]
    return [
        {
            "name": "window_tail_100_desc",
            "asks": "the newest 100 rows in the window; what a log UI opens with",
            "lp_cli": ["query"] + win + ["--order", "desc", "--limit", "100"],
            "lp_http": ("/v1/query", {"since": lo_rfc, "until": hi_rfc,
                                      "order": "desc", "limit": 100}),
            "oo_sql": "SELECT * FROM %s ORDER BY _timestamp DESC LIMIT 100" % stream,
            "oo_size": 100,
        },
        {
            "name": "severity_floor_error",
            "asks": "every ERROR-or-worse row in the window",
            "lp_cli": ["query"] + win + ["--min-severity", "17", "--limit", "100"],
            "lp_http": ("/v1/query", {"since": lo_rfc, "until": hi_rfc,
                                      "min_severity": 17, "limit": 100}),
            "oo_sql": "SELECT * FROM %s WHERE severity_number >= 17 "
                      "LIMIT 100" % stream,
            "oo_size": 100,
        },
        {
            "name": "substring_case_sensitive",
            "asks": "rows whose body contains a literal string, case-sensitive. "
                    "logpress decodes every block; str_match is OpenObserve's "
                    "matching semantic and also scans.",
            "lp_cli": ["query"] + win + ["--contains", needle, "--limit", "100"],
            "lp_http": ("/v1/query", {"since": lo_rfc, "until": hi_rfc,
                                      "contains": needle, "limit": 100}),
            "oo_sql": "SELECT * FROM %s WHERE str_match(body, '%s') "
                      "LIMIT 100" % (stream, needle),
            "oo_size": 100,
        },
        {
            "name": "substring_indexed_match_all",
            "asks": "the same question asked the way OpenObserve would ask it: "
                    "match_all uses the inverted index. logpress has no "
                    "equivalent, so its column here is the same full scan.",
            "lp_cli": ["query"] + win + ["--contains", needle, "--limit", "100"],
            "lp_http": ("/v1/query", {"since": lo_rfc, "until": hi_rfc,
                                      "contains": needle, "limit": 100}),
            "oo_sql": "SELECT * FROM %s WHERE match_all('%s') "
                      "LIMIT 100" % (stream, needle),
            "oo_size": 100,
            "note": "NOT like-for-like; match_all is case-insensitive and indexed.",
        },
        {
            "name": "histogram_1m",
            "asks": "a count per one-minute bucket over the window",
            "lp_cli": ["query"] + win + ["--histogram", "1m", "--limit", "0"],
            "lp_http": ("/v1/aggregate", {"since": lo_rfc, "until": hi_rfc,
                                          "histogram": "1m"}),
            "oo_sql": "SELECT histogram(_timestamp, '1 minute') AS b, "
                      "count(*) AS n FROM %s GROUP BY b ORDER BY b" % stream,
            "oo_size": 10000,
        },
        {
            "name": "group_by_severity",
            "asks": "row count per severity over the window",
            "lp_cli": ["query"] + win + ["--group-by", "severity", "--limit", "0"],
            "lp_http": ("/v1/aggregate", {"since": lo_rfc, "until": hi_rfc,
                                          "group_by": "severity"}),
            "oo_sql": "SELECT severity_number, count(*) AS n FROM %s "
                      "GROUP BY severity_number ORDER BY n DESC" % stream,
            "oo_size": 1000,
        },
        {
            "name": "count_window",
            "asks": "how many rows in the window. logpress answers this from "
                    "minute counters in meta.db and opens no block at all, "
                    "which is the point of the shape.",
            "lp_cli": ["count"] + win,
            "lp_http": None,
            "oo_sql": "SELECT count(*) AS n FROM %s" % stream,
            "oo_size": 10,
        },
    ]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--stream", required=True,
                    help="OpenObserve stream, already loaded")
    ap.add_argument("--lp-data", required=True,
                    help="logpress data dir holding the same corpus")
    ap.add_argument("--span-ms", type=int, required=True,
                    help="record count of the corpus; one record a millisecond")
    ap.add_argument("--needle", required=True,
                    help="literal that occurs in the corpus body")
    ap.add_argument("--service", default="corpus")
    ap.add_argument("--blocks", type=int, default=5,
                    help="counterbalanced blocks; each is 4 timings a side")
    ap.add_argument("--warmup", type=int, default=10,
                    help="timings to discard per shape. Not only for caches: an "
                         "idle CPU is a slow one, and on this machine a fixed "
                         "single-threaded loop took 2.60s, 0.50s then 0.34s "
                         "back to back. Two warmups measured the wake-up.")
    ap.add_argument("--no-cache", action="store_true",
                    help="turn off BOTH result caches -- OpenObserve's "
                         "use_cache=false and logpress's LOGPRESS_QUERY_CACHE=0 "
                         "-- so both latencies are real scans")
    ap.add_argument("--out", default=os.path.join(
        REPO, "bench/results/openobserve-query.json"))
    a = ap.parse_args()

    global USE_CACHE
    USE_CACHE = not a.no_cache

    # Whether the machine was warm and quiet while the timings were taken; a
    # run that was not is marked provisional.
    ctx = runctx.Run(warmup=a.warmup).start()

    sock = os.path.join(HERE, ".lpquery.sock")
    if os.path.exists(sock):
        os.remove(sock)
    # Spawned with the same environment the CLI subject gets, so the two
    # logpress columns are the same engine asked the same way. It used to take
    # the ambient one, which left its result cache on however `--no-cache` was
    # set.
    srv = subprocess.Popen(
        [BIN, "query-server", "--data", a.lp_data, "--listen", "unix:%s" % sock],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=lp_env())
    for _ in range(300):
        if os.path.exists(sock):
            break
        time.sleep(0.1)

    lo_us = BASE_MS * 1000
    hi_us = (BASE_MS + a.span_ms) * 1000

    result = {
        "question": "For the same question over the same corpus, how long does "
                    "each store take and how much does each read?",
        "date": time.strftime("%Y-%m-%d"),
        "harness": "bench/openobserve/measure_query.py",
        "binary": hostinfo.binary_stamp(BIN),
        "openobserve_image_digest": oo_image_digest(),
        "use_cache": USE_CACHE,
        "status": "IN PROGRESS",
        "machine_caveat": "Latency only means anything on a quiet machine. See "
                          "bench/results/ab-harness-bias.json.",
        "corpus": {"stream": a.stream, "logpress_data": a.lp_data,
                   "span_ms": a.span_ms, "needle": a.needle},
        "shapes": {},
    }

    try:
        for sh in shapes(a.stream, a.span_ms, a.needle, a.service):
            name = sh["name"]
            print("shape %s" % name, file=sys.stderr, flush=True)
            row = {"asks": sh["asks"], "oo_sql": sh["oo_sql"]}
            if "note" in sh:
                row["note"] = sh["note"]

            for _ in range(a.warmup):
                with contextlib.suppress(Exception):
                    oo_search(sh["oo_sql"], lo_us, hi_us, sh["oo_size"])
                lp_cli(sh["lp_cli"], a.lp_data)
                if sh["lp_http"]:
                    lp_server(sock, sh["lp_http"][0], sh["lp_http"][1])

            oo_t, lpc_t, lps_t = [], [], []
            oo_stats = lpc_stats = lps_stats = None
            err = {}
            # A B B A within each block, so neither side always runs second.
            for b in range(a.blocks):
                order = ["oo", "lp", "lp", "oo"] if b % 2 == 0 else \
                        ["lp", "oo", "oo", "lp"]
                for who in order:
                    if who == "oo":
                        try:
                            t, s = oo_search(sh["oo_sql"], lo_us, hi_us,
                                             sh["oo_size"])
                            oo_t.append(t)
                            oo_stats = s
                        except Exception as e:
                            err["openobserve"] = str(e)[:300]
                    else:
                        t, s = lp_cli(sh["lp_cli"], a.lp_data)
                        lpc_t.append(t)
                        lpc_stats = s
                        if sh["lp_http"]:
                            t, s = lp_server(sock, sh["lp_http"][0],
                                             sh["lp_http"][1])
                            lps_t.append(t)
                            lps_stats = s

            def summarise(ts):
                if not ts:
                    return None
                return {
                    "n": len(ts),
                    "median_ms": round(statistics.median(ts), 3),
                    "min_ms": round(min(ts), 3),
                    "max_ms": round(max(ts), 3),
                    "mean_ms": round(statistics.mean(ts), 3),
                    "sd_ms": round(statistics.stdev(ts), 3) if len(ts) > 1 else 0.0,
                    "samples_ms": [round(x, 3) for x in ts],
                }

            row["openobserve"] = {"latency": summarise(oo_t), "read": oo_stats}
            row["logpress_cli"] = {"latency": summarise(lpc_t), "read": lpc_stats}
            row["logpress_server"] = {"latency": summarise(lps_t),
                                      "read": lps_stats}
            if err:
                row["errors"] = err
            result["shapes"][name] = row
            with open(a.out, "w") as f:
                json.dump(result, f, indent=1)
    finally:
        srv.terminate()
        try:
            srv.wait(timeout=30)
        except subprocess.TimeoutExpired:
            srv.kill()
        if os.path.exists(sock):
            os.remove(sock)

    result["status"] = "COMPLETE"
    result["run_context"] = ctx.finish()
    if ctx.provisional:
        result["PROVISIONAL"] = ctx.why_provisional
    stamp.write(a.out, result, binary=BIN)
    print("wrote %s" % a.out, file=sys.stderr)


if __name__ == "__main__":
    main()
