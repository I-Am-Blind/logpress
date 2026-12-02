#!/usr/bin/env python3
"""The peak RSS ceiling for each thing the agent does.

Peak RSS, in bytes, from `/usr/bin/time`, for every shape of work the agent
does. A run that cannot get a reading fails instead of writing `null`: an
operator sizing a cgroup or a Kubernetes limit reads RSS, not live heap, so
that is the number this measures.

The two `--group-by` rows are here because their accumulator is an
unbounded map, one entry per distinct template or service seen, held for
the whole scan: the one query shape whose cost is not bounded by `--limit`.

    python3 bench/memory/measure.py --out bench/out/memory.json
    python3 bench/memory/measure.py --only Hadoop --repeat 2   # smoke test
"""

import argparse
import importlib.util
import json
import os
import resource
import shlex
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

#: The five Loghub-2.0 corpora, and the digests two of them must reproduce.
#: Same list and oracle as `bench/storage/measure.py` and
#: `bench/ingest/measure.py`: if a store does not match, the memory figures
#: belong to some other build's output.
CORPORA = [
    ("Spark", "lh2_Spark/Spark/Spark_full.log",
     "8081e6618920d0d71076951ac01918f7721c450c6c1f6db1c8af52c9665925d1"),
    ("Thunderbird", "lh2_Thunderbird/Thunderbird/Thunderbird_full.log",
     "f2472168d93aaaede131bb83de77ab9b459dbd68186037fa6e7e5e439cd0c6fb"),
    ("HDFS", "lh2_HDFS/HDFS/HDFS_full.log", None),
    ("OpenStack", "lh2_OpenStack/OpenStack/OpenStack_full.log", None),
    ("Hadoop", "lh2_Hadoop/Hadoop/Hadoop_full.log", None),
]

#: Older than any corpus in `bench/data`, which are dated 2015 in their text and
#: stamped at ingest. "All of it" has to be a literal, not `--since 30d`: the
#: default window would quietly measure a scan of nothing.
ALL_TIME = "2000-01-01T00:00:00Z"


def clean_env(extra=None):
    """The environment with every `LOGPRESS_*` stripped, plus what we chose."""
    env = {k: v for k, v in os.environ.items() if not k.startswith("LOGPRESS_")}
    env["LOGPRESS_LOG"] = "error"
    env.update(extra or {})
    return env


def child_cpu():
    r = resource.getrusage(resource.RUSAGE_CHILDREN)
    return r.ru_utime + r.ru_stime


def require_time_wrapper():
    w = hostinfo.time_wrapper()
    if w is None:
        sys.exit(
            "no /usr/bin/time that reports peak RSS.\n"
            "Peak RSS is the only thing this harness measures, so there is "
            "nothing to write without it. The shell's `time` builtin is a "
            "different program and does not report it.\n"
            "  apt install time      (Debian/Ubuntu)\n"
            "  dnf install time      (Fedora/RHEL)")
    return w


def rss_or_die(stderr, flag, what):
    """Peak RSS in bytes, or a loud death.

    A `null` written here would read as "measured, and it was nothing",
    which is worse than no file at all.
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


def measure(wrapper, argv, what, pipe=None, env_extra=None):
    """One command under the time wrapper: wall, CPU, peak RSS.

    `pipe` sends stdout through `tail -n 1` or `wc -l`, not into this
    process: a full scan can emit hundreds of millions of JSON lines, and
    reading them here would make the harness itself the memory hog under
    test. Both filters stream and hold nothing.

    Which filter depends on what the command prints. `--group-by` ends with
    a `_summary` object, so `tail -n 1` is the whole result; a plain
    `--json` query prints one row per line with no summary at all, so the
    only fact worth keeping is the row count, from `wc -l`.

    The wrapper brackets the binary alone in both cases, so `peak_rss_bytes`
    is the binary's alone.
    """
    path, flag = wrapper
    cmd = [path, flag] + list(argv)
    cpu0, wall0 = child_cpu(), time.time()
    if pipe:
        p = subprocess.run(
            ["/bin/sh", "-c", " ".join(shlex.quote(c) for c in cmd) + " | " + pipe],
            capture_output=True, text=True, env=clean_env(env_extra), check=False)
    else:
        p = subprocess.run(cmd, capture_output=True, text=True,
                           env=clean_env(env_extra), check=False)
    wall = time.time() - wall0
    cpu = child_cpu() - cpu0
    if p.returncode != 0:
        sys.exit(f"{what} failed ({p.returncode}):\n{p.stderr[-2000:]}")

    row = {
        "wall_seconds": round(wall, 3),
        "cpu_seconds": round(cpu, 3),
        "cores_used": round(cpu / wall, 2) if wall > 0 else None,
        "peak_rss_bytes": rss_or_die(p.stderr, flag, what),
    }
    if pipe:
        # The filter's own CPU lands in RUSAGE_CHILDREN with the binary's,
        # so this row's CPU is the pipeline's, not purely the binary's.
        row["cpu_includes_pipeline"] = pipe
    return row, p.stdout


def summary_of(stdout):
    """The `_summary` object `query --json` prints last, or None."""
    for line in reversed(stdout.strip().splitlines()):
        if '"_summary"' in line:
            try:
                return json.loads(line)["_summary"]
            except (ValueError, KeyError):
                return None
    return None


def digest(data):
    p = subprocess.run(
        ["python3", os.path.join(ROOT, "bench/ingest-parallel/digest.py"), data],
        capture_output=True, text=True, env=clean_env(), check=False)
    if p.returncode != 0:
        sys.exit(f"digest.py failed:\n{p.stderr[-2000:]}")
    return json.loads(p.stdout)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--binary", default=os.path.join(ROOT, "target/release/logpress"))
    ap.add_argument("--corpora", default=os.path.join(ROOT, "bench/data"))
    ap.add_argument("--out", default=os.path.join(ROOT, "bench/out/memory.json"))
    ap.add_argument("--repeat", type=int, default=2,
                    help="runs per workload. Every one is reported.")
    ap.add_argument("--only", default=None,
                    help="comma-separated corpus names, for a smoke test")
    ap.add_argument("--no-gate", action="store_true",
                    help="record the digests but do not exit on a mismatch")
    a = ap.parse_args()

    if not os.path.exists(a.binary):
        sys.exit(f"{a.binary} is not built; cargo build --release")
    if a.repeat < 1:
        sys.exit("--repeat must be at least 1")
    wrapper = require_time_wrapper()
    only = {s.strip() for s in a.only.split(",")} if a.only else None

    # Idle: `stats` on an empty directory. The process starts, reads a
    # configuration, finds no store and prints zeroes. It is a proxy, not a
    # real idle agent with a listener and a block builder, but it is the
    # floor every other row is measured above.
    idle = {
        "what_was_measured": "logpress stats --json against an empty data "
                             "directory: process start, config load, no store "
                             "to open, no block decoded",
        "not_measured": "a running `query-server` with a listener bound and a "
                        "block builder allocated. This is a floor, not that.",
        "runs": [],
    }
    empty = scratch.scratch("memory-empty")
    for rep in range(a.repeat):
        row, _ = measure(wrapper, [a.binary, "--data", empty, "stats", "--json"],
                         "idle stats", )
        row["rep"] = rep + 1
        idle["runs"].append(row)
    print(f"  {'idle':12} {'stats on empty':24} "
          f"{idle['runs'][0]['peak_rss_bytes'] / 1e6:>8.1f} MB rss", flush=True)

    out, failures = [], []
    for name, rel, want_digest in CORPORA:
        if only and name not in only:
            continue
        corpus = os.path.join(a.corpora, rel)
        if not os.path.exists(corpus):
            print(f"  {name:12} SKIPPED, no corpus at {corpus}", flush=True)
            continue
        raw = os.path.getsize(corpus)
        data = scratch.scratch(f"memory-{name}")
        workloads = []

        # Ingest.
        ingest_runs = []
        for rep in range(a.repeat):
            # Wiped every repetition: an ingest into a store that already holds
            # the corpus is an append against a warm miner, which is a
            # different memory shape and a different digest.
            data = scratch.scratch(f"memory-{name}")
            # NO --service flag: the `corpus` default is what produced the
            # recorded digests, and the service name sits in every block's
            # resource blob, so a name of a different length moves them.
            row, _ = measure(wrapper, [a.binary, "--data", data,
                                       "ingest-file", corpus],
                             f"ingest of {name}")
            row["rep"] = rep + 1
            ingest_runs.append(row)
        workloads.append({
            "workload": "ingest",
            "command": f"logpress --data <store> ingest-file {rel}",
            "why": "the write path's ceiling: the block builder, the miner's "
                   "tree, and the column encoders all live here at once",
            "runs": ingest_runs,
        })

        dg = digest(data)
        stats = json.loads(subprocess.run(
            [a.binary, "--data", data, "stats", "--json"],
            capture_output=True, text=True, env=clean_env(), check=False).stdout)
        records = stats["events"]

        # Reads.
        reads = [
            ("full_scan",
             ["query", "--since", ALL_TIME, "--limit", "100000000", "--json"],
             "wc -l",
             "every row decoded and formatted. The row path's ceiling, and the "
             "only read here that emits output at all."),
            ("group_by_template",
             ["query", "--since", ALL_TIME, "--limit", "0",
              "--group-by", "template", "--json"],
             "tail -n 1",
             "one map entry per distinct template, held for the whole scan. "
             "Unbounded by --limit, which is why this row exists: --limit 0 "
             "emits nothing, so what is left is the accumulator."),
            ("group_by_service",
             ["query", "--since", ALL_TIME, "--limit", "0",
              "--group-by", "service", "--json"],
             "tail -n 1",
             "the same unbounded map over a key space that a corpus ingested "
             "under one service name barely exercises. The pair is the point: "
             "the gap between these two rows is what the key space costs."),
        ]
        for label, args, pipe, why in reads:
            runs, summary, emitted = [], None, None
            for rep in range(a.repeat):
                # LOGPRESS_QUERY_CACHE=0: the result cache can answer a
                # repeated `--group-by` whole, with no accumulator built at
                # all, and this file measures the cost of doing the work.
                # LOGPRESS_QUERY_ROLLUP=0 for the same reason: the minute
                # counters can answer `--group-by service` with no block
                # read, which also has no accumulator. Both are checked
                # below against `scanned`.
                row, stdout = measure(
                    wrapper, [a.binary, "--data", data] + args,
                    f"{label} on {name}", pipe=pipe,
                    env_extra={"LOGPRESS_QUERY_CACHE": "0",
                               "LOGPRESS_QUERY_ROLLUP": "0"})
                row["rep"] = rep + 1
                if pipe == "wc -l":
                    emitted = int(stdout.strip() or 0)
                    row["rows_emitted"] = emitted
                else:
                    summary = summary_of(stdout) or summary
                runs.append(row)
            entry_w = {
                "workload": label,
                "command": "logpress --data <store> " + " ".join(args),
                "why": why,
                "runs": runs,
            }
            if pipe == "wc -l":
                # A scan that quietly returned nothing would otherwise post the
                # smallest RSS in the file and read as a win.
                if emitted != records:
                    sys.exit(f"{label} on {name} emitted {emitted} rows but the "
                             f"store holds {records}. The reading would be of "
                             f"a scan that did not happen.")
                entry_w["rows_emitted"] = emitted
            else:
                if summary is None:
                    sys.exit(f"{label} on {name} printed no _summary line; the "
                             f"aggregate this row exists to measure did not run")
                entry_w["query_summary"] = summary
                if summary.get("scanned") != records:
                    sys.exit(f"{label} on {name} scanned {summary.get('scanned')} "
                             f"of {records} rows; --limit 0 is supposed to skip "
                             f"emitting, not scanning")
            workloads.append(entry_w)

        ceiling = max((r["peak_rss_bytes"] for w in workloads for r in w["runs"]),
                      default=None)
        worst = max(workloads, key=lambda w: max(r["peak_rss_bytes"] for r in w["runs"]))
        entry = {
            "corpus": name,
            "path": os.path.relpath(corpus, ROOT),
            "raw_bytes": raw,
            "records": records,
            "stored_bytes": dg["store_bytes"],
            "templates": dg["templates"],
            "payload_sha256": dg["payload_sha256"],
            # The answer to the question in one place, so it does not have to
            # be recomputed by whoever quotes this file.
            "peak_rss_ceiling_bytes": ceiling,
            "peak_rss_ceiling_workload": worst["workload"],
            "workloads": workloads,
        }
        if want_digest:
            entry["recorded_baseline_digest"] = want_digest
            entry["digest_matches_recorded_baseline"] = (
                dg["payload_sha256"] == want_digest)
            if dg["payload_sha256"] != want_digest:
                failures.append(
                    f"{name}: digest {dg['payload_sha256']} != recorded "
                    f"{want_digest}. Stored bytes moved.")
        out.append(entry)

        for w in workloads:
            hi = max(r["peak_rss_bytes"] for r in w["runs"])
            lo = min(r["peak_rss_bytes"] for r in w["runs"])
            print(f"  {name:12} {w['workload']:24} {hi / 1e6:>8.1f} MB rss "
                  f"(low {lo / 1e6:.1f})", flush=True)

    doc = {
        "question": "What is the peak RSS ceiling for each thing the agent does?",
        # A date and a build, in the shape bench/common/hostinfo.py holds for
        # every harness: a peak-RSS figure moves with the allocator, so the
        # run must say which build it measured without anyone remembering to.
        "date": hostinfo.taken_on(),
        "host": hostinfo.host(),
        "scratch": scratch.describe(),
        "binary": hostinfo.binary_stamp(a.binary),
        "time_wrapper": {"path": wrapper[0], "flag": wrapper[1],
                         "units": "peak_rss_bytes is BYTES on both GNU (-v, "
                                  "reports kB) and BSD (-l, reports bytes)"},
        "repetitions": a.repeat,
        "method": (
            "Peak RSS in bytes from /usr/bin/time wrapped around one process, "
            "one workload at a time, `--repeat` times each and every run "
            "reported. RSS deliberately, not live heap: "
            "bench/results/memory.json measures the macOS allocator's live "
            "heap and says in its own notes that there is no Linux equivalent, "
            "but a cgroup limit and the OOM killer both read RSS, so live heap "
            "cannot answer what an operator has to size. RSS includes the "
            "allocator's retained free pages and every mapped page touched, "
            "which is exactly why it is the number that gets a process killed. "
            "Reads run against a store built by this harness with the built-in "
            "defaults and NO --service flag, and gated on the recorded byte "
            "digests, so the memory figures belong to a known store. "
            "The two --group-by rows use --limit 0 on purpose: the scan still "
            "visits every row and the accumulator still grows, but no row is "
            "formatted or printed, so what the reading isolates is the map. "
            "Every read runs with LOGPRESS_QUERY_CACHE=0, because the result "
            "cache answers a repeated query whole -- `scanned: 0`, no "
            "accumulator, no decode -- and a ceiling taken from a cache hit is "
            "a ceiling for the cache. Each read row asserts it really scanned: "
            "the full scan against the store's row count, the group-bys "
            "against the summary's `scanned`."),
        "gate": {
            "oracle": "bench/ingest-parallel/digest.py, SHA-256 over every "
                      "block payload in day-file then block-id order",
            "recorded_digests": {n: d for n, _, d in CORPORA if d},
            "enforced": not a.no_gate,
        },
        "idle": idle,
        "what_this_does_not_tell_you": [
            "Not a Linux number unless `host.os` says linux. RSS is an "
            "allocator and page-size property before it is a program property: "
            "macOS on arm64 has 16 KiB pages and its own malloc, and neither "
            "figure carries over to a glibc x86_64 container.",
            "Not a limit to configure from. These are peaks of single "
            "one-shot commands on an otherwise idle box. A cgroup sized at "
            "exactly `peak_rss_ceiling_bytes` will OOM: it leaves nothing for "
            "concurrent queries, for compaction, or for the run-to-run spread "
            "visible in the repeated runs here.",
            "Nothing about a long-running agent. Every row is a process that "
            "starts, does one thing and exits, so nothing here can show a leak, "
            "fragmentation over days, or the sawtooth of a live block builder.",
            "Nothing about where the memory went. RSS is a total; it does not "
            "attribute. bench/results/memory.json's live-heap breakdown still "
            "answers that question, on macOS, and the two files are "
            "complementary rather than one replacing the other.",
            "The --group-by rows are bounded by the key spaces these corpora "
            "happen to have -- one service name each, and templates in the "
            "hundreds to low tens of thousands. A store with a million "
            "distinct services would put the same map somewhere else entirely.",
            "Nothing about a warm query. Every read here is cold by "
            "construction (LOGPRESS_QUERY_CACHE=0). What the result cache "
            "itself costs in memory is a separate question and this file does "
            "not answer it.",
            "`cpu_seconds` on the read rows includes the `wc`/`tail` the "
            "harness pipes into. Only `peak_rss_bytes` is the binary's alone.",
        ],
        "corpora": out,
    }
    os.makedirs(os.path.dirname(a.out), exist_ok=True)
    with open(a.out, "w") as f:
        json.dump(doc, f, indent=1)
    print(f"\n  wrote {a.out}")

    if failures:
        for f in failures:
            print(f"  GATE FAILED: {f}", file=sys.stderr)
        if not a.no_gate:
            sys.exit("stored bytes moved. Find out why before publishing anything.")


if __name__ == "__main__":
    main()
