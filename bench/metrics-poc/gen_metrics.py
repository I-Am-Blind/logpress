#!/usr/bin/env python3
"""Generate a synthetic metrics corpus, for sweeps only.

A generated float's mantissa comes from the generator's arithmetic, not a real
process, so a value-codec ranking taken from this file is a fact about this
file. Headline numbers must come from `bench/metrics-corpus/`, a real capture;
use this file for sensitivity curves instead: cardinality, churn, scrape
jitter, counter resets at a scale a six-hour capture cannot reach.

Output matches `bench/metrics-corpus/build_corpus.py`'s canonical schema.
"""

import argparse
import json
import math
import random
import struct


def bits_hex(x):
    return "0x" + struct.pack(">d", x).hex().upper()


def main():
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--out", required=True)
    ap.add_argument("--seed", type=int, default=1729)
    ap.add_argument("--series", type=int, default=2000)
    ap.add_argument("--ticks", type=int, default=1440, help="points per series")
    ap.add_argument("--interval-secs", type=float, default=15.0)
    ap.add_argument("--interval-jitter-ms", type=float, default=0.0,
                    help="uniform +/- jitter; zero is the best case for implicit "
                         "timestamps and would flatter them into a false win")
    ap.add_argument("--scrape-miss-rate", type=float, default=0.0)
    ap.add_argument("--counter-frac", type=float, default=0.5)
    ap.add_argument("--counter-integer-frac", type=float, default=0.8,
                    help="share of counters whose increments are whole numbers")
    ap.add_argument("--counter-reset-per-hour", type=float, default=0.0)
    ap.add_argument("--gauge-integer-frac", type=float, default=0.4,
                    help="memory bytes, queue depths, fd counts -- the gauges "
                         "that are exactly integers and that int_delta eats")
    ap.add_argument("--gauge-theta", type=float, default=0.05)
    ap.add_argument("--gauge-sigma", type=float, default=1.0)
    ap.add_argument("--label-count", type=int, default=3)
    ap.add_argument("--label-cardinality", type=int, default=40)
    ap.add_argument("--label-zipf", type=float, default=1.2)
    args = ap.parse_args()

    rng = random.Random(args.seed)
    import os
    os.makedirs(args.out, exist_ok=True)

    # Zipf-ish label values: real label distributions are skewed.
    def zipf_pool(n):
        w = [1.0 / ((i + 1) ** args.label_zipf) for i in range(n)]
        tot = sum(w)
        return [x / tot for x in w]

    pool = [f"v{i}" for i in range(args.label_cardinality)]
    weights = zipf_pool(args.label_cardinality)

    series = []
    # Identity must be unique, or two generated series collapse into one in
    # any store that keys on (name, labels).
    seen_identity = set()
    for sid in range(args.series):
        is_counter = rng.random() < args.counter_frac
        for _ in range(1000):
            labels = {f"l{j}": rng.choices(pool, weights)[0] for j in range(args.label_count)}
            ident = (is_counter, sid % 50, tuple(sorted(labels.items())))
            if ident not in seen_identity:
                seen_identity.add(ident)
                break
        else:
            raise SystemExit(
                f"cannot draw a unique label set for series {sid}: "
                f"--label-cardinality {args.label_cardinality} ** --label-count "
                f"{args.label_count} is too small for --series {args.series}")
        series.append({
            "sid": sid,
            "target": "synthetic",
            "name": f"synthetic_{'counter' if is_counter else 'gauge'}_{sid % 50}",
            "k": "c" if is_counter else "g",
            "prom_type": "counter" if is_counter else "gauge",
            "unit": "",
            "temporality": "cumulative" if is_counter else "unspecified",
            "labels": labels,
            "first_seen_ms": 0,
            "last_seen_ms": 0,
        })

    state = []
    for s in series:
        if s["k"] == "c":
            state.append({
                "v": float(rng.randrange(0, 10_000)),
                "rate": math.exp(rng.gauss(1.0, 1.5)),
                "int": rng.random() < args.counter_integer_frac,
            })
        else:
            state.append({
                "v": rng.gauss(100.0, 30.0),
                "int": rng.random() < args.gauge_integer_frac,
            })

    base_ms = 1_700_000_000_000
    reset_p = args.counter_reset_per_hour * args.interval_secs / 3600.0

    n_points = 0
    with open(f"{args.out}/corpus.jsonl", "w") as cf:
        for tick in range(args.ticks):
            t = base_ms + int(tick * args.interval_secs * 1000)
            if args.interval_jitter_ms:
                t += int(rng.uniform(-args.interval_jitter_ms, args.interval_jitter_ms))
            for sid, s in enumerate(series):
                if args.scrape_miss_rate and rng.random() < args.scrape_miss_rate:
                    continue
                st = state[sid]
                if s["k"] == "c":
                    if reset_p and rng.random() < reset_p:
                        st["v"] = 0.0
                    inc = st["rate"] * args.interval_secs
                    st["v"] += float(round(inc)) if st["int"] else inc
                    val = st["v"]
                else:
                    st["v"] += -args.gauge_theta * (st["v"] - 100.0) + rng.gauss(0, args.gauge_sigma)
                    val = float(round(st["v"])) if st["int"] else st["v"]
                if series[sid]["first_seen_ms"] == 0:
                    series[sid]["first_seen_ms"] = t
                series[sid]["last_seen_ms"] = t
                cf.write(json.dumps(
                    {"sid": sid, "t": t, "b": bits_hex(val), "v": repr(val)},
                    separators=(",", ":")) + "\n")
                n_points += 1

    with open(f"{args.out}/series.jsonl", "w") as sf:
        for s in series:
            sf.write(json.dumps(s, separators=(",", ":")) + "\n")

    summary = {"points": n_points, "series": len(series), "ticks": args.ticks,
               "seed": args.seed, "synthetic": True,
               "warning": "sweeps only; absolute values are a fact about this generator"}
    with open(f"{args.out}/corpus_summary.json", "w") as f:
        json.dump(summary, f, indent=2)
    print(json.dumps(summary, indent=2))


if __name__ == "__main__":
    main()
