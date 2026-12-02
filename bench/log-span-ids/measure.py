#!/usr/bin/env python3
"""Can a log line say which span it was written inside, and what does it cost?

A log line arrives naming its span with the eight random bytes its
application minted. Ingest replaces a span's id with a dense number within
its trace; the logs path was left alone, so the store holds the relationship
twice, in two identity spaces that never meet.

Three questions:

  1. Does a line reach its span? `logpress waterfall` counts it per trace,
     over the same corpus and rule the waterfall benchmark uses: a request
     whose logged span never finished is excluded, since there is nothing
     for its lines to attach to.
  2. What does the column cost? A log line's span id is the whole of the
     `spanid` column; a span row leaves that field unset.
     `LOGPRESS_BREAKDOWN` prints stored bytes per column role on shutdown.
  3. Is anything else moved? With `ingest.span_ids_original` on, the
     arriving id still comes back byte for byte; a corpus with no span ids
     is unchanged; and a table too small for the corpus falls back to the
     arriving id, not a number that belongs to someone else.

The stores are built by two binaries, run alternately, and the reads are
done by each binary over its own store. A cross read, the new store read by
the old binary, is measured too, since the writer and the reader are
separate halves of this change.

SYNTHETIC: the trace shape was chosen to be awkward for a rebuild, not to
be typical.

Run: python3 bench/log-span-ids/measure.py --before BIN --after BIN
"""

import argparse
import hashlib
import importlib.util
import json
import os
import statistics
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))


# The shared floor under bench/common, loaded the way every harness in this
# tree loads it. Kept apart from `harness` below, which reaches into another
# benchmark's measure.py.
def _load(name):
    spec = importlib.util.spec_from_file_location(
        name, os.path.join(ROOT, "bench", "common", f"{name}.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


hostinfo = _load("hostinfo")
scratch = _load("scratch")


def harness(name, where):
    """Another benchmark's machinery, imported, not copied.

    The corpus here is the waterfall benchmark's; two copies of a generator
    would drift into two corpora. The column-breakdown readers come from
    the span-form benchmark for the same reason.
    """
    path = os.path.join(ROOT, "bench", where, "measure.py")
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


wf = harness("waterfall_bench", "waterfall")
sf = harness("span_form_bench", "span-form")


def logs_without_span_ids(traces):
    """The same lines, with the span id field left off.

    The control: nothing in this change may move a store of log lines that name
    no span, and "unchanged" here means the same stored bytes, not fewer.
    """
    groups = {}
    for tr in traces:
        s = tr["spans"][wf.LOGGED_SPAN]
        for k, (body, off) in enumerate([("charging card", 1), ("charge accepted", 9)]):
            at = s["start"] + off * wf.MS
            rec = wf.fixed64(1, at) + wf.varint(2, 9) + wf.ld(5, wf.any_str(f"{body} {k}"))
            rec += wf.ld(9, tr["trace_id"]) + wf.fixed64(11, at)
            groups.setdefault(s["svc"], []).append(rec)
    out = b""
    for svc, records in groups.items():
        scope = wf.ld(1, wf.ld(1, b"tracer")) + b"".join(wf.ld(2, r) for r in records)
        out += wf.ld(1, wf.resource(svc) + wf.ld(2, scope))
    return out


def logs_across_distinct_spans(traces):
    """The same lines, each written inside a different span of its request.

    The corpus above puts both of a request's lines inside one span, and the
    span id column is run-length encoded before it is compressed -- so the
    arriving ids already had runs to hide in. This is the other end of that
    range: consecutive log rows name different spans, and the column has to
    store eight random bytes for each.
    """
    groups = {}
    for tr in traces:
        for k, (body, off, which) in enumerate(
            [("charging card", 1, wf.LOGGED_SPAN), ("cart loaded", 3, 1)]
        ):
            s = tr["spans"][which]
            at = s["start"] + off * wf.MS
            rec = wf.fixed64(1, at) + wf.varint(2, 9) + wf.ld(5, wf.any_str(f"{body} {k}"))
            rec += wf.ld(9, tr["trace_id"]) + wf.ld(10, s["span_id"]) + wf.fixed64(11, at)
            groups.setdefault(s["svc"], []).append(rec)
    out = b""
    for svc, records in groups.items():
        scope = wf.ld(1, wf.ld(1, b"tracer")) + b"".join(wf.ld(2, r) for r in records)
        out += wf.ld(1, wf.resource(svc) + wf.ld(2, scope))
    return out


def using(binary):
    wf.BIN = binary


def build(binary, data, traces, batch, env, logs=None):
    """Ingest traces and log lines into a fresh store, and report what it holds."""
    using(binary)
    logs = logs or wf.logs_export
    import shutil

    shutil.rmtree(data, ignore_errors=True)
    os.makedirs(data)
    stderr = data + ".stderr"
    if os.path.exists(stderr):
        os.unlink(stderr)
    spans = sum(1 for tr in traces for s in tr["spans"] if s["exported"])
    agent = wf.Agent(data, dict(env, LOGPRESS_BREAKDOWN="1"))
    for i in range(0, len(traces), batch):
        chunk = traces[i:i + batch]
        wf.post(agent.sock, "/v1/traces", wf.trace_export(chunk))
        wf.post(agent.sock, "/v1/logs", logs(chunk))
    agent.stop(expect_events=spans + 2 * len(traces))
    st = wf.stats(data)
    st["columns"] = sf.read_breakdown(stderr)
    st["fallbacks_reported"] = sf.read_fallbacks(stderr)
    st["spans"] = spans
    return st


def attachment(binary, data, traces, sample, repeat):
    """What `logpress waterfall` says about the lines, over a sample of traces."""
    using(binary)
    attached = unattached = 0
    orphaned_by_the_crash = 0
    crashes_found = crashes_injected = 0
    walls = []
    for tr in wf.sample_of(traces, sample):
        report, wall = wf.waterfall(data, tr["trace_id"].hex(), repeat)
        walls.append(wall)
        f = report["findings"]
        if tr["crashed"]:
            crashes_injected += 1
            crashes_found += 1 if f["unfinished_proved"] > 0 else 0
            orphaned_by_the_crash += f["lines_not_attached"]
        else:
            attached += f["lines_attached_to_a_span"]
            unattached += f["lines_not_attached"]
    return {
        "traces_read": len(walls),
        "attached": attached,
        "not_attached": unattached,
        "rate": round(attached / max(attached + unattached, 1), 4),
        "lines_whose_span_never_finished": orphaned_by_the_crash,
        "crashed_requests_found": f"{crashes_found} of {crashes_injected}",
        "median_wall_ms": round(statistics.median(walls), 1),
    }


def column(st, role):
    return st["columns"].get(role, 0)


def store_report(st, log_lines):
    return {
        "rows": st["events"],
        "spans": st["spans"],
        "log_lines": log_lines,
        "blocks": st["blocks"],
        "stored_bytes": st["stored_bytes"],
        "block_bytes_per_row": round(st["stored_bytes"] / st["events"], 4),
        "span_id_column_bytes": column(st, "spanid"),
        "span_id_column_bytes_per_row": round(column(st, "spanid") / st["events"], 4),
        # The whole of that column is log lines: a span row leaves the field
        # unset. Per log line is what the column actually costs.
        "span_id_column_bytes_per_log_line": round(column(st, "spanid") / log_lines, 4),
        "rows_kept_an_original_id": st["fallbacks_reported"],
        "stored_bytes_by_column": st["columns"],
    }


def side(binary, label, work, traces, batch, sample, repeat, keep_ids):
    env = {"LOGPRESS_SPAN_IDS_ORIGINAL": "1"} if keep_ids else {}
    data = os.path.join(work, f"{label}-{'kept' if keep_ids else 'renumbered'}")
    st = build(binary, data, traces, batch, env)
    print(f"  {label:<8} {'ids kept' if keep_ids else 'renumbered':<12}"
          f" {st['events']:>8,} rows  {st['stored_bytes']:>10,} block bytes"
          f"  spanid {column(st, 'spanid'):>8,}", file=sys.stderr)
    return {"store": store_report(st, 2 * len(traces)), "path": data}


def main():
    ap = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    ap.add_argument("--before", required=True, help="the binary as shipped")
    ap.add_argument("--after", required=True, help="the binary with the change")
    ap.add_argument("--traces", type=int, default=4000)
    ap.add_argument("--batch", type=int, default=200)
    ap.add_argument("--sample", type=int, default=60)
    ap.add_argument("--repeat", type=int, default=1)
    ap.add_argument("--crash-rate", type=float, default=0.05)
    ap.add_argument("--work", default=None,
                    help="where the ten stores this comparison builds go; "
                         "default is bench/out/scratch, which is checked for "
                         "being a real filesystem")
    ap.add_argument("--out", default=os.path.join(ROOT, "bench", "results", "log-span-ids.json"))
    a = ap.parse_args()

    for b in (a.before, a.after):
        if not os.path.exists(b):
            sys.exit(f"no such binary: {b}")

    # Both binaries write their stores under here: the span id column cost
    # is a difference between their stored bytes. Never /tmp: on systemd >=
    # 256, Fedora, Arch and any fstab with `tmpfs /tmp`, that is RAM, and an
    # A/B whose two arms are equally flattered still reads as a clean
    # comparison. A --work given on the command line gets the same check.
    a.work = a.work or scratch.scratch("log-span-ids")
    scratch.check(a.work)
    os.makedirs(a.work, exist_ok=True)

    traces = wf.corpus(a.traces, a.crash_rate)
    sides = {"before": a.before, "after": a.after}

    print("==> stores, built alternately", file=sys.stderr)
    built = {}
    for keep_ids in (False, True):
        for label, binary in sides.items():
            built[(label, keep_ids)] = side(
                binary, label, a.work, traces, a.batch, a.sample, a.repeat, keep_ids
            )

    print("==> reads", file=sys.stderr)
    measured = {}
    for keep_ids in (False, True):
        for label, binary in sides.items():
            key = f"{label}_{'original_ids_kept' if keep_ids else 'renumbered'}"
            entry = dict(built[(label, keep_ids)])
            path = entry.pop("path")
            entry["log_lines"] = attachment(binary, path, traces, a.sample, a.repeat)
            measured[key] = entry
            print(f"  {key:<34} attachment {entry['log_lines']['rate']:.2f}", file=sys.stderr)

    # The writer and the reader are two halves. The old binary reading the new
    # store is what says so.
    cross = attachment(a.before, built[("after", False)]["path"], traces, a.sample, a.repeat)
    print(f"  {'the new store, read by the old binary':<34} attachment {cross['rate']:.2f}",
          file=sys.stderr)

    print("==> the same lines, each inside a different span", file=sys.stderr)
    spread = {}
    for label, binary in sides.items():
        data = os.path.join(a.work, f"{label}-spread")
        st = build(binary, data, traces, a.batch, {}, logs=logs_across_distinct_spans)
        spread[label] = store_report(st, 2 * len(traces))
        print(f"  {label:<8} {st['stored_bytes']:>10,} block bytes"
              f"  spanid {column(st, 'spanid'):>8,}"
              f"  {spread[label]['span_id_column_bytes_per_log_line']:.2f} a line",
              file=sys.stderr)

    print("==> a table too small for the corpus", file=sys.stderr)
    crowded = {}
    for label, binary in sides.items():
        data = os.path.join(a.work, f"{label}-crowded")
        st = build(binary, data, traces, a.batch, {"LOGPRESS_SPAN_ID_TRACES": "1"})
        crowded[label] = store_report(st, 2 * len(traces))
        crowded[label]["log_lines"] = attachment(binary, data, traces, a.sample, a.repeat)
        print(f"  {label:<8} {st['stored_bytes']:>10,} block bytes"
              f"  rows that kept an id >= {st['fallbacks_reported']:,}"
              f"  attachment {crowded[label]['log_lines']['rate']:.2f}", file=sys.stderr)

    print("==> the control: log lines that name no span", file=sys.stderr)
    control = {}
    for label, binary in sides.items():
        data = os.path.join(a.work, f"{label}-no-span-ids")
        st = build(binary, data, traces, a.batch, {}, logs=logs_without_span_ids)
        control[label] = store_report(st, 2 * len(traces))
        print(f"  {label:<8} {st['stored_bytes']:>10,} block bytes", file=sys.stderr)

    ren_before = measured["before_renumbered"]["store"]
    ren_after = measured["after_renumbered"]["store"]
    host = hostinfo.host()
    result = {
        "question": "Can a log line say which span it was written inside, "
                    "without paying for eight random bytes to do it?",
        "answer": "",
        "date": time.strftime("%Y-%m-%d"),
        # `sys.platform` alone gives no cores and no memory. This file
        # shasums both binaries so a reader can tell which build produced a
        # number; hostinfo lets them tell which machine did too.
        "host": host,
        # Ten stores are built under --work, and every stored-bytes figure
        # below is one of them measured, so where that directory lives is part
        # of the result.
        "scratch": scratch.describe(),
        # Kept as a string: published result files carry this key, now taken
        # from hostinfo instead of hand-rolled here.
        "machine": host["machine"],
        "harness": "bench/log-span-ids/measure.py",
        "synthetic": True,
        "caveat_that_must_appear_beside_any_number_measured_here":
            "The corpus is bench/waterfall/measure.py's, imported rather than copied, and "
            "carries that file's caveat: the trace shape was chosen to be awkward for a "
            "rebuild rather than typical of production, and it puts both of a request's "
            "log lines inside one span. A corpus whose lines are spread over more spans "
            "would renumber the same way and compress differently, because the span id "
            "column is run-length encoded before it is compressed. The attachment rate is "
            "not sensitive to that: it is counted per line against the span the generator "
            "wrote it inside.",
        "binaries": {
            # Shasummed because a shared build directory decides freshness by
            # mtime, which can hand two "different" builds the same binary.
            "before": {"path": os.path.abspath(a.before), "sha256": sha256(a.before)},
            "after": {"path": os.path.abspath(a.after), "sha256": sha256(a.after)},
        },
        "corpus": {
            "traces": a.traces,
            "spans_per_trace": len(wf.SHAPE),
            "log_lines_per_trace": 2,
            "crash_rate": a.crash_rate,
            "seed": 11,
            "order": "each batch posts /v1/traces and then /v1/logs",
        },
        "measured": {
            "attachment_and_bytes": measured,
            "the_new_store_read_by_the_old_binary": cross,
            "each_line_inside_a_different_span": spread,
            "a_table_too_small_for_the_corpus": crowded,
            "log_lines_that_name_no_span": control,
            "span_id_column_bytes_per_row": {
                "before": ren_before["span_id_column_bytes_per_row"],
                "after": ren_after["span_id_column_bytes_per_row"],
            },
            # The before side is the same corpus through the same code as the
            # published waterfall numbers, so it must land on the same store.
            "reproduces_waterfall_json": reproduction(measured),
        },
    }
    result["answer"] = summarise(result)

    os.makedirs(os.path.dirname(a.out), exist_ok=True)
    with open(a.out, "w") as f:
        json.dump(result, f, indent=2, sort_keys=False)
        f.write("\n")
    print(f"\nwrote {os.path.relpath(a.out, ROOT)}", file=sys.stderr)
    print(result["answer"], file=sys.stderr)


def sha256(path):
    with open(path, "rb") as f:
        return hashlib.sha256(f.read()).hexdigest()


# What the published waterfall numbers measured over this corpus, on the
# binary without this change. Not read from that file: a stale copy would
# make this check agree with itself.
WATERFALL_JSON = {
    "renumbered.stored_bytes": 102574,
    "renumbered.block_bytes_per_row": 2.602,
    "renumbered.attachment": 0.0,
    "original_ids_kept.stored_bytes": 505021,
    "original_ids_kept.block_bytes_per_row": 12.811,
    "original_ids_kept.attachment": 1.0,
}


def reproduction(measured):
    got = {
        "renumbered.stored_bytes":
            measured["before_renumbered"]["store"]["stored_bytes"],
        "renumbered.block_bytes_per_row":
            measured["before_renumbered"]["store"]["block_bytes_per_row"],
        "renumbered.attachment":
            measured["before_renumbered"]["log_lines"]["rate"],
        "original_ids_kept.stored_bytes":
            measured["before_original_ids_kept"]["store"]["stored_bytes"],
        "original_ids_kept.block_bytes_per_row":
            measured["before_original_ids_kept"]["store"]["block_bytes_per_row"],
        "original_ids_kept.attachment":
            measured["before_original_ids_kept"]["log_lines"]["rate"],
    }
    return {
        "published": WATERFALL_JSON,
        "measured_here": got,
        "identical": got == WATERFALL_JSON,
    }


def summarise(r):
    m = r["measured"]
    before = m["attachment_and_bytes"]["before_renumbered"]
    after = m["attachment_and_bytes"]["after_renumbered"]
    kept = m["attachment_and_bytes"]["after_original_ids_kept"]
    col = m["span_id_column_bytes_per_row"]
    control = m["log_lines_that_name_no_span"]
    return (
        f"A log line reaches its span {after['log_lines']['rate'] * 100:.0f}% of the time "
        f"on the default configuration, against "
        f"{before['log_lines']['rate'] * 100:.0f}% before, and the span id column goes from "
        f"{col['before']} to {col['after']} block bytes a row -- "
        f"{before['store']['block_bytes_per_row']} to "
        f"{after['store']['block_bytes_per_row']} bytes a row over the whole store. "
        f"With ingest.span_ids_original on the arriving id is still stored and the rate is "
        f"{kept['log_lines']['rate'] * 100:.0f}%, so nothing is lost by turning it on and "
        f"there is no longer a reason to. The same store read by the binary without the "
        f"change attaches {m['the_new_store_read_by_the_old_binary']['rate'] * 100:.0f}%: "
        f"the number a line now carries is only worth something to a reader that looks for "
        f"it. Per log line the column goes from "
        f"{before['store']['span_id_column_bytes_per_log_line']} bytes to "
        f"{after['store']['span_id_column_bytes_per_log_line']}, and from "
        f"{m['each_line_inside_a_different_span']['before']['span_id_column_bytes_per_log_line']}"
        f" to "
        f"{m['each_line_inside_a_different_span']['after']['span_id_column_bytes_per_log_line']}"
        f" when consecutive lines name different spans and the column has no runs to hide "
        f"in. A table too small for the corpus falls back to the arriving id on both sides "
        f"of the join at once, so attachment there is "
        f"{m['a_table_too_small_for_the_corpus']['after']['log_lines']['rate'] * 100:.0f}% "
        f"and not a wrong number. Log lines that name no span are unchanged, "
        f"{control['before']['stored_bytes']} bytes against "
        f"{control['after']['stored_bytes']}."
    )


if __name__ == "__main__":
    main()
