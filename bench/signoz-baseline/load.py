#!/usr/bin/env python3
"""Load a log file into the SigNoz logs_v2 baseline table.

Shapes rows the way signoz-otel-collector does: a ULID per row, a resource
fingerprint, a 1800-second ts bucket, and the body stored verbatim. The point
of the exercise is a like-for-like storage comparison, so the record built here
must carry exactly what the logpress side is given and nothing more.
"""
import argparse
import json
import random
import sys
import urllib.request

CROCKFORD = "0123456789ABCDEFGHJKMNPQRSTVWXYZ"
LEVELS = {
    "TRACE": 1, "DEBUG": 5, "INFO": 9, "WARN": 13, "WARNING": 13,
    "ERROR": 17, "FATAL": 21, "CRITICAL": 21,
}


def ulid(rnd, ms):
    s = []
    v = ms
    for _ in range(10):
        s.append(CROCKFORD[v % 32])
        v //= 32
    s.reverse()
    return "".join(s) + "".join(rnd.choice(CROCKFORD) for _ in range(16))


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


def severity(body):
    head = body[:80]
    for name, num in LEVELS.items():
        if name in head:
            return name, num
    return "INFO", 9


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("file")
    ap.add_argument("--service", required=True)
    ap.add_argument("--ch", default="http://localhost:18123")
    ap.add_argument("--base-ts", type=int, default=1700000000000)
    ap.add_argument("--batch", type=int, default=20000)
    a = ap.parse_args()

    rnd = random.Random(20260818)
    fingerprint = "service.name=%s;hash:%d" % (a.service, rnd.getrandbits(48))
    url = "%s/?query=%s" % (
        a.ch, urllib.parse.quote("INSERT INTO signoz_logs.logs_v2 FORMAT JSONEachRow"))

    buf, n = [], 0
    ms = a.base_ts
    for body in records(a.file):
        ms += 1
        ns = ms * 1000000
        text, num = severity(body)
        buf.append(json.dumps({
            "ts_bucket_start": (ns // 1000000000) // 1800 * 1800,
            "resource_fingerprint": fingerprint,
            "timestamp": ns,
            "observed_timestamp": ns,
            "id": ulid(rnd, ms),
            "trace_id": "", "span_id": "", "trace_flags": 0,
            "severity_text": text, "severity_number": num,
            "body": body,
            "attributes_string": {}, "attributes_number": {}, "attributes_bool": {},
            "resources_string": {"service.name": a.service},
            "scope_name": "", "scope_version": "", "scope_string": {},
        }))
        n += 1
        if len(buf) >= a.batch:
            post(url, buf)
            buf = []
    if buf:
        post(url, buf)

    # The resource table gets one row per distinct label set, as SigNoz writes it.
    labels = json.dumps({"service.name": a.service})
    rurl = "%s/?query=%s" % (
        a.ch, urllib.parse.quote("INSERT INTO signoz_logs.logs_v2_resource FORMAT JSONEachRow"))
    post(rurl, [json.dumps({
        "labels": labels, "fingerprint": fingerprint,
        "seen_at_ts_bucket_start": (a.base_ts // 1000) // 1800 * 1800,
    })])
    print("loaded %d records" % n)


def post(url, lines):
    data = ("\n".join(lines) + "\n").encode()
    req = urllib.request.Request(url, data=data, method="POST")
    try:
        urllib.request.urlopen(req, timeout=300).read()
    except urllib.error.HTTPError as e:
        sys.exit("insert failed: %s" % e.read().decode()[:500])


if __name__ == "__main__":
    import urllib.parse
    main()
