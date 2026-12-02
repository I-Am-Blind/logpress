#!/usr/bin/env python3
"""Measure what one compaction merge does and what it costs.

Three questions, all of them about moving compaction off the writer thread:

  M1  Does a local re-merge mint a template id or an attribute key id? If it
      does, a compactor thread cannot hold read-only snapshots of the miner and
      the key dictionary, because two allocators that both hand out `len()`
      would issue the same id twice.

  M2  Where does a merge's time go? Specifically, what fraction of it is
      `Store::load_stacks`, which opens and scans the stacks table of every day
      file in the store on every merge.

  M3  What the change is worth: the shipped ingest time against the time with
      compaction forced to run throughout.

The agent binary must be built from a tree carrying the merge_trace hooks. It
writes one JSON line per merge to $LOGPRESS_MERGE_TRACE; this file starts the
agent, posts the corpus, and reduces those lines.

The load is bench/corpus30/measure.py's `load()` in every respect that touches
the store -- one keep-alive connection, requests in day order, SIGTERM at the
end -- and differs only in passing a config and an environment of its own.
"""

import argparse
import http.client
import json
import os
import shutil
import signal
import statistics
import struct
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
HERE = os.path.dirname(os.path.abspath(__file__))


def frames(path):
    """Yield each length-prefixed OTLP request in one .otlpstream file."""
    with open(path, "rb") as f:
        while True:
            head = f.read(4)
            if len(head) < 4:
                return
            (n,) = struct.unpack(">I", head)
            body = f.read(n)
            if len(body) < n:
                raise SystemExit(f"{path} ends mid-request; the file is truncated")
            yield body


def clean_env(extra=None):
    env = {k: v for k, v in os.environ.items() if not k.startswith("LOGPRESS_")}
    env["LOGPRESS_LOG"] = "error"
    env.update(extra or {})
    return env


def stats(binary, config, data):
    out = subprocess.run([binary, "--config", config, "--data", data, "stats", "--json"],
                         capture_output=True, text=True, env=clean_env(), check=False)
    if out.returncode != 0:
        sys.exit(f"stats failed: {out.stderr[:400]}")
    return json.loads(out.stdout)


def load(binary, config, corpus, data, port, trace=None):
    """Start an agent, post every request in day order, stop it, report stats."""
    shutil.rmtree(data, ignore_errors=True)
    os.makedirs(data, exist_ok=True)
    if trace and os.path.exists(trace):
        os.unlink(trace)
    # System temp dir, not the data directory or bench scratch: nothing
    # measured crosses this socket. portability-ok. sun_path caps at 104
    # bytes on macOS, which a deep repo-relative path can exceed.
    sock = os.path.join(tempfile.gettempdir(),
                        f"lp-compact-{os.getpid()}-{port}.sock")
    if os.path.exists(sock):
        os.unlink(sock)

    log_path = data + ".agent.log"
    log = open(log_path, "w")
    env = clean_env({"LOGPRESS_MERGE_TRACE": trace} if trace else None)
    agent = subprocess.Popen(
        [binary, "--config", config, "--data", data, "run",
         "--socket", sock, "--otlp-listen", f"tcp:127.0.0.1:{port}"],
        env=env, stdout=subprocess.DEVNULL, stderr=log)

    def die(message):
        agent.terminate()
        agent.wait(timeout=60)
        log.close()
        sys.exit(f"{message}\nagent log: {log_path}")

    conn = None
    for _ in range(200):
        if agent.poll() is not None:
            die(f"the agent exited during startup with code {agent.returncode}")
        try:
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=120)
            conn.connect()
            break
        except OSError:
            time.sleep(0.05)
    if conn is None:
        die(f"the agent never accepted a connection on port {port}")

    started = time.time()
    posted = sent = 0
    otlp_dir = os.path.join(corpus, "otlp")
    for name in sorted(os.listdir(otlp_dir)):
        for body in frames(os.path.join(otlp_dir, name)):
            conn.request("POST", "/v1/logs", body,
                         {"Content-Type": "application/x-protobuf",
                          "Content-Length": str(len(body))})
            resp = conn.getresponse()
            payload = resp.read()
            if resp.status != 200:
                die(f"the receiver returned {resp.status}: {payload[:200]!r}")
            posted += 1
            sent += len(body)
        print(f"  loaded {name}  ({posted} requests, {sent / 1e9:.2f} GB)", file=sys.stderr)
    conn.close()

    agent.send_signal(signal.SIGTERM)
    agent.wait(timeout=300)
    log.close()
    elapsed = time.time() - started
    return {"requests": posted, "bytes_posted": sent,
            "seconds": round(elapsed, 2), "stats": stats(binary, config, data)}


def read_trace(path):
    if not path or not os.path.exists(path):
        return []
    out = []
    with open(path) as f:
        for line in f:
            line = line.strip()
            if line:
                out.append(json.loads(line))
    return out


SPANS = ["select_ms", "load_stacks_ms", "decode_ms", "repack_ms",
         "seal_ms", "persist_tables_ms", "replace_blocks_ms"]


def pct(x, n):
    return round(100.0 * x / n, 2) if n else 0.0


def summarise(merges):
    """Reduce the per-merge records to the three answers."""
    if not merges:
        return {"merges": 0}

    minted_t = [m["templates_after"] - m["templates_before"] for m in merges]
    minted_k = [m["keys_after"] - m["keys_before"] for m in merges]

    # The measured cost of a merge, with the trace's own extra day_stamps call
    # taken back out.
    totals = [m["total_ms"] - m.get("trace_overhead_ms", 0.0) for m in merges]
    grand = sum(totals)
    span_totals = {s: sum(m[s] for m in merges) for s in SPANS}
    accounted = sum(span_totals.values())

    by_days = {}
    for m in merges:
        by_days.setdefault(m["day_files"], []).append(m)

    return {
        "merges": len(merges),
        "m1_id_allocation": {
            "template_ids_minted_total": sum(minted_t),
            "key_ids_minted_total": sum(minted_k),
            "merges_that_minted_a_template": sum(1 for v in minted_t if v),
            "merges_that_minted_a_key": sum(1 for v in minted_k if v),
            "max_minted_in_one_merge": {"templates": max(minted_t), "keys": max(minted_k)},
            "events_re_mined_total": sum(m["remined_events"] for m in merges),
            "events_merged_total": sum(m["events_in"] for m in merges),
        },
        "m2_where_the_time_goes": {
            "merge_ms": {
                "total": round(grand, 1),
                "mean": round(grand / len(merges), 2),
                "median": round(statistics.median(totals), 2),
                "min": round(min(totals), 2),
                "max": round(max(totals), 2),
            },
            "span_ms_total": {k: round(v, 1) for k, v in span_totals.items()},
            "span_pct_of_merge": {k: pct(v, grand) for k, v in span_totals.items()},
            "unaccounted_pct": pct(grand - accounted, grand),
            "load_stacks_vs_day_files": [
                {
                    "day_files": d,
                    "merges": len(g),
                    "load_stacks_ms_mean": round(statistics.mean(x["load_stacks_ms"] for x in g), 2),
                    "stack_rows_mean": round(statistics.mean(x["stack_rows"] for x in g), 1),
                }
                for d, g in sorted(by_days.items())
            ],
        },
        "per_merge": merges,
    }


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--binary", default=os.path.join(ROOT, "target", "release", "logpress"))
    ap.add_argument("--corpus", default=os.path.join(ROOT, "bench", "data", "corpus30"))
    ap.add_argument("--data", default=os.path.join(ROOT, "bench", "data", "compact-trace-store"))
    ap.add_argument("--config", default=os.path.join(HERE, "logpress.toml"))
    ap.add_argument("--trace", default=os.path.join(ROOT, "bench", "data", "compact-trace.jsonl"))
    ap.add_argument("--port", type=int, default=14461)
    ap.add_argument("--out", default=os.path.join(HERE, "run.json"))
    a = ap.parse_args()

    run = load(a.binary, a.config, a.corpus, a.data, a.port, a.trace)
    merges = read_trace(a.trace)
    result = {"load": run, **summarise(merges)}
    with open(a.out, "w") as f:
        json.dump(result, f, indent=1)
    slim = {k: v for k, v in result.items() if k != "per_merge"}
    slim.pop("load", None)
    print(json.dumps({"load": {k: v for k, v in run.items() if k != "stats"}, **slim}, indent=1))


if __name__ == "__main__":
    main()
