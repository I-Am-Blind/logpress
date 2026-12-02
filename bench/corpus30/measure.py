#!/usr/bin/env python3
"""Load the corpus30 corpus into a store, then check what actually arrived.

The generator declares what it wrote. This file measures what the store
holds and compares the two: a corpus whose manifest and store disagree makes
every ratio computed from it wrong without saying so.

FIVE GATES
----------
  day_files      The store must hold at least one day file per corpus day.
  record_count   `stats --json` events must equal the manifest's record
                 count; a mismatch is reported as INGEST_MISMATCH rather
                 than divided away.
  repeat_runs    The corpus must contain runs of byte-identical consecutive
                 rows that survive the round trip -- checked via
                 `Event::same_except_time`, the predicate the block builder
                 keys REPEAT on.
  trace_lookup   A trace id from the manifest must return the number of
                 lines the manifest says it has.
  text_framing   One day of the text form must ingest as exactly as many
                 records as the manifest declares for that day.

WHY OTLP, NOT `ingest-file`
----------------------------
`ingest-file` stamps its own timestamps a millisecond apart from a fixed
base, so a text ingest of a 30-day corpus is a one-day store. OTLP keeps the
corpus's own timestamps. The text path is still checked, on one day, since
both formats must describe the same records and record framing is easy to
break silently.

ONE CONNECTION, IN ORDER
--------------------------
Requests are posted one at a time over one keep-alive connection. Parallel
posting would interleave batches from different parts of the month, widening
every block's time range and costing day files.
"""

import argparse
import http.client
import json
import math
import os
import shutil
import signal
import statistics
import struct
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BIN = os.path.join(ROOT, "target", "release", "logpress")
CONFIG = os.path.join(ROOT, "bench", "corpus30", "logpress.toml")

CAVEAT = (
    "These figures are measured on a SYNTHETIC corpus. Its template inventory, "
    "frequency distribution, service mix, severity mix, malformed-line rate, "
    "instance churn and diurnal profile were chosen from published descriptions "
    "of real corpora -- Loghub's 65-to-11,800 template range, and the "
    "one-service-at-40%-of-volume shape in docs/workload_research.md -- and were "
    "NOT fitted to any real corpus, because no public month-scale log corpus "
    "exists to fit to. Absolute throughput, absolute latency and absolute "
    "compression measured here are therefore facts about bench/corpus30/"
    "gen_corpus30.py, not predictions about any production workload. Every query "
    "measured on this corpus must be reported with its match count and "
    "selectivity, because an index's advantage over a scan is a direct function "
    "of selectivity and selectivity here is partly an artifact of the generator. "
    "The generator, the seed, the parameters and the per-file checksums are "
    "published alongside this file so the corpus can be regenerated exactly."
)


def relative(path):
    """A repo-relative path where that is shorter, the absolute one otherwise.

    `os.path.relpath` happily walks out of the tree with a stack of `..`, which
    is unreadable and, worse, only correct from this one working directory.
    """
    rel = os.path.relpath(path, ROOT)
    return path if rel.startswith("..") else rel


def clean_env():
    """No inherited LOGPRESS_* setting may reach a measured process.

    A contributor with LOGPRESS_BLOCK_EVENTS exported would otherwise build
    a different store with no way to know.
    """
    env = {k: v for k, v in os.environ.items() if not k.startswith("LOGPRESS_")}
    env["LOGPRESS_LOG"] = "error"
    return env


def stats(data):
    out = subprocess.run([BIN, "--config", CONFIG, "--data", data, "stats", "--json"],
                         capture_output=True, text=True, env=clean_env(), check=False)
    if out.returncode != 0:
        sys.exit(f"stats failed: {out.stderr[:400]}")
    return json.loads(out.stdout)


def query(data, args):
    """One query, returning (rows, summary). Rows are JSON objects per line."""
    p = subprocess.run([BIN, "--config", CONFIG, "--data", data, "query", "--json"] + args,
                       capture_output=True, text=True, env=clean_env(), check=False)
    if p.returncode != 0:
        # The exit code goes in whatever stderr said, because a query killed by
        # a signal says nothing at all and an empty error string is
        # indistinguishable from a query that simply matched nothing.
        return [], {"error": f"exit {p.returncode}: {p.stderr.strip()[:400]}"}
    rows, summary = [], {}
    # split("\n"), never splitlines(): the corpus's mojibake lines contain
    # U+0085 (NEL), which Python's splitlines() treats as a line break and
    # Rust does not.
    for line in p.stdout.split("\n"):
        try:
            obj = json.loads(line)
        except ValueError:
            continue
        if "_summary" in obj:
            summary = obj["_summary"]
        else:
            rows.append(obj)
    return rows, summary


def frames(path):
    """Yield each length-prefixed OTLP request in one .otlpstream file."""
    with open(path, "rb") as f:
        while True:
            head = f.read(4)
            if len(head) < 4:
                return
            (n,) = struct.unpack(">I", head)
            body = f.read(n)
            if len(body) < n:
                raise SystemExit(f"{path} ends mid-request; the file is truncated")
            yield body


def load(corpus, data, port, quiet=False):
    """Start an agent, post every request in day order, stop it, report stats."""
    shutil.rmtree(data, ignore_errors=True)
    os.makedirs(data, exist_ok=True)
    # System temp dir: not inside the data directory, since Store::stats
    # sums every file there into db_bytes. Not bench scratch either, since
    # nothing measured crosses this socket. portability-ok. sun_path is 104
    # bytes on macOS, which a deep checkout's store path already eats into.
    sock = os.path.join(tempfile.gettempdir(),
                        f"lp-corpus30-{os.getpid()}-{port}.sock")
    if os.path.exists(sock):
        os.unlink(sock)

    # Diagnostics go to a file, not a pipe: an unread pipe holds 64 KiB then
    # blocks the writer, hanging the process this is waiting on.
    #
    # Beside the data directory, not inside it: Store::stats sums every file
    # there into db_bytes.
    log_path = data + ".agent.log"
    log = open(log_path, "w")
    agent = subprocess.Popen(
        [BIN, "--config", CONFIG, "--data", data, "run",
         "--socket", sock, "--otlp-listen", f"tcp:127.0.0.1:{port}"],
        env=clean_env(), stdout=subprocess.DEVNULL, stderr=log)

    def die(message):
        agent.terminate()
        agent.wait(timeout=60)
        log.close()
        sys.exit(f"{message}\nagent log: {log_path}\n" + tail(log_path))

    conn = None
    for _ in range(200):
        if agent.poll() is not None:
            die(f"the agent exited during startup with code {agent.returncode}")
        try:
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=120)
            conn.connect()
            break
        except OSError:
            time.sleep(0.05)
    if conn is None:
        die(f"the agent never accepted a connection on port {port}")

    started = time.time()
    posted = bytes_sent = 0
    otlp_dir = os.path.join(corpus, "otlp")
    for name in sorted(os.listdir(otlp_dir)):
        for body in frames(os.path.join(otlp_dir, name)):
            conn.request("POST", "/v1/logs", body,
                         {"Content-Type": "application/x-protobuf",
                          "Content-Length": str(len(body))})
            resp = conn.getresponse()
            payload = resp.read()
            if resp.status != 200:
                die(f"the receiver returned {resp.status}: {payload[:200]!r}")
            posted += 1
            bytes_sent += len(body)
        if not quiet:
            print(f"  loaded {name}  ({posted} requests, {bytes_sent / 1e9:.2f} GB)",
                  file=sys.stderr)
    conn.close()

    # SIGTERM rather than SIGKILL: the shutdown path seals the open block, and
    # a killed agent would lose up to one block of records and fail the count
    # cross-check for a reason that has nothing to do with the corpus.
    agent.send_signal(signal.SIGTERM)
    agent.wait(timeout=300)
    log.close()
    elapsed = time.time() - started
    return {"requests": posted, "bytes_posted": bytes_sent,
            "seconds": round(elapsed, 2), "stats": stats(data)}


def tail(path, lines=15):
    try:
        with open(path) as f:
            return "".join(f.readlines()[-lines:])
    except OSError:
        return ""


def ab_blocks(blocks, sides=("base", "new")):
    """The order to run an ingest A/B in, so a drifting machine cancels out.

    Two loads run back to back are not interchangeable: this machine's
    throughput wanders smoothly over minutes, so the later load of a pair
    carries whatever the machine did in between, and running `base` first
    every round would hand all of that to `new`.

    The fix is to give each side both positions. A block is four loads, base
    new new base, so the two `new` loads and the two `base` loads share the
    same mean position in time and a linear drift cancels exactly. Blocks
    alternate, so a drift that bends over eight loads cancels too.

    Yields one list of four side names per block, in the order to run them.
    """
    a, b = sides
    for i in range(blocks):
        yield [a, b, b, a] if i % 2 == 0 else [b, a, a, b]


def ab_change_pct(runs, key="agent_ns_per_event", sides=("base", "new")):
    """Per-block percentage change of the changed side against the base one.

    `runs` maps each side to its records in the order they ran, four loads to a
    block, two per side. Averaging a side's two loads within a block is what
    cancels the drift; nothing outside a block is compared with anything inside
    it. Returns one figure per complete block.
    """
    a, b = sides
    pairs = min(len(runs[a]), len(runs[b])) // 2
    out = []
    for i in range(pairs):
        lo, hi = i * 2, i * 2 + 2
        base = statistics.mean(r[key] for r in runs[a][lo:hi])
        new = statistics.mean(r[key] for r in runs[b][lo:hi])
        out.append(round((new / base - 1) * 100, 2))
    return out


def ab_resolution_pct(changes):
    """How small an effect a set of per-block changes could have distinguished.

    The half-width of a 95% interval on the mean, from the block-to-block
    scatter alone. It is what "no difference" is allowed to mean: an effect
    smaller than this was not measured, it was missed. Two blocks are the
    fewest this can be computed from, and it will be large.
    """
    if len(changes) < 2:
        return None
    return round(1.96 * statistics.stdev(changes) / math.sqrt(len(changes)), 2)


def same_except_time(a, b):
    """`Event::same_except_time`, as far as the query API exposes it.

    The REPEAT bit itself is not observable through a query, since the
    decoder reconstructs a repeated row transparently. What's checked
    instead is the property the encoder keys on: two adjacent rows equal in
    everything the API returns except their timestamps.

    The service is not in the row JSON, so two services could in principle
    look like a run, but random body and trace-id content makes a
    cross-service match on all three fields at once vanishingly unlikely.
    """
    return (a["body"] == b["body"]
            and a["severity_number"] == b["severity_number"]
            and a.get("trace_id") == b.get("trace_id")
            and a.get("span_id") == b.get("span_id")
            and a.get("host") == b.get("host"))


def longest_run(rows):
    best = run = 1 if rows else 0
    runs = rows_in_runs = 0
    for i in range(1, len(rows)):
        if same_except_time(rows[i - 1], rows[i]):
            run += 1
        else:
            if run > 1:
                runs += 1
                rows_in_runs += run - 1
            best = max(best, run)
            run = 1
    if run > 1:
        runs += 1
        rows_in_runs += run - 1
    return max(best, run), runs, rows_in_runs


def measure_repeat_runs(data, manifest, samples=4):
    """Read storm windows back and count the runs that survived the round trip.

    The manifest names every storm's day, service and start minute, so
    windows are asked for exactly rather than hunted for by scanning the
    whole store.

    Nothing is filtered out of the window: a predicate would hide the rows
    between two matches and make them look adjacent when they are not,
    overstating every run.
    """
    windows = []
    for storm in manifest["measured"].get("storm_windows", [])[:samples]:
        start, span = storm["start_minute"], storm["minutes"]
        end = min(start + span, 1439)
        rows, summary = query(data, [
            "--since", f"{storm['day']}T{start // 60:02d}:{start % 60:02d}:00Z",
            "--until", f"{storm['day']}T{end // 60:02d}:{end % 60:02d}:59Z",
            "--limit", "500000"])
        best, runs, in_runs = longest_run(rows)
        windows.append({
            "day": storm["day"],
            "service": storm["service"],
            "start_minute": start,
            "minutes": span,
            "storm_records_per_minute": storm["records_per_minute"],
            "rows_read": len(rows),
            "longest_run": best,
            "runs": runs,
            "rows_elided_by_those_runs": in_runs,
            "error": summary.get("error", ""),
        })
    return windows


def measure_traces(data, manifest):
    """Ask for a trace id the manifest names, and check the line count matches."""
    out = []
    for sample in manifest["measured"].get("sample_trace_ids", [])[:5]:
        # The histogram is asked for because it is what makes the query
        # emit its `_summary` object, where the block counters live.
        rows, summary = query(data, [
            "--since", "2000-01-01T00:00:00Z", "--trace-id", sample["trace_id"],
            "--histogram", "1d", "--limit", "1000"])
        out.append({
            "trace_id": sample["trace_id"],
            "records_declared": sample["records"],
            "records_returned": len(rows),
            "matched": summary.get("matched"),
            "blocks_decoded": summary.get("blocks_decoded"),
            "blocks_pruned": summary.get("blocks_pruned"),
            "first_result_ms": summary.get("first_result_ms"),
            "elapsed_ms": summary.get("elapsed_ms"),
            "error": summary.get("error", ""),
        })
    return out


def measure_distributions(data):
    """Service, severity, template and per-day counts, straight from the store."""
    out = {}
    for flag in ("service", "severity", "template"):
        _, summary = query(data, ["--since", "2000-01-01T00:00:00Z",
                                  "--group-by", flag, "--limit", "1"])
        groups = summary.get("groups", [])
        total = sum(g["n"] for g in groups) or 1
        out[flag] = {
            "distinct": len(groups),
            "top": [{"key": g["key"], "records": g["n"], "share": round(g["n"] / total, 5)}
                    for g in groups[:15]],
            "matched": summary.get("matched"),
        }
    _, summary = query(data, ["--since", "2000-01-01T00:00:00Z",
                              "--histogram", "1d", "--limit", "1"])
    out["per_day"] = [{"day": b["t"][:10], "records": b["n"]}
                      for b in summary.get("histogram", [])]
    _, summary = query(data, ["--since", "2000-01-01T00:00:00Z",
                              "--histogram", "1h", "--limit", "1"])
    hourly = [b["n"] for b in summary.get("histogram", [])]
    out["diurnal"] = {
        "hours": len(hourly),
        "busiest_hour_records": max(hourly) if hourly else 0,
        "quietest_hour_records": min(hourly) if hourly else 0,
        "peak_to_trough": round(max(hourly) / min(hourly), 3) if hourly and min(hourly) else None,
    }
    return out


def measure_span(data):
    oldest, _ = query(data, ["--since", "2000-01-01T00:00:00Z", "--limit", "1"])
    newest, _ = query(data, ["--since", "2000-01-01T00:00:00Z", "--order", "desc", "--limit", "1"])
    return {"oldest": oldest[0]["time"] if oldest else None,
            "newest": newest[0]["time"] if newest else None}


def measure_text_path(corpus, data, day, declared):
    """Ingest one day of the text form and check the record count agrees.

    Not a storage measurement -- `ingest-file` restamps every record, so
    this store is one day long regardless of what the corpus says. It exists
    because both formats must describe the same records, and record framing
    is the easiest part of that to break silently.
    """
    shutil.rmtree(data, ignore_errors=True)
    path = os.path.join(corpus, "text", day.replace("-", "") + ".log")
    if not os.path.exists(path):
        return {"skipped": f"no text file for {day}"}
    p = subprocess.run([BIN, "--config", CONFIG, "--data", data, "ingest-file",
                        path, "--service", "corpus30"],
                       capture_output=True, text=True, env=clean_env(), check=False)
    if p.returncode != 0:
        return {"error": p.stderr.strip()[:400]}
    st = stats(data)
    return {
        "day": day,
        "file": relative(path),
        "events": st["events"],
        "records_declared_for_that_day": declared,
        "framing_agrees": st["events"] == declared,
        "raw_bytes": st["raw_bytes"],
        "stored_bytes": st["stored_bytes"],
        "ratio": st["ratio"],
        "templates": st["templates"],
        "day_files": st["day_files"],
        "day_files_note": (
            "one, and that is correct: ingest-file assigns its own timestamps "
            "one millisecond apart from a fixed base, so the text path cannot "
            "produce a multi-day store"),
    }


def check_gates(manifest, store, per_day, repeat_windows, traces, days_requested,
                text_path):
    gates, failures = {}, []

    declared = manifest["measured"]["records"]
    gates["record_count"] = {
        "declared_by_manifest": declared,
        "reported_by_store": store["events"],
        "difference": store["events"] - declared,
        "pass": store["events"] == declared,
    }
    if store["events"] != declared:
        failures.append(
            f"INGEST_MISMATCH: the manifest declares {declared:,} records and the "
            f"store reports {store['events']:,}, a difference of "
            f"{store['events'] - declared:,}. Every per-record figure computed "
            f"from this store is wrong by that ratio.")

    gates["day_files"] = {
        "required": days_requested,
        "store_day_files": store["day_files"],
        "days_with_records": len(per_day),
        "pass": store["day_files"] >= days_requested,
    }
    if store["day_files"] < days_requested:
        failures.append(
            f"the store holds {store['day_files']} day files for a "
            f"{days_requested}-day corpus. A day with fewer records than one "
            f"block can pass without a block starting inside it.")

    best = max((w["longest_run"] for w in repeat_windows), default=0)
    gates["repeat_runs"] = {
        "declared_runs": manifest["measured"]["repeat_runs"],
        "declared_rows_in_runs": manifest["measured"]["repeat_rows"],
        "declared_longest_run": manifest["measured"]["longest_repeat_run"],
        "longest_run_read_back": best,
        # Sampled from a few storm windows, not the whole store, so this is
        # normally shorter than the declared longest run; the gate only
        # asks whether runs survived at all.
        "windows_sampled": len(repeat_windows),
        "pass": best > 1,
    }
    if best <= 1:
        failures.append(
            "no run of byte-identical consecutive rows survived the round trip, "
            "so the REPEAT path in crates/codec/src/block/build.rs is not "
            "exercised by this store.")

    matched = [t for t in traces if t["records_returned"] == t["records_declared"]]
    declared_traced = manifest["measured"]["records_with_trace_id"]
    gates["trace_lookup"] = {
        "sampled": len(traces),
        "returned_the_declared_line_count": len(matched),
        # A corpus generated with --trace-fraction 0 has nothing to look up, so
        # the gate has nothing to say rather than something to fail.
        "pass": len(matched) == len(traces) and (bool(traces) or declared_traced == 0),
    }
    if len(matched) != len(traces):
        failures.append(
            f"{len(traces) - len(matched)} of {len(traces)} sampled trace ids "
            f"returned a different number of lines than the manifest declares.")
    elif not traces and declared_traced:
        failures.append(
            f"the manifest declares {declared_traced:,} records carrying a trace "
            f"id but names no sample to look up, so the pivot is unverified.")

    # The text form is not the store being measured, but it has to describe the
    # same records as the OTLP form, and one stray newline in a mangled body
    # would split a record in two without anything else noticing.
    if "framing_agrees" in text_path:
        gates["text_record_framing"] = {
            "day": text_path["day"],
            "declared_by_manifest": text_path["records_declared_for_that_day"],
            "reported_by_store": text_path["events"],
            "pass": text_path["framing_agrees"],
        }
        if not text_path["framing_agrees"]:
            failures.append(
                f"INGEST_MISMATCH: the text file for {text_path['day']} ingested as "
                f"{text_path['events']:,} records and the manifest declares "
                f"{text_path['records_declared_for_that_day']:,}. The text and OTLP "
                f"forms are not the same corpus.")

    return gates, failures


def main():
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--corpus", default="bench/data/corpus30")
    ap.add_argument("--data", default="bench/data/corpus30-store")
    ap.add_argument("--port", type=int, default=14418)
    ap.add_argument("--out", default="bench/results/corpus30.json")
    ap.add_argument("--ab-repeat", default="",
                    help="a small corpus generated with the default "
                         "--storm-repeat-fraction, for the REPEAT A/B")
    ap.add_argument("--ab-no-repeat", default="",
                    help="the same corpus generated with --storm-repeat-fraction 0")
    ap.add_argument("--generation-seconds", type=float, default=0.0,
                    help="what the generator reported, carried into the result")
    ap.add_argument("--skip-text-path", action="store_true")
    a = ap.parse_args()

    def abspath(p):
        return p if os.path.isabs(p) else os.path.join(ROOT, p)

    corpus = abspath(a.corpus)
    if not os.path.exists(BIN):
        sys.exit("build first: cargo build --release")
    manifest_path = os.path.join(corpus, "manifest.json")
    if not os.path.exists(manifest_path):
        sys.exit(f"no manifest at {manifest_path}; run gen_corpus30.py first")
    with open(manifest_path) as f:
        manifest = json.load(f)

    print(f"loading {corpus} over OTLP/HTTP", file=sys.stderr)
    loaded = load(corpus, abspath(a.data), a.port)
    store = loaded["stats"]
    print(f"  {store['events']:,} events, {store['blocks']} blocks, "
          f"{store['day_files']} day files in {loaded['seconds']}s", file=sys.stderr)

    print("measuring what the store holds", file=sys.stderr)
    dist = measure_distributions(abspath(a.data))
    span = measure_span(abspath(a.data))
    repeat_windows = measure_repeat_runs(abspath(a.data), manifest)
    traces = measure_traces(abspath(a.data), manifest)

    text_path = {"skipped": "--skip-text-path"}
    if not a.skip_text_path:
        first_day = manifest["derived"]["first_day"]
        day_one = manifest["measured"]["records_per_day"][0]
        text_path = measure_text_path(corpus, abspath(a.data) + "-text",
                                      first_day, day_one["records"])

    ab = {}
    if a.ab_repeat and a.ab_no_repeat:
        print("A/B: the same corpus with and without byte-identical storm runs",
              file=sys.stderr)
        on = load(abspath(a.ab_repeat), abspath(a.data) + "-ab-on", a.port + 1, quiet=True)
        off = load(abspath(a.ab_no_repeat), abspath(a.data) + "-ab-off", a.port + 2, quiet=True)
        ab = {
            "question": "what do the byte-identical runs cost, or save, in the store?",
            "method": ("two corpora from the same seed drawing the same random "
                       "numbers in the same order, differing only in whether a "
                       "storm line repeats the line above it"),
            "with_repeat_runs": {k: on["stats"][k] for k in
                                 ("events", "blocks", "raw_bytes", "stored_bytes", "ratio")},
            "without_repeat_runs": {k: off["stats"][k] for k in
                                    ("events", "blocks", "raw_bytes", "stored_bytes", "ratio")},
            "raw_bytes_note": (
                "the two raw totals differ by a few dozen bytes out of a hundred "
                "million: a repeated line reuses the body above it rather than the "
                "one drawn for it, and the two are not always the same length. The "
                "record counts are identical, which is the part the comparison "
                "depends on"),
        }
        if off["stats"]["stored_bytes"]:
            ab["stored_bytes_ratio"] = round(
                off["stats"]["stored_bytes"] / max(1, on["stats"]["stored_bytes"]), 4)
        if on["stats"]["events"] != off["stats"]["events"]:
            ab["NOT_A_CONTROLLED_PAIR"] = (
                f"the two corpora hold {on['stats']['events']} and "
                f"{off['stats']['events']} events; they should hold the same "
                f"number and the comparison is not valid")

    gates, failures = check_gates(
        manifest, store, dist["per_day"], repeat_windows, traces,
        manifest["parameters"]["days"], text_path)

    record = {
        "question": ("Does a 30-day, multi-service, deliberately ugly corpus load "
                     "into a store that matches its own manifest?"),
        "harness": "bench/corpus30/measure.py",
        "generator": "bench/corpus30/gen_corpus30.py",
        "synthetic": True,
        "caveat_that_must_appear_beside_any_number_measured_here": CAVEAT,
        "corpus": {
            "path": relative(corpus),
            "seed": manifest["parameters"]["seed"],
            "generator_sha256": manifest["generator_sha256"],
            "command": manifest["command"],
            "generation_seconds": a.generation_seconds or None,
        },
        "manifest": manifest,
        "load": {k: loaded[k] for k in ("requests", "bytes_posted", "seconds")},
        "store": store,
        "measured": {
            "template_count_note": (
                "`--templates` is how many distinct message shapes the generator "
                "wrote. `store.templates` and `distributions.template.distinct` "
                "are how many the miner ended up with, and the second is much "
                "larger than the first. That is not a discrepancy: Drain splits a "
                "shape whose slot values differ in token count, and every "
                "malformed line is a shape of its own. The gap is a measurement "
                "of the miner against a known inventory, which is a thing this "
                "corpus can offer and a real corpus cannot."),
            "span": span,
            "distributions": dist,
            "repeat_run_windows": repeat_windows,
            "trace_lookups": traces,
            "text_path": text_path,
        },
        "repeat_ab": ab,
        "gates": gates,
    }
    if failures:
        record["GATE_FAILURES"] = failures

    text = json.dumps(record, indent=2)
    out = abspath(a.out)
    os.makedirs(os.path.dirname(out), exist_ok=True)
    with open(out, "w") as f:
        f.write(text + "\n")
    print(f"wrote {out}", file=sys.stderr)
    for f_ in failures:
        print(f"FAIL: {f_}", file=sys.stderr)
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
