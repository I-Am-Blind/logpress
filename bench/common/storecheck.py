#!/usr/bin/env python3
"""Is this store fit to be measured on, and if not, which defect and which cure.

Two independent defects, each with its own cure:

  * no minute rollup -- `meta.db` has no `rollup_version`, so `count`, `rate`,
    `detect` and `verify` refuse. `logpress reindex` rebuilds it.
  * a stale trace filter -- a block's `traceid_bloom` was sized by the binary
    that sealed it. `reindex` never re-seals a block, so the only cure is
    re-ingesting the corpus with a current binary.

The false-positive rate is a compile-time `const` (`TRACE_BLOOM_FP` in
`crates/codec/src/block/build.rs`), not a config key, so a stale filter means
an old binary sealed the block, not a bad setting.

`traceid_bloom` is a BLOB column of the `blocks` table in `logs-YYYYMMDD.db`,
encoded as `u8 k ++ uvarint m_bits ++ body` (`crates/codec/src/bloom.rs:3`). `k`
is derived (`round(m_bits / n * ln2)`, clamped to 1..8) from `m_bits` (clamped
to 64..524288), so both clamps produce a `k` other than 7 on a healthy block:
`k == 8` at the floor (almost no distinct trace ids), `k` below 7 above the
ceiling (~54,700 distinct traces). The defect is specifically `k == 4` strictly
between the two clamps -- the stale 5% sizing -- and cannot arise any other way.

Every connection is opened `immutable=1` so reading never changes the store (a
WAL file otherwise grows a `-shm` sidecar on first read); a non-empty `-wal`
means a writer is active and the answer is refused rather than guessed at.

    python3 bench/common/storecheck.py bench/data/corpus30-store
"""

import glob
import json
import os
import sqlite3
import sys

#: TRACE_BLOOM_MAX_BITS, crates/codec/src/block/build.rs. Restated here since
#: it's a Rust const with nowhere else to read it from.
MAX_BITS = 524_288
MIN_BITS = 64

#: k for a current filter (TRACE_BLOOM_FP = 0.01) versus the stale 5% sizing.
K_TARGET = 7
K_STALE_5PCT = 4

#: ROLLUP_VERSION, crates/store/src/lib.rs.
ROLLUP_VERSION = "1"

#: The commands that exit 1 without a rollup, so the report can name them.
ROLLUP_GATED = ("count", "rate", "detect", "verify")


def _ro(path):
    """A connection that cannot alter the file and leaves no sidecar behind."""
    return sqlite3.connect(f"file:{path}?immutable=1", uri=True)


def _uvarint(buf, pos=0):
    """LEB128, as `crates/codec/src/varint.rs` writes it. Returns (value, pos)."""
    val = shift = 0
    while pos < len(buf):
        b = buf[pos]
        pos += 1
        val |= (b & 0x7F) << shift
        if not b & 0x80:
            return val, pos
        shift += 7
    raise ValueError("uvarint ran off the end of the blob")


def _writer_active(store):
    """True if any WAL beside a database in `store` has bytes in it.

    Checked first, so a store somebody is writing to gets a refusal rather
    than an answer that looks fine but read a half-written file under
    `immutable=1`.
    """
    return any(os.path.getsize(w) > 0
               for w in glob.glob(os.path.join(store, "*.db-wal")))


def blooms(store):
    """Every block's `(k, m_bits)`, by day file.

    Every block, not a sample, since a sample can't see a store half re-sealed
    by a partial re-ingest.
    """
    out = {}
    for day in sorted(glob.glob(os.path.join(store, "logs-*.db"))):
        con = _ro(day)
        try:
            rows = con.execute("SELECT id, traceid_bloom FROM blocks").fetchall()
        finally:
            con.close()
        got = []
        for block_id, blob in rows:
            if not blob:
                continue
            m_bits, _ = _uvarint(blob, 1)
            got.append({"block": block_id, "k": blob[0], "m_bits": m_bits})
        out[os.path.basename(day)] = got
    return out


def rollup(store):
    """What `meta.db` says about the minute rollup.

    Distinguishes "table absent" from "table present, version wrong": the
    second is the more alarming story.
    """
    meta = os.path.join(store, "meta.db")
    if not os.path.exists(meta):
        return {"present": False, "version": None, "table": False,
                "why": "no meta.db"}
    con = _ro(meta)
    try:
        table = con.execute(
            "SELECT name FROM sqlite_master WHERE name = 'rollup_1m'"
        ).fetchone() is not None
        row = con.execute(
            "SELECT value FROM meta WHERE key = 'rollup_version'").fetchone()
    finally:
        con.close()
    version = row[0] if row else None
    return {
        "present": version == ROLLUP_VERSION,
        "version": version,
        "table": table,
        "why": ("current" if version == ROLLUP_VERSION else
                "no rollup_1m table and no rollup_version" if not table and not version else
                f"rollup_version is {version!r}, not {ROLLUP_VERSION!r}"),
    }


def health(store):
    """Everything a harness should be able to put in its result file.

    Returns a dict rather than raising, so a harness can record the verdict
    even on a store it measures anyway. `assert_healthy` is the version that
    stops.
    """
    store = os.path.abspath(store)
    report = {"store": store, "healthy": False, "defects": [], "checked": []}

    if not os.path.isdir(store):
        report["defects"].append({
            "defect": "the store does not exist",
            "detail": f"{store} is not a directory. A figure taken on a store "
                      f"that is not on this disk cannot be re-derived; "
                      f"`crates/query/src/scan.rs` cites "
                      f"`bench/data/corpus3-store` and it is one of these.",
            "cure": "rebuild it from the corpus the harness names, and record "
                    "which corpus that was.",
        })
        return report

    if _writer_active(store):
        report["defects"].append({
            "defect": "somebody is writing to this store",
            "detail": "a *.db-wal beside it is not empty, so an agent is live "
                      "on the directory. Nothing here is safe to read and "
                      "nothing measured on it would be reproducible.",
            "cure": "stop the agent, or point the harness at a store of its own.",
        })
        return report

    days = sorted(glob.glob(os.path.join(store, "logs-*.db")))
    if not days:
        report["defects"].append({
            "defect": "the store holds no day files",
            "detail": f"no logs-*.db under {store}.",
            "cure": "ingest the corpus into it.",
        })
        return report

    roll = rollup(store)
    report["rollup"] = roll
    report["checked"].append("minute rollup")
    if not roll["present"]:
        report["defects"].append({
            "defect": "no complete minute rollup",
            "detail": f"{roll['why']}. `logpress {'`, `'.join(ROLLUP_GATED)}` "
                      f"exit 1 on this store rather than answering.",
            "cure": "`logpress reindex` rebuilds it from the blocks that "
                    "survive. Note it rebuilds only the minutes where surviving "
                    "blocks still account for every event, so coverage after a "
                    "retention pass is legitimately shorter than the blocks.",
        })

    by_day = blooms(store)
    report["checked"].append("trace filter sizing")
    counts, stale, total = {}, [], 0
    for day, entries in by_day.items():
        for e in entries:
            total += 1
            counts[e["k"]] = counts.get(e["k"], 0) + 1
            # Only strictly between the clamps does k carry intent.
            if MIN_BITS < e["m_bits"] < MAX_BITS and e["k"] == K_STALE_5PCT:
                stale.append(f"{day}#{e['block']}")
    report["blocks"] = total
    report["bloom_k_histogram"] = {str(k): n for k, n in sorted(counts.items())}
    if stale:
        shown = ", ".join(stale[:4]) + (f", and {len(stale) - 4} more"
                                        if len(stale) > 4 else "")
        report["defects"].append({
            "defect": f"{len(stale)} of {total} blocks carry a 5% trace filter",
            "detail": f"k={K_STALE_5PCT} where a current binary writes "
                      f"k={K_TARGET}: {shown}. TRACE_BLOOM_FP went 0.05 to 0.01 "
                      f"in `dbc353b`, so these blocks were sealed by a binary "
                      f"older than that. It is not a setting anybody can change.",
            "cure": "re-ingest the corpus with a current binary. `logpress "
                    "reindex` does NOT fix this -- it rebuilds summaries and "
                    "the rollup and never re-seals a block.",
        })

    report["healthy"] = not report["defects"]
    return report


def describe(report):
    """The verdict as lines a harness can print. Empty when all is well."""
    if report["healthy"]:
        return []
    out = [f"{report['store']} is not fit to measure on:"]
    for d in report["defects"]:
        out.append(f"  * {d['defect']}")
        out.append(f"    {d['detail']}")
        out.append(f"    cure: {d['cure']}")
    return out


def assert_healthy(store):
    """Refuse to measure on a defective store. Returns the report otherwise,
    so the caller can record "this store was healthy" in its result file.
    """
    report = health(store)
    if not report["healthy"]:
        raise SystemExit("\n".join(describe(report)) + (
            "\n\nMeasuring anyway produces numbers that look ordinary. That is "
            "how bench/data/corpus30-store came to be published from."))
    return report


def main(argv):
    if not argv:
        raise SystemExit(f"usage: {sys.argv[0]} <store-dir> [<store-dir>...]")
    bad = 0
    for store in argv:
        report = health(store)
        if report["healthy"]:
            print(f"OK   {store}  {report['blocks']} blocks, "
                  f"bloom k {report['bloom_k_histogram']}, rollup current")
        else:
            bad += 1
            print("\n".join(describe(report)))
        print(json.dumps(report, indent=1))
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
