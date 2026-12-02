#!/usr/bin/env python3
"""Price the template prefilter that `--contains` does not do yet.

This implements nothing in the engine. It measures the cost of the two lookups
a template-first substring search would need, using only tables logpress already
writes, so that the claim "matching the needle against template text first would
be far cheaper than scanning rows" is a number rather than an assertion.

Three questions, timed:

  1. Which templates could match?      substring scan of `templates.text` in
                                       meta.db
  2. Which blocks hold them?           `block_templates` on (template_id,
                                       block_id), which lives in each per-day
                                       `logs-YYYYMMDD.db` rather than in meta.db
                                       -- templates are global and never pruned,
                                       block metadata ages out with its day
  3. How many rows is that?            sum(n) over those rows -- the count answer,
                                       with no block opened at all

What this is NOT: a query implementation. It does not fetch rows, so it is a
lower bound on a real `--contains ... --limit N`, which would still have to open
one block and decode it. It is an upper bound on nothing. The honest reading is
that steps 1-3 are what a real implementation would add to a query that today
starts by decoding every block.

    python3 template_prefilter_probe.py <lp-data-dir> <needle> [<needle> ...]
"""
import glob
import json
import os
import sqlite3
import sys
import time

REPEATS = 20


def probe(data, needle):
    meta_db = os.path.join(data, "meta.db")
    day_dbs = sorted(glob.glob(os.path.join(data, "logs-*.db")))
    c = sqlite3.connect("file:%s?mode=ro" % meta_db, uri=True)

    # 1. needle -> template ids. LIKE with a leading wildcard cannot use an
    #    index, which is the point: even a full scan of this table is trivial.
    t0 = time.perf_counter()
    for _ in range(REPEATS):
        ids = [r[0] for r in c.execute(
            "SELECT id FROM templates WHERE text LIKE ?", ("%" + needle + "%",))]
    t_templates = (time.perf_counter() - t0) / REPEATS * 1000

    n_templates = c.execute("SELECT count(*) FROM templates").fetchone()[0]
    text_bytes = c.execute("SELECT sum(length(text)) FROM templates").fetchone()[0] or 0

    if not ids:
        return {"needle": needle, "matching_templates": 0,
                "templates_total": n_templates, "template_text_bytes": text_bytes,
                "template_lookup_ms": round(t_templates, 4),
                "note": "needle is not in any template literal; a real "
                        "implementation would fall through to the column and "
                        "per-row paths, which this probe does not model"}

    marks = ",".join("?" * len(ids))
    days = [sqlite3.connect("file:%s?mode=ro" % d, uri=True) for d in day_dbs]

    t0 = time.perf_counter()
    for _ in range(REPEATS):
        blocks = sum(len(list(d.execute(
            "SELECT DISTINCT block_id FROM block_templates "
            "WHERE template_id IN (%s)" % marks, ids))) for d in days)
    t_blocks = (time.perf_counter() - t0) / REPEATS * 1000

    t0 = time.perf_counter()
    for _ in range(REPEATS):
        rows = sum((d.execute(
            "SELECT sum(n) FROM block_templates WHERE template_id IN (%s)" % marks,
            ids).fetchone()[0] or 0) for d in days)
    t_rows = (time.perf_counter() - t0) / REPEATS * 1000

    total_blocks = sum(d.execute(
        "SELECT count(DISTINCT block_id) FROM block_templates").fetchone()[0]
        for d in days)
    blocks = int(blocks)
    return {
        "needle": needle,
        "templates_total": n_templates,
        "template_text_bytes": text_bytes,
        "matching_templates": len(ids),
        "day_files": len(day_dbs),
        "blocks_holding_them": blocks,
        "blocks_total": total_blocks,
        "blocks_prunable_pct": round(100 * (1 - blocks / total_blocks), 1)
        if total_blocks else None,
        "matching_rows": rows,
        "template_lookup_ms": round(t_templates, 4),
        "block_lookup_ms": round(t_blocks, 4),
        "row_count_ms": round(t_rows, 4),
        "total_ms": round(t_templates + t_blocks + t_rows, 4),
    }


def main():
    if len(sys.argv) < 3:
        sys.exit(__doc__)
    data, needles = sys.argv[1], sys.argv[2:]
    if not os.path.exists(os.path.join(data, "meta.db")):
        sys.exit("no meta.db in %s" % data)
    out = [probe(data, n) for n in needles]
    print(json.dumps(out, indent=2))


if __name__ == "__main__":
    main()
