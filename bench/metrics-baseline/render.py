#!/usr/bin/env python3
"""Render the canonical corpus into each store's own import format.

One reader, several writers. Every store under comparison is fed from this file
and therefore from the same points, which is the property the whole comparison
rests on -- the same reason `crates/codec/examples/emit_rows.rs` exists for the
logs comparison, so that "both stores receive the same bytes" is a fact about the
pipeline rather than an assurance.

Values are read from the corpus's `b` field, the IEEE-754 bit pattern, and
converted back to a float here. The decimal `v` field is never read: it is a
reading convenience, and rendering from it would quietly feed the competitors a
rounded corpus while logpress got the exact one.

Formats:

  vm          VictoriaMetrics /api/v1/import, one JSON object per series with
              parallel values/timestamps arrays. The documented bulk path.
  openmetrics OpenMetrics text with explicit timestamps, for
              `promtool tsdb create-blocks-from openmetrics`. The documented
              deterministic Prometheus path; samples must be in ascending
              timestamp order, which is done here rather than assumed.
"""

import argparse
import json
import struct
import sys


def bits_to_float(h):
    return struct.unpack(">d", bytes.fromhex(h[2:] if h.startswith("0x") else h))[0]


def load(corpus_dir):
    series = {}
    with open(f"{corpus_dir}/series.jsonl") as f:
        for line in f:
            if line.strip():
                s = json.loads(line)
                series[s["sid"]] = s
    points = []
    with open(f"{corpus_dir}/corpus.jsonl") as f:
        for line in f:
            if line.strip():
                p = json.loads(line)
                points.append((p["sid"], p["t"], bits_to_float(p["b"])))
    return series, points


def sanitise(name):
    """Prometheus metric names allow [a-zA-Z_:][a-zA-Z0-9_:]*."""
    out = []
    for i, ch in enumerate(name):
        ok = ch.isalnum() or ch in "_:"
        if i == 0 and ch.isdigit():
            ok = False
        out.append(ch if ok else "_")
    return "".join(out)


def esc(v):
    return v.replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n")


def render_vm(series, points, out):
    by_sid = {}
    for sid, t, v in points:
        by_sid.setdefault(sid, ([], [])) [0].append(v)
        by_sid[sid][1].append(t)
    for sid, (vals, ts) in by_sid.items():
        s = series[sid]
        metric = {"__name__": sanitise(s["name"])}
        for k, val in s.get("labels", {}).items():
            metric[sanitise(k)] = val
        # A target label, so two targets exposing the same metric name stay
        # distinct series -- which is how they arrived and how logpress sees them.
        metric["target"] = s.get("target", "")
        out.write(json.dumps({"metric": metric, "values": vals, "timestamps": ts},
                             separators=(",", ":")) + "\n")


def render_openmetrics(series, points, out):
    # promtool's backfill requires ascending timestamps. Sorting here is a
    # property of Prometheus's importer, not of the corpus, and the corpus on
    # disk stays in arrival order.
    points = sorted(points, key=lambda p: p[1])
    declared = set()
    for sid, t, v in points:
        s = series[sid]
        name = sanitise(s["name"])
        if name not in declared:
            declared.add(name)
            out.write(f"# TYPE {name} {'counter' if s['k'] == 'c' else 'gauge'}\n")
        labels = dict(s.get("labels", {}))
        labels["target"] = s.get("target", "")
        lbl = ",".join(f'{sanitise(k)}="{esc(x)}"' for k, x in sorted(labels.items()))
        # OpenMetrics counters are exposed as `<name>_total`; promtool accepts
        # the bare name for a counter only when it is not suffixed, so the type
        # line above is what carries it. Timestamps are seconds with millisecond
        # precision, which is the format's own unit.
        out.write(f'{name}{{{lbl}}} {v!r} {t / 1000:.3f}\n')
    out.write("# EOF\n")


def main():
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--corpus", required=True)
    ap.add_argument("--format", required=True, choices=["vm", "openmetrics"])
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    series, points = load(args.corpus)
    with open(args.out, "w") as f:
        if args.format == "vm":
            render_vm(series, points, f)
        else:
            render_openmetrics(series, points, f)
    print(f"{args.format}: {len(points)} points, {len(series)} series -> {args.out}",
          file=sys.stderr)


if __name__ == "__main__":
    main()
