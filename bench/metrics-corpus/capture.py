#!/usr/bin/env python3
"""Scrape Prometheus exposition endpoints at a fixed interval and record them verbatim.

What this writes is the *raw exposition text*, byte for byte, with a timestamp
header per scrape. Nothing is parsed here. That is deliberate: parsing is itself
a transformation, and if the corpus were only ever available post-parse then
nobody could audit whether the parse was faithful. `build_corpus.py` turns this
into the canonical form; this file is the provenance underneath it.

Output layout, one append-only file per target:

    raw/<target>.txt
        ### <epoch_millis> <status> <byte_count>\\n
        <body bytes>\\n

A failed scrape is recorded with a non-200 status and a zero byte count rather
than being skipped, because the *rate* of missed scrapes is one of the corpus
invariants `verify_corpus.py` checks, and a silently dropped scrape would make a
flaky capture look like a clean one.

Scrape timing is anchored to a fixed grid rather than sleeping a fixed interval
after each request. Sleeping accumulates the request duration into the interval,
which would make the capture's own latency look like clock jitter -- and jitter
is precisely what decides whether implicit timestamps are viable.
"""

import argparse
import json
import os
import signal
import sys
import time
import urllib.error
import urllib.request

STOP = False


def _stop(signum, frame):
    global STOP
    STOP = True


def scrape(url, timeout):
    """Fetch one exposition body. Returns (status, body_bytes)."""
    try:
        with urllib.request.urlopen(url, timeout=timeout) as r:
            return r.status, r.read()
    except urllib.error.HTTPError as e:
        return e.code, b""
    except Exception:
        # Connection refused, DNS, timeout, reset. All the same to the corpus:
        # a scrape that produced nothing at a moment when one was due.
        return 0, b""


def main():
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--target", action="append", required=True, metavar="NAME=URL",
                    help="repeatable, e.g. --target node=http://127.0.0.1:39100/metrics")
    ap.add_argument("--interval", type=float, default=15.0, help="seconds between scrapes")
    ap.add_argument("--hours", type=float, required=True)
    ap.add_argument("--out", required=True, help="output directory")
    ap.add_argument("--timeout", type=float, default=10.0)
    args = ap.parse_args()

    targets = []
    for spec in args.target:
        if "=" not in spec:
            sys.exit(f"--target must be NAME=URL, got {spec!r}")
        name, url = spec.split("=", 1)
        targets.append((name, url))

    raw_dir = os.path.join(args.out, "raw")
    os.makedirs(raw_dir, exist_ok=True)

    signal.signal(signal.SIGINT, _stop)
    signal.signal(signal.SIGTERM, _stop)

    handles = {n: open(os.path.join(raw_dir, f"{n}.txt"), "wb") for n, _ in targets}
    counts = {n: {"ok": 0, "fail": 0, "bytes": 0} for n, _ in targets}

    start = time.time()
    deadline = start + args.hours * 3600.0
    # The grid is absolute, so a slow scrape delays that scrape and not the next.
    tick = 0
    meta = {
        "started_unix": start,
        "interval_secs": args.interval,
        "hours": args.hours,
        "targets": dict(targets),
    }

    while not STOP:
        due = start + tick * args.interval
        now = time.time()
        if due > now:
            time.sleep(min(due - now, 1.0))
            if time.time() < due:
                continue
        if due >= deadline:
            break
        tick += 1

        for name, url in targets:
            t_ms = int(time.time() * 1000)
            status, body = scrape(url, args.timeout)
            h = handles[name]
            h.write(f"### {t_ms} {status} {len(body)}\n".encode())
            if body:
                h.write(body)
                if not body.endswith(b"\n"):
                    h.write(b"\n")
            c = counts[name]
            if status == 200 and body:
                c["ok"] += 1
                c["bytes"] += len(body)
            else:
                c["fail"] += 1

        if tick % 40 == 0:
            for h in handles.values():
                h.flush()
            elapsed = time.time() - start
            done = min(1.0, elapsed / (args.hours * 3600.0))
            print(f"[{elapsed/60:6.1f} min] {done*100:5.1f}%  " +
                  "  ".join(f"{n}:{counts[n]['ok']}ok/{counts[n]['fail']}fail"
                            for n, _ in targets), flush=True)

    for h in handles.values():
        h.flush()
        h.close()

    meta["ended_unix"] = time.time()
    meta["scrapes"] = counts
    meta["ticks"] = tick
    with open(os.path.join(args.out, "capture.json"), "w") as f:
        json.dump(meta, f, indent=2)
    print(json.dumps(meta["scrapes"], indent=2))
    print(f"captured {tick} ticks over {(meta['ended_unix']-start)/60:.1f} min into {args.out}")


if __name__ == "__main__":
    main()
