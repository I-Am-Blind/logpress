#!/usr/bin/env python3
"""What `ingest-file` ingests per second, on how many cores, at what peak RSS.

A rate without `cores_used` beside it is not a measurement of the ingest
path, it is a measurement of the machine, so this harness refuses to emit
a row without one.

Peak RSS is the other half: cgroup limits and the OOM killer read RSS, so
RSS here comes from `/usr/bin/time`, in bytes, on both platforms, and a
run that cannot get one fails instead of writing `null`.

Where the time goes comes from `LOGPRESS_INGEST_PHASES=1`, in its own
untimed run: the phase timers are two `Instant::now()` calls on a path
that runs hundreds of thousands of times a second, so a run with them on
is not the run whose rate should be published.

    python3 bench/ingest/measure.py --out bench/out/ingest.json
    python3 bench/ingest/measure.py --only Hadoop --repeat 2   # smoke test
"""

import argparse
import importlib.util
import json
import os
import re
import resource
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))


def _load(name):
    spec = importlib.util.spec_from_file_location(
        name, os.path.join(ROOT, "bench", "common", f"{name}.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


hostinfo = _load("hostinfo")
scratch = _load("scratch")
sys.path.insert(0, os.path.join(ROOT, "bench", "common"))
import runctx  # noqa: E402
import stamp  # noqa: E402

#: The five Loghub-2.0 corpora, and the digests two of them must reproduce.
#: Same list, same order, same oracle as `bench/storage/measure.py`.
CORPORA = [
    ("Spark", "lh2_Spark/Spark/Spark_full.log",
     "8081e6618920d0d71076951ac01918f7721c450c6c1f6db1c8af52c9665925d1"),
    ("Thunderbird", "lh2_Thunderbird/Thunderbird/Thunderbird_full.log",
     "f2472168d93aaaede131bb83de77ab9b459dbd68186037fa6e7e5e439cd0c6fb"),
    ("HDFS", "lh2_HDFS/HDFS/HDFS_full.log", None),
    ("OpenStack", "lh2_OpenStack/OpenStack/OpenStack_full.log", None),
    ("Hadoop", "lh2_Hadoop/Hadoop/Hadoop_full.log", None),
]

#: `[capture]` off and on. OFF is no config file at all, not one with the
#: filter unset, because the recorded digests were taken with the built-in
#: defaults.
CONFIGS = [
    ("capture_off", None),
    ("capture_on_warn", '[capture]\nmin_severity = "warn"\n'),
]


def clean_env(extra=None):
    """The environment with every `LOGPRESS_*` stripped, plus what we chose.

    A `LOGPRESS_DATA` or a stray `LOGPRESS_INGEST_PHASES` left in the shell
    would silently retarget or re-time the run, and the result file would not
    show it.
    """
    env = {k: v for k, v in os.environ.items() if not k.startswith("LOGPRESS_")}
    env["LOGPRESS_LOG"] = "error"
    env.update(extra or {})
    return env


def child_cpu():
    """CPU seconds this process's children have used so far.

    `RUSAGE_CHILDREN` accumulates every waited-for descendant, so it still adds
    up correctly when the child is `/usr/bin/time` and the grandchild is the
    binary under test.
    """
    r = resource.getrusage(resource.RUSAGE_CHILDREN)
    return r.ru_utime + r.ru_stime


def rss_or_die(stderr, flag, what):
    """Peak RSS in bytes, or a loud death.

    A `null` here would not fail; it would publish a column of nulls that
    reads as "not measured" to one person and "measured as zero" to
    another.
    """
    rss = hostinfo.peak_rss_bytes(stderr, flag)
    if rss is None:
        sys.exit(
            f"could not read peak RSS for {what}.\n"
            f"The time wrapper ran with {flag} but printed no maximum resident "
            f"set size:\n{stderr[-800:]}\n"
            f"Install GNU time -- `apt install time` -- and re-run. This "
            f"harness will not write a null RSS.")
    return rss


def require_time_wrapper():
    w = hostinfo.time_wrapper()
    if w is None:
        sys.exit(
            "no /usr/bin/time that reports peak RSS.\n"
            "Peak RSS is half of what this harness measures -- cgroup limits "
            "and the OOM killer read RSS, not heap -- so there is nothing "
            "useful to write without it.\n"
            "  apt install time      (Debian/Ubuntu; the shell builtin is not "
            "the same program)\n"
            "  dnf install time      (Fedora/RHEL)")
    return w


#: `ingested 179993 records (31887283 raw bytes) into 1 blocks in 0.5s (369373 rec/s)`
RE_INGESTED = re.compile(
    r"ingested (\d+) records \((\d+) raw bytes\) into (\d+) blocks in ([\d.]+)s")
#: `templates 275 (overflow sinks 0)`
RE_TEMPLATES = re.compile(r"templates (\d+) \(overflow sinks (\d+)\)")
#: `sealing 0.2s (37.6% of the run) on 12 threads`
RE_SEALING = re.compile(r"sealing ([\d.]+)s \(([\d.]+)% of the run\) on (\d+) thread")
#: `leaf scan 180039 scans, 239 clusters for 275 templates, per line: 12.2
#:  offered, 12.2 reached, 1.2 compared, 15.6 tokens`
RE_LEAF = re.compile(
    r"leaf scan (\d+) scans, (\d+) clusters for (\d+) templates, per line: "
    r"([\d.]+) offered, ([\d.]+) reached, ([\d.]+) compared, ([\d.]+) tokens")
#: `  ruled out on the parameter count 31.1%, on the word fingerprint 58.7%,
#:   reached a string comparison 10.2%, 12.5 tokens per comparison`
RE_RULED = re.compile(
    r"ruled out on the parameter count ([\d.]+)%, on the word fingerprint "
    r"([\d.]+)%, reached a string comparison ([\d.]+)%, "
    r"([\d.]+) tokens per comparison")
#: `phases read 2.5% prepare 27.0% mine 19.2% columns 7.1% promote 2.9% seal 37.6%`
RE_PHASES = re.compile(
    r"phases read ([\d.]+)% prepare ([\d.]+)% mine ([\d.]+)% columns ([\d.]+)% "
    r"promote ([\d.]+)% seal ([\d.]+)%")


def parse_summary(text):
    """Everything `ingest-file` prints about the run it just did.

    Renamed on the way through: what the CLI prints as `records` is
    `FileSummary::records`, lines read, not lines stored. Calling that
    `records` beside a `[capture]` arm that stores far fewer would invite
    dividing the wrong pair of numbers.
    """
    out = {}
    m = RE_INGESTED.search(text)
    if m:
        # `FileSummary::records` is records READ, including the ones
        # `[capture]` later deletes, so this denominator means the same
        # thing in both arms. What survived comes from `stats --json`.
        out["records_read"] = int(m.group(1))
        out["raw_bytes_read"] = int(m.group(2))
        out["blocks"] = int(m.group(3))
        out["binary_reported_seconds"] = float(m.group(4))
    m = RE_TEMPLATES.search(text)
    if m:
        out["templates"] = int(m.group(1))
        out["overflow_sinks"] = int(m.group(2))
    m = RE_SEALING.search(text)
    if m:
        out["seal_seconds"] = float(m.group(1))
        out["seal_pct_of_run"] = float(m.group(2))
        out["seal_threads"] = int(m.group(3))
    m = RE_LEAF.search(text)
    if m:
        out["leaf_scan"] = {
            "scans": int(m.group(1)),
            "clusters": int(m.group(2)),
            "templates": int(m.group(3)),
            # The one reading of ingest's hot loop that does not move when the
            # machine does: offered is what an unpruned scan would have walked,
            # compared is what this one did.
            "per_line_offered": float(m.group(4)),
            "per_line_reached": float(m.group(5)),
            "per_line_compared": float(m.group(6)),
            "per_line_tokens": float(m.group(7)),
        }
    m = RE_RULED.search(text)
    if m:
        out["leaf_scan_pruning"] = {
            "ruled_out_on_parameter_count_pct": float(m.group(1)),
            "ruled_out_on_word_fingerprint_pct": float(m.group(2)),
            "reached_a_string_comparison_pct": float(m.group(3)),
            "tokens_per_comparison": float(m.group(4)),
        }
    m = RE_PHASES.search(text)
    if m:
        out["phases_pct_of_wall"] = {
            "read": float(m.group(1)), "prepare": float(m.group(2)),
            "mine": float(m.group(3)), "columns": float(m.group(4)),
            "promote": float(m.group(5)), "seal": float(m.group(6)),
        }
    return out


def ingest_once(binary, data, corpus, config_path, wrapper, phases=False):
    """One `ingest-file`, timed on the wall and on the CPU, with peak RSS.

    All three from the same run: `/usr/bin/time` gives RSS, `RUSAGE_CHILDREN`
    deltas give CPU across the wrapper, and the wall clock brackets both. Taking
    them from separate runs would let a run that was slow because the box was
    busy be reported with the CPU of a run that was not.
    """
    path, flag = wrapper
    # NO --service flag. It exists and defaults to `corpus`, which is what
    # produced the recorded digests; the service name is in every block's
    # resource blob, so a name of a different length moves every block by a byte
    # and the gate below fires on a difference that is not a regression.
    cmd = [path, flag, binary, "--data", data]
    if config_path:
        cmd += ["--config", config_path]
    cmd += ["ingest-file", corpus]

    env = clean_env({"LOGPRESS_INGEST_PHASES": "1"} if phases else None)
    cpu0, wall0 = child_cpu(), time.time()
    p = subprocess.run(cmd, capture_output=True, text=True, env=env, check=False)
    wall = time.time() - wall0
    cpu = child_cpu() - cpu0
    if p.returncode != 0:
        sys.exit(f"ingest-file failed ({p.returncode}):\n{p.stderr[-2000:]}")

    row = {
        "wall_seconds": round(wall, 3),
        "cpu_seconds": round(cpu, 3),
        # Without this, a rec/s figure is a measurement of the machine, not
        # the ingest path.
        "cores_used": round(cpu / wall, 2) if wall > 0 else None,
        "peak_rss_bytes": rss_or_die(p.stderr, flag, f"ingest of {corpus}"),
        "phases_timers_on": phases,
    }
    row.update(parse_summary(p.stdout + p.stderr))
    return row


def digest(data):
    p = subprocess.run(
        ["python3", os.path.join(ROOT, "bench/ingest-parallel/digest.py"), data],
        capture_output=True, text=True, env=clean_env(), check=False)
    if p.returncode != 0:
        sys.exit(f"digest.py failed:\n{p.stderr[-2000:]}")
    return json.loads(p.stdout)


def stored_records(binary, data):
    """Rows the store actually holds, from `stats --json`.

    Not from the ingest summary: that counts lines read, `[capture]` on or off,
    and the difference between the two is the whole point of the filtered arm.
    """
    p = subprocess.run([binary, "--data", data, "stats", "--json"],
                       capture_output=True, text=True, env=clean_env(), check=False)
    if p.returncode != 0:
        sys.exit(f"stats failed:\n{p.stderr[-2000:]}")
    return json.loads(p.stdout)["events"]


def capture_counters(data):
    """What `[capture]` deleted, from the store's own counter table.

    `ingest-file` does not print it -- `FileSummary::dropped` is counted and
    never reaches stdout, and the one report of it is a `tracing::info!` that a
    benchmark run silences. Without this the filtered arm's rate has no
    denominator a reader can check.
    """
    import sqlite3
    db = os.path.join(data, "meta.db")
    if not os.path.exists(db):
        return {}
    con = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
    try:
        rows = con.execute("SELECT name, value FROM counters").fetchall()
    except sqlite3.OperationalError:
        return {}
    finally:
        con.close()
    return {n: int(v) for n, v in rows if n.startswith("capture_")}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--binary", default=os.path.join(ROOT, "target/release/logpress"))
    ap.add_argument("--corpora", default=os.path.join(ROOT, "bench/data"))
    ap.add_argument("--out", default=os.path.join(ROOT, "bench/out/ingest.json"))
    ap.add_argument("--repeat", type=int, default=2,
                    help="timed runs per configuration. Every one is reported; "
                         "nothing is averaged away.")
    ap.add_argument("--only", default=None,
                    help="comma-separated corpus names, for a smoke test")
    ap.add_argument("--no-gate", action="store_true",
                    help="record the digests but do not exit on a mismatch. "
                         "For bisecting a mismatch, not for publishing.")
    a = ap.parse_args()

    if not os.path.exists(a.binary):
        sys.exit(f"{a.binary} is not built; cargo build --release")
    if a.repeat < 1:
        sys.exit("--repeat must be at least 1")
    wrapper = require_time_wrapper()
    only = {s.strip() for s in a.only.split(",")} if a.only else None

    # One untimed ingest of the smallest corpus before any timed one, so the
    # first timed run does not pay the CPU's wake-up. `runctx` records whether
    # the machine was warm and quiet, and marks the file provisional if not.
    ctx = runctx.Run(warmup=1).start()
    warm = os.path.join(a.corpora, CORPORA[-1][1])
    if os.path.exists(warm):
        ingest_once(a.binary, scratch.scratch("ingest-warmup"), warm, None, wrapper)

    conf_dir = scratch.scratch("ingest-configs")
    conf_paths = {}
    for label, toml in CONFIGS:
        if toml is None:
            conf_paths[label] = None
            continue
        p = os.path.join(conf_dir, f"{label}.toml")
        with open(p, "w") as f:
            f.write(toml)
        conf_paths[label] = p

    out, failures = [], []
    for name, rel, want_digest in CORPORA:
        if only and name not in only:
            continue
        corpus = os.path.join(a.corpora, rel)
        if not os.path.exists(corpus):
            print(f"  {name:12} SKIPPED, no corpus at {corpus}", flush=True)
            continue
        raw = os.path.getsize(corpus)
        entry = {"corpus": name, "path": os.path.relpath(corpus, ROOT),
                 "raw_bytes": raw, "configs": []}

        for label, toml in CONFIGS:
            runs, digests = [], []
            for rep in range(a.repeat):
                # One directory per corpus+config, wiped by `scratch` on every
                # repetition: a second ingest into a live store would be
                # measuring an append, and its digest would not be comparable
                # to the recorded one.
                data = scratch.scratch(f"ingest-{name}-{label}")
                row = ingest_once(a.binary, data, corpus, conf_paths[label], wrapper)
                dg = digest(data)
                secs = row["wall_seconds"]
                row["rep"] = rep + 1
                row["records_stored"] = stored_records(a.binary, data)
                row["capture_counters"] = capture_counters(data)
                row["mb_per_second"] = round(raw / 1e6 / secs, 1) if secs else None
                # Two rates, because the filtered arm makes them disagree.
                # READ is keyed to the file, so both arms share a
                # denominator; STORED is what came out the other end.
                # `[capture]` drops a line after it is read and parsed but
                # before the miner sees it, so the filtered arm is faster
                # because it does less, not because it is better tuned.
                row["records_per_second_read"] = (
                    round(row["records_read"] / secs)
                    if secs and row.get("records_read") else None)
                row["records_per_second_stored"] = (
                    round(row["records_stored"] / secs) if secs else None)
                row["payload_sha256"] = dg["payload_sha256"]
                row["stored_bytes"] = dg["store_bytes"]
                row["payload_bytes"] = dg["payload_bytes"]
                digests.append(dg["payload_sha256"])
                runs.append(row)
                print(f"  {name:12} {label:16} rep{rep + 1}  "
                      f"{secs:>7.2f}s  {row['mb_per_second']:>6} MB/s  "
                      f"{row['records_per_second_read']:>9,} rec/s read  "
                      f"{row['records_stored']:>9,} stored  "
                      f"{row['cores_used']:>5} cores  "
                      f"{row['peak_rss_bytes'] / 1e6:>7.1f} MB rss", flush=True)

            # The phase split, in a run of its own and never in the timed set.
            # The timers are two clock reads per line; publishing a rate taken
            # with them on would be publishing the cost of the measurement.
            data = scratch.scratch(f"ingest-{name}-{label}")
            phases = ingest_once(a.binary, data, corpus, conf_paths[label],
                                 wrapper, phases=True)
            phases["rep"] = None
            phases["payload_sha256"] = digest(data)["payload_sha256"]
            if phases.get("phases_pct_of_wall"):
                # The six phases do not add to 100 and are not meant to: the
                # timers bracket the phases, not the gaps between them
                # (process start, the meta.db open, the final commit), and
                # `seal` is a wall-clock share while the rest are summed
                # nanoseconds.
                phases["phases_unaccounted_pct"] = round(
                    100.0 - sum(phases["phases_pct_of_wall"].values()), 1)

            cfg = {
                "config": label,
                "capture_toml": toml,
                "runs": runs,
                "phases_run": phases,
                "phase_timer_overhead_pct": (
                    round(100.0 * (phases["wall_seconds"] - min(r["wall_seconds"] for r in runs))
                          / min(r["wall_seconds"] for r in runs), 1) if runs else None),
                "digest_stable_across_runs": len(set(digests + [phases["payload_sha256"]])) == 1,
            }
            if want_digest:
                cfg["recorded_baseline_digest"] = want_digest
                if label == "capture_off":
                    # Only this arm is gated, on every repetition.
                    # `[capture]` deletes rows by design, so its store is
                    # supposed to differ; gating it would turn a working
                    # filter into a failed build.
                    bad = [d for d in digests + [phases["payload_sha256"]] if d != want_digest]
                    cfg["digest_matches_recorded_baseline"] = not bad
                    if bad:
                        failures.append(
                            f"{name} {label}: digest {bad[0]} != recorded "
                            f"{want_digest}. Stored bytes moved.")
                else:
                    cfg["digest_matches_recorded_baseline"] = None
                    cfg["digest_note"] = (
                        "not gated: [capture] deletes rows at ingest, so this "
                        "store is supposed to differ from the recorded one.")
            entry["configs"].append(cfg)
        out.append(entry)

    doc = {
        "question": ("What does ingest-file ingest per second, on how many "
                     "cores, at what peak RSS, and where does the time go?"),
        "host": hostinfo.host(),
        "scratch": scratch.describe(),
        "harness": "bench/ingest/measure.py",
        "binary": hostinfo.binary_stamp(a.binary),
        "time_wrapper": {"path": wrapper[0], "flag": wrapper[1],
                         "units": "peak_rss_bytes is BYTES on both GNU (-v, "
                                  "reports kB) and BSD (-l, reports bytes)"},
        "repetitions": a.repeat,
        "method": (
            "One fresh store per corpus per configuration, wiped between "
            "repetitions, ingested with `ingest-file` and NO --service flag so "
            "the `corpus` default that produced the recorded digests applies. "
            "Wall time from the harness, CPU time from RUSAGE_CHILDREN deltas "
            "around the same run, peak RSS from /usr/bin/time around the same "
            "run -- all three of one run, never stitched from three. "
            "`cores_used` is cpu_seconds/wall_seconds and appears on every row: "
            "a rec/s figure without it is not comparable to any other rec/s "
            "figure in this repo, which is how a one-core number and an "
            "eight-core number came to sit side by side as a speedup. The "
            "phase split needs LOGPRESS_INGEST_PHASES=1, whose timers are two "
            "clock reads per line, so it is taken in a separate untimed run "
            "and `phase_timer_overhead_pct` says what it cost."),
        "gate": {
            "oracle": "bench/ingest-parallel/digest.py, SHA-256 over every "
                      "block payload in day-file then block-id order",
            "gated_configuration": "capture_off only",
            # By name, not by position: a positional lookup into CORPORA breaks
            # the moment the list is filtered or reordered, and it breaks in the
            # gate's own bookkeeping, which is the last place a failure should
            # hide.
            "recorded_digests": {n: d for n, _, d in CORPORA if d},
            "enforced": not a.no_gate,
        },
        "what_this_does_not_tell_you": [
            "Not a Linux number unless `host.os` says linux. Peak RSS in "
            "particular differs between allocators and between platforms, and "
            "an arm64 macOS reading is not a bound for an x86_64 container.",
            "Nothing about a shared machine. Wall time -- and therefore MB/s "
            "and cores_used -- moves with whatever else is running. Every "
            "repetition is reported unaveraged so the spread is visible; if "
            "the reps disagree by more than a few percent, the box was busy "
            "and the run should be retaken, not explained.",
            "Nothing about steady-state RSS. This is the peak of one process "
            "over one whole file; an agent that ingests continuously has a "
            "different curve, and `bench/memory/measure.py` covers the other "
            "shapes.",
            "Nothing about ingest through OTLP. This is the file path, which "
            "has no network, no decompression, and no batching in front of it.",
            "The `[capture]` arm is one setting -- min_severity = warn -- on "
            "corpora whose severity mix is their own. It shows the cost of "
            "having the filter on, not what any particular deployment saves.",
            "`records_per_second_stored` counts rows the writer kept, which "
            "with [capture] on is far fewer than the lines it read; only "
            "`records_per_second_read` and MB/s, keyed to the file rather than "
            "to the store, share a denominator across the two arms. Even then "
            "the arms are not doing the same work: a dropped line is read and "
            "parsed but never mined, never encoded and never sealed, which is "
            "visible in `leaf_scan.scans` and in the phase split. The filtered "
            "arm being faster is arithmetic, not a tuning result.",
        ],
        "corpora": out,
    }
    doc["run_context"] = ctx.finish()
    if ctx.provisional:
        doc["PROVISIONAL"] = ctx.why_provisional
    os.makedirs(os.path.dirname(a.out), exist_ok=True)
    stamp.write(a.out, doc, binary=a.binary)
    print(f"\n  wrote {a.out}")

    if failures:
        for f in failures:
            print(f"  GATE FAILED: {f}", file=sys.stderr)
        if not a.no_gate:
            sys.exit("stored bytes moved. Find out why before publishing anything.")


if __name__ == "__main__":
    main()
