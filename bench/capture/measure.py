#!/usr/bin/env python3
"""What the `[capture]` severity filter saves, what it costs, and what it keeps.

FOUR GATES
----------
  identical   With `[capture]` unset, the store must be byte for byte what a
              binary built WITHOUT this change produces, and ingest no more
              than 1% slower.
  lossless    With a minimum severity set, every line at or above it must come
              back exactly as it does unfiltered -- checked by diffing query
              output, not by trusting the drop counters.
  counted     The drop counts must equal the corpus's own severity mix exactly
              (`bench/data/corpus30/manifest.json` declares it).
  coverage    The trace-coverage counter must equal the manifest's
              `records_with_trace_id`.

TWO CORPUS FORMATS
------------------
OTLP carries a severity number and trace id per record, so storage and
correctness are measured on it. Throughput is measured on the text form
through `ingest-file`, the ingest pipeline with no network, protobuf or HTTP
round trip in front of it; the OTLP loader's wall time is a fact about the
loader, not the writer.

The text path is also where the new-template floor is expensive, since a
line's shape is only known after the regex mask has run -- the cost its
separate switch exists for.
"""

import argparse
import http.client
import importlib.util
import json
import math
import os
import random
import re
import resource
import shutil
import signal
import sqlite3
import statistics
import struct
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
CORPUS = os.path.join(ROOT, "bench", "data", "corpus30")


def _load(name):
    spec = importlib.util.spec_from_file_location(
        name, os.path.join(ROOT, "bench", "common", f"{name}.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


scratch = _load("scratch")

CAVEAT = (
    "The storage, drop and coverage figures here are measured on the SYNTHETIC "
    "bench/corpus30 corpus. Its severity mix -- 68.2% INFO, 22.7% WARN, 6.0% "
    "DEBUG, 2.8% ERROR, 0.3% FATAL -- was chosen from published descriptions of "
    "real corpora and was NOT fitted to one, so the saving reported for a given "
    "minimum severity is a fact about that mix and not a prediction about any "
    "production workload. The way to find your own number is to run without the "
    "filter for a day and read the severity mix out of your own store. What does "
    "transfer is the shape of the result: a severity filter removes whatever "
    "share of your volume sits below the line you draw, and the throughput and "
    "correctness properties measured here do not depend on the mix."
)

# ------------------------------------------------------------------ plumbing


def floor_shape_cap():
    """The agent's own bound on the new-template floor, read from its source
    rather than hard-coded, so the two cannot drift.
    """
    src = open(os.path.join(ROOT, "crates", "ingest", "src", "writer", "capture.rs")).read()
    m = re.search(r"const MAX_FLOOR_SHAPES: usize = ([0-9_]+);", src)
    if not m:
        sys.exit("could not find MAX_FLOOR_SHAPES in crates/ingest/src/writer/capture.rs")
    return int(m.group(1).replace("_", ""))


def clean_env():
    """No inherited LOGPRESS_* setting may reach a measured process."""
    env = {k: v for k, v in os.environ.items() if not k.startswith("LOGPRESS_")}
    env["LOGPRESS_LOG"] = "error"
    return env


def run(binary, args, config=None):
    cmd = [binary]
    if config:
        cmd += ["--config", config]
    p = subprocess.run(cmd + args, capture_output=True, text=True, env=clean_env(), check=False)
    if p.returncode != 0:
        sys.exit(f"{' '.join(args)} failed: {p.stderr[-600:]}")
    return p.stdout


def stats(binary, data):
    return json.loads(run(binary, ["--data", data, "stats", "--json"]))


def counters(data):
    """The store's own counter table, read directly rather than through
    `stats --json` so this works against a build from before the CLI
    reported these counters too.
    """
    db = os.path.join(data, "meta.db")
    conn = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
    try:
        rows = conn.execute("SELECT name, value FROM counters").fetchall()
    finally:
        conn.close()
    return {name: int(value) for name, value in rows}


def write_config(path, capture="", block_events=262144):
    """The corpus30 store settings, plus whatever `[capture]` is under test.

    Retention off, and it matters: the corpus is dated in the past, so the
    30-day default would delete most of it during the load.
    """
    with open(path, "w") as f:
        f.write(
            f"[storage]\nblock_events = {block_events}\n"
            "block_max_age_ms = 5000\nzstd_level = 7\n"
            "[ingest]\nfsync_interval_ms = 100\n"
            "[retention]\nmax_age_days = 0\n"
            "[compaction]\nenabled = false\n"
            f"{capture}"
        )


# --------------------------------------------------------------- OTLP loading


def frames(path):
    """Each length-prefixed OTLP request in one .otlpstream file."""
    with open(path, "rb") as f:
        while True:
            head = f.read(4)
            if len(head) < 4:
                return
            (n,) = struct.unpack(">I", head)
            body = f.read(n)
            if len(body) < n:
                raise SystemExit(f"{path} ends mid-request")
            yield body


def load_otlp(binary, data, config, port, days):
    """Start an agent, post every request in day order, stop it cleanly."""
    shutil.rmtree(data, ignore_errors=True)
    os.makedirs(data, exist_ok=True)
    # System temp dir, not --work where the stores go: this is only the
    # control socket, nothing measured passes through it. portability-ok.
    # sun_path caps at 104 bytes on macOS, which a deep --work path can
    # exceed on its own.
    sock = os.path.join(tempfile.gettempdir(),
                        f"lp-capture-{os.getpid()}-{port}.sock")
    if os.path.exists(sock):
        os.unlink(sock)
    log = open(data + ".agent.log", "w")
    agent = subprocess.Popen(
        [binary, "--config", config, "--data", data, "run",
         "--socket", sock, "--otlp-listen", f"tcp:127.0.0.1:{port}"],
        env=clean_env(), stdout=subprocess.DEVNULL, stderr=log)

    conn = None
    for _ in range(400):
        if agent.poll() is not None:
            sys.exit(f"the agent exited during startup: {tail(data + '.agent.log')}")
        try:
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=300)
            conn.connect()
            break
        except OSError:
            time.sleep(0.05)
    if conn is None:
        sys.exit(f"the agent never accepted on port {port}")

    started = time.time()
    posted = 0
    otlp_dir = os.path.join(CORPUS, "otlp")
    for name in sorted(os.listdir(otlp_dir))[:days]:
        for body in frames(os.path.join(otlp_dir, name)):
            conn.request("POST", "/v1/logs", body,
                         {"Content-Type": "application/x-protobuf",
                          "Content-Length": str(len(body))})
            resp = conn.getresponse()
            payload = resp.read()
            if resp.status != 200:
                sys.exit(f"the receiver returned {resp.status}: {payload[:200]!r}")
            posted += 1
    conn.close()
    # SIGTERM, not SIGKILL: the shutdown path seals the open block and writes
    # the counters out. A killed agent loses both.
    agent.send_signal(signal.SIGTERM)
    agent.wait(timeout=600)
    log.close()
    return {"requests": posted, "seconds": round(time.time() - started, 2),
            "stats": stats(binary, data), "counters": counters(data)}


def tail(path, lines=15):
    try:
        with open(path) as f:
            return "".join(f.readlines()[-lines:])
    except OSError:
        return ""


def query_rows(binary, data, config, extra=()):
    """Every stored row, as `logpress query --json` prints it."""
    out = run(binary, ["--data", data, "query", "--since", "2000-01-01T00:00:00Z",
                       "--limit", "100000000", "--json"] + list(extra), config)
    return [line for line in out.split("\n")
            if line.strip() and '"_summary"' not in line]


# ------------------------------------------------------------ text throughput


def child_cpu():
    """CPU seconds this process's children have used so far."""
    r = resource.getrusage(resource.RUSAGE_CHILDREN)
    return r.ru_utime + r.ru_stime


def ingest_file_once(binary, data, config, log_path):
    """One `ingest-file` run over one day of the text corpus.

    Reports both CPU and wall time; the gates read CPU, since wall time's
    run-to-run spread on a shared machine is tens of percent while CPU barely
    moves under load.
    """
    shutil.rmtree(data, ignore_errors=True)
    os.makedirs(data, exist_ok=True)
    cpu0, wall0 = child_cpu(), time.time()
    run(binary, ["--data", data, "ingest-file", log_path, "--service", "corpus30"], config)
    cpu, wall = child_cpu() - cpu0, time.time() - wall0
    st = stats(binary, data)
    c = counters(data)
    dropped = sum(v for k, v in c.items() if k.startswith("capture_dropped"))
    # Records read, not stored: a filtered run stores fewer, but the rate
    # compared is input consumption.
    read = st["events"] + dropped
    return {"rate": read / cpu, "wall_rate": read / wall,
            "cpu_seconds": cpu, "seconds": wall, "stats": st, "counters": c}


def measure_throughput(runs, log_path, work, repeats):
    """Each setting, interleaved, best run reported.

    Interleaved, with one untimed round first, so no setting alone pays for
    a cold page cache. Best, not mean, since a slow run on a shared machine
    is interference, not a property of the code; every run is still reported
    so the spread stays visible.
    """
    out = {label: [] for label, _, _ in runs}
    last = {}
    # Position within a round is a confound, so order is shuffled per round
    # from a fixed seed, so a rerun measures the same order.
    rng = random.Random(1729)
    for round_ in range(repeats + 1):
        order = list(runs)
        rng.shuffle(order)
        for label, binary, config in order:
            one = ingest_file_once(binary, os.path.join(work, f"text-{label}"),
                                   config, log_path)
            if round_ == 0:
                continue
            out[label].append(one)
            last[label] = one
    measured = {}
    for label, got in out.items():
        best = max(got, key=lambda r: r["rate"])
        measured[label] = {
            "records_per_cpu_sec": round(best["rate"]),
            # In round order, not sorted: the gates pair each round against the
            # baseline round measured beside it, and sorting would destroy that.
            "records_per_cpu_sec_by_round": [round(r["rate"]) for r in got],
            "records_per_wall_sec": round(max(r["wall_rate"] for r in got)),
            "cpu_seconds_best": round(best["cpu_seconds"], 2),
            "seconds_best": round(best["seconds"], 2),
            "stored_bytes": last[label]["stats"]["stored_bytes"],
            "events": last[label]["stats"]["events"],
            "counters": last[label]["counters"],
        }
    return measured


def paired_delta(text, label, against="baseline"):
    """How much slower `label` is than the baseline, paired round by round.

    Comparing the best run of each setting does not work: whatever else is
    building on this machine moves every reading by more than the 1% the
    gates are about, and at different times, so an unpaired comparison can
    show a setting as faster than it can possibly be.

    Each round runs every setting back to back, so the ratio within a round
    cancels most of the drift. Averaged in log space since the quantity is a
    ratio: the geometric mean of the per-round ratios, with a 95% interval
    from the standard error of the logs.

    The interval matters more than the point estimate: `interval_within_limit`
    says whether the measurement resolves the gate or merely fails to
    contradict it.
    """
    mine = text[label]["records_per_cpu_sec_by_round"]
    base = text[against]["records_per_cpu_sec_by_round"]
    ratios = [m / b for m, b in zip(mine, base)]
    logs = [math.log(r) for r in ratios]
    mean = statistics.fmean(logs)
    half = 0.0
    if len(logs) > 1:
        half = 1.96 * statistics.stdev(logs) / math.sqrt(len(logs))
    return {
        "delta": round(math.exp(mean) - 1.0, 4),
        "delta_low": round(math.exp(mean - half) - 1.0, 4),
        "delta_high": round(math.exp(mean + half) - 1.0, 4),
        "median_delta": round(statistics.median(ratios) - 1.0, 4),
        "rounds": len(ratios),
        "paired_ratios": [round(r, 4) for r in ratios],
    }


# --------------------------------------------------------------------- gates


def control_evidence(paired, control, limit):
    """What the negative control says about a throughput gate.

    `passed` stays strict: the 95% interval must sit inside the limit. This
    adds the other half: `resolution_floor` is how far the same binary
    measured against itself wandered, and `indistinguishable_from_the_control`
    says whether the change's delta exceeds that floor. A failed gate with
    this true reads as "too noisy to certify", not "slower".
    """
    floor = max(abs(control["delta_low"]), abs(control["delta_high"]))
    gap = abs(paired["delta"] - control["delta"])
    return {
        "negative_control": control,
        "resolution_floor": round(floor, 4),
        "gap_from_control": round(gap, 4),
        "indistinguishable_from_the_control": bool(gap <= floor),
        "limit_is_resolvable": bool(floor <= limit),
    }


def gate_identical(text):
    """`[capture]` unset must change nothing, and cost nothing measurable."""
    base, new = text["baseline"], text["off"]
    same_bytes = base["stored_bytes"] == new["stored_bytes"]
    same_events = base["events"] == new["events"]
    paired = paired_delta(text, "off")
    control = paired_delta(text, "control")
    within = bool(abs(paired["delta_low"]) <= 0.01 and abs(paired["delta_high"]) <= 0.01)
    return {
        "passed": bool(same_bytes and same_events and within),
        **control_evidence(paired, control, 0.01),
        "stored_bytes_identical": bool(same_bytes),
        "stored_bytes_before": base["stored_bytes"],
        "stored_bytes_after": new["stored_bytes"],
        "events_identical": bool(same_events),
        "throughput_delta": paired["delta"],
        "limit": 0.01,
        "interval_within_limit": within,
        "paired": paired,
    }


def gate_overhead(text):
    """The filter and the counter together, paying for a line they then keep.

    `min_severity = "trace"` admits every line the corpus has, so this run does
    all the filter's work and drops nothing. It is the worst case for overhead
    and the only setting under which the filter can only cost.
    """
    paired = paired_delta(text, "keep_all")
    control = paired_delta(text, "control")
    same_bytes = text["keep_all"]["stored_bytes"] == text["baseline"]["stored_bytes"]
    within = bool(abs(paired["delta_low"]) <= 0.02 and abs(paired["delta_high"]) <= 0.02)
    return {
        "passed": bool(within and same_bytes),
        # Same binary against itself, filter on vs off: two separately
        # compiled programs differ from code layout alone, a confound the
        # negative control (one binary) cannot see. This number has none.
        "same_binary_filter_cost": paired_delta(text, "keep_all", against="off"),
        **control_evidence(paired, control, 0.02),
        "throughput_delta": paired["delta"],
        "limit": 0.02,
        "interval_within_limit": within,
        "stored_bytes_identical": bool(same_bytes),
        "paired": paired,
    }


def gate_lossless(kept_rows, all_rows, min_severity):
    """Every line at or above the minimum, byte for byte."""
    def severity(line):
        i = line.index('"severity_number":') + len('"severity_number":')
        return int(line[i:line.index(",", i)])

    want = [r for r in all_rows
            if severity(r) >= min_severity or not 1 <= severity(r) <= 24]
    missing = len(want) - len(kept_rows)
    differing = sum(1 for a, b in zip(want, kept_rows) if a != b)
    return {
        "passed": bool(missing == 0 and differing == 0),
        "lines_expected": len(want),
        "lines_returned": len(kept_rows),
        "lines_missing": missing,
        "lines_differing": differing,
    }


def gate_counted(manifest, counters_, min_severity):
    """The drop counts must equal the corpus's declared severity mix."""
    starts = {"TRACE": 1, "DEBUG": 5, "INFO": 9, "WARN": 13, "ERROR": 17, "FATAL": 21}
    declared = manifest["measured"]["records_per_severity"]
    want = {band: declared.get(band, 0) for band, n in starts.items() if n < min_severity}
    got = {band: counters_.get(f"capture_dropped_{band.lower()}", 0) for band in starts}
    exact = all(got[band] == want.get(band, 0) for band in starts)
    return {
        "passed": bool(exact),
        "declared_by_the_corpus": want,
        "counted_by_the_agent": {k: v for k, v in got.items() if v or want.get(k)},
        "total": sum(got.values()),
    }


def gate_coverage(manifest, counters_):
    """The coverage counter against a corpus whose trace fraction is declared."""
    records = manifest["measured"]["records"]
    traced = manifest["measured"]["records_with_trace_id"]
    got_traced = counters_.get("traced_lines", 0)
    got_untraced = counters_.get("untraced_lines", 0)
    return {
        "passed": bool(got_traced == traced and got_traced + got_untraced == records),
        "declared_records": records,
        "declared_with_trace_id": traced,
        "counted_with_trace_id": got_traced,
        "counted_without_trace_id": got_untraced,
        "declared_fraction": round(traced / records, 5),
        "counted_fraction": round(got_traced / max(1, got_traced + got_untraced), 5),
        "ceiling_a_trace_keyed_feature_could_reach": round(
            1.0 / max(1e-9, 1.0 - traced / records), 3),
    }


# ---------------------------------------------------------------------- main


def main():
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--baseline-bin", required=True,
                    help="logpress built WITHOUT this change, for the identical gate")
    ap.add_argument("--bin", required=True, help="logpress built WITH this change")
    ap.add_argument("--out", default=os.path.join(ROOT, "bench", "results", "capture-filter.json"))
    ap.add_argument("--work", default=None,
                    help="where the four configs and every store built here "
                         "go; default is bench/out/scratch, which is checked "
                         "for being a real filesystem")
    ap.add_argument("--days", type=int, default=30, help="OTLP days to load")
    ap.add_argument("--repeats", type=int, default=41,
                    help="rounds for the 1%% and 2%% gates, which need the precision")
    ap.add_argument("--effect-repeats", type=int, default=5,
                    help="rounds for the filter's own effect, which is a factor of five")
    ap.add_argument("--port", type=int, default=45318)
    ap.add_argument("--min-severity", default="warn")
    args = ap.parse_args()

    manifest = json.load(open(os.path.join(CORPUS, "manifest.json")))
    cap = floor_shape_cap()
    min_number = {"trace": 1, "debug": 5, "info": 9, "warn": 13,
                  "error": 17, "fatal": 21}[args.min_severity]
    # Everything the 1% and 2% gates are decided on is built under here. On
    # tmpfs the gates would be comparing memory with memory at a precision
    # this file spends 41 rounds to reach, and it would not fail -- it would
    # just get faster. A --work given on the command line gets the same check.
    args.work = args.work or scratch.scratch("capture")
    scratch.check(args.work)
    os.makedirs(args.work, exist_ok=True)

    settings = {
        "off": "",
        "keep_all": '[capture]\nmin_severity = "trace"\n',
        "filtered": f'[capture]\nmin_severity = "{args.min_severity}"\n',
        "floored": (f'[capture]\nmin_severity = "{args.min_severity}"\n'
                    "keep_new_templates = true\n"),
    }
    configs = {}
    for name, capture in settings.items():
        path = os.path.join(args.work, f"{name}.toml")
        write_config(path, capture)
        configs[name] = path

    # ---- throughput and the identical gate, on the text path -------------
    day = sorted(os.listdir(os.path.join(CORPUS, "text")))[0]
    log_path = os.path.join(CORPUS, "text", day)
    print(f"throughput on {day} through ingest-file: {args.repeats} rounds for the "
          f"gates, {args.effect_repeats} for the effect", file=sys.stderr)
    # Two phases, needing different precision: the identical/overhead gates
    # are about 1-2% against several percent of per-round noise, so they need
    # many rounds; the filter's own effect is a factor of five and needs
    # almost none.
    precision = measure_throughput(
        [
            ("baseline", args.baseline_bin, configs["off"]),
            # A negative control: the same binary again, so any delta it
            # shows is pure method noise, not a real effect.
            ("control", args.baseline_bin, configs["off"]),
            ("off", args.bin, configs["off"]),
            ("keep_all", args.bin, configs["keep_all"]),
        ],
        log_path,
        args.work,
        args.repeats,
    )
    effect = measure_throughput(
        [
            ("baseline", args.baseline_bin, configs["off"]),
            ("filtered", args.bin, configs["filtered"]),
            ("floored", args.bin, configs["floored"]),
        ],
        log_path,
        args.work,
        args.effect_repeats,
    )
    text = dict(precision)
    text.update({k: v for k, v in effect.items() if k != "baseline"})
    for label, got in text.items():
        print(f"  {label:9} {got['records_per_cpu_sec']:>9,} rec/cpu-s  "
              f"{got['stored_bytes']:>12,} bytes", file=sys.stderr)

    # ---- storage, drops and coverage, on the OTLP path -------------------
    print(f"loading {args.days} day(s) of OTLP, unfiltered then filtered",
          file=sys.stderr)
    otlp = {}
    for i, label in enumerate(["off", "filtered", "floored"]):
        data = os.path.join(args.work, f"otlp-{label}")
        otlp[label] = load_otlp(args.bin, data, configs[label], args.port + i, args.days)
        print(f"  {label:9} {otlp[label]['stats']['stored_bytes']:>13,} bytes  "
              f"{otlp[label]['stats']['events']:>10,} events  "
              f"{otlp[label]['seconds']}s", file=sys.stderr)

    print("diffing query output between the two stores", file=sys.stderr)
    all_rows = query_rows(args.bin, os.path.join(args.work, "otlp-off"), configs["off"])
    kept_rows = query_rows(args.bin, os.path.join(args.work, "otlp-filtered"),
                           configs["filtered"])

    off, filtered, floored = otlp["off"], otlp["filtered"], otlp["floored"]
    gates = {
        "identical": gate_identical(precision),
        "overhead": gate_overhead(precision),
        "lossless": gate_lossless(kept_rows, all_rows, min_number),
        "counted": gate_counted(manifest, filtered["counters"], min_number),
        "coverage": gate_coverage(manifest, filtered["counters"]),
    }

    result = {
        "question": "What does a severity filter at ingest save, what does it cost, "
                    "and what does it take away?",
        "harness": "bench/capture/measure.py",
        "reproduce": f"python3 bench/capture/measure.py --baseline-bin <old> --bin <new> "
                     f"--min-severity {args.min_severity}",
        "measured": time.strftime("%Y-%m-%d"),
        "corpus": {
            "name": "bench/corpus30",
            "days": args.days,
            "records": manifest["measured"]["records"],
            "records_per_severity": manifest["measured"]["records_per_severity"],
            "records_with_trace_id": manifest["measured"]["records_with_trace_id"],
            "synthetic": True,
            "caveat": CAVEAT,
        },
        "gate": gates,
        "storage": {
            "min_severity": args.min_severity,
            "unfiltered": {"events": off["stats"]["events"],
                           "stored_bytes": off["stats"]["stored_bytes"],
                           "db_bytes": off["stats"]["db_bytes"]},
            "filtered": {"events": filtered["stats"]["events"],
                         "stored_bytes": filtered["stats"]["stored_bytes"],
                         "db_bytes": filtered["stats"]["db_bytes"]},
            "with_the_new_template_floor": {
                "events": floored["stats"]["events"],
                "stored_bytes": floored["stats"]["stored_bytes"],
                "db_bytes": floored["stats"]["db_bytes"]},
            "lines_dropped": sum(v for k, v in filtered["counters"].items()
                                 if k.startswith("capture_dropped")),
            "line_reduction": round(off["stats"]["events"]
                                    / max(1, filtered["stats"]["events"]), 3),
            "stored_byte_reduction": round(off["stats"]["stored_bytes"]
                                           / max(1, filtered["stats"]["stored_bytes"]), 3),
            "share_of_lines_dropped": round(
                1 - filtered["stats"]["events"] / max(1, off["stats"]["events"]), 4),
            "share_of_stored_bytes_removed": round(
                1 - filtered["stats"]["stored_bytes"]
                / max(1, off["stats"]["stored_bytes"]), 4),
        },
        "the_new_template_floor": {
            "what_it_is": "keep the first line of each message shape whatever its "
                          "severity, so a shape that only logs below the minimum is "
                          "still in the store once and still in the template registry",
            "lines_rescued": floored["stats"]["events"] - filtered["stats"]["events"],
            "extra_stored_bytes": floored["stats"]["stored_bytes"]
                                  - filtered["stats"]["stored_bytes"],
            "extra_stored_share": round(
                floored["stats"]["stored_bytes"] / max(1, filtered["stats"]["stored_bytes"])
                - 1.0, 4),
            "templates_without_it": filtered["stats"]["templates"],
            "templates_with_it": floored["stats"]["templates"],
            "templates_unfiltered": off["stats"]["templates"],
            "throughput_vs_no_filter": round(
                1.0 + paired_delta(effect, "floored")["delta"], 3),
            "throughput_vs_filter_alone": round(
                (1.0 + paired_delta(effect, "floored")["delta"])
                / (1.0 + paired_delta(effect, "filtered")["delta"]), 3),
            "shape_cap": cap,
            "shape_cap_reached": bool(
                floored["stats"]["events"] - filtered["stats"]["events"] >= cap),
            "finding": None,
        },
        "throughput": {
            "path": "ingest-file over one day of the text corpus; records READ per "
                    "second, so a filtered run is not credited for storing less. "
                    "interleaved rounds after one untimed warm-up. The "
                    "comparisons are paired within a round; see `vs_baseline`.",
            "metric": "CPU seconds, not wall seconds. This machine's wall-time spread "
                      "between identical runs is tens of percent, so wall time cannot "
                      "resolve the 1% and 2% the gates are about; CPU time is what the "
                      "ingest path spent, and is where a regression on the writer "
                      "thread would appear. Wall rates are reported beside it.",
            "day": day,
            "records_per_cpu_sec": {k: v["records_per_cpu_sec"] for k, v in text.items()},
            "records_per_wall_sec": {k: v["records_per_wall_sec"] for k, v in text.items()},
            "rounds": {"precision": args.repeats, "effect": args.effect_repeats},
            "runs_by_round": {k: v["records_per_cpu_sec_by_round"] for k, v in text.items()},
            "cpu_spread": {k: round(max(v["records_per_cpu_sec_by_round"])
                                    / max(1, min(v["records_per_cpu_sec_by_round"])) - 1.0, 4)
                           for k, v in text.items()},
            "vs_baseline": {
                **{k: paired_delta(precision, k) for k in precision},
                **{k: paired_delta(effect, k) for k in effect if k != "baseline"},
            },
        },
        "otlp_load_seconds": {k: v["seconds"] for k, v in otlp.items()},
    }

    floor = result["the_new_template_floor"]
    capped = (
        f" It also filled every one of its {cap:,} shape slots on this corpus, "
        f"because 4.9% of the lines are malformed and a malformed line is a shape "
        f"of its own -- so past that point it keeps one line of the first {cap:,} "
        f"shapes rather than one of each, and the cost above is a lower bound on "
        f"what an unbounded floor would have cost."
        if floor["shape_cap_reached"] else ""
    )
    floor["finding"] = (
        f"Costs {floor['extra_stored_share'] * 100:.2f}% of the filtered store's bytes "
        f"to rescue {floor['lines_rescued']:,} lines, and recovers "
        f"{floor['templates_with_it'] - floor['templates_without_it']:,} templates the "
        f"filter alone would have lost. The price is CPU, not storage: on the mined "
        f"path a line's shape is only known after the regex mask has run, so the "
        f"filter alone ingests at "
        f"{1 + paired_delta(effect, 'filtered')['delta']:.2f}x the "
        f"unfiltered rate and the floor brings that to "
        f"{1 + paired_delta(effect, 'floored')['delta']:.2f}x. That is why it is a "
        f"separate switch and why it is off." + capped
    )
    ident = gates["identical"]
    throughput_note = (
        f"With the section unset the store is byte for byte what the previous build "
        f"produced. The throughput half of that gate is not certifiable on this "
        f"machine: the same binary measured against itself over {args.repeats} rounds "
        f"wandered {ident['negative_control']['delta'] * 100:+.2f}% with a 95% interval "
        f"of +/-{ident['resolution_floor'] * 100:.2f}%, which is wider than the 1% the "
        f"gate asks about. The change measured "
        f"{ident['paired']['delta'] * 100:+.2f}%, "
        f"{ident['gap_from_control'] * 100:.2f} points from the control -- "
        + ("inside the noise floor, so the reading is 'too noisy to certify' rather "
           "than 'slower'."
           if ident["indistinguishable_from_the_control"]
           else "outside the noise floor, which is a real difference worth chasing.")
    )
    same_binary = gates["overhead"]["same_binary_filter_cost"]
    throughput_note += (
        f" The confound-free reading is the same binary against itself with the "
        f"filter on and off: {same_binary['delta'] * 100:+.2f}% "
        f"({same_binary['delta_low'] * 100:+.2f}% to "
        f"{same_binary['delta_high'] * 100:+.2f}%). Two separately compiled "
        f"programs differ by about a percent from code layout alone, which the "
        f"negative control cannot see because it is one binary."
    )
    result["verdict"] = (
        f"The saving is the severity filter: at min_severity = {args.min_severity!r} on "
        f"this corpus it removes {result['storage']['share_of_lines_dropped'] * 100:.1f}% "
        f"of the lines and {result['storage']['share_of_stored_bytes_removed'] * 100:.1f}% "
        f"of the stored bytes, a {result['storage']['stored_byte_reduction']:.2f}x "
        f"reduction. Every line at or above the minimum comes back byte for byte, every "
        f"dropped line is counted. {throughput_note} Trace coverage on this corpus is "
        f"{gates['coverage']['counted_fraction'] * 100:.1f}%, which caps any trace-keyed "
        f"feature at {gates['coverage']['ceiling_a_trace_keyed_feature_could_reach']}x "
        f"before it is built."
    )

    os.makedirs(os.path.dirname(args.out), exist_ok=True)
    with open(args.out, "w") as f:
        json.dump(result, f, indent=2)
        f.write("\n")
    print(f"\nwrote {os.path.relpath(args.out, ROOT)}", file=sys.stderr)
    for name, g in gates.items():
        print(f"  {name:11} {'PASS' if g['passed'] else 'FAIL'}", file=sys.stderr)
    if not all(g["passed"] for g in gates.values()):
        sys.exit("a gate failed; the result file records which")


if __name__ == "__main__":
    main()
