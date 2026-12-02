#!/usr/bin/env python3
"""What do `diff`, `first-seen` and `facets` cost, and are their answers right?

Three query shapes that read the per-block summaries and never open a
payload. Each has a gate, checked against something that cannot take the
same shortcut:

  diff        counted against a full scan's `--group-by template` over the
              same two windows. The corpus is repeat-heavy: storms are
              stored as one live row and a run of REPEAT bits, so a diff
              reading only the block header's live-only counts would be
              short. The windows are block-aligned to the nanosecond,
              since a summary describes a whole block and only a window
              that contains whole blocks is comparable with a scan.
  first-seen  read from `template_registry`, which retention never prunes.
              The gate deletes the day file the answer points at and asks
              again.
  facets      counted against a full scan's `--group-by service`.

Every latency here is the elapsed time the command reports for itself,
taken as a median over repeated runs, next to the wall-clock time of the
whole process so the fixed cost of starting one is visible, not hidden.

Usage: python3 bench/summary/measure.py [--data DIR] [--out FILE]
"""

import argparse
import datetime
import importlib.util
import json
import os
import shutil
import sqlite3
import statistics
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BIN = os.path.join(ROOT, "target", "release", "logpress")


# Only hostinfo. The gates below work under --scratch, inside bench/data
# beside the store they clone, so there is no /tmp here for
# bench/common/scratch.py to fix. Loading it would also shadow the
# `scratch` parameter three of the gates below take.
def _load(name):
    spec = importlib.util.spec_from_file_location(
        name, os.path.join(ROOT, "bench", "common", f"{name}.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


hostinfo = _load("hostinfo")

CAVEAT = (
    "Measured on the SYNTHETIC 30-day corpus described in "
    "bench/results/corpus30.json. Its template inventory, service mix, storm "
    "shape and repeat fraction were chosen from published descriptions of real "
    "corpora and were not fitted to any real one, so the absolute latencies "
    "here are facts about bench/corpus30/gen_corpus30.py and not predictions "
    "about a production workload. What does carry over is the shape of the "
    "cost: none of these three commands reads a payload byte, so their time is "
    "a function of how many blocks and day files a store has, not of how much "
    "data those blocks hold."
)


def clean_env():
    """No inherited LOGPRESS_* setting may reach a measured process."""
    env = {k: v for k, v in os.environ.items() if not k.startswith("LOGPRESS_")}
    env["LOGPRESS_LOG"] = "error"
    # Every measured run is cold: the result cache answers a repeated
    # query outright, so the median and min below would otherwise be cache
    # hits reported as query latencies.
    env["LOGPRESS_QUERY_CACHE"] = "0"
    return env


def run(data, args, check=True):
    """One command, returning (returncode, stdout, stderr, wall_ms)."""
    started = time.perf_counter()
    p = subprocess.run([BIN, "--data", data] + args,
                       capture_output=True, text=True, env=clean_env(), check=False)
    wall = (time.perf_counter() - started) * 1000.0
    if check and p.returncode != 0:
        sys.exit(f"logpress {args} failed:\n{p.stderr[-2000:]}")
    return p.returncode, p.stdout, p.stderr, wall


def measure(data, args, repeat=7):
    """Run a JSON command `repeat` times; return its report and the medians.

    Median, not mean: the first run pays page-cache misses no later run does,
    and a mean lets that one run set the number.
    """
    selfs, walls, report = [], [], None
    for _ in range(repeat):
        _, out, _, wall = run(data, args)
        report = json.loads(out)
        selfs.append(report["stats"]["elapsed_ms"])
        walls.append(wall)
    return report, {
        "runs": repeat,
        "elapsed_ms_median": round(statistics.median(selfs), 3),
        "elapsed_ms_min": round(min(selfs), 3),
        "elapsed_ms_max": round(max(selfs), 3),
        "process_wall_ms_median": round(statistics.median(walls), 1),
    }


def iso(ns):
    """Epoch nanoseconds as RFC 3339, to the nanosecond.

    Nanoseconds and not milliseconds because a block boundary is a nanosecond:
    consecutive blocks are one nanosecond apart, so a window rounded to the
    second would pull in the neighbouring block and stop being comparable with
    anything.
    """
    t = datetime.datetime.fromtimestamp(ns // 10**9, datetime.timezone.utc)
    return t.strftime("%Y-%m-%dT%H:%M:%S") + f".{ns % 10**9:09d}Z"


def day_files(data):
    return sorted(f for f in os.listdir(data)
                  if f.startswith("logs-") and f.endswith(".db"))


def blocks(data):
    """Every block in the store as (day, id, ts_min, ts_max, n_events)."""
    out = []
    for name in day_files(data):
        stamp = int(name[len("logs-"):-len(".db")])
        conn = sqlite3.connect(f"file:{os.path.join(data, name)}?mode=ro", uri=True)
        out += [(stamp,) + row for row in
                conn.execute("SELECT id, ts_min, ts_max, n_events FROM blocks ORDER BY id")]
        conn.close()
    out.sort(key=lambda b: b[2])
    return out


def isolated(bs, i):
    """The window holding block `i` and no other, or None if none exists.

    A block's own time range is the tightest window that contains it. It
    works as a window only when no other block overlaps that range, which
    this checks instead of assuming.
    """
    _, _, lo, hi, _ = bs[i]
    for j, b in enumerate(bs):
        if j != i and b[3] >= lo and b[2] <= hi:
            return None
    return (iso(lo), iso(hi))


def scan_groups(data, axis, window, required=True):
    """`query --group-by <axis>` over one window, as {label: rows}.

    The full scan the summaries have to agree with: it decodes every block
    in the window and counts every row it materialises, REPEAT rows
    included.

    A query that matched nothing prints no summary at all, which is a real
    answer in one place (the window whose blocks retention has deleted)
    and a harness bug everywhere else, so the caller says which it
    expects.
    """
    _, out, _, _ = run(data, ["query", "--group-by", axis,
                              "--since", window[0], "--until", window[1],
                              "--limit", "1", "--json"])
    summary = None
    for line in out.split("\n"):
        try:
            obj = json.loads(line)
        except ValueError:
            continue
        if "_summary" in obj:
            summary = obj["_summary"]
    if summary is None:
        if required:
            sys.exit(f"no _summary from a --group-by {axis} over {window}")
        return {}, {}
    return {g["key"]: g["n"] for g in summary["groups"]}, summary


def diff_counts(report, window):
    """{template: rows} for one side of a diff, over every section."""
    out = {}
    for section in ("new", "returned", "gone", "shifted", "steady"):
        for row in report.get(section, []):
            if row[window]:
                out[row["template"]] = row[window]
    return out


def clone(data, into):
    """A copy of the store to damage.

    `cp -Rc` asks APFS for a clone, which costs no bytes and no time; the plain
    copy is the fallback for a filesystem that cannot.
    """
    shutil.rmtree(into, ignore_errors=True)
    os.makedirs(os.path.dirname(into), exist_ok=True)
    if subprocess.run(["cp", "-Rc", data, into], capture_output=True, check=False).returncode != 0:
        subprocess.run(["cp", "-R", data, into], check=True)
    return into


def gate_diff_speed(data, bs, results):
    """Gate 8a: two windows on the 30-day corpus, under 500 ms, nothing read."""
    span = bs[-1][3] - bs[0][2]
    half = bs[0][2] + span // 2
    windows = {
        "a_week_against_the_week_before": (
            (iso(bs[-1][3] - 14 * 86_400 * 10**9), iso(bs[-1][3] - 7 * 86_400 * 10**9)),
            (iso(bs[-1][3] - 7 * 86_400 * 10**9), iso(bs[-1][3])),
        ),
        "half_the_store_against_the_other_half": (
            (iso(bs[0][2]), iso(half)),
            (iso(half), iso(bs[-1][3])),
        ),
    }
    shapes = {}
    for name, (a, b) in windows.items():
        report, timing = measure(data, [
            "diff", "--since", b[0], "--until", b[1],
            "--baseline-since", a[0], "--baseline-until", a[1],
            "--json", "--limit", "5",
        ])
        st = report["stats"]
        shapes[name] = {
            "baseline": a, "current": b,
            "blocks_counted": st["blocks_counted"],
            "day_files_opened": st["day_files_opened"],
            "templates_tested": report["test"]["tests"],
            "rows_a": report["baseline"]["rows"],
            "rows_b": report["current"]["rows"],
            "bytes_not_read": st["bytes_not_read"],
            "bytes_decoded": st["bytes_decoded"],
            "blocks_decoded": st["blocks_decoded"],
            **timing,
        }
    worst = max(s["elapsed_ms_median"] for s in shapes.values())
    results["gate_8a_diff_is_fast_and_reads_nothing"] = {
        "gate": "diff over two windows on the 30-day corpus: under 500 ms with bytes_decoded == 0",
        "shapes": shapes,
        "worst_elapsed_ms": worst,
        "pass": worst < 500.0 and all(
            s["bytes_decoded"] == 0 and s["blocks_decoded"] == 0 for s in shapes.values()),
    }


def gate_diff_exactness(data, bs, results):
    """Gate 8b: the counts are a full scan's counts, exactly."""
    pair = [i for i in range(len(bs)) if isolated(bs, i)]
    if len(pair) < 2:
        sys.exit("no two blocks in this store have a window of their own")
    # The last two isolable blocks: the busiest end of the corpus, and adjacent
    # so the diff is one a person might actually run.
    i, j = pair[-2], pair[-1]
    a, b = isolated(bs, i), isolated(bs, j)

    _, out, _, _ = run(data, [
        "diff", "--since", b[0], "--until", b[1],
        "--baseline-since", a[0], "--baseline-until", a[1],
        "--json", "--all", "--limit", "1000000",
    ])
    report = json.loads(out)
    scan_a, sum_a = scan_groups(data, "template", a)
    scan_b, sum_b = scan_groups(data, "template", b)
    got_a, got_b = diff_counts(report, "a"), diff_counts(report, "b")

    def compare(got, want):
        keys = set(got) | set(want)
        return {k: {"diff": got.get(k, 0), "scan": want.get(k, 0)}
               for k in keys if got.get(k, 0) != want.get(k, 0)}

    bad_a, bad_b = compare(got_a, scan_a), compare(got_b, scan_b)
    # The evidence that repeats are in the counts at all: the widest single
    # template in the window, and what the block header alone would have said.
    widest = max(got_b.items(), key=lambda kv: kv[1]) if got_b else ("", 0)
    results["gate_8b_diff_counts_equal_a_full_scan"] = {
        "gate": "diff counts equal a full-scan --group-by template over the same "
                "two windows exactly, on a repeat-heavy corpus",
        "why_the_windows_are_block_aligned":
            "A summary describes a whole block, so a window that cuts a block in "
            "half counts rows a scan of that window would not. These two windows "
            "are exactly the time ranges of two blocks that no other block "
            "overlaps, so both sides are looking at the same rows.",
        "baseline": {"window": a, "blocks": 1, "block": f"logs-{bs[i][0]}.db#{bs[i][1]}",
                     "rows": bs[i][4]},
        "current": {"window": b, "blocks": 1, "block": f"logs-{bs[j][0]}.db#{bs[j][1]}",
                    "rows": bs[j][4]},
        "templates_compared": {"baseline": len(set(got_a) | set(scan_a)),
                               "current": len(set(got_b) | set(scan_b))},
        "rows_compared": {"baseline": sum(scan_a.values()), "current": sum(scan_b.values())},
        "scan_cost": {"baseline_blocks_decoded": sum_a["blocks_decoded"],
                      "current_blocks_decoded": sum_b["blocks_decoded"],
                      "baseline_ms": sum_a["elapsed_ms"], "current_ms": sum_b["elapsed_ms"]},
        "diff_cost": {"blocks_decoded": report["stats"]["blocks_decoded"],
                      "bytes_decoded": report["stats"]["bytes_decoded"],
                      "ms": report["stats"]["elapsed_ms"]},
        "widest_template_in_the_current_window": {"template": widest[0], "rows": widest[1]},
        "mismatches": {"baseline": bad_a, "current": bad_b},
        "pass": not bad_a and not bad_b,
    }


def gate_first_seen(data, scratch, results):
    """Gate 9: no block decoded, and it survives the day file being deleted."""
    oldest = day_files(data)[0]
    conn = sqlite3.connect(f"file:{os.path.join(data, 'meta.db')}?mode=ro", uri=True)
    # A template whose first block is in the file about to be deleted: the only
    # kind whose answer a scan could no longer reconstruct.
    stamp = int(oldest[len("logs-"):-len(".db")])
    row = conn.execute(
        "SELECT template_id, lifetime_count FROM template_registry "
        "WHERE first_block_day = ? ORDER BY lifetime_count DESC LIMIT 1", (stamp,)).fetchone()
    registry_rows, registry_bytes = conn.execute(
        "SELECT count(*), sum(length(cast(template_id as text)))"
        " FROM template_registry").fetchone()
    conn.close()
    if row is None:
        sys.exit(f"no template first appears in {oldest}")
    template_id = str(row[0])

    report, timing = measure(data, ["first-seen", "--id", template_id, "--json"])
    before = report["rows"][0]

    copy = clone(data, scratch)
    os.remove(os.path.join(copy, oldest))
    for sidecar in ("-wal", "-shm"):
        side = os.path.join(copy, oldest + sidecar)
        if os.path.exists(side):
            os.remove(side)
    _, out, _, _ = run(copy, ["first-seen", "--id", template_id, "--json"])
    after = json.loads(out)["rows"][0]

    # The contrast: at the instant the registry names, a scan of the store now
    # finds nothing at all, because the block holding it has been deleted.
    scan_after, _ = scan_groups(copy, "template",
                                (before["first_seen"], before["first_seen"]), required=False)

    results["gate_9_first_seen_decodes_nothing_and_outlives_retention"] = {
        "gate": "first-seen reports blocks_decoded == 0, and still answers after "
                "the first day file is deleted",
        "template_id": row[0],
        "day_file_deleted": oldest,
        "templates_in_registry": registry_rows,
        "before": {k: before[k] for k in
                   ("first_seen", "first_block_day", "first_block_id",
                    "first_block_present", "last_seen", "lifetime_count")},
        "after": {k: after[k] for k in
                  ("first_seen", "first_block_day", "first_block_id",
                   "first_block_present", "last_seen", "lifetime_count")},
        "answer_unchanged": all(before[k] == after[k] for k in
                                ("first_seen", "first_block_day", "first_block_id",
                                 "last_seen", "lifetime_count")),
        "a_scan_at_the_instant_the_registry_names_now_finds": scan_after,
        "stats": report["stats"],
        **timing,
        "pass": (report["stats"]["blocks_decoded"] == 0
                 and report["stats"]["bytes_decoded"] == 0
                 and report["stats"]["day_files_opened"] == 0
                 and before["first_block_present"] is True
                 and after["first_block_present"] is False
                 and all(before[k] == after[k] for k in
                         ("first_seen", "first_block_day", "first_block_id",
                          "last_seen", "lifetime_count"))),
    }


def gate_facets(data, bs, results):
    """Gate 10: 24 hours, under 20 ms, nothing read, and the counts are right."""
    newest = bs[-1][3]
    window = (iso(newest - 86_400 * 10**9), iso(newest))
    report, timing = measure(data, [
        "facets", "--since", window[0], "--until", window[1], "--json",
    ])
    st = report["stats"]

    # Exactness on its own terms: a window holding whole blocks, where a facet
    # and a scan are looking at the same rows.
    aligned = next((isolated(bs, i) for i in range(len(bs) - 1, -1, -1)
                    if isolated(bs, i)), None)
    exact = {}
    if aligned:
        _, out, _, _ = run(data, ["facets", "--since", aligned[0],
                                  "--until", aligned[1], "--json"])
        got = {r["name"]: r["rows"] for r in json.loads(out)["rows"]}
        want, _ = scan_groups(data, "service", aligned)
        exact = {"window": aligned, "facet": got, "scan": want, "equal": got == want}

    # How the cost scales. It is not the blocks: it is the day files, every one
    # of which has to be opened because nothing bounds how far a block's newest
    # event reaches past its oldest.
    scaling = []
    for days_back in (1, 8, 15, 22, 29):
        w = (iso(bs[0][2]), iso(bs[0][2] + days_back * 86_400 * 10**9))
        _, timed = measure(data, ["facets", "--since", w[0], "--until", w[1], "--json"], repeat=5)
        _, out, _, _ = run(data, ["facets", "--since", w[0], "--until", w[1], "--json"])
        s = json.loads(out)["stats"]
        scaling.append({"day_files_opened": s["day_files_opened"],
                        "blocks_counted": s["blocks_counted"],
                        "elapsed_ms_median": timed["elapsed_ms_median"]})

    results["gate_10_facets_are_instant_and_read_nothing"] = {
        "gate": "facets over 24 hours: under 20 ms with bytes_decoded == 0",
        "window": window,
        "distinct_services": report["distinct"],
        "rows": report["rows"],
        "blocks_counted": st["blocks_counted"],
        "day_files_opened": st["day_files_opened"],
        "bytes_not_read": st["bytes_not_read"],
        "bytes_decoded": st["bytes_decoded"],
        "blocks_decoded": st["blocks_decoded"],
        **timing,
        "counts_equal_a_full_scan_on_a_block_aligned_window": exact,
        "what_the_cost_scales_with": scaling,
        "pass": (timing["elapsed_ms_median"] < 20.0
                 and st["bytes_decoded"] == 0 and st["blocks_decoded"] == 0
                 and (not exact or exact["equal"])),
    }


def finding_reindex_after_retention(data, scratch, results):
    """What a rebuild does to the history retention was not allowed to touch.

    `template_registry` outlives the blocks it describes, which is the whole
    reason `first-seen` works after retention. `logpress reindex` rebuilds that
    table from the blocks that are still there. This measures what that costs
    the answer, because the two facts together are not obvious from either one.
    """
    copy = clone(data, scratch)
    oldest = day_files(copy)[0]
    stamp = int(oldest[len("logs-"):-len(".db")])

    def registry_row(store, template_id):
        conn = sqlite3.connect(f"file:{os.path.join(store, 'meta.db')}?mode=ro", uri=True)
        row = conn.execute(
            "SELECT first_seen_ts, first_block_day, lifetime_count FROM template_registry"
            " WHERE template_id = ?", (template_id,)).fetchone()
        total = conn.execute("SELECT count(*) FROM template_registry").fetchone()[0]
        conn.close()
        return row, total

    conn = sqlite3.connect(f"file:{os.path.join(copy, 'meta.db')}?mode=ro", uri=True)
    template_id = conn.execute(
        "SELECT template_id FROM template_registry WHERE first_block_day = ?"
        " ORDER BY lifetime_count DESC LIMIT 1", (stamp,)).fetchone()[0]
    conn.close()
    before, before_total = registry_row(copy, template_id)

    os.remove(os.path.join(copy, oldest))
    for sidecar in ("-wal", "-shm"):
        side = os.path.join(copy, oldest + sidecar)
        if os.path.exists(side):
            os.remove(side)
    started = time.perf_counter()
    run(copy, ["reindex"])
    seconds = round(time.perf_counter() - started, 1)
    after, after_total = registry_row(copy, template_id)

    results["finding_a_reindex_rebuilds_the_registry_from_what_survives"] = {
        "what": "`template_registry` is never pruned by retention, so `first-seen` "
                "answers after a day file is deleted. `logpress reindex` deletes the "
                "table and rebuilds it from the blocks that are still on disk, so a "
                "reindex run after retention moves every first sighting forward to the "
                "oldest block that survives, and drops the templates that no surviving "
                "block carries. Nothing in the tree says so, and it is the one way the "
                "history this feature depends on can be lost.",
        "template_id": template_id,
        "day_file_deleted": oldest,
        "reindex_seconds": seconds,
        "before": {"first_seen_ts": before[0], "first_block_day": before[1],
                   "lifetime_count": before[2], "templates_in_registry": before_total},
        "after": ({"first_seen_ts": after[0], "first_block_day": after[1],
                   "lifetime_count": after[2], "templates_in_registry": after_total}
                  if after else {"row": None, "templates_in_registry": after_total}),
        "history_moved_forward": after is None or after[0] != before[0],
        "owner": "crates/store/src/lib.rs::reindex; reported, not changed",
    }


def findings(data, bs, results):
    """The things the plan for these three shapes did not have quite right."""
    conn = sqlite3.connect(f"file:{os.path.join(data, 'meta.db')}?mode=ro", uri=True)
    registry_columns = [c[1] for c in conn.execute("PRAGMA table_info(template_registry)")]
    templates, in_registry = conn.execute(
        "SELECT (SELECT count(*) FROM templates), (SELECT count(*) FROM template_registry)"
    ).fetchone()
    conn.close()

    # What a window really covers, against what it asked for.
    newest = bs[-1][3]
    window = (iso(newest - 86_400 * 10**9), iso(newest))
    _, out, _, _ = run(data, ["facets", "--since", window[0], "--until", window[1], "--json"])
    coverage = json.loads(out)["coverage"]

    scaling = results["gate_10_facets_are_instant_and_read_nothing"]["what_the_cost_scales_with"]
    first, last = scaling[0], scaling[-1]
    per_file = ((last["elapsed_ms_median"] - first["elapsed_ms_median"])
                / (last["day_files_opened"] - first["day_files_opened"]))

    results["findings"] = {
        "the_registry_is_store_wide_not_per_service": {
            "what": "'new in B' was specified as new to this service's history. "
                    "`template_registry` has no service column, so that question "
                    "cannot be asked of it. What `diff` reports is new to the whole "
                    "store's history, which is a stronger claim in one direction and "
                    "a weaker one in the other: a template that is new to one service "
                    "but old to another is reported as returned, not new.",
            "registry_columns": registry_columns,
            "what_it_would_take": "a service_id column in the primary key, which "
                                  "multiplies the table by the number of services that "
                                  "carry each template.",
        },
        "not_every_template_has_a_registry_row": {
            "what": "The registry has a row only for templates a sealed block actually "
                    "counted. The miner holds more templates than that.",
            "templates": templates,
            "in_registry": in_registry,
        },
        "a_window_selects_blocks_not_rows": {
            "what": "A summary describes a whole block, so a window takes every row of "
                    "every block it touches. Rates therefore divide by the span of the "
                    "blocks counted, not by the window asked for, and every report says "
                    "which. A 24-hour window on this corpus really covers more.",
            "requested_seconds": coverage["requested"]["seconds"],
            "counted_seconds": coverage["counted"]["seconds"],
            "blocks": coverage["blocks"],
            "what_would_fix_it": "minute-level rollups, which would make a window exact "
                                 "to the minute instead of to the block.",
        },
        "the_fixed_cost_is_the_day_files_not_the_blocks": {
            "what": "A block is filed under the day its OLDEST event falls in, and "
                    "nothing bounds how far its newest event reaches past that, so no "
                    "day file older than the window can be ruled out without opening it. "
                    "The cost of all three commands is therefore linear in the age of "
                    "the store rather than in the size of the window.",
            "measured": scaling,
            "ms_per_day_file": round(per_file, 3),
            "so": f"a store of {int(20.0 / per_file)} day files would put a 24-hour "
                  "facet at the 20 ms gate on this machine.",
            "what_would_fix_it": "a per-day (ts_min, ts_max) summary in meta.db, or a "
                                 "cached day-file connection, either of which belongs in "
                                 "store.rs.",
        },
    }


def gate_staleness(data, scratch, bs, results):
    """A store whose summaries have holes must say so, not answer."""
    copy = clone(data, scratch)
    conn = sqlite3.connect(os.path.join(copy, "meta.db"))
    conn.execute("DELETE FROM meta WHERE key = 'meta_index_version'")
    conn.commit()
    conn.close()

    window = (iso(bs[-1][2]), iso(bs[-1][3]))
    commands = {
        "diff": ["diff", "--since", window[0], "--until", window[1]],
        "first-seen": ["first-seen", "--id", "1"],
        "facets": ["facets", "--since", window[0], "--until", window[1]],
    }
    refused = {}
    for name, args in commands.items():
        code, out, err, _ = run(copy, args, check=False)
        refused[name] = {"exit": code,
                         "names_the_repair": "reindex" in err,
                         "printed_an_answer": bool(out.strip()),
                         "message": err.strip()[:400]}
    results["gate_stale_index_says_so_rather_than_answering"] = {
        "gate": "a stale metadata index makes all three say so rather than answer wrongly",
        "how_it_was_made_stale": "DELETE FROM meta WHERE key = 'meta_index_version'",
        "commands": refused,
        "pass": all(r["exit"] != 0 and r["names_the_repair"] and not r["printed_an_answer"]
                    for r in refused.values()),
    }


def main():
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--data", default=os.path.join(ROOT, "bench", "data", "corpus30-store"))
    ap.add_argument("--scratch", default=os.path.join(ROOT, "bench", "data", "summary-scratch"))
    ap.add_argument("--out", default=os.path.join(
        ROOT, "bench", "results", "query-diff-firstseen-facets.json"))
    args = ap.parse_args()

    if not os.path.exists(BIN):
        sys.exit("build the release binary first: make bench-build")
    if not os.path.isdir(args.data):
        sys.exit(f"no store at {args.data}; build it with bench/corpus30/build.sh")

    bs = blocks(args.data)
    stats = json.loads(run(args.data, ["stats", "--json"])[1])
    host = hostinfo.host()
    results = {
        "question": "Can diff, first-seen and facets be answered from the per-block "
                    "summaries alone, and are the answers the same ones a full scan gives?",
        "answer": None,
        "date": datetime.date.today().isoformat(),
        # `sys.platform` alone gives no version, no cores and no memory.
        # Gate 8a is an absolute wall-clock budget, so which machine met it
        # is part of whether it was met.
        "host": host,
        # Kept as a string: published result files carry this key, now
        # taken from hostinfo instead of hand-rolled here.
        "machine": host["machine"],
        "build": "cargo build --release",
        "harness": "bench/summary/measure.py",
        "synthetic": True,
        "caveat_that_must_appear_beside_any_number_measured_here": CAVEAT,
        "store": {"path": os.path.relpath(args.data, ROOT), **stats},
    }

    gate_diff_speed(args.data, bs, results)
    gate_diff_exactness(args.data, bs, results)
    gate_first_seen(args.data, os.path.join(args.scratch, "retention"), results)
    gate_facets(args.data, bs, results)
    findings(args.data, bs, results)
    gate_staleness(args.data, os.path.join(args.scratch, "stale"), bs, results)
    finding_reindex_after_retention(
        args.data, os.path.join(args.scratch, "reindexed"), results)

    gates = {k: v["pass"] for k, v in results.items() if isinstance(v, dict) and "pass" in v}
    results["gates"] = gates
    results["answer"] = (
        "Yes. " + ", ".join(f"{k}: {'pass' if v else 'FAIL'}" for k, v in gates.items())
        if all(gates.values())
        else "No. " + ", ".join(k for k, v in gates.items() if not v) + " did not pass."
    )

    os.makedirs(os.path.dirname(args.out), exist_ok=True)
    with open(args.out, "w") as f:
        json.dump(results, f, indent=2)
        f.write("\n")
    shutil.rmtree(args.scratch, ignore_errors=True)
    print(json.dumps(gates, indent=2))
    print(f"wrote {os.path.relpath(args.out, ROOT)}")


if __name__ == "__main__":
    main()
