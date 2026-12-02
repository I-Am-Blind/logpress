#!/usr/bin/env python3
"""Turn captured exposition text into the canonical corpus every consumer reads.

Two outputs, both JSON Lines:

  series.jsonl   one descriptor per series, `sid` assigned in first-appearance
                 order of the arrival stream
  corpus.jsonl   one object per point, **in scrape arrival order**

Arrival order is load-bearing and must not be "improved" by sorting. One of the
questions the PoC exists to answer is whether a series-major layout beats a
time-major one; a corpus sorted by series has already answered it, wrongly, in
the corpus.

Values carry their IEEE-754 **bit pattern** as `b`, which is normative. The `v`
field is the decimal form and is a reading convenience that loaders MUST NOT
read. The whole PoC turns on lossless versus bounded error, and a corpus that
records values as decimal text cannot tell the difference between a codec that
round-tripped and one that produced a value printing the same way.

On histograms: node_exporter and cadvisor emit Prometheus *classic* histograms
and summaries, whose buckets are already separate cumulative counter series.
They are recorded as exactly that -- `kind: "c"` with the parent's name and type
noted -- because that is what they are on the wire and what every store here
receives. Exponential histograms are a different instrument and come from a
different source; see README.md.
"""

import argparse
import json
import math
import os
import re
import struct
import sys
import contextlib

# `name{label="v",...} value [ts]`. The label section is parsed separately
# because values may contain escaped quotes and commas.
SAMPLE_RE = re.compile(r'^([a-zA-Z_:][a-zA-Z0-9_:]*)(\{.*\})?\s+(.+)$')
LABEL_RE = re.compile(r'([a-zA-Z_][a-zA-Z0-9_]*)="((?:[^"\\]|\\.)*)"')

TYPE_TO_KIND = {
    "counter": "c",
    "gauge": "g",
    "histogram": "c",   # classic buckets are cumulative counters on the wire
    "summary": "c",
    "untyped": "g",
    "unknown": "g",
}


def unescape(s):
    return s.replace("\\\\", "\\").replace('\\"', '"').replace("\\n", "\n")


def parse_value(tok):
    """Prometheus value text -> float, honouring its Inf/NaN spellings."""
    t = tok.strip()
    if t in ("+Inf", "Inf"):
        return math.inf
    if t == "-Inf":
        return -math.inf
    if t == "NaN":
        return math.nan
    return float(t)


def bits_hex(x):
    return "0x" + struct.pack(">d", x).hex().upper()


def iter_scrapes(path):
    """Yield (epoch_ms, status, body_str) from one raw capture file."""
    with open(path, "rb") as f:
        header = f.readline()
        while header:
            if not header.startswith(b"### "):
                # A torn tail from a capture that was killed mid-write. Stop
                # rather than guess; the ticks already yielded are all valid.
                return
            try:
                _, t_ms, status, nbytes = header.split()
                t_ms, status, nbytes = int(t_ms), int(status), int(nbytes)
            except ValueError:
                return
            body = f.read(nbytes) if nbytes else b""
            if len(body) != nbytes:
                return  # truncated final scrape
            # The writer appends a separator newline only when the body does not
            # already end in one, so consume one only if it is actually there.
            # Reading unconditionally ate the next record's header, which showed
            # up as a capture that appeared to stop after two scrapes.
            pos = f.tell()
            if f.read(1) != b"\n":
                f.seek(pos)
            yield t_ms, status, body.decode("utf-8", "replace")
            header = f.readline()


def main():
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--capture", required=True, help="directory holding raw/")
    ap.add_argument("--out", required=True)
    ap.add_argument("--max-ticks", type=int, default=0,
                    help="stop after N ticks per target; 0 means all")
    args = ap.parse_args()

    raw_dir = os.path.join(args.capture, "raw")
    files = sorted(f for f in os.listdir(raw_dir) if f.endswith(".txt"))
    if not files:
        sys.exit(f"no raw capture files in {raw_dir}")

    os.makedirs(args.out, exist_ok=True)

    # Interleave targets by scrape timestamp so the arrival stream looks the way
    # a collector would have seen it, rather than all of one target then all of
    # the next.
    streams = []
    for fn in files:
        target = fn[:-4]
        streams.append((target, iter_scrapes(os.path.join(raw_dir, fn))))

    series_index = {}   # key -> sid
    series_out = []
    n_points = 0
    n_missed = 0
    n_ticks = 0

    pending = {}
    for target, it in streams:
        with contextlib.suppress(StopIteration):
            pending[target] = (next(it), it)

    cpath = os.path.join(args.out, "corpus.jsonl")
    with open(cpath, "w") as cf:
        while pending:
            target = min(pending, key=lambda t: pending[t][0][0])
            (t_ms, status, body), it = pending[target]
            try:
                pending[target] = (next(it), it)
            except StopIteration:
                del pending[target]

            n_ticks += 1
            if args.max_ticks and n_ticks > args.max_ticks * len(files):
                break
            if status != 200 or not body:
                n_missed += 1
                continue

            types = {}
            units = {}
            for line in body.split("\n"):
                if not line:
                    continue
                if line[0] == "#":
                    parts = line.split(None, 3)
                    if len(parts) >= 4 and parts[1] == "TYPE":
                        types[parts[2]] = parts[3].strip()
                    elif len(parts) >= 4 and parts[1] == "UNIT":
                        units[parts[2]] = parts[3].strip()
                    continue
                m = SAMPLE_RE.match(line)
                if not m:
                    continue
                name, labelpart, rest = m.groups()
                toks = rest.split()
                try:
                    val = parse_value(toks[0])
                except ValueError:
                    continue
                # An exposed timestamp, when the target supplies one. Recorded
                # separately from the scrape time: they are different clocks and
                # conflating them would hide real jitter.
                te = int(toks[1]) if len(toks) > 1 else None

                labels = {}
                if labelpart:
                    for k, v in LABEL_RE.findall(labelpart):
                        labels[k] = unescape(v)

                base = name
                for suffix in ("_bucket", "_sum", "_count", "_total"):
                    if name.endswith(suffix) and (base[:-len(suffix)] in types):
                        base = name[:-len(suffix)]
                        break
                ptype = types.get(name) or types.get(base) or "unknown"
                kind = TYPE_TO_KIND.get(ptype, "g")

                key = (target, name, tuple(sorted(labels.items())))
                sid = series_index.get(key)
                if sid is None:
                    sid = len(series_out)
                    series_index[key] = sid
                    series_out.append({
                        "sid": sid, "target": target, "name": name,
                        "k": kind, "prom_type": ptype,
                        "unit": units.get(base, ""),
                        "temporality": "cumulative" if kind == "c" else "unspecified",
                        "labels": labels,
                        "first_seen_ms": t_ms,
                    })
                series_out[sid]["last_seen_ms"] = t_ms

                rec = {"sid": sid, "t": t_ms, "b": bits_hex(val), "v": repr(val)}
                if te is not None:
                    rec["te"] = te
                cf.write(json.dumps(rec, separators=(",", ":")) + "\n")
                n_points += 1

    with open(os.path.join(args.out, "series.jsonl"), "w") as sf:
        for s in series_out:
            sf.write(json.dumps(s, separators=(",", ":")) + "\n")

    kinds = {}
    for s in series_out:
        kinds[s["k"]] = kinds.get(s["k"], 0) + 1
    summary = {
        "points": n_points,
        "series": len(series_out),
        "ticks": n_ticks,
        "missed_scrapes": n_missed,
        "series_by_kind": kinds,
        "corpus_bytes": os.path.getsize(cpath),
    }
    with open(os.path.join(args.out, "corpus_summary.json"), "w") as f:
        json.dump(summary, f, indent=2)
    print(json.dumps(summary, indent=2))


if __name__ == "__main__":
    main()
