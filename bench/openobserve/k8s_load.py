#!/usr/bin/env python3
"""Load the prepared K8s JSONL corpus into OpenObserve, records passed through
unchanged.

This is the counterpart of load.py for OpenObserve's own synthetic corpus. The
difference is that there is nothing to derive here: k8s_prepare.py has already
produced the exact records, so every line goes to OpenObserve verbatim and the
same file goes to logpress verbatim. Neither store is handed anything the other
was not.

Records are shipped as a JSON array to /api/{org}/{stream}/_json, which is
OpenObserve's own documented ingest endpoint.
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
                    failed = sum(s.get("failed", 0) for s in resp.get("status", []))
                    if failed:
                        self.errs.append("rejected %d records: %s" % (failed, resp))
                    break
                except urllib.error.HTTPError as e:
                    if attempt == 4:
                        self.errs.append("HTTP %s: %s" % (e.code, e.read()[:400]))
                    time.sleep(1 + attempt)
                except Exception as e:
                    if attempt == 4:
                        self.errs.append(repr(e))
                    time.sleep(1 + attempt)
            self.q.task_done()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("file")
    ap.add_argument("--stream", default="logs_bench",
                    help="their query set names the stream logs_bench")
    ap.add_argument("--url", required=True, help="e.g. http://10.0.0.4:35080")
    ap.add_argument("--org", default="default")
    ap.add_argument("--user", default="bench@logpress.local")
    ap.add_argument("--password", default="Benchmark#2026")
    ap.add_argument("--batch", type=int, default=5000)
    ap.add_argument("--workers", type=int, default=8)
    ap.add_argument("--progress-every", type=int, default=5_000_000)
    a = ap.parse_args()

    url = "%s/api/%s/%s/_json" % (a.url, a.org, a.stream)
    auth = base64.b64encode(("%s:%s" % (a.user, a.password)).encode()).decode()
    q, errs = queue.Queue(maxsize=a.workers * 2), []
    for _ in range(a.workers):
        Poster(url, auth, q, errs).start()

    t0 = time.time()
    n, raw, buf = 0, 0, []
    with open(a.file, encoding="utf-8", errors="replace") as f:
        for line in f:
            line = line.rstrip("\n")
            if not line:
                continue
            n += 1
            raw += len(line.encode()) + 1
            buf.append(line)
            if len(buf) >= a.batch:
                q.put(("[" + ",".join(buf) + "]").encode())
                buf = []
            if errs:
                break
            if a.progress_every and n % a.progress_every == 0:
                el = time.time() - t0
                print("  %d records, %.0f rec/s" % (n, n / el), flush=True)
    if buf and not errs:
        q.put(("[" + ",".join(buf) + "]").encode())

    q.join()
    elapsed = time.time() - t0
    if errs:
        sys.exit("load failed: " + "; ".join(errs[:3]))
    print(json.dumps({"records": n, "raw_bytes": raw,
                      "seconds": round(elapsed, 2),
                      "records_per_sec": round(n / elapsed)}))


if __name__ == "__main__":
    main()
