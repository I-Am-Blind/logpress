#!/usr/bin/env python3
"""Cost and selectivity of a per-block bloom filter over whole value tokens.

Every row of a store is read back, and each body is scanned for four token
shapes: UUIDs, hex runs of 8 or more, IPv4 addresses and integers. Distinct
tokens are counted per block, and a bloom filter at 1% false positives is
sized from the count (9.585 bits per token). Rows are assigned to blocks by
the `blocks` time ranges in the day files.

Shapes are taken in order (UUIDs, hex runs, IPv4, integers), and each match
is removed from the body before the next shape is searched, so groups inside
a UUID are not counted again as hex runs or integers.

    python3 bench/token-bloom/measure.py --bin target/release/logpress \
        --store bench/data/corpus30-store --needle 426f2d31-7fb6-fbd9-4b0a-1fedccb65234 \
        --out bench/results/token-bloom.json
"""

import argparse
import bisect
import datetime
import glob
import json
import math
import os
import re
import sqlite3
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, os.path.join(ROOT, "bench", "common"))
import stamp  # noqa: E402

RX = {
    "uuid": re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}"),
    "hex": re.compile(r"\b(?=[0-9a-f]*[a-f])(?=[0-9a-f]*[0-9])[0-9a-f]{8,}\b"),
    "ipv4": re.compile(r"\b\d{1,3}(?:\.\d{1,3}){3}\b"),
    "int": re.compile(r"\b\d+\b"),
}
BITS_PER_TOKEN = -math.log(0.01) / math.log(2) ** 2


def read_blocks(store):
    blocks = []
    for f in sorted(glob.glob(os.path.join(store, "logs-*.db"))):
        con = sqlite3.connect(f"file:{f}?mode=ro", uri=True)
        q = "select ts_min, ts_max, n_events, stored_bytes from blocks"
        blocks.extend(con.execute(q).fetchall())
        con.close()
    return sorted(blocks)


def nanos(t):
    dt = datetime.datetime.strptime(t[:19], "%Y-%m-%dT%H:%M:%S")
    dt = dt.replace(tzinfo=datetime.timezone.utc)
    return int(dt.timestamp()) * 10**9 + int(t[20:23]) * 10**6


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True)
    ap.add_argument("--store", required=True)
    ap.add_argument("--needle", required=True, help="a whole token to locate")
    ap.add_argument("--out", default="")
    a = ap.parse_args()
    binary = os.path.abspath(a.bin)

    blocks = read_blocks(a.store)
    starts = [b[0] for b in blocks]
    seen = [{k: set() for k in RX} for _ in blocks]
    rows = [0] * len(blocks)
    holding = set()

    def take(line):
        if not line.strip():
            return
        r = json.loads(line)
        if "_summary" in r:
            return
        ns = nanos(r["time"])
        i = bisect.bisect_right(starts, ns) - 1
        while i > 0 and not blocks[i][0] <= ns <= blocks[i][1]:
            i -= 1
        rows[i] += 1
        body = r["body"]
        for k, rx in RX.items():
            seen[i][k].update(rx.findall(body))
            body = rx.sub(" ", body)
        if a.needle in r["body"]:
            holding.add(i)

    env = dict(os.environ, LOGPRESS_QUERY_CACHE="0")
    p = subprocess.Popen([binary, "query", "--data", a.store, "--since",
                          "2000-01-01T00:00:00Z", "--limit", "1000000000", "--json"],
                         stdout=subprocess.PIPE, env=env, text=True)
    buf = ""
    for chunk in iter(lambda: p.stdout.read(1 << 20), ""):
        buf += chunk
        *lines, buf = buf.split("\n")
        for line in lines:
            take(line)
    take(buf)
    p.wait()

    per_block = []
    for i, (_, _, n_events, stored) in enumerate(blocks):
        counts = {k: len(seen[i][k]) for k in RX}
        bloom = math.ceil(sum(counts.values()) * BITS_PER_TOKEN / 8)
        ids = math.ceil((counts["uuid"] + counts["hex"]) * BITS_PER_TOKEN / 8)
        per_block.append({"events": n_events, "rows_read": rows[i], "distinct": counts,
                          "bloom_bytes_1pct": bloom, "uuid_hex_bloom_bytes_1pct": ids,
                          "stored_bytes": stored})
    bloom_total = sum(b["bloom_bytes_1pct"] for b in per_block)
    stored_total = sum(b["stored_bytes"] for b in per_block)
    doc = {
        "question": "What would a per-block bloom filter over whole value tokens "
                    "cost in bytes, and how many blocks would it rule out for a "
                    "needle that is one whole token?",
        "harness": "bench/token-bloom/measure.py",
        "store": os.path.abspath(a.store),
        "token_shapes": {k: v.pattern for k, v in RX.items()},
        "blocks": len(blocks),
        "bloom_bytes_total": bloom_total,
        "stored_bytes_total": stored_total,
        "bloom_share_of_stored": round(bloom_total / stored_total, 4),
        "uuid_hex_bloom_bytes_total": sum(b["uuid_hex_bloom_bytes_1pct"] for b in per_block),
        "uuid_hex_share_of_stored": round(
            sum(b["uuid_hex_bloom_bytes_1pct"] for b in per_block) / stored_total, 4),
        "bloom_bytes_per_block_median": sorted(b["bloom_bytes_1pct"] for b in per_block)[len(per_block) // 2],
        "needle": a.needle,
        "blocks_holding_needle": len(holding),
        "blocks_ruled_out_expected": round((len(blocks) - len(holding)) * 0.99, 1),
        "per_block": per_block,
    }
    if a.out:
        stamp.write(a.out, doc, binary)
    else:
        print(json.dumps(doc, indent=1))


if __name__ == "__main__":
    main()
