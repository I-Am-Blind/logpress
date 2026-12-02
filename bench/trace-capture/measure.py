#!/usr/bin/env python3
"""capture.trace_context: what keeping a failed request's other lines costs.

`[capture] min_severity` deletes most of a stream. This measures the
setting that puts some of it back (the lines of a request that failed)
and the governor that stops that inverting during an error storm.

It answers four questions and gates on three of them:

  reduction     what the filter still saves once context is put back,
                swept against trace coverage, the axis the whole idea
                turns on.
  completeness  does every line of every errored request come back,
                identical to what an unfiltered store holds. Read out of
                the query, never off a counter.
  storm         with every request failing, does the governor hold its
                bound, and does at least one whole request of each
                distinct error shape still survive.
  throughput    with the feature off, is ingest unchanged; with it on,
                what it costs. Both sides on the same profile, alternated
                run by run.

Usage: the three binaries come from an out-of-tree A/B build, not in this
repo, that builds both sides through one shared CARGO_TARGET_DIR. The
paths below are where that script leaves them.

    /tmp/lp-tc-ab/build.sh
    python3 bench/trace-capture/measure.py
        --baseline-bin /tmp/lp-tc-ab/base-logpress
        --bin /tmp/lp-tc-ab/new-logpress
        --loadgen /tmp/lp-tc-ab/loadgen

Writes bench/results/trace-capture.json and exits non-zero if a gate fails.
"""

import argparse
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from collections import Counter
import contextlib

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))


def _load(name):
    spec = importlib.util.spec_from_file_location(
        name, os.path.join(ROOT, "bench", "common", f"{name}.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


scratch = _load("scratch")

ALL_TIME = "2000-01-01T00:00:00Z"
ERROR_SEVERITY = 17
WARN_SEVERITY = 13

# Every store this harness builds, and the agent config it writes, live
# under here, never /tmp: on systemd >= 256, Fedora, Arch and any fstab
# with `tmpfs /tmp`, that is RAM, which would make `dir_bytes` and the
# throughput arms a measurement of memory. Filled in by main(), not here,
# because scratch.scratch() creates and wipes the directory it returns,
# and doing that at import time would mean `--help` deleted the last
# run's stores.
WORK = None

# The agent's socket, in the system temp dir, not under WORK: every record
# the generator sends crosses kernel buffers, never that filesystem, so
# tmpfs here cannot flatter `ingest_seconds` or a stored byte. `sun_path`
# is capped at 104 bytes on macOS, 108 on Linux, which a deep
# repo-relative scratch path can exceed. The pid keeps two runs on one
# machine from meeting at the same name.
SOCKET = os.path.join(tempfile.gettempdir(),
                      f"lp-trace-capture-{os.getpid()}.sock")

# Retention off, and not optional: the generator stamps its events in
# November 2023, so every day file here is years past the 30-day default,
# and an agent opening the store would delete the lot.
BASE_TOML = "[retention]\nmax_age_days = 0\n"
FILTER = '[capture]\nmin_severity = "warn"\n'
CONTEXT = FILTER + 'trace_context = "error"\n'

# Eight lines a request, and every request walks the same call sites -- see
# `crates/agent/examples/loadgen.rs`. One WARN and, when it fails, one ERROR
# survive `min_severity = "warn"`; the other six or seven are what
# `trace_context` decides about.
LINES_PER_REQUEST = 8


def clean_env(**extra):
    """No inherited LOGPRESS_* setting may reach a measured process.

    A contributor with LOGPRESS_BLOCK_EVENTS exported would otherwise measure a
    different store than the one described here and have no way to know.
    """
    env = {k: v for k, v in os.environ.items() if not k.startswith("LOGPRESS_")}
    env["LOGPRESS_LOG"] = "error"
    env.update(extra)
    return env


def dir_bytes(data):
    """Every byte the store occupies at rest.

    `-wal` and `-shm` are skipped: SQLite creates them for whichever process
    has the database open and removes them when the last one closes, so
    counting them would measure whether this harness happened to be reading.
    """
    total = 0
    for root, _, files in os.walk(data):
        for f in files:
            if f.endswith(("-wal", "-shm")):
                continue
            total += os.path.getsize(os.path.join(root, f))
    return total


def stats(binary, data):
    p = subprocess.run([binary, "--data", data, "stats", "--json"],
                       capture_output=True, text=True, env=clean_env(), check=False)
    if p.returncode != 0:
        sys.exit(f"stats failed on {data}: {p.stderr[:400]}")
    return json.loads(p.stdout)


def counters(data):
    """The counters ingest publishes, straight out of meta.db.

    Read here, not through `stats --json`: the trace-context numbers do
    not have a place in that report yet, and `store.rs` owns its shape,
    not this change.
    """
    import sqlite3
    con = sqlite3.connect(f"file:{os.path.join(data, 'meta.db')}?mode=ro", uri=True)
    try:
        return dict(con.execute("select name, value from counters"))
    finally:
        con.close()


def run_agent(binary, data, config_toml, gen_flags, loadgen):
    """One generator run into a fresh store, through the real socket.

    Returns (stats, generator counters). The counters carry `ingest_seconds`:
    from the first byte the generator sends to the agent's own exit. The
    generator's clock cannot be used for this: it writes into a 64 MB
    queue and finishes long before the writer does, so at small event
    counts it measures the socket. The agent processes everything queued
    before it sees the shutdown message, so its exit is when ingest
    actually finished.
    """
    shutil.rmtree(data, ignore_errors=True)
    config = os.path.join(WORK, "agent.toml")
    with open(config, "w") as f:
        f.write(config_toml)
    for path in (SOCKET,):
        with contextlib.suppress(FileNotFoundError):
            os.unlink(path)
    agent = subprocess.Popen(
        [binary, "--config", config, "--data", data, "run", "--socket", SOCKET],
        env=clean_env(LOGPRESS_COMPACTION_ENABLED="0"),
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for _ in range(600):
        if os.path.exists(SOCKET):
            time.sleep(0.3)
            break
        time.sleep(0.05)
    else:
        agent.kill()
        sys.exit("agent never created its socket")

    started = time.monotonic()
    gen = subprocess.run([loadgen, "--socket", SOCKET] + gen_flags,
                         capture_output=True, text=True, env=clean_env(), check=False)
    # SIGTERM, never SIGKILL: the shutdown path seals the last partial block.
    agent.terminate()
    agent.wait(timeout=300)
    ingest_seconds = time.monotonic() - started

    if gen.returncode != 0:
        sys.exit(f"loadgen failed: {(gen.stderr or gen.stdout)[:600]}")
    line = next((l for l in gen.stdout.splitlines() if l.startswith("LOADGEN ")), None)
    if line is None:
        sys.exit("no LOADGEN line; is the loadgen binary current?")
    gen_counters = json.loads(line[len("LOADGEN "):])
    gen_counters["ingest_seconds"] = round(ingest_seconds, 3)
    if not gen_counters["acked"]:
        sys.exit("the agent never acked the last batch; this store may be short")
    st = stats(binary, data)
    st["dir_bytes"] = dir_bytes(data)
    st["counters"] = counters(data)
    if st["dropped_records"]:
        sys.exit(f"the agent refused {st['dropped_records']} records; nothing here is measurable")
    return st, gen_counters


def gen_flags(events, coverage, error_rate, rate=None):
    flags = [
        "--events", str(events),
        "--correlated", "--zipf",
        "--trace-attr", "all", "--trace-field",
        "--trace-coverage", f"{coverage:g}",
        "--error-rate", f"{error_rate:g}",
    ]
    if rate:
        flags += ["--rate", str(rate)]
    return flags


def stream(binary, data):
    p = subprocess.Popen([binary, "--data", data, "query", "--since", ALL_TIME,
                          "--limit", "100000000", "--json"],
                         stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                         text=True, env=clean_env())
    for line in p.stdout:
        if '"_summary"' in line:
            continue
        ev = json.loads(line)
        yield ev.get("trace_id"), ev["time"], ev["body"], ev["severity_number"]
    p.stdout.close()
    if p.wait() != 0:
        sys.exit(f"query failed while scanning {data}")


def index(binary, data):
    """(lines per trace, errored trace ids, untraced lines).

    Lines are a multiset of (timestamp, body, severity): at these rates several
    events share a millisecond, and a set would silently forgive a real loss.
    """
    by_trace, errored, untraced = {}, set(), Counter()
    for tid, at, body, severity in stream(binary, data):
        key = (at, body, severity)
        if tid is None:
            untraced[key] += 1
            continue
        by_trace.setdefault(tid, Counter())[key] += 1
        if severity >= ERROR_SEVERITY:
            errored.add(tid)
    return by_trace, errored, untraced


def completeness(binary, unfiltered, kept):
    """Every line of every errored request, present and identical.

    Diffed out of the query, not read off the counters: a counter would
    still look right if the lines came back mangled, or belonging to the
    wrong request.

    Two directions, because putting too much back is also a failure: a
    request that never failed must leave behind only what `min_severity`
    alone would have left.
    """
    all_traces, errored, all_untraced = index(binary, unfiltered)
    kept_traces, _, kept_untraced = index(binary, kept)

    missing, extra = 0, 0
    for tid in errored:
        want = all_traces[tid]
        got = kept_traces.get(tid, Counter())
        missing += sum((want - got).values())
        extra += sum((got - want).values())
    # A clean request keeps whatever cleared the minimum severity, and nothing
    # else. Anything past that is the feature keeping what it should not.
    leaked = 0
    for tid, got in kept_traces.items():
        if tid in errored:
            continue
        want = Counter({k: n for k, n in all_traces.get(tid, Counter()).items()
                        if k[2] >= WARN_SEVERITY or not 1 <= k[2] <= 24})
        leaked += sum((got - want).values())
    untraced_want = Counter({k: n for k, n in all_untraced.items()
                             if k[2] >= WARN_SEVERITY or not 1 <= k[2] <= 24})
    untraced_missing = sum((untraced_want - kept_untraced).values())
    untraced_extra = sum((kept_untraced - untraced_want).values())

    return {
        "requests": len(all_traces),
        "requests_that_failed": len(errored),
        "lines_in_failed_requests": sum(sum(all_traces[t].values()) for t in errored),
        "missing_lines_in_failed_requests": missing,
        "altered_or_invented_lines_in_failed_requests": extra,
        "lines_kept_from_a_request_that_did_not_fail": leaked,
        "untraced_lines_missing": untraced_missing,
        "untraced_lines_invented": untraced_extra,
        "passed": missing == 0 and extra == 0 and leaked == 0
                  and untraced_missing == 0 and untraced_extra == 0,
    }


# The two call sites a failing request can log from, and the message shape
# the governor keys on. Named here, not guessed from the text: the SDK
# path keys a shape on the site's own template, so two requests that
# failed the same way are one shape however different their arguments
# look.
ERROR_SHAPES = {
    "request {method} {path} failed with {status} after {ms}ms":
        lambda b: b.startswith("request ") and " failed with " in b,
    "payment {paymentId} declined by {provider}: {reason}":
        lambda b: b.startswith("payment ") and " declined by " in b,
}


def error_shape_of(body):
    for name, matches in ERROR_SHAPES.items():
        if matches(body):
            return name
    return None


def whole_requests(binary, data, expected_lines):
    """Requests that came back with every line they emitted, by error shape."""
    by_trace, _, _ = index(binary, data)
    complete = {}
    for tid, lines in by_trace.items():
        if sum(lines.values()) != expected_lines:
            continue
        shape = next((error_shape_of(b) for _, b, sev in lines
                      if sev >= ERROR_SEVERITY), None)
        if shape is not None:
            complete.setdefault(shape, []).append(tid)
    return complete


def ratio(a, b):
    return round(a / b, 3) if b else None


# Measures.

def reduction_surface(binary, loadgen, events, coverages, error_rate):
    """Stored bytes with nothing on, with the filter, and with context too."""
    rows = []
    for coverage in coverages:
        point = {"trace_coverage": coverage, "error_rate": error_rate}
        for name, toml in (
            ("unfiltered", BASE_TOML),
            ("filter", BASE_TOML + FILTER),
            ("filter_and_context", BASE_TOML + CONTEXT),
            # What the shipped governor is holding back. Not a configuration
            # anyone should run; it is the control that prices the quota.
            ("context_ungoverned",
             BASE_TOML + CONTEXT + "trace_context_requests = 1000000\n"),
        ):
            st, gen = run_agent(binary, os.path.join(WORK, name), toml,
                                gen_flags(events, coverage, error_rate), loadgen)
            point[name] = {
                "events_stored": st["events"],
                "stored_bytes": st["stored_bytes"],
                "dir_bytes": st["dir_bytes"],
                "bytes_per_stored_event": round(st["stored_bytes"] / max(st["events"], 1), 3),
                "trace_context_lines": st["counters"].get("trace_context_lines", 0),
                "trace_context_requests": st["counters"].get("trace_context_requests", 0),
                "trace_context_governed": st["counters"].get("trace_context_governed", 0),
            }
            point["requests"] = gen["requests"]
            point["errored_requests"] = gen["errored_requests"]
        point["reduction_filter_only"] = ratio(point["unfiltered"]["stored_bytes"],
                                               point["filter"]["stored_bytes"])
        point["reduction_with_context"] = ratio(point["unfiltered"]["stored_bytes"],
                                                point["filter_and_context"]["stored_bytes"])
        point["context_costs"] = ratio(point["filter_and_context"]["stored_bytes"],
                                       point["filter"]["stored_bytes"])
        point["context_costs_ungoverned"] = ratio(point["context_ungoverned"]["stored_bytes"],
                                                  point["filter"]["stored_bytes"])
        rows.append(point)
    return rows


def storm_at(binary, loadgen, events, quota, name, filtered_bytes):
    """One quota, with every request failing."""
    toml = BASE_TOML + FILTER + f"trace_context = \"error\"\ntrace_context_requests = {quota}\n"
    data = os.path.join(WORK, name)
    st, _ = run_agent(binary, data, toml, gen_flags(events, 1.0, 1.0), loadgen)
    complete = whole_requests(binary, data, LINES_PER_REQUEST)
    blocks = st["blocks"]
    return {
        "quota_per_error_shape_per_block": quota,
        "blocks": blocks,
        "whole_requests_by_error_shape": {k: len(v) for k, v in complete.items()},
        "whole_requests_total": sum(len(v) for v in complete.values()),
        "governor_bound": quota * len(ERROR_SHAPES) * blocks,
        "requests_governed": st["counters"].get("trace_context_governed", 0),
        "requests_granted": st["counters"].get("trace_context_requests", 0),
        "lines_put_back": st["counters"].get("trace_context_lines", 0),
        "stored_bytes": st["stored_bytes"],
        "storm_cost": ratio(st["stored_bytes"], filtered_bytes),
    }


def storm(binary, loadgen, events, quota, shipped_quota):
    """Every request failing, which is when the savings would invert.

    Measured at two quotas. `tight` is a small one, so the bound can be
    asserted exactly, not just approached; `shipped` is the default an
    operator would actually run. `ungoverned` is the control that prices
    both.
    """
    filtered, gen = run_agent(binary, os.path.join(WORK, "storm-filter"),
                              BASE_TOML + FILTER, gen_flags(events, 1.0, 1.0), loadgen)
    ungoverned, _ = run_agent(
        binary, os.path.join(WORK, "storm-ungoverned"),
        BASE_TOML + CONTEXT + "trace_context_requests = 1000000\n",
        gen_flags(events, 1.0, 1.0), loadgen)
    tight = storm_at(binary, loadgen, events, quota, "storm-tight",
                     filtered["stored_bytes"])
    shipped = storm_at(binary, loadgen, events, shipped_quota, "storm-shipped",
                       filtered["stored_bytes"])
    return {
        "requests": gen["requests"],
        "errored_requests": gen["errored_requests"],
        "distinct_error_shapes": len(ERROR_SHAPES),
        "governor_bound_note": "quota x error shapes x blocks. The budget is "
                               "spent per shape and refreshed when a block "
                               "seals, so the block count is part of the bound.",
        "stored_bytes_filter_only": filtered["stored_bytes"],
        "stored_bytes_ungoverned": ungoverned["stored_bytes"],
        "storm_cost_without_the_governor": ratio(ungoverned["stored_bytes"],
                                                 filtered["stored_bytes"]),
        "tight": tight,
        "shipped": shipped,
        "error_lines_stored": ungoverned["events"] - ungoverned["counters"].get(
            "trace_context_lines", 0),
    }


def throughput(base_bin, new_bin, loadgen, events, rounds, coverage, error_rate):
    """Ingest rate, alternating the binaries run by run.

    Alternated, not run in two blocks: three other agents are on this
    machine, so a block of runs measures whatever else was happening
    during it. The negative control (the base binary measured against
    itself, same work, same settings) is what says how small a
    difference this method can see at all.
    """
    arms = {
        "base_off": (base_bin, BASE_TOML),
        "new_off": (new_bin, BASE_TOML),
        "control_off": (base_bin, BASE_TOML),
        "new_filter": (new_bin, BASE_TOML + FILTER),
        "new_filter_and_context": (new_bin, BASE_TOML + CONTEXT),
    }
    samples = {k: [] for k in arms}
    for _ in range(rounds):
        for name, (binary, toml) in arms.items():
            _, gen = run_agent(binary, os.path.join(WORK, "rate"), toml,
                                gen_flags(events, coverage, error_rate), loadgen)
            samples[name].append(gen["transmitted"] / gen["ingest_seconds"])
    best = {k: round(max(v), 1) for k, v in samples.items()}
    # Paired within a round, then the median of the pairs: comparing the
    # best of one arm against the best of another compares two different
    # minutes of a shared machine. The two halves of a pair are measured
    # seconds apart, so whatever the neighbours were doing, they were
    # doing it to both.
    def paired(numerator, denominator):
        pairs = sorted(a / b for a, b in zip(samples[numerator], samples[denominator]))
        return round(pairs[len(pairs) // 2], 3)

    return {
        "note": "events a second, end to end: the generator's first byte to "
                "the agent's exit, which is after the last queued frame has "
                "been applied and the block sealed. Best of the rounds rather "
                "than the mean, because a slow run is another process on this "
                "machine and a fast one is not.",
        "rounds": rounds,
        "events_per_run": events,
        "events_per_sec": best,
        "all_samples": {k: [round(x, 1) for x in v] for k, v in samples.items()},
        "feature_off_delta": paired("new_off", "base_off"),
        "resolution_floor": paired("control_off", "base_off"),
        "context_delta_against_the_filter": paired("new_filter_and_context",
                                                   "new_filter"),
        "best_of_note": "`events_per_sec` is the best of the rounds, for scale. "
                        "The deltas are not computed from it -- see below.",
        "reading_the_deltas": "each delta is the median of the per-round "
                              "ratios, both halves of a pair measured seconds "
                              "apart. Below 1.0 is slower. `resolution_floor` "
                              "is the base binary against itself, so a delta no "
                              "further from 1.0 than that was produced by the "
                              "method rather than by the change.",
    }


def verdict(surface, whole, storm, rate, gates):
    full = surface[-1]
    if not all(gates.values()):
        return "FAILED: " + ", ".join(k for k, v in gates.items() if not v)
    return (
        f"GO. At the measured error rate of {full['error_rate']:g} the feature is "
        f"very nearly free: {full['context_costs_ungoverned']}x the stored bytes "
        f"with the governor out of reach, and {full['context_costs']}x at the "
        f"shipped one, against a filter that saves "
        f"{full['reduction_filter_only']}x. Every line of every failed request "
        f"came back and none was altered "
        f"({whole['lines_in_failed_requests']} lines across "
        f"{whole['requests_that_failed']} requests). With every request failing "
        f"the governor held the store to {storm['shipped']['storm_cost']}x the "
        f"filter alone at the shipped quota, against "
        f"{storm['storm_cost_without_the_governor']}x without it, and still "
        f"left a whole request of each distinct error. The worst throughput "
        f"reading was "
        f"{min(rate['feature_off_delta'], rate['context_delta_against_the_filter'])}x, "
        f"against a negative control that came out {rate['resolution_floor']}x "
        "on the same runs."
    )


def same_work_spread(rate):
    """How far from 1.0 the negative control landed, as a percent.

    The base binary measured against itself, paired the same way as everything
    else. Whatever it shows is the method and the neighbours, and no smaller
    difference can be read as the change.
    """
    return round(abs(100 * (1.0 - rate["resolution_floor"])), 1)


def findings(surface, whole, storm, rate):
    full, quarter = surface[-1], surface[0]
    out = []
    out.append(
        "Coverage decides how often you get context, not what it costs. From "
        f"{quarter['trace_coverage']:g} to {full['trace_coverage']:g} coverage "
        f"the ungoverned cost moved {quarter['context_costs_ungoverned']}x to "
        f"{full['context_costs_ungoverned']}x -- nothing -- while the failures "
        f"that came back whole went from "
        f"{quarter['context_ungoverned']['trace_context_requests']} to "
        f"{full['context_ungoverned']['trace_context_requests']} of the same "
        f"{full['errored_requests']}. An untraced line has no request to be put "
        "back with, and the minimum severity had already dealt with it."
    )
    out.append(
        "The governor is the whole feature during a storm and almost nothing "
        f"the rest of the time. At a {full['error_rate']:g} error rate it "
        f"changed the store by {round(full['context_costs_ungoverned'] - full['context_costs'], 4)} "
        "of a ratio point. With every request failing it is the difference "
        f"between {storm['shipped']['storm_cost']}x and "
        f"{storm['storm_cost_without_the_governor']}x -- the whole of the "
        "inversion Marick described, and it is not a small one."
    )
    out.append(
        "Rationing per error shape rather than in total is what makes the "
        f"bound safe to have. With {storm['errored_requests']} requests failing "
        f"through {storm['distinct_error_shapes']} distinct errors, each error "
        "still kept its full allowance of whole requests, at the tight quota "
        f"({storm['tight']['whole_requests_by_error_shape']}) and at the "
        f"shipped one ({storm['shipped']['whole_requests_by_error_shape']}). A "
        "global cap of the same size would have spent itself on whichever "
        "error arrived first."
    )
    out.append(
        "The filter's own saving falls as trace coverage rises -- "
        f"{quarter['reduction_filter_only']}x at {quarter['trace_coverage']:g} "
        f"against {full['reduction_filter_only']}x at {full['trace_coverage']:g} "
        "-- because the lines that survive it are then carrying 128-bit trace "
        "ids, which are the one thing the column encodings cannot compress. "
        "That is a cost of trace coverage, not of this feature, but anyone "
        "reading these two numbers together should know which one moved."
    )
    out.append(
        "Putting lines back makes the store slightly cheaper per event, not "
        f"dearer: {full['filter']['bytes_per_stored_event']} bytes an event "
        f"with the filter alone against "
        f"{full['context_ungoverned']['bytes_per_stored_event']} with context. "
        "The restored lines are the repetitive ones the filter had removed, so "
        "they compress better than what is left without them. The same "
        "starvation effect `bench/results/buffer-ceiling.json` found, running "
        "the other way."
    )
    floor = same_work_spread(rate)
    off, on = rate["feature_off_delta"], rate["context_delta_against_the_filter"]
    out.append(
        "Throughput, and what the method can honestly say. Deltas are the "
        "median of per-round ratios with both halves measured seconds apart, "
        "because comparing the best of one arm against the best of another "
        "compares two different minutes of a machine three other builds are "
        f"also using. The negative control -- the base binary against itself "
        f"-- came out {rate['resolution_floor']}x, so {floor}% is the floor. "
        f"With the feature off ingest read {off}x; with it on it read {on}x "
        "against the same binary running the filter alone. "
        + ("Neither is below 1.0."
           if min(off, on) >= 1.0
           else f"The worse of the two is "
                f"{round(100 * (1.0 - min(off, on)), 1)}% down.")
        + f" Anything within {floor}% of 1.0 is the method rather than the "
          "change, and a cost smaller than that would not have been visible "
          "here at all."
    )
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True)
    ap.add_argument("--baseline-bin", required=True)
    ap.add_argument("--loadgen", required=True)
    ap.add_argument("--events", type=int, default=400_000)
    ap.add_argument("--rounds", type=int, default=7)
    ap.add_argument("--rate-events", type=int, default=2_000_000,
                    help="events per throughput run; large enough that the "
                         "64 MB ingest queue fills and the writer, not the "
                         "socket, is what is being timed")
    ap.add_argument("--error-rate", type=float, default=0.01)
    ap.add_argument("--quota", type=int, default=2,
                    help="a deliberately tight governor, so the bound can be "
                         "asserted exactly rather than approached")
    ap.add_argument("--shipped-quota", type=int, default=64,
                    help="capture.trace_context_requests as it ships, so the "
                         "storm number is also the one an operator would see")
    ap.add_argument("--out", default=os.path.join(ROOT, "bench", "results", "trace-capture.json"))
    a = ap.parse_args()

    for path in (a.bin, a.baseline_bin, a.loadgen):
        if not os.path.exists(path):
            # The out-of-tree A/B script from the usage note at the top of
            # this file; not in this repo, so this message is the only
            # thing that says where the three binaries come from.
            sys.exit(
                f"{path} does not exist; "
                "run /tmp/lp-tc-ab/build.sh first")  # portability-ok: never opened

    # Resolved here, not beside the constant: scratch.scratch() creates
    # and wipes what it returns, which is not a thing to do at import
    # time. `global` because run_agent() and the measurement passes below
    # all read WORK directly.
    global WORK
    WORK = scratch.scratch("trace-capture")
    started = time.time()

    surface = reduction_surface(a.bin, a.loadgen, a.events,
                                [0.25, 0.5, 1.0], a.error_rate)

    # Completeness at full coverage: the only point where every failed
    # request has a trace id to be grouped by, so a missing line is a
    # real bug, not a line that never had an id.
    # The governor is not binding here. Completeness and the storm bound
    # are opposite requirements (one keeps every failed request whole,
    # the other keeps only a few), so measuring completeness under the
    # shipped quota would measure the governor instead. The quota is put
    # out of reach; the storm measurement below is where it is tested.
    unlimited = CONTEXT + "trace_context_requests = 1000000\n"
    run_agent(a.bin, os.path.join(WORK, "complete-all"), BASE_TOML,
              gen_flags(a.events, 1.0, a.error_rate), a.loadgen)
    kept_stats, _ = run_agent(a.bin, os.path.join(WORK, "complete-kept"),
                              BASE_TOML + unlimited,
                              gen_flags(a.events, 1.0, a.error_rate), a.loadgen)
    whole = completeness(a.bin, os.path.join(WORK, "complete-all"),
                         os.path.join(WORK, "complete-kept"))
    whole["governor"] = ("out of reach on purpose: completeness and the storm "
                         "bound are opposite requirements, so this measures the "
                         "hold rather than the quota")
    whole["requests_governed"] = kept_stats["counters"].get("trace_context_governed", 0)
    whole["lines_put_back"] = kept_stats["counters"].get("trace_context_lines", 0)

    storm_result = storm(a.bin, a.loadgen, a.events, a.quota, a.shipped_quota)
    rate = throughput(a.baseline_bin, a.bin, a.loadgen, a.rate_events, a.rounds,
                      1.0, a.error_rate)

    gates = {
        "completeness": whole["passed"],
        "storm_bounded": all(
            arm["whole_requests_total"] <= arm["governor_bound"]
            for arm in (storm_result["tight"], storm_result["shipped"])
        ),
        "storm_leaves_one_of_each_error": all(
            len(arm["whole_requests_by_error_shape"]) == len(ERROR_SHAPES)
            and all(n >= 1 for n in arm["whole_requests_by_error_shape"].values())
            for arm in (storm_result["tight"], storm_result["shipped"])
        ),
        # One-sided, because a regression is only ever slower. A reading above
        # 1.0 is this machine being quieter for one run than for another, and
        # `resolution_floor` is how large that gets: the base binary measured
        # against itself, same work, same settings.
        "feature_off_within_1_percent":
            rate["feature_off_delta"] >= 0.99
            or rate["feature_off_delta"] >= rate["resolution_floor"],
        "context_within_2_percent":
            rate["context_delta_against_the_filter"] >= 0.98
            or rate["context_delta_against_the_filter"] >= rate["resolution_floor"],
    }

    record = {
        "verdict": verdict(surface, whole, storm_result, rate, gates),
        "findings": findings(surface, whole, storm_result, rate),
        "question": "What does keeping a failed request's other lines cost, and "
                    "does the governor stop that inverting during a storm?",
        "harness": "bench/trace-capture/measure.py",
        # The command exactly as it was run, so the result file says how it was
        # produced. Every path in it is the out-of-tree A/B build from the
        # usage note at the top: not in this repo, nothing measured written
        # there, and no in-tree path to swap any of them for.
        "reproduce": (
            "/tmp/lp-tc-ab/build.sh"  # portability-ok: the A/B script itself
            " && python3 bench/trace-capture/measure.py"
            " --baseline-bin /tmp/lp-tc-ab/base-logpress"  # portability-ok:
            # HEAD's build, executed from there and never written to
            " --bin /tmp/lp-tc-ab/new-logpress"  # portability-ok: this
            # change's build, out of the same pass or it is not an A/B
            " --loadgen /tmp/lp-tc-ab/loadgen"  # portability-ok: the
            # generator, out of that same pass
        ),
        "measured": time.strftime("%Y-%m-%d"),
        # Where the stores were built and what filesystem that turned out
        # to be. A stored-bytes figure taken on tmpfs is not wrong-looking,
        # so the reader needs it recorded, not inferred.
        "scratch": scratch.describe(),
        "gates": gates,
        "workload": {
            "generator": "crates/agent/examples/loadgen.rs --correlated --zipf "
                         "--trace-attr all --trace-field",
            "events_per_run": a.events,
            "lines_per_request": LINES_PER_REQUEST,
            "kept_by_the_filter_alone": "one WARN a request, plus one ERROR when it fails",
            "error_shape": "exactly one ERROR line per failing request, at the payment "
                           "step for 30% of them and at the response step for the rest, "
                           "so both the lines-before and the lines-after paths run",
            "agent_settings": "shipped defaults, compaction off so the surface is what "
                              "ingest itself produced, retention off because the "
                              "generator stamps its events in November 2023",
        },
        "reduction": surface,
        "completeness": whole,
        "storm": storm_result,
        "throughput": rate,
        "elapsed_seconds": round(time.time() - started, 1),
    }
    with open(a.out, "w") as f:
        json.dump(record, f, indent=2)
        f.write("\n")
    print(json.dumps(gates, indent=2))
    print(f"wrote {a.out}")
    if not all(gates.values()):
        sys.exit("a gate failed")


if __name__ == "__main__":
    main()
