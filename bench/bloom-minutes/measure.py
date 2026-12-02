#!/usr/bin/env python3
"""What the trace-id bloom's sizing costs and what it buys, and what the minute
counters sealed into a block cost on ingest.

Loads bench/corpus30 into a store with each of two release binaries,
alternating, then reads the trace-id filters back out of both stores and
probes them.

    bench/alert-rollups/build-ab.sh <patch>
    python3 bench/bloom-minutes/measure.py --corpus bench/data/corpus30

Filters are read and probed here rather than in Rust, since a filter is
self-describing on disk (SPEC.md 6.2); `check_prober` checks the
reimplementation against the shipped one by replaying published trace lookups
and requiring the same block counts.

Measured on a SYNTHETIC corpus; see bench/corpus30/README.md before quoting a
number.
"""

import argparse
import glob
import hashlib
import importlib.util
import json
import math
import os
import random
import resource
import sqlite3
import statistics
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, os.path.join(ROOT, "bench", "corpus30"))
import measure as corpus30  # noqa: E402  reuses the existing loader

CONFIG = os.path.join(ROOT, "bench", "alert-rollups", "logpress.toml")
WATERFALL = os.path.join(ROOT, "bench", "results", "waterfall.json")


def _load(name):
    """A bench/common module by path, the way every harness reaches them."""
    spec = importlib.util.spec_from_file_location(
        name, os.path.join(ROOT, "bench", "common", f"{name}.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


hostinfo = _load("hostinfo")


M64 = (1 << 64) - 1
FNV_OFFSET = 0xCBF29CE484222325
FNV_PRIME = 0x100000001B3
BLOOM_SEED = 0x9E3779B97F4A7C15


def fnv1a64(data, seed=0):
    h = (FNV_OFFSET ^ seed) & M64
    for b in data:
        h ^= b
        h = (h * FNV_PRIME) & M64
    return h


def uvarint_len(value):
    """Bytes `write_uvarint` spends on `value`."""
    n = 1
    while value >= 0x80:
        value >>= 7
        n += 1
    return n


def uvarint(buf, i):
    value = shift = 0
    while True:
        byte = buf[i]
        i += 1
        value |= (byte & 0x7F) << shift
        if not byte & 0x80:
            return value, i
        shift += 7


def hashes(item):
    """The two hashes every probe of `item` is built from (SPEC.md 6.2)."""
    return fnv1a64(item), fnv1a64(item, BLOOM_SEED) | 1


class Bloom:
    """SPEC.md 6.2, read side."""

    __slots__ = ("k", "m_bits", "bits", "encoded_len")

    def __init__(self, blob):
        self.k = blob[0]
        self.m_bits, i = uvarint(blob, 1)
        self.bits = blob[i:i + (self.m_bits + 7) // 8]
        self.encoded_len = len(blob)

    def contains(self, item):
        return self.contains_hashed(hashes(item))

    def contains_hashed(self, h):
        """`h` is `hashes(item)`. Hoisted out so probing many filters with one
        trace id hashes it once, not once per filter."""
        h1, h2 = h
        for i in range(self.k):
            p = ((h1 + h2 * i) & M64) % self.m_bits
            if not self.bits[p >> 3] & (0x80 >> (p & 7)):
                return False
        return True

    def set_fraction(self):
        return sum(bin(b).count("1") for b in self.bits) / self.m_bits


def read_store(data):
    """Every block's trace-id filter, with the bytes its payload occupies."""
    blocks = []
    for path in sorted(glob.glob(os.path.join(data, "logs-*.db"))):
        conn = sqlite3.connect("file:" + path + "?mode=ro", uri=True)
        for blob, stored in conn.execute(
            "SELECT traceid_bloom, stored_bytes FROM blocks ORDER BY id"
        ):
            blocks.append((Bloom(blob), stored))
        conn.close()
    return blocks


def check_prober(store):
    """Replay the published trace lookups against the filters that served them,
    checked against the agent's own answer for the same store.

    A prober with the wrong hash still reports a plausible false-positive
    rate, but cannot find the block that actually holds a trace -- which
    every lookup below must. This checks both at once.
    """
    blocks = read_store(store)
    with open(WATERFALL) as f:
        published = json.load(f)["measured"]["one_trace_from_the_30_day_store"]
    if len(blocks) != published["store"]["blocks"]:
        sys.exit(
            f"{store} holds {len(blocks)} blocks where the published run had "
            f"{published['store']['blocks']}; the filters are not the ones measured"
        )
    wrong = []
    for row in published["per_trace"]:
        h = hashes(bytes.fromhex(row["trace_id"]))
        admitted = sum(1 for b, _ in blocks if b.contains_hashed(h))
        if admitted != row["blocks_decoded"]:
            wrong.append((row["trace_id"], admitted, row["blocks_decoded"]))
    if wrong:
        sys.exit(
            f"the prober disagrees with the agent on {len(wrong)} of "
            f"{len(published['per_trace'])} published lookups: {wrong[:4]}"
        )
    return {
        "store": os.path.relpath(store, ROOT),
        "lookups_replayed": len(published["per_trace"]),
        "note": "every one matched the block count the agent reported, so the "
                "filters below are being read the way the agent reads them",
    }


def probe(blocks, probes, seed):
    """Admit rate for trace ids the store does not hold.

    A trace id is 128 random bits, so a freshly drawn one is absent with
    certainty for any store that will ever exist.
    """
    rnd = random.Random(seed)
    admitted = []
    for _ in range(probes):
        h = hashes(rnd.randbytes(16))
        admitted.append(sum(1 for b, _ in blocks if b.contains_hashed(h)))
    decisions = probes * len(blocks)
    return {
        "probes": probes,
        "blocks": len(blocks),
        "decisions": decisions,
        "false_positive_rate": round(sum(admitted) / decisions, 6),
        "blocks_admitted_for_an_absent_trace": {
            "mean": round(statistics.mean(admitted), 3),
            "median": statistics.median(admitted),
            "max": max(admitted),
        },
    }


def filters(blocks):
    fp = [b.encoded_len for b, _ in blocks]
    stored = sum(s for _, s in blocks)
    return {
        "blocks": len(blocks),
        "k": sorted({b.k for b, _ in blocks}),
        "m_bits_median": statistics.median(b.m_bits for b, _ in blocks),
        "m_bits_max": max(b.m_bits for b, _ in blocks),
        "set_fraction_median": round(
            statistics.median(b.set_fraction() for b, _ in blocks), 4
        ),
        "filter_bytes": sum(fp),
        "stored_block_bytes": stored,
        "pct_of_stored_blocks": round(100 * sum(fp) / stored, 4),
    }


def population(blocks):
    """Distinct trace ids each filter holds, from how much of it is set.

    The standard estimator, `n = -(m/k) ln(1 - set/m)`, recovered from the
    filter so neither store needs decoding.
    """
    return [
        -(b.m_bits / b.k) * math.log(1 - b.set_fraction())
        for b, _ in blocks
    ]


def sizing_sweep(blocks, candidates):
    """What each candidate sizing would cost and deliver on this corpus.

    Modelled, not measured: the shipped sizing formula applied to the real
    per-block trace population, then the textbook rate for the resulting
    filter.
    """
    ln2 = math.log(2)
    populations = population(blocks)
    stored = sum(s for _, s in blocks)
    rows = []
    for fp, ceiling in candidates:
        total = 0
        rates = []
        for n in populations:
            m = math.ceil(-(n * math.log(fp)) / (ln2 * ln2))
            m = min(max(m, 64), ceiling)
            k = min(max(round((m / n) * ln2), 1), 8)
            total += 1 + uvarint_len(m) + (m + 7) // 8
            rates.append((1 - math.exp(-k * n / m)) ** k)
        modelled = sum(rates) / len(rates)
        rows.append({
            "target_fp": fp,
            "ceiling_bits": ceiling,
            "modelled_fp": round(modelled, 5),
            "filter_bytes": total,
            "pct_of_stored_blocks": round(100 * total / stored, 4),
            "blocks_admitted_holding_nothing": round(modelled * (len(blocks) - 1), 3),
        })
    return rows


def lookups(blocks, traces):
    """Blocks a real trace lookup admits, against the one that holds it."""
    rows = []
    for trace in traces:
        h = hashes(bytes.fromhex(trace))
        rows.append(sum(1 for b, _ in blocks if b.contains_hashed(h)))
    return {
        "traces": len(rows),
        "median_blocks_admitted": statistics.median(rows),
        "mean_blocks_admitted": round(statistics.mean(rows), 2),
        "max_blocks_admitted": max(rows),
        "blocks_that_hold_the_trace": 1,
        "per_trace": rows,
    }


def false_positive_cost():
    """What one wasted block decode is worth, regressed over the published
    trace lookups rather than taken as the whole query time, since most of
    that is fixed cost.
    """
    with open(WATERFALL) as f:
        per_trace = json.load(f)["measured"]["one_trace_from_the_30_day_store"]["per_trace"]
    xs = [r["blocks_decoded"] for r in per_trace]
    ys = [r["in_process_ms"] for r in per_trace]
    mx, my = statistics.mean(xs), statistics.mean(ys)
    slope = sum((a - mx) * (b - my) for a, b in zip(xs, ys)) / sum((a - mx) ** 2 for a in xs)
    return {
        "source": "bench/results/waterfall.json, 20 trace lookups",
        "ms_per_block_decoded": round(slope, 2),
        "fixed_ms_per_lookup": round(my - slope * mx, 1),
        "mib_decompressed_per_block": round(
            statistics.median(r["mib_decoded"] / r["blocks_decoded"] for r in per_trace), 1
        ),
        "note": "a lookup is mostly fixed cost, so a false positive is worth "
                "the slope and not the whole query",
    }


def waterfall(binary, data, trace_hex, repeat=3):
    """Rebuild one trace through the real query path, and report what it read.

    Repeated and reduced to the median because the timing is the noisy part:
    what the scan READ is the same every time, what it took is not.
    """
    env = dict(os.environ)
    env["LOGPRESS_LOG"] = "warn"
    scans = []
    for _ in range(repeat):
        out = subprocess.run(
            [binary, "--data", data, "waterfall", "--trace-id", trace_hex,
             "--since", "2000-01-01T00:00:00Z", "--json"],
            capture_output=True, text=True, env=env, check=False,
        )
        if out.returncode != 0:
            sys.exit(f"waterfall failed on {trace_hex}: {out.stderr.strip()[:400]}")
        scans.append(json.loads(out.stdout)["scan"])
    if len({s["blocks_decoded"] for s in scans}) != 1:
        sys.exit(f"{trace_hex} decoded a different number of blocks each run")
    best = dict(scans[0])
    best["elapsed_ms"] = statistics.median(s["elapsed_ms"] for s in scans)
    return best


def end_to_end(binary, data, traces):
    """The gate, through the shipped query path rather than through a model."""
    rows = [waterfall(binary, data, t) for t in traces]
    decoded = [r["blocks_decoded"] for r in rows]
    holding = [r["blocks_with_a_row"] for r in rows]
    return {
        "traces": len(rows),
        "median_blocks_decoded": statistics.median(decoded),
        "mean_blocks_decoded": round(statistics.mean(decoded), 2),
        "max_blocks_decoded": max(decoded),
        "median_blocks_holding_a_row": statistics.median(holding),
        "median_mib_decoded": round(
            statistics.median(r["bytes_decoded"] / 1048576 for r in rows), 1
        ),
        "median_in_process_ms": round(
            statistics.median(r["elapsed_ms"] for r in rows), 1
        ),
        "blocks_decoded": decoded,
    }


def load_once(binary, corpus, data, port):
    """One full load, reporting wall time and the agent's own CPU seconds."""
    corpus30.BIN = binary
    corpus30.CONFIG = CONFIG
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    result = corpus30.load(corpus, data, port, quiet=True)
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    cpu = (after.ru_utime - before.ru_utime) + (after.ru_stime - before.ru_stime)
    events = int(result["stats"]["events"])
    return {
        "wall_seconds": round(result["seconds"], 2),
        "agent_cpu_seconds": round(cpu, 2),
        "events": events,
        "agent_ns_per_event": round(cpu * 1e9 / events, 1),
        "db_bytes": int(result["stats"]["db_bytes"]),
        "blocks": int(result["stats"]["blocks"]),
    }


def rollup_totals(data):
    """The minute counters the agent wrote, so a change can be shown not to
    have moved them."""
    conn = sqlite3.connect(os.path.join(data, "meta.db"))
    rows, events = conn.execute(
        "SELECT count(*), coalesce(sum(n), 0) FROM rollup_1m"
    ).fetchone()
    digest = conn.execute(
        "SELECT count(*), sum(bucket_min), sum(service_id), sum(severity), sum(n) "
        "FROM rollup_1m"
    ).fetchone()
    conn.close()
    return {"rows": rows, "events": events, "digest": list(digest)}


# hashlib, not a shell-out: shasum is perl, and a minimal image may have none.
# An empty digest from both sides would compare equal and hide the bug.
def sha256(path):
    """A binary's digest, for the guard that refuses an A/B against itself."""
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--corpus", default=os.path.join(ROOT, "bench", "data", "corpus30"))
    ap.add_argument("--base", default=os.path.join(ROOT, "target", "rollup-ab", "base", "logpress"))
    ap.add_argument("--new", default=os.path.join(ROOT, "target", "rollup-ab", "new", "logpress"))
    ap.add_argument("--blocks", type=int, default=2,
                    help="blocks of four loads, base new new base. Two is the "
                         "fewest that reports a resolution.")
    ap.add_argument(
        "--reuse-stores", action="store_true",
        help="skip loading, read the stores already on disk, and carry the "
             "ingest section over from the file at --out",
    )
    ap.add_argument("--probes", type=int, default=200_000)
    ap.add_argument("--out", default=os.path.join(ROOT, "bench", "results", "codec-bloom-minutes.json"))
    args = ap.parse_args()

    if sha256(args.base) == sha256(args.new):
        sys.exit("the two binaries are byte-identical; there is nothing to compare")

    stores = {
        "base": os.path.join(ROOT, "bench", "data", "bloom-ab-base"),
        "new": os.path.join(ROOT, "bench", "data", "bloom-ab-new"),
    }
    binaries = {"base": args.base, "new": args.new}
    if args.reuse_stores:
        with open(args.out) as f:
            ingest = json.load(f)["ingest"]
    else:
        runs = {"base": [], "new": []}
        port = 44551
        # Four loads per block, base new new base: the second load of a pair
        # carries whatever the machine did during the first, and alternating
        # alone hands that bias to one side every round.
        for block, sides in enumerate(corpus30.ab_blocks(args.blocks)):
            for step, side in enumerate(sides):
                print(f"block {block + 1} load {step + 1}: {side}", file=sys.stderr)
                runs[side].append(load_once(binaries[side], args.corpus, stores[side], port))
                port += 1
        best = {s: min(runs[s], key=lambda r: r["agent_ns_per_event"]) for s in runs}
        block_changes = corpus30.ab_change_pct(runs)
        ingest = {
            "gate": "agent CPU per event no more than 2% above the base binary",
            "base": best["base"],
            "new": best["new"],
            "block_change_pct": block_changes,
            "block_mean_change_pct": (round(statistics.mean(block_changes), 2)
                                      if block_changes else None),
            "resolution_pct": corpus30.ab_resolution_pct(block_changes),
            "read_the_resolution_first": "The half-width of a 95% interval on the change, "
                                         "from the block-to-block scatter. An effect smaller "
                                         "than this was not measured, it was missed.",
            "regression_pct": round(
                100 * (best["new"]["agent_ns_per_event"]
                       / best["base"]["agent_ns_per_event"] - 1), 2
            ),
            "run_to_run_spread_pct": {
                s: round(
                    100 * (max(r["agent_ns_per_event"] for r in runs[s])
                           / min(r["agent_ns_per_event"] for r in runs[s]) - 1), 2
                )
                for s in runs
            },
            "all_runs": runs,
            "rollup_1m": {s: rollup_totals(stores[s]) for s in stores},
        }

    read = {s: read_store(stores[s]) for s in stores}
    with open(WATERFALL) as f:
        traces = [
            r["trace_id"]
            for r in json.load(f)["measured"]["one_trace_from_the_30_day_store"]["per_trace"]
        ]

    host = hostinfo.host()
    out = {
        "date": "2026-08-22",
        "host": host,
        # Kept as a string for published result files that already read it,
        # but built by hostinfo now rather than hand-rolled.
        "machine": host["machine"],
        "harness": "bench/bloom-minutes/measure.py",
        "corpus": os.path.relpath(args.corpus, ROOT),
        "synthetic": True,
        "caveat_that_must_appear_beside_any_number_measured_here":
            "Measured on bench/corpus30, which is SYNTHETIC -- see "
            "bench/corpus30/README.md. The false-positive rate a filter "
            "delivers is a function of how many DISTINCT traces land in one "
            "block, and that is this generator's choice: 5.06 records per "
            "trace over 262,144-event blocks puts ~34,000 of them in each. A "
            "deployment with longer traces puts fewer in a block and does "
            "better than this; one storing spans, where every row is its own "
            "trace, puts far more in and does worse. The blocks-admitted "
            "figures also scale with how many blocks a store holds, which is "
            "44 here; the rate is per block and the waste is the rate times "
            "the blocks a lookup considers. The machine was running three "
            "other build-and-benchmark agents throughout, which is why the "
            "ingest section reports the run-to-run spread beside the "
            "regression.",
        "minutes": {
            "what_changed": "count_rows in crates/codec/src/block/build.rs "
                            "fills SealedBlock::minutes in the walk it already "
                            "makes, so the agent no longer has to decode a "
                            "block it just sealed to bucket its rows.",
            "verified_by": [
                "crates/codec/tests/block_counts.rs::"
                "minute_buckets_agree_with_a_full_decode",
                "crates/codec/tests/block_counts.rs::"
                "a_burst_lands_in_every_minute_it_spans",
                "crates/codec/tests/block_counts.rs::"
                "minute_buckets_agree_with_a_full_decode_for_arbitrary_rows",
            ],
            "not_yet_wired_up": "Store::write_block still calls "
                                "minutes_of(walk_rows(..)). The ingest figures "
                                "below therefore measure what filling the field "
                                "COSTS, not what dropping the second walk saves.",
        },
        "binaries": {"base": sha256(args.base), "new": sha256(args.new)},
        "prober": check_prober(
            os.path.join(ROOT, "bench", "data", "corpus30-store")
        ),
        "ingest": ingest,
        "false_positive_costs": false_positive_cost(),
        "bloom": {
            "base": {
                "sizing": "fp 0.05, ceiling 262,144 bits",
                "filters": filters(read["base"]),
                "absent_trace": probe(read["base"], args.probes, 7),
                "real_trace_lookups": lookups(read["base"], traces),
                "end_to_end": end_to_end(binaries["base"], stores["base"], traces),
            },
            "new": {
                "sizing": "fp 0.01, ceiling 524,288 bits",
                "filters": filters(read["new"]),
                "absent_trace": probe(read["new"], args.probes, 7),
                "real_trace_lookups": lookups(read["new"], traces),
                "end_to_end": end_to_end(binaries["new"], stores["new"], traces),
            },
            "distinct_traces_per_block": {
                "median": round(statistics.median(population(read["base"]))),
                "max": round(max(population(read["base"]))),
                "summed": round(sum(population(read["base"]))),
                "method": "estimated from the fraction of each filter that is set",
            },
            "sizing_sweep": sizing_sweep(
                read["base"],
                [(0.05, 262_144), (0.03, 262_144), (0.02, 262_144), (0.02, 524_288),
                 (0.01, 262_144), (0.01, 524_288), (0.005, 524_288), (0.002, 524_288),
                 (0.001, 524_288)],
            ),
        },
    }
    with open(args.out, "w") as f:
        json.dump(out, f, indent=1)
        f.write("\n")
    print(json.dumps(out["bloom"], indent=1))
    print(json.dumps(out["ingest"]["regression_pct"]))


if __name__ == "__main__":
    main()
