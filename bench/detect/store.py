#!/usr/bin/env python3
"""What `logpress detect` costs on a real store, and what it opens to do it.

The example binary measures the detectors on a log file. This measures the
command on a store, which is the only place the claim that matters can be
checked: **the two detectors that are meant to run on a timer read `meta.db`
and never open a day file.** The counters come out of `--explain`, so they are
the shipped binary's own accounting rather than a reading of the source.

    cargo build --release
    python3 bench/detect/store.py

Writes bench/out/detect/store.json. Needs bench/data/baseline-store, which
`python3 bench/baseline/load.py` builds.
"""

import hashlib
import json
import pathlib
import re
import subprocess
import sys
import time

ROOT = pathlib.Path(__file__).resolve().parents[2]
BIN = ROOT / "target" / "release" / "logpress"
STORE = ROOT / "bench" / "data" / "baseline-store"
OUT = ROOT / "bench" / "out" / "detect" / "store.json"

# One day inside the corpus, and the day before it as history. corpus30 covers
# 2026-07-01 to 2026-07-30, so a relative --since would find nothing.
DAY = ["--since", "2026-07-29T00:00:00Z", "--until", "2026-07-30T00:00:00Z", "--history", "1d"]
MONTH = ["--since", "2026-07-01T00:00:00Z", "--until", "2026-07-31T00:00:00Z", "--history", "60d"]

COUNTERS = re.compile(
    r"read (\d+) rollup row\(s\) from meta\.db; opened (\d+) day file\(s\), "
    r"read (\d+) block payload\(s\) \(([\d.]+) MiB\), decoded (\d+) event\(s\), "
    r"saw (\d+) request\(s\) and (\d+) metric point\(s\)"
)
REDUCED = re.compile(
    r"(\d+) finding\(s\) -> (\d+) card\(s\); (\d+) suppressed, (\d+) deduplicated; ([\d.]+) ms"
)
PATHS = re.compile(
    r"(\d+) distinct request path\(s\) over (\d+) bucket counter\(s\); "
    r"the ten busiest are ([\d.]+)% of requests; (\d+) first appeared"
)
SKIPPED = re.compile(r"(\d+) row\(s\) had no template")


def run(args, rounds=5):
    """Best of `rounds`, because a shared machine's median is the machine."""
    best = None
    for _ in range(rounds):
        started = time.perf_counter()
        p = subprocess.run(
            [str(BIN), "--data", str(STORE), "detect", *args, "--explain", "--json"],
            capture_output=True,
            text=True,
            check=True,
        )
        wall = time.perf_counter() - started
        if best is None or wall < best[0]:
            best = (wall, p)
    wall, p = best
    err = p.stderr
    c = COUNTERS.search(err)
    r = REDUCED.search(err)
    if not c or not r:
        sys.exit(f"could not read the counters out of --explain:\n{err}")
    row = {
        "flags": " ".join(args),
        "wall_seconds": round(wall, 4),
        "in_process_ms": float(r.group(5)),
        "rollup_rows_read": int(c.group(1)),
        "day_files_opened": int(c.group(2)),
        "block_payloads_read": int(c.group(3)),
        "block_mib_read": float(c.group(4)),
        "events_decoded": int(c.group(5)),
        "requests_seen": int(c.group(6)),
        "metric_points_seen": int(c.group(7)),
        "findings": int(r.group(1)),
        "cards": int(r.group(2)),
        "deduplicated": int(r.group(4)),
        "cards_printed": len([l for l in p.stdout.splitlines() if l.strip()]),
    }
    s = SKIPPED.search(err)
    if s:
        row["untemplated_rows_skipped"] = int(s.group(1))
    m = PATHS.search(err)
    if m:
        row["distinct_paths"] = int(m.group(1))
        row["bucket_counters"] = int(m.group(2))
        row["top_ten_share_pct"] = float(m.group(3))
        row["paths_first_seen_in_the_window"] = int(m.group(4))
    return row


# hashlib, not a shell-out: shasum is perl, and a minimal image may lack
# it, producing a silent empty digest instead of an error.
def sha256(path):
    """The digest of the binary the counters below came out of."""
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def store_size():
    blocks = 0
    for day in STORE.glob("logs-*.db"):
        blocks += day.stat().st_size
    return {
        "day_file_bytes": blocks,
        "meta_db_bytes": (STORE / "meta.db").stat().st_size,
    }


def main():
    if not BIN.exists():
        sys.exit(f"missing {BIN}; run `cargo build --release` first")
    if not STORE.exists():
        sys.exit(f"missing {STORE}; run `python3 bench/baseline/load.py` first")

    result = {
        "store": str(STORE.relative_to(ROOT)),
        **store_size(),
        "binary_sha256": sha256(BIN),
        "runs": {
            "a_month_of_counters": run(MONTH),
            "a_day_of_counters": run(DAY),
            "the_same_day_with_paths": run([*DAY, "--paths"]),
        },
    }
    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text(json.dumps(result, indent=2) + "\n")
    print(f"wrote {OUT.relative_to(ROOT)}")


if __name__ == "__main__":
    main()
