#!/usr/bin/env python3
"""What does the observed-time column cost, and what would each encoding cost?

`ROLE_OBS` stores `observed_time - time` for every row. The span receiver
puts a span's start time in the timestamp and its end time in the observed
time, so on a trace store this column holds the duration of every span, and
it is the largest column there.

The encoder writes it as a bare signed-varint vector with no choice of
representation. Every other value column goes through `choose_candidate`
and is offered frame-of-reference, successive differences, run-length and
the rest. This asks what the choices it never gets offered would have been
worth.

The duration column is rebuilt from the corpus `bench/span-form/measure.py`
generates, in the order the receiver appends the rows, and checked
byte-exact against `PUBLISHED_OBS_BYTES` before anything else is measured.

Alongside it are synthetic clock shapes the corpus does not have, because
one corpus cannot say whether a change is safe on a store that looks
different.

    python3 bench/obs-column/measure.py
"""

import argparse
import importlib.util
import json
import math
import os
import random
import subprocess
import sys
import tempfile
from collections import Counter
from functools import reduce

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BLOCK_ROWS = 65536
# What span-as-events.json publishes for this column and the store around
# it: the first is the reproduction check, the second turns a column saving
# into bytes per span.
PUBLISHED_OBS_BYTES = 973828
PUBLISHED_BLOCK_BYTES = 2677167
PUBLISHED_SPANS = 262144


def _load(name):
    """A bench/common module by path, the way `span_form` loads the corpus."""
    spec = importlib.util.spec_from_file_location(
        name, os.path.join(ROOT, "bench", "common", f"{name}.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


hostinfo = _load("hostinfo")


def span_form():
    """The span corpus generator, imported, not copied."""
    path = os.path.join(ROOT, "bench", "span-form", "measure.py")
    spec = importlib.util.spec_from_file_location("span_form", path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def span_durations(traces, batch):
    """Every span's duration, in the order the receiver appends the rows.

    One request carries `batch` traces grouped by service, and within a service
    the spans stay in trace order. Blocks fill in that order, so this is the
    column the encoder actually sees.
    """
    mod = span_form()
    corpus = mod.corpus(traces)
    out = []
    for i in range(0, len(corpus), batch):
        for _svc, members in mod.by_service(corpus[i : i + batch]).items():
            for _tr, _idx, s in members:
                out.append(s["end"] - s["start"])
    return out


def clock_shapes(rows):
    """Duration columns from clocks the span corpus does not have.

    Synthetic, and each one is a deployment that exists: an SDK reading a
    millisecond clock, one reading a microsecond clock, a service whose
    latencies span five orders of magnitude, and the logs and metrics case where
    nothing ever sets an observed time and the column is all zero.
    """
    ms = random.Random(12)
    us = random.Random(13)
    wide = random.Random(11)
    return {
        "logs and metrics: observed time equals the timestamp": [0] * rows,
        "millisecond clock, 1-100ms": [ms.randint(1, 100) * 10**6 for _ in range(rows)],
        "microsecond clock, 1-100ms": [us.randint(1000, 100000) * 10**3 for _ in range(rows)],
        "wide latencies, lognormal 1us-30s": [
            max(1, int(wide.lognormvariate(16.8, 1.6))) for _ in range(rows)
        ],
    }


def price(values, per_block, work):
    """Run the codec's own writers over a column and return what each costs."""
    path = os.path.join(work, "column.txt")
    with open(path, "w") as f:
        f.write("\n".join(str(v) for v in values))
    out = subprocess.run(
        [
            "cargo", "run", "--release", "--quiet",
            "-p", "logpress-codec", "--example", "obs_column",
            "--", path, str(per_block),
        ],
        cwd=ROOT,
        capture_output=True,
        text=True,
        check=True,
    )
    return json.loads(out.stdout)


def svarint_len(v):
    z = (v << 1) if v >= 0 else ((-v << 1) - 1)
    n = 1
    while z >= 0x80:
        z >>= 7
        n += 1
    return n


def distribution(values):
    """What the column looks like, before any encoding is priced against it."""
    n = len(values)
    counts = Counter(values)
    return {
        "rows": n,
        "min": min(values),
        "max": max(values),
        "mean": round(sum(values) / n),
        "median": sorted(values)[n // 2],
        "distinct": len(counts),
        "distinct_share": round(len(counts) / n, 6),
        "appearing_once": sum(1 for c in counts.values() if c == 1),
        "longest_run_of_one_value": max(counts.values()),
        "greatest_common_divisor": reduce(math.gcd, values),
        "divisible_by": {
            f"1e{e}": sum(1 for v in values if v % 10**e == 0) for e in (3, 6, 9)
        },
        "bit_widths": dict(sorted(Counter(v.bit_length() for v in values).items())),
        "svarint_byte_widths": dict(sorted(Counter(svarint_len(v) for v in values).items())),
    }


def shape_entropy():
    """Bits a duration in this corpus carries, given the span it belongs to.

    Every span's duration is uniform over an interval 1.6 times its nominal
    length, so knowing which of the eight spans a row is leaves exactly
    log2(interval) bits. It is the floor an encoding that cannot see which span
    a row is could never reach, and it says how much of the column is left.
    """
    nominal_ms = [dur for _svc, _n, _k, _p, _o, dur in span_form().SHAPE]
    bits = [math.log2(d * 10**6 * 1.6) for d in nominal_ms]
    mean = sum(bits) / len(bits)
    return {"bits_per_duration": round(mean, 4), "bytes_per_duration": round(mean / 8, 4)}


def store_cost(obs_bytes):
    """A column size as the span store around it, from span-as-events.json."""
    total = PUBLISHED_BLOCK_BYTES - PUBLISHED_OBS_BYTES + obs_bytes
    return {
        "block_bytes": total,
        "block_bytes_per_span": round(total / PUBLISHED_SPANS, 4),
        "change": round(total / PUBLISHED_BLOCK_BYTES - 1, 6),
    }


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--traces", type=int, default=32768, help="eight spans each")
    ap.add_argument("--batch", type=int, default=256, help="traces per export request")
    ap.add_argument("--out", default=os.path.join(ROOT, "bench", "results", "obs-column.json"))
    a = ap.parse_args()

    with tempfile.TemporaryDirectory() as work:
        print("rebuilding the span duration column", file=sys.stderr)
        durations = span_durations(a.traces, a.batch)
        spans = price(durations, BLOCK_ROWS, work)
        shipped = spans["candidates"]["shipped: bare svarint"]["stored"]
        if shipped != PUBLISHED_OBS_BYTES:
            raise SystemExit(
                f"reproduction is {shipped:,} bytes, span-as-events.json says "
                f"{PUBLISHED_OBS_BYTES:,}; this is not the column that ships"
            )
        print(f"  reproduced {shipped:,} bytes exactly", file=sys.stderr)

        others = {}
        for name, values in clock_shapes(BLOCK_ROWS).items():
            print(f"pricing {name}", file=sys.stderr)
            others[name] = price(values, BLOCK_ROWS, work)

    cands = spans["candidates"]
    best = cands["VT_INT_FOR"]["stored"]
    planes = cands["byte planes"]["stored"]
    ms = others["millisecond clock, 1-100ms"]["candidates"]

    host = hostinfo.host()
    doc = {
        "question": "ROLE_OBS is the largest column in a span store, it is the duration of "
        "every span, and it is the one value column offered no choice of encoding. "
        "What would the choices be worth?",
        "answer": "Frame-of-reference is worth 9.15% of the column and 3.33% of the store: "
        "3.7149 bytes a span becomes 3.3751. Nothing else in the encoder helps -- "
        "successive differences are 1.9% worse, a dictionary is 60% worse, and "
        "run-length is not offered at all. The unit divisor the column beside it "
        "uses is worth nothing here and the reason is arithmetic: not one duration "
        "in 262,144 divides by 1,000, so the rule choose_ts_unit follows returns "
        "the same nanoseconds it was given. It is worth a great deal on a coarser "
        "clock, and that is the part of this that generalises.",
        "verdict": "Worth changing, and not changed here: the read side is another agent's "
        "file this week. What it needs is in `what_decode_needs`, and the two "
        "costs a reader should weigh before agreeing are in `what_it_costs`.",
        "date": "2026-08-21",
        # hostinfo supplies cores and CPU that a hand-typed platform string
        # does not, and stays correct on whatever machine the harness runs on.
        "host": host,
        # Kept as a string: published result files carry this key, now taken
        # from hostinfo instead of hand-rolled here.
        "machine": host["machine"],
        # A human note about the conditions of this one run; it does not
        # regenerate, so it cannot live in a field that does.
        "conditions": "with two other agents building on it",
        "method": "Every figure comes from crates/codec/examples/obs_column.rs, which builds "
        "each candidate with the codec's own writers -- write_svarint, BitWriter, "
        "the sizing rule inside choose_for -- and compresses it exactly the way "
        "compress_column does: zstd at DEFAULT_ZSTD_LEVEL, the plain bytes when "
        "that does not help, and no compression at all below 64 bytes. The span "
        "column is rebuilt from the corpus in bench/span-form/measure.py, in "
        "receiver order, and checked against the 973,828 bytes that file published "
        "before anything else is measured. It reproduces exactly, so the table "
        "below is priced on the column that ships and not on a model of it.",
        "the_column": {
            "what_it_holds": "obs - ts for every row. The span receiver stores a span's start "
            "time as the row timestamp and its end time as the observed time, so on a "
            "trace store this is the duration of every span in the system.",
            "why_it_is_large": "It is written by crates/codec/src/block/build.rs at the "
            "ROLE_OBS push: a signed varint per row, straight into the column, with no "
            "tag byte and no call to choose_candidate. zstd is the only thing that ever "
            "looks at it, and it finds 7%.",
            "distribution": distribution(durations),
            "reading": "Every value is exactly four signed-varint bytes and the widths in "
            "bits run 21 to 27, so the varint framing spends 32 bits to carry at most "
            "27. The values are 99.57% distinct and no value appears more than three "
            "times, which is what leaves the dictionary and run-length with nothing to "
            "hold on to. The greatest common divisor is 1.",
            "floor": shape_entropy(),
            "floor_note": "A duration in this corpus is uniform over an interval 1.6 times "
            "its span's nominal length, so a coder that knew which of the eight spans a "
            "row was would still spend 2.9931 bytes on it. Today's 3.7149 is 0.72 bytes "
            "above that floor; frame-of-reference takes 47% of the gap and byte planes "
            "68%. The rest is only reachable by conditioning on which span a row is, "
            "which a column encoder cannot see.",
        },
        "candidates_on_the_span_column": {
            "note": "Summed over the four blocks. `not offered` means the encoder's own "
            "condition for that candidate is not met on this column, not that it was "
            "left out of the measurement.",
            "rows": spans["rows"],
            "blocks": spans["blocks"],
            "unit_exponent": spans["unit_exponent"],
            "table": cands,
            "what_the_shipped_selector_picks": spans["selector_pick_on_block_0"],
            "selector_note": "The same values handed to encode_str_column_no_dict as text, "
            "which is how every other value column reaches the selector, come back as "
            f"{spans['selector_pick_on_block_0']} at "
            f"{spans['selector_bytes_on_block_0']:,} bytes a block. No new selection "
            "logic is needed to find this: the machinery already reaches the right "
            "answer, it is simply never asked.",
        },
        "clock_shapes": {
            "note": "Synthetic, one block each, and here to answer what one corpus cannot: "
            "whether the change is safe somewhere else.",
            "measured": others,
            "the_trap": {
                "what": "Routing ROLE_OBS through choose_candidate without a divisor first "
                "regresses a millisecond clock by 46.6%.",
                "why": "choose_candidate compares candidates on uncompressed size by default, "
                "and its own doc comment says why that is biased: bit-packed encodings "
                "straddle byte boundaries and destroy the redundancy zstd feeds on. A "
                "millisecond clock is exactly that case. Frame-of-reference is the "
                "smallest uncompressed and the selector duly picks it.",
                "shipped_today": ms["shipped: bare svarint"]["stored"],
                "picked_without_a_divisor": ms["VT_INT_FOR"]["stored"],
                "regression": round(
                    ms["VT_INT_FOR"]["stored"] / ms["shipped: bare svarint"]["stored"] - 1, 4
                ),
                "with_a_1e6_divisor_first": ms["1e6 divisor, then VT_INT_FOR"]["stored"],
                "improvement": round(
                    ms["1e6 divisor, then VT_INT_FOR"]["stored"]
                    / ms["shipped: bare svarint"]["stored"]
                    - 1,
                    4,
                ),
                "so": "The divisor is not an optional extra that happens to buy nothing on "
                "this corpus. It is the thing that makes candidate selection safe, and "
                "with it in front the uncompressed comparison picks the best-stored "
                "candidate on every shape measured here.",
            },
            "what_generalises": "The divisor. It is worth nothing on this corpus and 27% on a "
            "millisecond clock, 39% on a microsecond clock. Frame-of-reference is the "
            "opposite: worth 9.15% here, worth nothing on wide latencies, where the "
            "encoder's own sizing rule declines to offer it and the column is left "
            "exactly as it is today but for one tag byte a block.",
            "the_honest_caveat": "The 9.15% belongs to a corpus whose spans all last between "
            "1.2 and 92 milliseconds. A production trace store holding a 10-microsecond "
            "cache read and a 30-second timeout in the same block has a range of 35 "
            "bits, and on that shape -- `wide latencies` above -- frame-of-reference is "
            "not offered and buys nothing. This is a trace-workload win on a corpus "
            "with a narrow duration spread, and it should not be quoted as more.",
        },
        "if_it_were_changed": {
            "span_store_today": store_cost(PUBLISHED_OBS_BYTES),
            "with_frame_of_reference": store_cost(best),
            "with_byte_planes": store_cost(planes),
            "log_corpora": "Unchanged, and for a reason no measurement can move: the mined "
            "path sets observed_time_unix_nano to the timestamp "
            "(crates/ingest/src/writer.rs), so obs - ts is 0 on every row of every "
            "Loghub corpus. bench/results/constant-columns.json censused real blocks "
            "and found obs constant and all zero in every block of both stores it "
            "read. A column of zeros stores 25 bytes at the shipped block size and "
            "would store 3: frame-of-reference with a bit width of zero, which is the "
            "same three bytes the selector reaches as a constant when the values come "
            "to it as text. So Spark, HDFS, Hadoop and OpenStack in "
            "bench/results/real-datasets.json cannot move by more than 22 bytes a "
            "block, on stores of 24 to 72 megabytes.",
            "a_second_benefit_not_in_bytes": "On every log and metric store this column is "
            "one raw byte per row -- 262,144 bytes a block at the shipped block size "
            "-- that decompresses to all zeros. As a constant it is three bytes, and "
            "the decompression and the 2 MiB of u64 it fills both go away. "
            "bench/results/constant-columns.json has just made the decoder fast at "
            "reading that stream; this would stop it being written.",
        },
        "what_it_costs": {
            "a_format_version_bump": "Any change to what ROLE_OBS holds makes blocks that "
            "older binaries cannot read. decode.rs rejects a block whose version is not "
            "FORMAT_VERSION, and Store::stamp_versions refuses a store whose "
            "block_format_version differs in either direction, with no migration in the "
            "tree. So this orphans every existing store. That is a bigger decision than "
            "3.33% of a trace store and it belongs to whoever owns the release, not to "
            "this measurement.",
            "ingest_work": "One pass to test divisibility and one to find the minimum and "
            "maximum, over a column that is already being walked. Frame-of-reference "
            "then writes bits instead of bytes. Nothing here compresses a candidate "
            "twice: measure_above_bytes stays off, which the trap above shows is safe "
            "once the divisor runs first.",
        },
        "what_decode_needs": {
            "owner": "crates/codec/src/block/decode.rs, held by another agent while this was "
            "measured. Nothing in that file was touched.",
            "today": "read_svarint_rows(get(ROLE_OBS, 0, 0), n) at decode.rs:947, which reads "
            "n signed varints from a bare stream.",
            "needed": [
                "A tag byte at the head of the ROLE_OBS column, read before anything else: "
                "VT_INT, VT_INT_FOR and VT_INT_DELTA are the three the encoder would "
                "produce, and the bodies are exactly the ones decode_str_column already "
                "knows how to read for those tags.",
                "A unit exponent for the observed-time column, alongside the timestamp's own "
                "in the block header. It cannot share the timestamp's: a store can have "
                "whole-millisecond durations and nanosecond timestamps, or the reverse. "
                "Reject an exponent above 9, the way the timestamp's is rejected at "
                "decode.rs:635, and multiply each value by 10^exponent after decoding.",
                "The result stays a per-event stream of length n, not n_live. RES, SCOPE, "
                "DROPPED and FLAGS beside it are per-live and a shared helper that got "
                "that wrong would be caught by crates/codec/tests/block_counts.rs, which "
                "is where it should be caught and not in a store.",
                "The constant case is the common one and is worth keeping cheap. An all-zero "
                "column becomes VT_INT_FOR with a bit width of zero: three bytes, and "
                "every row is the minimum. That is exactly RowColumn::Const, which "
                "read_svarint_rows already returns and which commit 0e1b7a1 added for "
                "this same stream, so it should feed that path and materialise nothing.",
            ],
            "losslessness": "The divisor may only be applied when every value in the column "
            "divides exactly, which is the rule choose_ts_unit already follows, so the "
            "multiply on the way out is exact. obs - ts is written through wrapping_sub "
            "and can be negative or enormous when a producer leaves the observed time "
            "unset; frame-of-reference declines itself in that case, because choose_for "
            "returns None as soon as packing is not smaller than varints.",
        },
        "reproduce": [
            "python3 bench/obs-column/measure.py",
            "cargo run --release -p logpress-codec --example obs_column -- <durations.txt>",
        ],
    }
    with open(a.out, "w") as f:
        json.dump(doc, f, indent=2)
        f.write("\n")
    print(f"written to {a.out}", file=sys.stderr)


if __name__ == "__main__":
    main()
