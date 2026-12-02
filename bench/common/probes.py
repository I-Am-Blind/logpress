"""The commands a refactor must not change, and how each one reports itself.

Shared by two callers so the set of probes cannot drift between them:

    scripts/refactor-guard.sh      did THIS COMMIT cost anything?
    bench/refactor-cost/measure.py did the WHOLE REFACTOR cost anything?

Three kinds of probe:

  timed     reports its own `elapsed_ms` (stderr `QUERYSTATS` for query shapes,
            `.stats` of `--json` for summary ones); compared by median plus
            exact work counters.
  answer    reports no time of its own; its `--json` output is hashed instead.
  answered  both: median/work counters like `timed`, plus a hash of the answer
            with every timing removed.

`waterfall`, `advise` and `ingest` are `answered`: their time comes from
`.scan.elapsed_ms`, the summed per-configuration `seconds`, and the printed
rate respectively; their answer is the rest of the output with timings and
echoed input stripped.

Fixtures, passed in as `Fixtures`: `store` (a Spark text corpus), `traces`
(three days of OTLP-loaded synthetic logs with trace ids, for `waterfall`),
`text` (one day of the same generator's text form, for `advise`/`ingest`),
`scratch` (emptied and filled by `ingest` on every run). Built by
`bench/refactor-cost/fixture.py`.
"""

import collections
import glob
import hashlib
import json
import os
import re
import shutil
import sqlite3
import statistics as st
import subprocess

#: Where one run of the table reads and writes. See the module docs.
Fixtures = collections.namedtuple("Fixtures", "store traces text scratch")

#: Fixed window every probe on `store` is measured over, so the same blocks
#: are read on every run.
WIN = ["--since", "2023-11-14T22:13:20Z", "--until", "2023-11-14T23:03:21Z"]

#: A substring of one template in the fixture.
FIRST_SEEN_PATTERN = "Running task"

#: The three days `traces` holds.
TRACE_WIN = ["--since", "2026-07-01T00:00:00Z", "--until", "2026-07-04T00:00:00Z"]

#: One trace in `traces`: seven log lines in three spans, on the first day.
TRACE_ID = "59e4153b79240734a2ab96a13b52a57c"

#: Rows `waterfall` must return for `TRACE_ID`. The fixture build checks it.
TRACE_ROWS = 7

#: Stands for `Fixtures.text` in an argv below.
TEXT = "<text>"

#: The sweep `advise` runs, over a 2 MiB sample. Block sizes and zstd levels are
#: spread wide enough that no two configurations store the same byte count,
#: since `advise` breaks a stored-bytes tie on time.
ADVISE_SWEEP = ["--sample-bytes", "2m", "--block-sizes", "1024,4096",
                "--zstd-levels", "3,19"]

#: Events per block for `ingest`, so the input seals several blocks and the
#: global dictionary has a second block to promote into.
INGEST_BLOCK_EVENTS = "32768"

TIMED_QUERYSTATS = {
    "query:INFO": ["query"] + WIN + ["--contains", "INFO", "--limit", "100"],
    "query:BlockManager": ["query"] + WIN + ["--contains", "BlockManager", "--limit", "100"],
    "query:miss": ["query"] + WIN + ["--contains", "zzzz-not-here", "--limit", "100"],
}

TIMED_JSON = {
    "diff": ["diff"] + WIN + ["--json"],
    "facets": ["facets"] + WIN + ["--field", "service", "--json"],
    "first-seen": ["first-seen", FIRST_SEEN_PATTERN, "--json"],
}

TIMED_ANSWERED = {
    "waterfall": ["waterfall", "--trace-id", TRACE_ID] + TRACE_WIN + ["--json"],
    "advise": ["advise", TEXT, "--json"] + ADVISE_SWEEP,
    "ingest": ["ingest-file", TEXT, "--max-events", INGEST_BLOCK_EVENTS],
}

ANSWER = {
    "count": ["count"] + WIN + ["--json"],
    "rate": ["rate"] + WIN + ["--json"],
    "detect": ["detect"] + WIN + ["--json"],
}

#: The `--data` each probe runs against, by `Fixtures` field. `store` unless
#: named here.
DATA = {"waterfall": "traces", "ingest": "scratch"}

#: The counters that must not move, per probe kind: a command doing a
#: different amount of work is a behaviour change, not a performance one.
WORK = {
    "querystats": ("rows_materialised", "events_matched"),
    "jsonstats": ("day_files_opened", "blocks_counted", "blocks_decoded",
                  "bytes_decoded", "bytes_not_read"),
    "waterfall": ("blocks_decoded", "blocks_with_a_row", "blocks_pruned_bloom",
                  "bytes_decoded", "events_scanned", "rows_matched"),
    "advise": ("records", "sample_bytes", "configurations", "blocks_analysed",
               "columns_analysed"),
    "ingest": ("records", "raw_bytes", "blocks", "templates", "overflow_sinks",
               "leaf_scans", "clusters"),
}

#: Fields of `waterfall --json`'s `.scan` that are clocks.
WATERFALL_TIMINGS = ("startup_ms", "decode_ms", "elapsed_ms")

#: Fields of `advise --json` that are clocks, or derived from one, at any depth.
ADVISE_TIMINGS = ("seconds", "baseline_seconds", "ingest_time_change_pct")

#: The lines `ingest-file` prints that the `ingest` probe reads.
INGESTED = re.compile(r"^ingested (\d+) records \((\d+) raw bytes\) into (\d+) "
                      r"blocks in \S+s \(([\d.]+) rec/s\)$", re.M)
TEMPLATES = re.compile(r"^templates (\d+) \(overflow sinks (\d+)\)$", re.M)
LEAF_SCAN = re.compile(r"^leaf scan (\d+) scans, (\d+) clusters ", re.M)

#: Every probe that reports a time, and every probe whose answer is hashed.
TIMED = list(TIMED_QUERYSTATS) + list(TIMED_JSON) + list(TIMED_ANSWERED)
ANSWERED = list(TIMED_ANSWERED) + list(ANSWER)

#: Median of 8 after 4 warm passes.
ROUNDS = 8
WARM = 4


def kind_of(name):
    if name in TIMED_QUERYSTATS:
        return "querystats"
    if name in TIMED_JSON:
        return "jsonstats"
    if name in TIMED_ANSWERED:
        return name
    return "answer"


def argv_of(name):
    for table in (TIMED_QUERYSTATS, TIMED_JSON, TIMED_ANSWERED, ANSWER):
        if name in table:
            return table[name]
    raise KeyError("unknown probe: %s" % name)


def _run(binary, fx, name):
    """One run of one probe. Returns the finished process."""
    kind = kind_of(name)
    data = getattr(fx, DATA.get(name, "store"))
    if kind == "ingest":
        # ingest-file appends, so every run starts from an empty directory.
        shutil.rmtree(data, ignore_errors=True)
        os.makedirs(data)
    # No inherited LOGPRESS_* may reach a probe.
    env = {k: v for k, v in os.environ.items() if not k.startswith("LOGPRESS_")}
    env["LOGPRESS_QUERY_CACHE"] = "0"
    env["LOGPRESS_LOG"] = "error"
    if kind == "querystats":
        env["LOGPRESS_QUERY_STATS_JSON"] = "1"
    argv = [fx.text if a == TEXT else a for a in argv_of(name)]
    p = subprocess.run([binary, "--data", data] + argv,
                       capture_output=True, text=True, env=env, check=False)
    if p.returncode != 0:
        raise RuntimeError("%s %s exited %d:\n%s"
                           % (binary, name, p.returncode, p.stderr[:800]))
    return p


def stats_of(binary, fx, name):
    """The time and work counters one run of a timed probe reported."""
    kind = kind_of(name)
    p = _run(binary, fx, name)
    if kind == "querystats":
        tag = "QUERYSTATS "
        for line in p.stderr.splitlines():
            if line.startswith(tag):
                return json.loads(line[len(tag):])
        raise RuntimeError("%s printed no QUERYSTATS line" % name)
    if kind == "jsonstats":
        return json.loads(p.stdout)["stats"]
    if kind == "waterfall":
        return json.loads(p.stdout)["scan"]
    if kind == "advise":
        return _advise_stats(json.loads(p.stdout))
    if kind == "ingest":
        return _ingest_stats(p.stdout)
    raise KeyError("%s reports no time of its own" % name)


def _advise_stats(report):
    # A configuration can appear in both sweeps; counted once.
    runs = {(m["max_events"], m["zstd_level"]): m["seconds"]
            for m in report["block_size_sweep"] + report["zstd_level_sweep"]}
    return {
        "elapsed_ms": 1000.0 * sum(runs.values()),
        "records": report["records"],
        "sample_bytes": report["sample_bytes"],
        "configurations": len(runs),
        "blocks_analysed": report["encoding"]["blocks_analysed"],
        "columns_analysed": report["encoding"]["columns_analysed"],
    }


def _ingest_stats(text):
    head, templates, scan = (INGESTED.search(text), TEMPLATES.search(text),
                             LEAF_SCAN.search(text))
    if not (head and templates and scan):
        raise RuntimeError("ingest-file did not print the three lines the ingest "
                           "probe reads:\n%s" % text[:800])
    records = int(head.group(1))
    return {
        "elapsed_ms": 1000.0 * records / float(head.group(4)),
        "records": records,
        "raw_bytes": int(head.group(2)),
        "blocks": int(head.group(3)),
        "templates": int(templates.group(1)),
        "overflow_sinks": int(templates.group(2)),
        "leaf_scans": int(scan.group(1)),
        "clusters": int(scan.group(2)),
    }


def answer_sha256(binary, fx, name):
    """The hash of one run's answer, with every timing taken out of it."""
    kind = kind_of(name)
    p = _run(binary, fx, name)
    if kind == "answer":
        return hashlib.sha256(p.stdout.encode()).hexdigest()
    if kind == "waterfall":
        report = json.loads(p.stdout)
        for key in WATERFALL_TIMINGS:
            del report["scan"][key]
        return _json_sha256(report)
    if kind == "advise":
        report = _without(json.loads(p.stdout), ADVISE_TIMINGS)
        del report["file"]
        return _json_sha256(report)
    if kind == "ingest":
        return stored_sha256(fx.scratch)
    raise KeyError("%s prints no answer" % name)


def _without(doc, keys):
    """`doc` with every field named in `keys` removed, at any depth."""
    if isinstance(doc, dict):
        return {k: _without(v, keys) for k, v in doc.items() if k not in keys}
    if isinstance(doc, list):
        return [_without(v, keys) for v in doc]
    return doc


def _json_sha256(doc):
    return hashlib.sha256(json.dumps(doc, sort_keys=True).encode()).hexdigest()


def stored_sha256(data):
    """Hash of everything a store holds: every database file in name order, its
    schema, then every table's rows in name and column order. Each value is
    length-prefixed so one value can't run into the next.
    """
    h = hashlib.sha256()

    def feed(value):
        b = value if isinstance(value, bytes) else repr(value).encode()
        h.update(b"%d:" % len(b) + b)

    for path in sorted(glob.glob(os.path.join(data, "*.db"))):
        feed(os.path.basename(path))
        con = sqlite3.connect("file:%s?mode=ro" % path, uri=True)
        try:
            schema = con.execute("SELECT type, name, tbl_name, sql FROM sqlite_master "
                                 "ORDER BY type, name").fetchall()
            for row in schema:
                for value in row:
                    feed(value)
            for kind, table, _, _ in schema:
                if kind != "table":
                    continue
                columns = len(con.execute("SELECT * FROM \"%s\" LIMIT 0" % table)
                              .description)
                order = ", ".join(str(i + 1) for i in range(columns))
                for row in con.execute("SELECT * FROM \"%s\" ORDER BY %s" % (table, order)):
                    for value in row:
                        feed(value)
        finally:
            con.close()
    return h.hexdigest()


def warm(binary, fx, rounds=WARM):
    for _ in range(rounds):
        for name in TIMED:
            stats_of(binary, fx, name)


def measure(binary, fx, rounds=ROUNDS):
    """Every probe against one binary, in the shape the guard's baseline holds."""
    warm(binary, fx)
    samples = {name: [] for name in TIMED}
    for _ in range(rounds):
        for name in TIMED:
            samples[name].append(stats_of(binary, fx, name))

    out = {}
    for name, runs in samples.items():
        kind = kind_of(name)
        out[name] = {
            "kind": kind,
            "median_ms": round(st.median(r["elapsed_ms"] for r in runs), 3),
            # From the first run: exact counts, so disagreement between runs
            # is itself the finding.
            "work": {c: runs[0][c] for c in WORK[kind]},
        }
    for name in ANSWERED:
        out.setdefault(name, {})["answer_sha256"] = answer_sha256(binary, fx, name)
    return out


def main():
    import argparse
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--binary", required=True)
    ap.add_argument("--store", required=True)
    ap.add_argument("--traces", required=True)
    ap.add_argument("--text", required=True)
    ap.add_argument("--scratch", required=True)
    ap.add_argument("--rounds", type=int, default=ROUNDS)
    a = ap.parse_args()
    fx = Fixtures(a.store, a.traces, a.text, a.scratch)
    print(json.dumps(measure(a.binary, fx, a.rounds)))


if __name__ == "__main__":
    main()
