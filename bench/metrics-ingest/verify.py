#!/usr/bin/env python3
"""Every point, out of a sealed block, bit for bit.

The unit tests in `crates/otlp/src/metrics.rs` prove the decode and the
export are inverses; the integration tests prove a point survives the receiver.
Neither reads a point back out of a *sealed, compressed block*, and that is the
step where a lossy column encoding would show up.

So this ingests a bounded slice of the real corpus, seals it, reads every row
back through `logpress query --json`, and checks each one against the corpus.

Values are compared as IEEE-754 bit patterns, never as printed text. Two
different f64 values can print identically, and a check comparing printed forms
would report a lossy store as lossless. That is `bench/metrics-poc/src/corpus.rs`'s
rule and it is not weaker here.

Run:  python3 bench/metrics-ingest/verify.py --corpus <canonical-dir> --ticks 40
"""

import argparse
import json
import math
import os
import struct
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import measure


def parse_value(text):
    """The receiver's text form, read back as the f64 it came from.

    Only parsing is reimplemented here, never formatting. The question this
    file asks is whether the number survived, and that is answered by parsing
    whatever the store printed and comparing bits.
    """
    if text.startswith("NaN:"):
        return struct.unpack(">d", bytes.fromhex(text[4:]))[0]
    return float(text)


def millis(stamp):
    """The RFC 3339 stamp `query --json` prints, as epoch milliseconds.

    Milliseconds because that is the resolution the capture recorded; a
    Prometheus scrape stamps one time for the whole pass.
    """
    from datetime import datetime, timezone

    return int(
        datetime.strptime(stamp, "%Y-%m-%dT%H:%M:%S.%fZ")
        .replace(tzinfo=timezone.utc)
        .timestamp()
        * 1000
    )


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--corpus", required=True)
    ap.add_argument("--ticks", type=int, default=40)
    ap.add_argument("--tmp", default=None,
                    help="where the store sealed and read back here is built; "
                         "default is bench/out/scratch, which is checked for "
                         "being a real filesystem")
    ap.add_argument("--bin", help="override the binary under test")
    args = ap.parse_args()

    if args.bin:
        measure.BIN = args.bin

    corpus = measure.Corpus(args.corpus, args.ticks)
    measure.RESOURCE_ATTRS.clear()
    for s in corpus.series.values():
        target = s.get("target", "synthetic")
        measure.RESOURCE_ATTRS.setdefault(target, corpus.resource_attrs(target))
    points = measure.encoded_points(corpus)
    bodies = measure.requests_by_tick(points, 1)

    # measure's scratch module rather than a second loader here, on the same
    # rule as everything else in this file: nothing measure already has is
    # reimplemented. The old default was /tmp/lp-metrics-verify, and a
    # bit-for-bit check cannot be flattered by RAM the way a timing can -- but
    # it would then be sealing and reading every block on a filesystem no
    # result in this directory was taken on, and whether a value survives a
    # sealed block is the whole question here. A --tmp given on the command
    # line gets the same check.
    args.tmp = args.tmp or measure.scratch.scratch("metrics-verify")
    measure.scratch.check(args.tmp)
    data = os.path.join(args.tmp, "verify")
    os.makedirs(args.tmp, exist_ok=True)
    measure.ingest("verify", data, "/v1/metrics", bodies, len(points))

    out = subprocess.run(
        [
            measure.BIN, "--data", data, "query", "--json",
            "--since", "4000d", "--limit", str(len(points) + 1),
        ],
        capture_output=True,
        text=True,
        env=measure.clean_env(), check=False,
    )
    rows = [json.loads(line) for line in out.stdout.splitlines() if line.strip()]
    if len(rows) != len(points):
        raise SystemExit(f"queried {len(rows)} rows for {len(points)} points")

    # What went in: (metric name, timestamp) -> the multiset of value bits.
    #
    # Keyed without the labels because `query --json` renders a row as text and
    # the labels are attributes it does not print. The name, the instant and
    # the value are what a losslessness claim about the *number* rests on, and
    # the value is compared as bits.
    want = {}
    for sid, t_ms, value in corpus.points:
        key = (corpus.series[sid]["name"], t_ms)
        want.setdefault(key, []).append(struct.pack(">d", value))

    checked, mismatches = 0, []
    for r in rows:
        body = r.get("body", "")
        name, _, text = body.rpartition(" ")
        key = (name, millis(r["time"]))
        bits = struct.pack(">d", parse_value(text))
        if key not in want or bits not in want[key]:
            if len(mismatches) < 10:
                mismatches.append(body)
            continue
        want[key].remove(bits)
        if not want[key]:
            del want[key]
        checked += 1

    result = {
        "points": len(points),
        "rows_read_back": len(rows),
        "matched_bit_for_bit": checked,
        "unmatched_rows": len(rows) - checked,
        "points_never_seen": sum(len(v) for v in want.values()),
        "examples": mismatches,
    }
    print(json.dumps(result, indent=2))
    if checked != len(points) or want:
        raise SystemExit("the store did not return every point bit for bit")
    # NaN is the case a naive check gets wrong, so say whether the corpus had any.
    nans = sum(1 for _, _, v in corpus.points if math.isnan(v))
    print(f"({nans} of them NaN, compared by payload rather than by equality)", file=sys.stderr)


if __name__ == "__main__":
    main()
