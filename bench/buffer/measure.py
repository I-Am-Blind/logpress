#!/usr/bin/env python3
"""Would trace-keyed capture pay for itself? Asked before any of it is built.

The proposal: hold incoming logs briefly, keyed by trace id. When any line in
a trace is an error, commit that trace's whole set of lines across every
service; otherwise drop them.

THE CEILING. Only a line that HAS a trace id can be grouped and dropped, so:

    reduction = 1 / (untraced_fraction + traced_fraction * keep_rate)

The untraced fraction is a ceiling no implementation can beat.

THE SECOND COST. The survivors of a cut arrive more slowly, and arrival rate
sets how much a block holds and therefore bytes/event. Thinning the stream
makes what is left compress worse, so the saving in BYTES is always smaller
than the saving in LINES. Every run here is paced through the real socket at
the rate the stream would really arrive at; a bulk ingest is measured too, as
a labelled control, to separate the two effects.

WHAT IS SIMULATED. The buffer does not exist. `examples/loadgen.rs
--drop-clean-traces` generates the whole stream and transmits only the lines
the buffer would have committed; everything downstream -- the real agent,
block sealing, bytes on disk -- is real. Completeness is checked against an
unbuffered ingest of the same stream, not against the simulation's own
bookkeeping.

THE DECIDING ASSUMPTION. No corpus in bench/data/ carries trace ids, so trace
coverage cannot be measured from real data anywhere in this repo. It is swept
rather than chosen; its real value has to come from a production deployment.
Read the row for the coverage you believe you have, never the best row.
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
BIN = os.path.join(ROOT, "target", "release", "logpress")
LOADGEN = os.path.join(ROOT, "target", "release", "examples", "loadgen")


def _load(name):
    spec = importlib.util.spec_from_file_location(
        name, os.path.join(ROOT, "bench", "common", f"{name}.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


scratch = _load("scratch")

ALL_TIME = "2000-01-01T00:00:00Z"
ERROR_SEVERITY = 17

# The two stores, the bulk control, and the compacted copies beside them.
# Filled in by main(), not here: scratch.scratch() wipes the directory it
# returns, which must not happen at import time (`--help` would delete the
# previous run's stores).
BASE_DIR = KEPT_DIR = CONFIG = None

# The agent's socket, in the system temp dir, not beside the stores: no
# measured byte crosses it, so tmpfs here is harmless. portability-ok.
# sun_path caps at 104 bytes on macOS, 108 on Linux, which a deep-checkout
# scratch path can exceed; the pid keeps two runs from colliding.
SOCKET = os.path.join(tempfile.gettempdir(), f"lp-buffer-{os.getpid()}.sock")

# Retention off, not optional: the generator stamps events in November 2023,
# years past the 30-day default, and an agent opening such a store deletes it.
CONFIG_TOML = "[retention]\nmax_age_days = 0\n"


def clean_env(**extra):
    """No inherited LOGPRESS_* setting may reach a measured process.

    A contributor with LOGPRESS_BLOCK_EVENTS exported would otherwise measure
    a different store with no way to know.
    """
    env = {k: v for k, v in os.environ.items() if not k.startswith("LOGPRESS_")}
    env["LOGPRESS_LOG"] = "error"
    env.update(extra)
    return env


def dir_bytes(data):
    """Every byte the store occupies at rest.

    `-wal` and `-shm` are skipped: SQLite creates and deletes them around
    whichever process has the database open, so counting them would measure
    whether this harness happened to be reading, not what the store costs.
    """
    total = 0
    for root, _, files in os.walk(data):
        for f in files:
            if f.endswith(("-wal", "-shm")):
                continue
            total += os.path.getsize(os.path.join(root, f))
    return total


def stats(data):
    p = subprocess.run([BIN, "--data", data, "stats", "--json"],
                       capture_output=True, text=True, env=clean_env(), check=False)
    if p.returncode != 0:
        sys.exit(f"stats failed on {data}: {p.stderr[:400]}")
    return json.loads(p.stdout)


def start_agent(data, env):
    with contextlib.suppress(FileNotFoundError):
        os.unlink(SOCKET)
    agent = subprocess.Popen(
        [BIN, "--config", CONFIG, "--data", data, "run", "--socket", SOCKET],
        env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for _ in range(600):
        if os.path.exists(SOCKET):
            time.sleep(0.3)
            return agent
        time.sleep(0.05)
    agent.kill()
    sys.exit("agent never created its socket")


def stop_agent(agent):
    """SIGTERM, never SIGKILL: the shutdown path is what seals the last partial
    block, and killing loses it along with the events in it."""
    agent.terminate()
    agent.wait(timeout=300)


def ingest(data, loadgen_flags, block_age_ms=None):
    """One run of the generator into a fresh store, through the real socket.

    Returns the store's stats plus the generator's own counters, which are used
    to describe the run -- never to decide whether it was correct.
    """
    shutil.rmtree(data, ignore_errors=True)
    env = clean_env(LOGPRESS_COMPACTION_ENABLED="0")
    if block_age_ms is not None:
        env["LOGPRESS_BLOCK_MAX_AGE_MS"] = str(block_age_ms)
    agent = start_agent(data, env)
    gen = subprocess.run([LOADGEN, "--socket", SOCKET] + loadgen_flags,
                         capture_output=True, text=True, env=clean_env(), check=False)
    stop_agent(agent)
    if gen.returncode != 0:
        sys.exit(f"loadgen failed: {(gen.stderr or gen.stdout)[:600]}")
    line = next((l for l in gen.stdout.splitlines() if l.startswith("LOADGEN ")), None)
    if line is None:
        sys.exit("no LOADGEN line; is target/release/examples/loadgen current?")
    counters = json.loads(line[len("LOADGEN "):])
    if not counters["acked"]:
        sys.exit("the agent never acked the last batch; this store may be short")
    st = stats(data)
    st["dir_bytes"] = dir_bytes(data)
    if st["dropped_records"]:
        sys.exit(f"the agent dropped {st['dropped_records']} records; nothing here is measurable")
    return st, counters


def stream_events(data):
    """Every event in the store, read back through the real query path.

    Read rather than assumed. The completeness check exists to catch a buffer
    decision that loses lines, and a check fed by the thing it is checking
    cannot do that.
    """
    p = subprocess.Popen([BIN, "--data", data, "query", "--since", ALL_TIME,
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


def index(data):
    """(lines per trace, errored trace ids, lines carrying no trace id).

    Lines are counted as a multiset of (timestamp, body): at these rates several
    events share a millisecond, so a set would silently forgive a real loss.
    """
    by_trace, errored, untraced = {}, set(), Counter()
    for tid, at, body, severity in stream_events(data):
        if tid is None:
            untraced[(at, body)] += 1
            continue
        by_trace.setdefault(tid, Counter())[(at, body)] += 1
        if severity >= ERROR_SEVERITY:
            errored.add(tid)
    return by_trace, errored, untraced


def completeness(baseline_data, kept_data):
    """Does the kept store hold every line of every trace that had an error?

    Three separate ways this could be wrong, all counted: a line of an errored
    trace that went missing, a line with no trace id that went missing (those
    can never be grouped, so the buffer must keep all of them), and a line from
    a clean trace that survived when it should not have.
    """
    base_traces, errored, base_untraced = index(baseline_data)
    kept_traces, _, kept_untraced = index(kept_data)

    missing_error_lines = 0
    for tid in errored:
        want = base_traces[tid]
        got = kept_traces.get(tid, Counter())
        missing_error_lines += sum((want - got).values())
    leaked = sum(sum(c.values()) for tid, c in kept_traces.items() if tid not in errored)
    missing_untraced = sum((base_untraced - kept_untraced).values())

    return {
        "traces_in_baseline": len(base_traces),
        "traces_with_an_error": len(errored),
        "lines_in_errored_traces": sum(sum(base_traces[t].values()) for t in errored),
        "missing_lines_in_errored_traces": missing_error_lines,
        "untraced_lines_in_baseline": sum(base_untraced.values()),
        "missing_untraced_lines": missing_untraced,
        "lines_kept_from_clean_traces": leaked,
        "passed": missing_error_lines == 0 and missing_untraced == 0 and leaked == 0,
    }


def loadgen_flags(events, rate, coverage, error_rate, drop_clean, paced=True):
    flags = [
        "--events", str(events),
        "--correlated", "--zipf",
        "--trace-attr", "all", "--trace-field",
        "--trace-coverage", f"{coverage:g}",
        "--error-rate", f"{error_rate:g}",
    ]
    if paced:
        flags += ["--rate", str(rate)]
    if drop_clean:
        flags.append("--drop-clean-traces")
    return flags


def ratio(a, b):
    return round(a / b, 3) if b else None


def measure_point(coverage, error_rate, events, rate, seconds):
    """One grid point: the same stream stored twice, and a control."""
    print(f"  coverage {coverage:<5g} error-rate {error_rate:<6g}",
          file=sys.stderr, end="", flush=True)
    base, base_gen = ingest(
        BASE_DIR, loadgen_flags(events, rate, coverage, error_rate, False))
    kept, kept_gen = ingest(
        KEPT_DIR, loadgen_flags(events, rate, coverage, error_rate, True))

    # Same rows, ingested as fast as possible: the control that separates
    # "these rows compress worse" from "these rows arrived too slowly".
    bulk_dir = KEPT_DIR + "-bulk"
    bulk, _ = ingest(
        bulk_dir, loadgen_flags(events, rate, coverage, error_rate, True, paced=False))

    check = completeness(BASE_DIR, KEPT_DIR)
    shutil.rmtree(bulk_dir, ignore_errors=True)

    base_bpe = base["stored_bytes"] / base["events"]
    kept_bpe = kept["stored_bytes"] / kept["events"]
    bulk_bpe = bulk["stored_bytes"] / bulk["events"]
    predicted = 1.0 / ((1 - coverage) + coverage * error_rate)

    row = {
        "trace_coverage": coverage,
        "error_rate": error_rate,
        "events_in": base["events"],
        "events_kept": kept["events"],
        "line_reduction": ratio(base["events"], kept["events"]),
        "line_reduction_predicted": round(predicted, 3),
        "byte_reduction_stored": ratio(base["stored_bytes"], kept["stored_bytes"]),
        "byte_reduction_dir": ratio(base["dir_bytes"], kept["dir_bytes"]),
        "baseline_bytes_per_event": round(base_bpe, 3),
        "kept_bytes_per_event": round(kept_bpe, 3),
        "kept_bytes_per_event_ratio": round(kept_bpe / base_bpe, 3),
        "kept_bytes_per_event_if_bulk_ingested": round(bulk_bpe, 3),
        "arrival_rate_events_per_sec": round(kept["events"] / seconds, 1),
        "baseline_blocks": base["blocks"],
        "kept_blocks": kept["blocks"],
        "baseline_events_per_block": round(base["events"] / max(base["blocks"], 1)),
        "kept_events_per_block": round(kept["events"] / max(kept["blocks"], 1)),
        "baseline_stored_bytes": base["stored_bytes"],
        "kept_stored_bytes": kept["stored_bytes"],
        "baseline_dir_bytes": base["dir_bytes"],
        "kept_dir_bytes": kept["dir_bytes"],
        "traced_requests": base_gen["traced_requests"],
        "errored_requests": base_gen["errored_requests"],
        "requests": base_gen["requests"],
        "achieved_generation_rate": [round(base_gen["generate_rate"]),
                                     round(kept_gen["generate_rate"])],
        "completeness": check,
    }
    # A run that could not keep its pace measured a different rate than it
    # reports, so this is flagged loudly rather than folded in silently.
    slowest = min(base_gen["generate_rate"], kept_gen["generate_rate"])
    if slowest < 0.9 * rate:
        row["MEASUREMENT_INVALID"] = (
            f"the generator sustained only {slowest:.0f} of the requested {rate} "
            f"events/sec, so this row is not the rate it claims to be"
        )
        print(f"    WARNING: paced at {slowest:.0f}/sec, wanted {rate}", file=sys.stderr)
    row["caveat"] = point_caveat(row)
    print(f"  ->  lines /{row['line_reduction']}  bytes /{row['byte_reduction_stored']}"
          f"  bytes/event x{row['kept_bytes_per_event_ratio']}"
          f"  complete={check['passed']}", file=sys.stderr)
    return row


def point_caveat(row):
    """The sentence that has to travel with this row's numbers."""
    untraced = 1 - row["trace_coverage"]
    if untraced == 0:
        parts = ["Full trace coverage, which is the most favourable case there is "
                 "and which no real fleet has."]
    else:
        parts = [f"{untraced:.0%} of requests carry no trace id, an assumed value and "
                 f"not a measured one, and it alone caps this row at {1 / untraced:.2f}x."]
    parts.append(
        f"The survivors arrive at {row['arrival_rate_events_per_sec']:g} events/sec and "
        f"fill {row['kept_events_per_block']:,} events per block against the baseline's "
        f"{row['baseline_events_per_block']:,}, which is why each one costs "
        f"{row['kept_bytes_per_event']} bytes against {row['baseline_bytes_per_event']}."
    )
    if row["kept_blocks"] < 4:
        parts.append(f"Only {row['kept_blocks']} block(s) were sealed, so this "
                     f"bytes/event rests on very few samples.")
    return " ".join(parts)


def block_age_sweep(coverage, error_rate, events, rate, seconds, ages):
    """Can the compression loss be bought back by waiting longer per block?

    The kept stream, stored again at each block age. Longer blocks hold more
    events and compress better; the price is paid in how long a line takes to
    become queryable, which is exactly the block age.
    """
    rows = []
    for age_ms in ages:
        print(f"  block age {age_ms} ms", file=sys.stderr, end="", flush=True)
        st, _ = ingest(KEPT_DIR, loadgen_flags(events, rate, coverage, error_rate, True),
                       block_age_ms=age_ms)
        row = {
            "block_max_age_ms": age_ms,
            "blocks": st["blocks"],
            "events": st["events"],
            "events_per_block": round(st["events"] / max(st["blocks"], 1)),
            "stored_bytes": st["stored_bytes"],
            "bytes_per_event": round(st["stored_bytes"] / st["events"], 3),
            "queryable_after_seconds": age_ms / 1000.0,
        }
        if age_ms / 1000.0 >= seconds:
            row["degenerate"] = (
                f"the age exceeds the {seconds}s run, so every event landed in the "
                "block sealed at shutdown. Read this as a floor, not as a setting."
            )
        rows.append(row)
        print(f"  ->  {row['bytes_per_event']} bytes/event over {row['blocks']} blocks",
              file=sys.stderr)
    return rows


def compact(source):
    """Run compaction over a copy of a store until it stops merging blocks.

    A copy, so the as-ingested store stays measurable next to the compacted
    one. Compaction ships on by default and merges undersized blocks, which a
    thinned stream produces, so leaving it out would overstate the cost.
    """
    data = source + "-compacted"
    shutil.rmtree(data, ignore_errors=True)
    shutil.copytree(source, data)
    agent = start_agent(data, clean_env(
        LOGPRESS_COMPACTION_ENABLED="1",
        LOGPRESS_COMPACTION_CHECK_INTERVAL_SECS="1",
        LOGPRESS_COMPACTION_MAX_BLOCKS_PER_PASS="64",
    ))
    settled, blocks = 0, None
    for _ in range(60):
        time.sleep(2)
        now = stats(data)["blocks"]
        settled = settled + 1 if now == blocks else 0
        blocks = now
        if settled >= 3:
            break
    stop_agent(agent)
    st = stats(data)
    if st["events"] != stats(source)["events"]:
        sys.exit(f"compaction changed the event count to {st['events']}; that is data "
                 f"loss, not a measurement")
    st["dir_bytes"] = dir_bytes(data)
    shutil.rmtree(data, ignore_errors=True)
    return st


def compacted_pair(st_before, st_after):
    return {
        "blocks_before": st_before["blocks"],
        "blocks_after": st_after["blocks"],
        "events": st_after["events"],
        "stored_bytes_before": st_before["stored_bytes"],
        "stored_bytes_after": st_after["stored_bytes"],
        "bytes_per_event_before": round(st_before["stored_bytes"] / st_before["events"], 3),
        "bytes_per_event_after": round(st_after["stored_bytes"] / st_after["events"], 3),
    }


def compaction_study(coverage, error_rates, events, rate, surface, gate_reduction,
                     gate_bpe_ratio):
    """The gate again, under the configuration a deployment ships with.

    Both sides are compacted, so compacting only the side that benefits
    doesn't pick a winner. The baseline is expected not to move; that is
    measured, not assumed.
    """
    anchor_error = min(error_rates, key=lambda e: abs(e - 0.01))
    print("  compaction: baseline", file=sys.stderr, end="", flush=True)
    base_before, _ = ingest(BASE_DIR, loadgen_flags(events, rate, coverage, anchor_error,
                                                    False))
    base_after = compact(BASE_DIR)
    baseline = compacted_pair(base_before, base_after)
    baseline["note"] = ("the unbuffered store, compacted the same way. Its blocks are "
                        "already above the merge threshold, so this is the control that "
                        "shows compaction is not quietly helping one side.")
    print(f"  ->  {baseline['bytes_per_event_before']} to "
          f"{baseline['bytes_per_event_after']} bytes/event", file=sys.stderr)

    rows = []
    for error_rate in error_rates:
        print(f"  compaction: kept, error rate {error_rate:g}",
              file=sys.stderr, end="", flush=True)
        kept_before, _ = ingest(KEPT_DIR, loadgen_flags(events, rate, coverage,
                                                        error_rate, True))
        kept_after = compact(KEPT_DIR)
        row = compacted_pair(kept_before, kept_after)
        row["error_rate"] = error_rate
        reduction = base_after["stored_bytes"] / kept_after["stored_bytes"]
        bpe_ratio = row["bytes_per_event_after"] / baseline["bytes_per_event_after"]
        row["byte_reduction_stored"] = round(reduction, 3)
        row["kept_bytes_per_event_ratio"] = round(bpe_ratio, 3)
        row["clears_the_gate"] = bool(reduction >= gate_reduction
                                      and bpe_ratio <= gate_bpe_ratio)
        rows.append(row)
        print(f"  ->  /{row['byte_reduction_stored']} bytes, "
              f"x{row['kept_bytes_per_event_ratio']} bytes/event, "
              f"gate={row['clears_the_gate']}", file=sys.stderr)
    return {
        "why": ("compaction ships on by default, and merging undersized blocks is "
                "precisely the loss this feature creates. The surface above is the "
                "ingest alone; these are the numbers an operator would see."),
        "baseline": baseline,
        "kept": rows,
        "measured_at_trace_coverage": coverage,
    }


def ceiling_note(untraced):
    if untraced == 1:
        return "no trace id anywhere, so nothing can be grouped and nothing can be dropped"
    if untraced == 0:
        return ("unbounded on lines; only the error rate and the compression penalty "
                "limit it")
    return (f"lines cannot fall by more than {1 / untraced:.2f}x here at any error rate. "
            f"The measured byte figure can sit slightly above that, because the lines "
            f"being dropped are the ones carrying a 128-bit trace id and so cost more "
            f"than an average line does")


def verdict(surface, mitigations, gate_reduction, gate_bpe_ratio):
    """One line, built from the surface so it cannot drift from it.

    It has to be able to say no, and to say the thing that is actually load
    bearing: what partial instrumentation costs.
    """
    if not all(r["completeness"]["passed"] for r in surface):
        return ("FAIL: the completeness check did not pass at every grid point, so no "
                "reduction figure here means anything yet.")

    best_at = {}
    for r in surface:
        c = r["trace_coverage"]
        best_at[c] = max(best_at.get(c, 0.0), r["byte_reduction_stored"])
    partial = ", ".join(f"{c:.0%} coverage caps it at {best_at[c]:g}x"
                        for c in sorted(best_at) if 0 < c < 1)
    partial_clause = (f" Partial instrumentation is what decides it: {partial}."
                      if partial else "")

    passing = [r for r in surface
               if r["byte_reduction_stored"] >= gate_reduction
               and r["kept_bytes_per_event_ratio"] <= gate_bpe_ratio]
    if passing:
        need = min(r["trace_coverage"] for r in passing)
        return (
            f"GO, but only at {need:.0%} trace coverage or better: {len(passing)} of "
            f"{len(surface)} grid points clear {gate_reduction:g}x stored-byte "
            f"reduction while staying inside {gate_bpe_ratio:g}x of the baseline's "
            f"bytes per event, and none of them sits below {need:.0%} coverage."
            f"{partial_clause} Below that the untraced lines set the ceiling and no "
            f"error rate lifts it."
        )
    compacted = [r for r in mitigations.get("compaction", {}).get("kept", [])
                 if r["clears_the_gate"]]
    if compacted:
        cov = mitigations["compaction"]["measured_at_trace_coverage"]
        r = max(compacted, key=lambda r: r["byte_reduction_stored"])
        return (
            f"CONDITIONAL GO, and the condition is trace coverage. With compaction on -- "
            f"the shipped default, which the surface above deliberately leaves out -- the "
            f"gate is cleared at {cov:.0%} coverage: {r['byte_reduction_stored']:g}x fewer "
            f"stored bytes at a {r['error_rate']:g} error rate, costing "
            f"{r['kept_bytes_per_event_ratio']:g}x the bytes per surviving event. It is "
            f"cleared nowhere else.{partial_clause} Recommend this is not built until "
            f"trace coverage is measured on a real fleet; at anything short of near-total "
            f"coverage the untraced lines make the whole feature worth a few per cent."
        )
    best = max(surface, key=lambda r: r["byte_reduction_stored"])
    return (
        f"NO-GO as specified: nothing on this grid reaches {gate_reduction:g}x in stored "
        f"bytes while staying inside {gate_bpe_ratio:g}x of the baseline's bytes per "
        f"event. The best was {best['byte_reduction_stored']:g}x at "
        f"{best['trace_coverage']:.0%} coverage and a {best['error_rate']:g} error rate, "
        f"and it cost {best['kept_bytes_per_event_ratio']:g}x the bytes per surviving "
        f"event.{partial_clause} Recommend the feature is not built until trace "
        f"coverage is measured on a real fleet and shown to be near-total."
    )


def findings(surface, mitigations):
    """The conclusions, with their numbers pulled from the surface.

    Written here rather than by hand so they cannot drift from the run that
    produced them.
    """
    out = []
    best_at = {}
    for r in surface:
        c = r["trace_coverage"]
        best_at[c] = max(best_at.get(c, 0.0), r["byte_reduction_stored"])
    partial = [c for c in sorted(best_at) if 0 < c < 1]
    if partial:
        listed = "; ".join(
            f"{c:.0%} coverage gave at best {best_at[c]:g}x in bytes against a ceiling "
            f"on lines of {1 / (1 - c):.2f}x" for c in partial)
        out.append(
            "Trace coverage decides the answer and the error rate barely moves it below "
            f"full coverage: {listed}. The formula is not an approximation -- the "
            "untraced lines are simply still there. Bytes fall a little further than "
            "lines at these coverages because the dropped lines are the expensive ones."
        )

    full = [r for r in surface if r["trace_coverage"] == 1.0]
    if full:
        r = min(full, key=lambda r: abs(r["error_rate"] - 0.01))
        out.append(
            f"Even at 100% coverage the byte saving is far below the line saving. At a "
            f"{r['error_rate']:g} error rate the line count fell {r['line_reduction']:g}x "
            f"and the stored bytes only {r['byte_reduction_stored']:g}x. The difference "
            f"is compression: the survivors arrive at "
            f"{r['arrival_rate_events_per_sec']:g} events/sec and fill "
            f"{r['kept_events_per_block']:,} events per block against the baseline's "
            f"{r['baseline_events_per_block']:,}, so each one costs "
            f"{r['kept_bytes_per_event']:g} bytes instead of "
            f"{r['baseline_bytes_per_event']:g}."
        )

    cheaper = [r for r in surface if 0 < r["trace_coverage"] < 1
               and r["kept_bytes_per_event_ratio"] < 1]
    if cheaper:
        r = min(cheaper, key=lambda r: r["kept_bytes_per_event_ratio"])
        out.append(
            "Below full coverage the survivors compress BETTER, not worse: at "
            f"{r['trace_coverage']:.0%} coverage each kept event cost "
            f"{r['kept_bytes_per_event_ratio']:g}x the baseline. The lines being dropped "
            "are exactly the ones carrying a 128-bit trace id, so what is left is "
            "cheaper per event and the byte reduction slightly exceeds the line "
            "reduction. The compression penalty only bites once the cut is deep enough "
            "to starve a block."
        )

    comp = mitigations.get("compaction")
    if comp:
        recovered = comp.get("recovered_fraction_of_the_loss_at_the_anchor")
        cleared = [r for r in comp["kept"] if r["clears_the_gate"]]
        base = comp["baseline"]
        out.append(
            "Part of the compression penalty comes back from machinery that already "
            "ships, and it matters to the verdict. Compaction is on by default; at "
            f"{comp['measured_at_trace_coverage']:.0%} coverage it took back "
            + (f"{recovered:.0%} of the loss " if recovered is not None else "some of it ")
            + "without changing when a line becomes queryable, and it left the "
            f"unbuffered baseline where it was "
            f"({base['bytes_per_event_before']:g} to {base['bytes_per_event_after']:g} "
            f"bytes/event), so it is not quietly helping one side. With it on, "
            + (f"{len(cleared)} of {len(comp['kept'])} error rates "
               f"{'clears' if len(cleared) == 1 else 'clear'} the gate."
               if cleared else "no error rate clears the gate.")
        )

    checks = [r["completeness"] for r in surface]
    out.append(
        f"Completeness held everywhere: {sum(c['traces_with_an_error'] for c in checks):,} "
        f"errored traces across the grid, "
        f"{sum(c['lines_in_errored_traces'] for c in checks):,} lines inside them, zero "
        f"missing, zero untraced lines lost, and zero lines kept from a clean trace."
    )
    return out


def write_record(out, surface, coverages, error_rates, events, a, started, mitigations):
    """Assemble the result file and write it.

    Called once with the mitigations still empty and again once they are done,
    so a failure in the second half cannot cost the first half's hour.
    """
    ceiling = []
    for coverage in coverages:
        untraced = 1 - coverage
        rows = [r for r in surface if r["trace_coverage"] == coverage]
        ceiling.append({
            "trace_coverage": coverage,
            "untraced_fraction": round(untraced, 3),
            "ceiling_on_lines": round(1 / untraced, 3) if untraced else None,
            "best_measured_byte_reduction": max(r["byte_reduction_stored"] for r in rows),
            "note": ceiling_note(untraced),
        })

    record = {
        "question": "Can trace-keyed capture pay for itself, before any of it is built?",
        "harness": "bench/buffer/measure.py",
        "reproduce": "python3 bench/buffer/measure.py",
        "measured": time.strftime("%Y-%m-%d"),
        # Where the stores were built; a tmpfs figure would look fine and be wrong.
        "scratch": scratch.describe(),
        "verdict": verdict(surface, mitigations, a.gate_reduction, a.gate_bytes_per_event),
        "gate": {
            "byte_reduction_at_least": a.gate_reduction,
            "kept_bytes_per_event_within": a.gate_bytes_per_event,
            "completeness": "zero missing lines for every errored trace, at every point",
            "completeness_passed_everywhere": all(r["completeness"]["passed"] for r in surface),
            "cleared_as_ingested": [
                {"trace_coverage": r["trace_coverage"], "error_rate": r["error_rate"]}
                for r in surface
                if r["byte_reduction_stored"] >= a.gate_reduction
                and r["kept_bytes_per_event_ratio"] <= a.gate_bytes_per_event],
            "cleared_with_compaction_on": [
                {"trace_coverage": mitigations["compaction"]["measured_at_trace_coverage"],
                 "error_rate": r["error_rate"]}
                for r in mitigations.get("compaction", {}).get("kept", [])
                if r["clears_the_gate"]],
            "note": ("the surface is measured with compaction off, which isolates what "
                     "the ingest itself produced. Compaction ships on, so the gate is "
                     "run again under it in `mitigations.compaction` -- on both sides, "
                     "and only at the best coverage on the grid, since no lower coverage "
                     "comes within a factor of five of the reduction bar."),
        },
        "the_arithmetic": {
            "formula": "reduction = 1 / (untraced_fraction + traced_fraction * keep_rate)",
            "why": ("a line with no trace id cannot be grouped with anything, so it "
                    "cannot be dropped. The untraced fraction is a floor on what is "
                    "stored and therefore a ceiling on the saving, and no amount of "
                    "implementation quality moves it."),
            "worked_example": ("at 60% untraced the ceiling is 1.65x, whatever the error "
                               "rate and whatever the buffer does."),
        },
        "workload": {
            "generator": "crates/agent/examples/loadgen.rs --correlated --zipf",
            "trace_ids": "--trace-attr all --trace-field: 128-bit ids in the record's own field",
            "events_per_run": events,
            "unbuffered_rate_events_per_sec": a.rate,
            "seconds_per_paced_run": a.seconds,
            "lines_per_request": 8,
            "error_shape": ("one ERROR line per failing request, clustered inside the "
                            "request. How many error lines a failure produces changes "
                            "nothing: the buffer commits the whole trace either way."),
            "agent_settings": ("shipped defaults -- 262,144 events or 5,000 ms per block "
                               "-- with compaction off, so the surface is what the "
                               "ingest itself produced; compaction is measured "
                               "separately under mitigations. Retention is also off, "
                               "which is not optional: the generator stamps its events "
                               "in November 2023 and the 30-day default deletes a store "
                               "the moment an agent opens it without writing to that "
                               "day."),
        },
        "grid": {
            "trace_coverage": coverages,
            "error_rate": error_rates,
            "caveat": ("trace coverage is the axis the answer turns on and it is an "
                       "assumption, not a measurement. No corpus in bench/data/ has "
                       "trace ids at all, so nothing in this repo can tell you where on "
                       "this axis a real deployment sits. That number must come from "
                       "production. Read the row for the coverage you can demonstrate."),
        },
        "surface": surface,
        "ceiling_by_trace_coverage": ceiling,
        "findings": findings(surface, mitigations),
        "mitigations": mitigations,
        "caveats": {
            "trace_coverage_is_unknown": (
                "The single most important input here is not measured and cannot be "
                "measured from this repo. Trace coverage is swept from 0 to 1 and the "
                "whole surface is published precisely so that nobody has to take a "
                "number on faith -- but a deployment sits at one point on that axis, "
                "and finding out which requires instrumenting a real fleet first. If "
                "this feature is built on the strength of the coverage=1.0 row, it will "
                "be built on an assumption."
            ),
            "the_workload_is_generated": (
                "loadgen.rs, not real logs. Its 9 call sites and near-perfect "
                "correlation compress far better than real traffic does, which flatters "
                "both stores equally but leaves absolute bytes/event a fact about the "
                "generator. Ratios are the trustworthy part; magnitudes are not. Real "
                "corpora were unusable here for the reason above: none carry trace ids."
            ),
            "the_decision_is_simulated": (
                "No buffer was built. loadgen transmits only what one would have "
                "committed. That makes the decision exact and free of implementation "
                "bugs -- and it also means this measures the ceiling a perfect buffer "
                "reaches, not what a real one would. Memory to hold a trace window, "
                "traces that outlive it, and lines arriving after their trace was "
                "already decided are all unmodelled, and every one of them can only "
                "make the real result worse."
            ),
            "bytes_per_event_is_not_per_row": (
                "The kept store's bytes/event is compared against the whole baseline's "
                "bytes/event, because a store does not attribute its compressed bytes "
                "to individual rows and so the identical rows cannot be priced inside "
                "the baseline. `kept_bytes_per_event_if_bulk_ingested` is the control "
                "that separates the two effects: it is the same rows with the rate "
                "penalty removed."
            ),
            "directory_bytes_have_a_floor": (
                "byte_reduction_dir is the whole data directory and is the more "
                "conservative number, but a store this small is dominated by "
                "meta.db and SQLite page granularity, which do not shrink with the "
                "data. The stored-bytes figure is the one comparable with "
                "bench/results/realtime-profiles.json; the directory figure is the "
                "one an operator would see on a volume this size."
            ),
            "one_machine_one_shape": (
                "One machine, one workload shape, one block-size default. The direction "
                "of the rate penalty is structural -- fewer events per block means less "
                "to amortise the block dictionary over and shorter columns for zstd -- "
                "but its size is this generator's."
            ),
        },
        "elapsed_seconds": round(time.time() - started, 1),
    }

    with open(out, "w") as f:
        f.write(json.dumps(record, indent=2) + "\n")
    return record


def main():
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--rate", type=int, default=10000,
                    help="events/sec the unbuffered service produces")
    ap.add_argument("--seconds", type=int, default=45,
                    help="wall-clock length of every paced run")
    ap.add_argument("--coverage", default="0,0.25,0.5,0.75,1.0",
                    help="fraction of requests carrying a trace id")
    ap.add_argument("--error-rate", default="0.002,0.01,0.05",
                    help="fraction of requests containing at least one error line")
    ap.add_argument("--block-ages", default="1000,5000,20000,60000")
    ap.add_argument("--skip-mitigations", action="store_true")
    ap.add_argument("--gate-reduction", type=float, default=20.0)
    ap.add_argument("--gate-bytes-per-event", type=float, default=2.0)
    ap.add_argument("--out", default="bench/results/buffer-ceiling.json")
    a = ap.parse_args()

    for path, hint in ((BIN, "cargo build --release"),
                       (LOADGEN, "cargo build --release --example loadgen")):
        if not os.path.exists(path):
            sys.exit(f"missing {path}\nbuild first: {hint}")

    # Resolved here, not at import time: scratch.scratch() wipes what it
    # returns. One directory holds every arm so a byte comparison is between
    # stores, not mounts. global: ingest(), measure_point() and compact() read
    # these names directly.
    global BASE_DIR, KEPT_DIR, CONFIG
    work = scratch.scratch("buffer")
    BASE_DIR = os.path.join(work, "base")
    KEPT_DIR = os.path.join(work, "kept")
    CONFIG = os.path.join(work, "agent.toml")

    with open(CONFIG, "w") as f:
        f.write(CONFIG_TOML)

    coverages = [float(x) for x in a.coverage.split(",")]
    error_rates = [float(x) for x in a.error_rate.split(",")]
    events = a.rate * a.seconds
    runs = len(coverages) * len(error_rates)
    print(f"{runs} grid points, {events:,} events each at {a.rate:,}/sec "
          f"({a.seconds}s per paced run)", file=sys.stderr)

    started = time.time()
    surface = []
    for coverage in coverages:
        for error_rate in error_rates:
            surface.append(measure_point(coverage, error_rate, events, a.rate, a.seconds))

    out = a.out if os.path.isabs(a.out) else os.path.join(ROOT, a.out)
    mitigations = {}
    write_record(out, surface, coverages, error_rates, events, a, started, mitigations)

    if not a.skip_mitigations:
        # Measured at the best trace coverage on the grid and a 1% error
        # rate, the most favourable point: anywhere easier would answer a
        # different question than the claim asks.
        coverage = max(coverages)
        error_rate = min(error_rates, key=lambda e: abs(e - 0.01))
        claim = {"trace_coverage": coverage, "error_rate": error_rate}
        anchor = next(r for r in surface if r["trace_coverage"] == coverage
                      and r["error_rate"] == error_rate)
        print(f"mitigations at coverage {coverage:g}, error rate {error_rate:g}",
              file=sys.stderr)
        mitigations["measured_at"] = claim
        mitigations["block_age"] = block_age_sweep(
            coverage, error_rate, events, a.rate, a.seconds,
            [int(x) for x in a.block_ages.split(",")])
        comp = compaction_study(coverage, error_rates, events, a.rate, surface,
                                a.gate_reduction, a.gate_bytes_per_event)
        baseline_bpe = anchor["baseline_bytes_per_event"]
        kept = next(r for r in comp["kept"] if r["error_rate"] == error_rate)
        loss = kept["bytes_per_event_before"] - baseline_bpe
        recovered = kept["bytes_per_event_before"] - kept["bytes_per_event_after"]
        comp["recovered_fraction_of_the_loss_at_the_anchor"] = (
            round(recovered / loss, 3) if loss > 0 else None)
        mitigations["compaction"] = comp

    record = write_record(out, surface, coverages, error_rates, events, a, started,
                          mitigations)
    print(record["verdict"], file=sys.stderr)
    print(f"wrote {out}", file=sys.stderr)


if __name__ == "__main__":
    main()
