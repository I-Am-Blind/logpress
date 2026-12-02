#!/usr/bin/env python3
"""Declared anomalies: what the branch costs, and what it says.

Two arms, because they answer two different questions and neither answers the
other's.

**What it costs** runs the shipped `logpress detect` against
`bench/data/baseline-store` -- a real 441 MB store that declares *nothing*.
That is the honest cost of the branch: what every row pays to be looked at and
found not to be a declared record, and what a second detector costs when the
block scan is already being paid for by `--metrics`.

**What it says** builds a store that does declare, because no corpus in this
tree carries `logpress.anomaly.*` records and one had to be written. Everything
that arm reports is a fact about a generator in this file and not about any
application. It is here for two things a synthetic corpus can honestly answer:
that the three classes survive a real ingest and a real read-back at scale, and
that a declared value warms up on the same eight-visit schedule
`bench/results/baseline.json` measured for a row counter.

    cargo build --release
    python3 bench/detect/declared.py

Writes bench/out/detect/declared.json. `--skip-load` reuses the store from a
previous run; `--weeks N` shortens the declared corpus for a smoke test.
"""

import argparse
import http.client
import json
import os
import pathlib
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time

ROOT = pathlib.Path(__file__).resolve().parents[2]
BIN = ROOT / "target" / "release" / "logpress"
REAL_STORE = ROOT / "bench" / "data" / "baseline-store"
DECLARED_STORE = ROOT / "bench" / "data" / "declared-store"
OUT = ROOT / "bench" / "out" / "detect" / "declared.json"

MINUTE_NS = 60_000_000_000
HOUR_NS = 60 * MINUTE_NS
DAY_NS = 24 * HOUR_NS

# The corpus starts on a Monday midnight UTC, so an hour-of-week bucket is
# visited exactly once a week and warm-up is countable.
START_NS = 1_767_312_000_000_000_000  # 2026-01-02T00:00:00Z is a Friday...
START_NS -= 4 * DAY_NS  # ...so back up to the Monday.

# One day of the corpus is faulty, and it is the last one. Everything the
# "what it says" arm reports about a finding is about this day.
FAULT_HOUR_OF_LAST_DAY = 14

COUNTERS = re.compile(
    r"read (\d+) rollup row\(s\) from meta\.db; opened (\d+) day file\(s\), "
    r"read (\d+) block payload\(s\) \(([\d.]+) MiB\), decoded (\d+) event\(s\), "
    r"saw (\d+) request\(s\) and (\d+) metric point\(s\) and (\d+) declared record\(s\)"
)
REDUCED = re.compile(
    r"(\d+) finding\(s\) -> (\d+) card\(s\); (\d+) suppressed, (\d+) deduplicated; ([\d.]+) ms"
)
DECLARED = re.compile(
    r"(\d+) declared record\(s\): (\d+) invariant\(s\) checked (\d+) time\(s\) and "
    r"violated (\d+); (\d+) checkpoint\(s\) over (\d+) request\(s\), (\d+) of which "
    r"stopped early; (\d+) baseline series over (\d+) reading\(s\)"
)


def clean_env():
    """No inherited LOGPRESS_* setting may reach a measured process."""
    env = {k: v for k, v in os.environ.items() if not k.startswith("LOGPRESS_")}
    env["LOGPRESS_LOG"] = "error"
    return env


# ------------------------------------------------------------- the generator


def attr(key, value):
    return {"key": key, "value": value}


def declared_record(ts, severity, body, template, attrs, trace=None):
    """One record exactly as `@logpress/otel` writes it: the rendered body,
    the message template in `{OriginalFormat}`, its arguments as named
    attributes, and the reserved keys `docs/ANOMALY-ATTRIBUTES.md` defines.
    Written out here rather than imported, since the contract is normative
    for both ends.
    """
    attrs = attrs + [attr("{OriginalFormat}", {"stringValue": template})]
    record = {
        "timeUnixNano": str(ts),
        "observedTimeUnixNano": str(ts),
        "severityNumber": severity,
        "body": {"stringValue": body},
        "attributes": attrs,
    }
    if trace is not None:
        record["traceId"] = f"{trace:032x}"
    return record


def invariant(ts, name, held):
    word = "held" if held else "violated"
    return declared_record(
        ts,
        9 if held else 17,
        f"invariant {name} {word}",
        "invariant {logpress.anomaly.name} " + word,
        [
            attr("logpress.anomaly.name", {"stringValue": name}),
            attr("logpress.anomaly.class", {"stringValue": "invariant"}),
            attr("logpress.anomaly.held", {"boolValue": held}),
        ],
    )


def checkpoint(ts, name, trace):
    return declared_record(
        ts,
        9,
        f"checkpoint {name}",
        "checkpoint {logpress.anomaly.name}",
        [
            attr("logpress.anomaly.name", {"stringValue": name}),
            attr("logpress.anomaly.class", {"stringValue": "checkpoint"}),
        ],
        trace=trace,
    )


def baseline(ts, name, value):
    return declared_record(
        ts,
        9,
        f"baseline {name} {value}",
        "baseline {logpress.anomaly.name} {logpress.anomaly.value}",
        [
            attr("logpress.anomaly.name", {"stringValue": name}),
            attr("logpress.anomaly.value", {"intValue": str(value)}),
            attr("logpress.anomaly.class", {"stringValue": "baseline"}),
        ],
    )


CHECKPOINTS = ["cart.validated", "payment.authorised", "order.placed"]


def minutes(weeks):
    """Every record the corpus holds, minute by minute, in time order.

    One invariant check and one declared value a minute, and one request
    every six minutes leaving three checkpoints behind. The shape is boring:
    a weekday-versus-weekend swing on the value so an hour-of-week bucket
    has something to learn, nothing else moving.

    The last day is faulty: in one hour the invariant fails a tenth of the
    time, a fifth of requests stop after the second checkpoint, and the
    declared value triples. Nothing else in ten weeks departs from the
    pattern, which makes this arm a check that the three classes reach the
    output rather than a measurement of precision.
    """
    total = weeks * 7 * 24 * 60
    fault_from = (weeks * 7 - 1) * 24 * 60 + FAULT_HOUR_OF_LAST_DAY * 60
    fault_to = fault_from + 60
    trace = 1
    for m in range(total):
        at = START_NS + m * MINUTE_NS
        weekend = (m // (24 * 60)) % 7 >= 5
        faulty = fault_from <= m < fault_to
        rows = []

        # A value with an hour-of-week shape: quieter at night, quieter at the
        # weekend. Deterministic, so two runs of this file build one corpus.
        hour = (m // 60) % 24
        level = 40 if 8 <= hour < 20 else 12
        if weekend:
            level //= 2
        level += m % 5
        rows.append(baseline(at, "cart.items", level * 3 if faulty else level))

        rows.append(invariant(at + 1_000, "balance.non_negative", not (faulty and m % 10 == 0)))

        if m % 6 == 0:
            stops_early = faulty and (m // 6) % 5 == 0
            reached = CHECKPOINTS[:2] if stops_early else CHECKPOINTS
            for i, name in enumerate(reached):
                rows.append(checkpoint(at + 2_000 + i * 1_000, name, trace))
            trace += 1
        yield rows


def load(weeks, port):
    """Start an agent, post the corpus, stop it. Returns what was posted."""
    shutil.rmtree(DECLARED_STORE, ignore_errors=True)
    DECLARED_STORE.mkdir(parents=True, exist_ok=True)
    # System temp dir, not the store or bench scratch: nothing measured
    # crosses this socket. portability-ok. sun_path caps at 104 bytes on
    # macOS, which a deep repo-relative path can eat into before the
    # filename even starts.
    sock = os.path.join(tempfile.gettempdir(),
                        f"lp-declared-{os.getpid()}.sock")
    if os.path.exists(sock):
        os.unlink(sock)
    log_path = str(DECLARED_STORE) + ".agent.log"
    log = open(log_path, "w")
    agent = subprocess.Popen(
        [str(BIN), "--data", str(DECLARED_STORE), "run",
         "--socket", sock, "--otlp-listen", f"tcp:127.0.0.1:{port}"],
        env=clean_env(), stdout=subprocess.DEVNULL, stderr=log)

    def die(message):
        agent.terminate()
        agent.wait(timeout=60)
        log.close()
        sys.exit(f"{message}\nagent log: {log_path}")

    conn = None
    for _ in range(400):
        if agent.poll() is not None:
            die(f"the agent exited during startup with code {agent.returncode}")
        try:
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=300)
            conn.connect()
            break
        except OSError:
            time.sleep(0.05)
    if conn is None:
        die(f"the agent never accepted a connection on port {port}")

    started = time.time()
    posted = records = 0
    batch = []

    def flush():
        nonlocal posted, batch
        if not batch:
            return
        body = json.dumps({"resourceLogs": [{
            "resource": {"attributes": [
                {"key": "service.name", "value": {"stringValue": "checkout"}}]},
            "scopeLogs": [{"scope": {"name": "@logpress/otel"}, "logRecords": batch}],
        }]})
        conn.request("POST", "/v1/logs", body,
                     {"Content-Type": "application/json",
                      "Content-Length": str(len(body))})
        resp = conn.getresponse()
        payload = resp.read()
        if resp.status != 200:
            die(f"the receiver returned {resp.status}: {payload[:200]!r}")
        posted += 1
        batch = []

    for rows in minutes(weeks):
        batch.extend(rows)
        records += len(rows)
        if len(batch) >= 4000:
            flush()
    flush()
    conn.close()

    # SIGTERM, not SIGKILL: the shutdown path seals the open block, and a
    # killed agent loses up to one block for a reason unrelated to the corpus.
    agent.send_signal(signal.SIGTERM)
    agent.wait(timeout=600)
    log.close()
    return {
        "weeks": weeks,
        "records": records,
        "exports": posted,
        "load_seconds": round(time.time() - started, 2),
        "first_nanos": START_NS,
        "last_nanos": START_NS + (weeks * 7 * 24 * 60 - 1) * MINUTE_NS,
    }


def detect(store, args, rounds=3):
    """Best of `rounds`, because a shared machine's median is the machine."""
    best = None
    for _ in range(rounds):
        started = time.perf_counter()
        p = subprocess.run(
            [str(BIN), "--data", str(store), "detect", *args, "--explain", "--json"],
            capture_output=True, text=True, env=clean_env(), check=False)
        wall = time.perf_counter() - started
        if p.returncode != 0:
            sys.exit(f"detect {args} failed:\n{p.stderr}")
        if best is None or wall < best[0]:
            best = (wall, p)
    wall, p = best
    err = p.stderr
    c = COUNTERS.search(err)
    r = REDUCED.search(err)
    if not c or not r:
        sys.exit(f"could not read the counters out of --explain:\n{err}")
    row = {
        "flags": " ".join(a for a in args if a != "--explain"),
        "wall_seconds": round(wall, 4),
        "in_process_ms": float(r.group(5)),
        "rollup_rows_read": int(c.group(1)),
        "day_files_opened": int(c.group(2)),
        "block_payloads_read": int(c.group(3)),
        "block_mib_read": float(c.group(4)),
        "events_decoded": int(c.group(5)),
        "requests_seen": int(c.group(6)),
        "metric_points_seen": int(c.group(7)),
        "declared_records_seen": int(c.group(8)),
        "findings": int(r.group(1)),
        "cards": int(r.group(2)),
        "deduplicated": int(r.group(4)),
    }
    d = DECLARED.search(err)
    if d:
        row["declared"] = {
            "invariants": int(d.group(2)),
            "invariant_occurrences": int(d.group(3)),
            "invariant_violations": int(d.group(4)),
            "checkpoints": int(d.group(5)),
            "checkpoint_requests": int(d.group(6)),
            "requests_that_stopped_early": int(d.group(7)),
            "baseline_series": int(d.group(8)),
            "baseline_readings": int(d.group(9)),
        }
    row["cards_printed"] = [json.loads(line) for line in p.stdout.splitlines() if line.strip()]
    return row


def rfc3339(nanos):
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(nanos // 1_000_000_000))


def cost_on_a_store_that_declares_nothing():
    """What the branch costs where there is nothing for it to find.

    The store is real and holds no `logpress.anomaly.*` record at all, so every
    row pays the attribute lookup and none of them is a declared record. That
    is the floor, and it is also the case a user who turns the flag on before
    instrumenting anything is in.
    """
    if not REAL_STORE.exists():
        return {"skipped": f"{REAL_STORE} does not exist; run python3 bench/baseline/load.py"}
    window = ["--since", "2026-07-29T00:00:00Z", "--until", "2026-07-30T00:00:00Z",
              "--history", "1d"]
    arms = [
        ("counters_only", []),
        ("metrics", ["--metrics"]),
        ("declared", ["--declared"]),
        ("metrics_and_declared", ["--metrics", "--declared"]),
        ("paths_metrics_and_declared", ["--paths", "--metrics", "--declared"]),
    ]
    # Round-robin, not one arm at a time: this machine's throughput wanders
    # by more than the difference being measured, so every arm has to see
    # the same minutes. Best of the rounds, since the fastest run has the
    # least of somebody else's work in it.
    runs = {}
    for _ in range(7):
        for label, flags in arms:
            row = detect(REAL_STORE, window + flags, rounds=1)
            row.pop("cards_printed", None)
            best = runs.get(label)
            if best is None or row["wall_seconds"] < best["wall_seconds"]:
                runs[label] = row
    return runs


DECLARED_KINDS = ("invariant", "stopped-early", "declared-baseline")


def declared_members(row):
    """Every declared class the run said something about, in card order."""
    out = []
    for rank, card in enumerate(row.get("cards_printed", []), start=1):
        for member in card["members"]:
            if member["kind"] in DECLARED_KINDS:
                out.append({"card": rank, "kind": member["kind"],
                            "signal": member["signal"],
                            "evidence": member["evidence"],
                            "occurrences": member["occurrences"]})
    return out


def what_it_says(corpus):
    """The three classes on a corpus that declares, and warm-up by week."""
    weeks = corpus["weeks"]
    last = corpus["last_nanos"]
    fault_from = last - (24 * 60 - FAULT_HOUR_OF_LAST_DAY * 60 - 1) * MINUTE_NS
    fault_to = fault_from + HOUR_NS
    window = ["--since", rfc3339(fault_from), "--until", rfc3339(fault_to),
              "--history", f"{weeks * 7}d", "--declared"]
    faulty = detect(DECLARED_STORE, window)
    faulty["declared_members"] = declared_members(faulty)
    faulty["top_card"] = faulty["cards_printed"][0] if faulty["cards_printed"] else None
    faulty.pop("cards_printed", None)

    # The same hour a week earlier, where nothing is wrong. The control: a
    # detector that reports the same thing here is reporting the corpus.
    quiet_from = fault_from - 7 * DAY_NS
    if quiet_from < corpus["first_nanos"]:
        quiet = {"skipped": "the corpus is too short to hold the same hour a week earlier"}
    else:
        quiet = detect(DECLARED_STORE, [
            "--since", rfc3339(quiet_from), "--until", rfc3339(quiet_from + HOUR_NS),
            "--history", f"{(weeks - 1) * 7}d", "--declared"])
        quiet["declared_members"] = declared_members(quiet)
        quiet.pop("cards_printed", None)

    # Warm-up: the same faulty hour judged with one week of history, then two,
    # and so on. A declared value is judged by the same baseline a row counter
    # is, so it should cross from Provisional to Established on the eighth
    # visit to its hour-of-week bucket.
    by_week = []
    for history in range(1, weeks + 1):
        p = subprocess.run(
            [str(BIN), "--data", str(DECLARED_STORE), "detect",
             "--since", rfc3339(fault_from), "--until", rfc3339(fault_to),
             "--history", f"{history * 7}d", "--declared", "--bands", "--json"],
            capture_output=True, text=True, env=clean_env(), check=False)
        if p.returncode != 0:
            sys.exit(f"detect --bands failed:\n{p.stderr}")
        row = None
        for line in p.stdout.splitlines():
            if not line.strip():
                continue
            band = json.loads(line)
            if band["signal"] == "checkout cart.items":
                row = band
        if row is None:
            by_week.append({"history_weeks": history, "signal": None})
            continue
        by_week.append({
            "history_weeks": history,
            "level": row["level"],
            "confidence": row["confidence"],
            "visits_to_this_bucket": row["visits_to_this_bucket"],
            "hour_of_week_buckets_covered": row["hour_of_week_buckets_covered"],
        })

    return {"the_faulty_hour": faulty, "the_same_hour_a_week_earlier": quiet,
            "warm_up_of_a_declared_value": by_week}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--weeks", type=int, default=10)
    ap.add_argument("--port", type=int, default=19871)
    ap.add_argument("--skip-load", action="store_true")
    args = ap.parse_args()

    if not BIN.exists():
        sys.exit(f"{BIN} does not exist; run cargo build --release")

    marker = DECLARED_STORE.parent / "declared-store.corpus.json"
    if args.skip_load and marker.exists():
        corpus = json.loads(marker.read_text())
    else:
        print(f"loading {args.weeks} week(s) of declared records", file=sys.stderr)
        corpus = load(args.weeks, args.port)
        marker.write_text(json.dumps(corpus, indent=1) + "\n")
    print(f"  {corpus['records']} record(s) in {corpus['load_seconds']}s", file=sys.stderr)

    result = {
        "binary": str(BIN),
        "corpus": corpus,
        "cost_where_nothing_declares": cost_on_a_store_that_declares_nothing(),
        "what_it_says_where_something_does": what_it_says(corpus),
    }
    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text(json.dumps(result, indent=1) + "\n")
    print(f"wrote {OUT}", file=sys.stderr)


if __name__ == "__main__":
    main()
