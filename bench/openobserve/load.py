#!/usr/bin/env python3
"""Load a raw log file into OpenObserve, one record per log record.

Both stores must be given the same bytes, so this reproduces exactly what
`logpress ingest-file` does to a file before either store sees it, and nothing
else. Three rules, all mirrored from crates/agent/src/{ingest,mined}.rs:

  1. Records are folded: a line beginning with a space or a tab continues the
     record above it, so a Java stack trace is one record in both stores.
  2. Timestamps are synthetic and monotonic -- base 1_700_000_000_000_000_000 ns
     plus 1 ms per record, assigned before the record is built, so record n
     (1-based) carries base + n ms. A log file's own timestamps stay inside the
     body, so neither store gets an advantage from parsing them, and a corpus
     ingested twice produces identical bytes.
  3. Severity is read from the first 80 characters, first match wins in the
     order TRACE, DEBUG, INFO, WARN, ERROR, FATAL, defaulting to INFO/9.

Verified against logpress's own figures: this yields 179,993 records /
31,887,283 bytes on Loghub Hadoop and 207,632 / 61,407,564 on OpenStack, which
is what bench/results/storage.json records for the same files.

Field names are OpenObserve's own: `_timestamp` in microseconds, and `body`,
which is in OpenObserve's built-in full-text-index field list, so the stock
indexing behaviour applies to the log line exactly as it would for a real user.

Posting is done by a small pool of threads. A single stream of synchronous
POSTs leaves OpenObserve idle between batches, which would understate its
ingest rate and make a 16 M-record corpus take hours for no reason.
"""
import argparse
import base64
import json
import queue
import sys
import threading
import time
import urllib.error
import urllib.request

TS_BASE_NANOS = 1_700_000_000_000_000_000
TS_STEP_NANOS = 1_000_000
LEVELS = (("TRACE", 1), ("DEBUG", 5), ("INFO", 9),
          ("WARN", 13), ("ERROR", 17), ("FATAL", 21))


def severity(body):
    head = body[:80]
    for name, num in LEVELS:
        if name in head:
            return name, num
    return "INFO", 9


def records(path):
    """Yield folded records: an indented line continues the one above it."""
    cur = None
    with open(path, encoding="utf-8", errors="replace") as f:
        for line in f:
            line = line.rstrip("\n")
            if cur is not None and line[:1] in (" ", "\t"):
                cur += "\n" + line
                continue
            if cur is not None:
                yield cur
            cur = line
    if cur is not None:
        yield cur


class Poster(threading.Thread):
    def __init__(self, url, auth, q, errs):
        super().__init__(daemon=True)
        self.url, self.auth, self.q, self.errs = url, auth, q, errs

    def run(self):
        while True:
            payload = self.q.get()
            if payload is None:
                self.q.task_done()
                return
            for attempt in range(5):
                try:
                    req = urllib.request.Request(
                        self.url, data=payload, method="POST",
                        headers={"Content-Type": "application/json",
                                 "Authorization": "Basic " + self.auth})
                    resp = json.loads(urllib.request.urlopen(req, timeout=900).read())
                    # A 200 with per-stream `failed` counts is still a partial
                    # loss, and a storage number measured on a partial load is
                    # worthless. Treat any failure as fatal.
                    failed = sum(s.get("failed", 0) for s in resp.get("status", []))
                    if failed:
                        self.errs.append("rejected %d records: %s" % (failed, resp))
                    break
                except urllib.error.HTTPError as e:
                    if attempt == 4:
                        self.errs.append("HTTP %s: %s" % (e.code, e.read()[:400]))
                    time.sleep(1 + attempt)
                except Exception as e:      # connection reset under load
                    if attempt == 4:
                        self.errs.append(repr(e))
                    time.sleep(1 + attempt)
            self.q.task_done()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("file")
    ap.add_argument("--stream", required=True)
    ap.add_argument("--service", default="corpus")
    ap.add_argument("--org", default="default")
    ap.add_argument("--url", default="http://127.0.0.1:35080")
    ap.add_argument("--user", default="bench@logpress.local")
    ap.add_argument("--password", default="Benchmark#2026")
    ap.add_argument("--batch", type=int, default=5000)
    ap.add_argument("--workers", type=int, default=6)
    ap.add_argument("--limit", type=int, default=0, help="stop after N records")
    a = ap.parse_args()

    url = "%s/api/%s/%s/_json" % (a.url, a.org, a.stream)
    auth = base64.b64encode(("%s:%s" % (a.user, a.password)).encode()).decode()
    q, errs = queue.Queue(maxsize=a.workers * 2), []
    for _ in range(a.workers):
        Poster(url, auth, q, errs).start()

    svc = json.dumps(a.service)
    t0 = time.time()
    n, raw_bytes, buf = 0, 0, []
    for rec in records(a.file):
        n += 1
        raw_bytes += len(rec.encode()) + 1
        ns = TS_BASE_NANOS + n * TS_STEP_NANOS
        text, num = severity(rec)
        buf.append('{"_timestamp":%d,"body":%s,"severity_text":"%s",'
                   '"severity_number":%d,"service_name":%s}'
                   % (ns // 1000, json.dumps(rec), text, num, svc))
        if len(buf) >= a.batch:
            q.put(("[" + ",".join(buf) + "]").encode())
            buf = []
        if errs:
            break
        if a.limit and n >= a.limit:
            break
    if buf and not errs:
        q.put(("[" + ",".join(buf) + "]").encode())

    q.join()
    elapsed = time.time() - t0
    if errs:
        sys.exit("load failed: " + "; ".join(errs[:3]))
    print(json.dumps({"records": n, "raw_bytes": raw_bytes,
                      "seconds": round(elapsed, 2),
                      "records_per_sec": round(n / elapsed)}))


if __name__ == "__main__":
    main()
