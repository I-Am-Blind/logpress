#!/usr/bin/env python3
"""What does a span cost, and what does its id cost?

A span is stored as one templated event: the name as the body, the start
as the timestamp and the end as `observed_time_unix_nano`, which the
block writes as `obs - ts` so the duration reaches disk as the small
number it is. Two things about that are worth measuring, and this file
measures both from one corpus.

First, the row shape: it was built as two rows (`name:enter` and
`name:exit`) before it was built as one. Measured, the pair cost more,
and the whole of the difference was the timestamps: two absolute times
in one delta-of-delta stream against one time and a duration. The
two-row form is still built here, so the number that overturned it stays
current, not a story.

Second, the span id: eight random bytes is the one shape the column
encodings can do nothing with, not repeated so no runs, not sequential
so no deltas. At ingest each arriving id is replaced by a dense counter
within its own trace, which is the shape those encodings are best at.
`raw ids` is what that replaced.

The variants, and what each isolates:

  shipped            what `POST /v1/traces` stores today: one row, the
                     span and its parent as counters within the trace.
  raw ids            the same row with the arriving ids instead: the
                     span id in the record field that has a column of
                     its own, the cheapest place it could go, and the
                     parent id as raw bytes. The number renumbering has
                     to beat.
  originals kept     shipped, plus `ingest.span_ids_original`. The cost
                     of being able to look a span up by an id minted
                     somewhere else.
  no ids             one row with no span id and no parent at all. The
                     floor, and the only variant here that is not
                     lossless.
  table too small    shipped, with the renumbering table cut to one
                     trace, so nearly every span falls out of it and
                     keeps its real id. What the bound being wrong
                     costs: bytes, never the tree.
  two rows           the enter/exit pair, with the same renumbered ids,
                     kept for the record.

The harness builds every variant except `shipped` and `table too small`
itself, so it is checked against the receiver first: it also builds the
shipped shape, and if that does not land on the same byte count as
`POST /v1/traces`, the harness is not the receiver and none of its
variants are comparable.

Every store also reports where its bytes went, per column role, because
a total alone says which form is cheaper and only the breakdown says why.

Run: python3 bench/span-form/measure.py   (after cargo build --release)
"""

import argparse
import importlib.util
import json
import os
import random
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time
import contextlib

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BIN = os.path.join(ROOT, "target", "release", "logpress")


def _load(name):
    spec = importlib.util.spec_from_file_location(
        name, os.path.join(ROOT, "bench", "common", f"{name}.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


hostinfo = _load("hostinfo")
scratch = _load("scratch")

# Hand-rolled, like the encoders in `crates/agent/tests/`: a bench that
# encoded with the same library the receiver decodes with would be
# measuring agreement, not the wire format.


def uvarint(v):
    out = bytearray()
    while v >= 0x80:
        out.append((v & 0x7F) | 0x80)
        v >>= 7
    out.append(v)
    return bytes(out)


def tag(field, wire):
    return uvarint((field << 3) | wire)


def ld(field, body):
    return tag(field, 2) + uvarint(len(body)) + body


def fixed64(field, v):
    return tag(field, 1) + struct.pack("<Q", v)


def varint(field, v):
    # int64 fields are two's complement on the wire, not zigzag.
    return tag(field, 0) + uvarint(v & 0xFFFFFFFFFFFFFFFF)


def any_value(v):
    """`AnyValue`: string_value = 1, int_value = 3, bytes_value = 7."""
    kind, val = v
    if kind == "s":
        return ld(1, val.encode())
    if kind == "b":
        return ld(7, val)
    return varint(3, val)


def key_value(k, v):
    return ld(1, k.encode()) + ld(2, any_value(v))


def attributes(field, attrs):
    return b"".join(ld(field, key_value(k, v)) for k, v in attrs)


# Corpus.

SERVICES = {
    "gateway": [
        ("service.name", ("s", "gateway")),
        ("service.version", ("s", "3.4.1")),
        ("host.name", ("s", "edge-07")),
        ("deployment.environment.name", ("s", "production")),
    ],
    "orders-api": [
        ("service.name", ("s", "orders-api")),
        ("service.version", ("s", "1.19.0")),
        ("host.name", ("s", "app-22")),
        ("deployment.environment.name", ("s", "production")),
    ],
    "payments": [
        ("service.name", ("s", "payments")),
        ("service.version", ("s", "0.8.3")),
        ("host.name", ("s", "app-31")),
        ("deployment.environment.name", ("s", "production")),
    ],
}

MS = 1_000_000
BASE = 1_760_000_000_000_000_000

# One trace: a request through a gateway into two services and two datastores.
# Spans 2 and 3 overlap: that is the `Promise.all` case, the one bracket
# matching cannot recover a tree from.
#
# (service, name, kind, parent index, start offset ms, nominal duration ms)
SHAPE = [
    ("gateway", "GET /orders/:id", 2, None, 0, 42),
    ("orders-api", "GET /orders/:id", 2, 0, 2, 38),
    ("orders-api", "SELECT orders", 3, 1, 4, 11),
    ("orders-api", "GET redis", 3, 1, 5, 2),
    ("orders-api", "POST /charge", 3, 1, 18, 17),
    ("payments", "POST /charge", 2, 4, 19, 15),
    ("payments", "SELECT payments", 3, 5, 21, 6),
    ("orders-api", "serialize response", 1, 1, 37, 2),
]

ROUTES = ["/orders/:id", "/orders", "/orders/:id/items", "/customers/:id"]
PEERS = ["db-a.internal", "db-b.internal", "db-c.internal"]


def span_attrs(rng, name, status):
    """Attributes a real instrumentation library puts on this kind of span."""
    if name.startswith("SELECT"):
        return [
            ("db.system.name", ("s", "postgresql")),
            ("db.namespace", ("s", "shop")),
            ("db.collection.name", ("s", name.split()[1])),
            ("db.operation.name", ("s", "SELECT")),
            ("server.address", ("s", rng.choice(PEERS))),
            ("db.response.returned_rows", ("i", rng.randint(0, 40))),
        ]
    if name == "GET redis":
        return [
            ("db.system.name", ("s", "redis")),
            ("server.address", ("s", "cache-1.internal")),
            ("db.operation.name", ("s", "GET")),
        ]
    if name == "serialize response":
        return [
            ("code.function.name", ("s", "serialize")),
            ("http.response.body.size", ("i", rng.randint(200, 9000))),
        ]
    return [
        ("http.request.method", ("s", name.split()[0])),
        ("http.route", ("s", rng.choice(ROUTES))),
        ("http.response.status_code", ("i", 500 if status else 200)),
        ("url.scheme", ("s", "https")),
        ("network.protocol.version", ("s", "1.1")),
        (
            "client.address",
            ("s", f"10.{rng.randint(0, 3)}.{rng.randint(0, 255)}.{rng.randint(1, 254)}"),
        ),
    ]


def corpus(n_traces, seed=7):
    """`n_traces` traces of eight spans each, deterministic for a given seed."""
    rng = random.Random(seed)
    traces = []
    for i in range(n_traces):
        trace_id = bytes(rng.getrandbits(8) for _ in range(16))
        t0 = BASE + i * 3 * MS
        # 2% of traces fail, which is the shape an error rate has.
        failing = rng.random() < 0.02
        spans = []
        for idx, (svc, name, kind, parent, off, dur) in enumerate(SHAPE):
            start = t0 + off * MS + rng.randint(0, 4) * MS // 2
            end = start + int(dur * MS * rng.uniform(0.6, 2.2))
            status = 2 if (failing and idx >= 4) else 0
            spans.append(
                {
                    "svc": svc,
                    "name": name,
                    "kind": kind,
                    "span_id": bytes(rng.getrandbits(8) for _ in range(8)),
                    "parent": parent,
                    "start": start,
                    "end": end,
                    "status": status,
                    "message": "upstream refused the charge" if status else "",
                    "attrs": span_attrs(rng, name, status),
                }
            )
        traces.append({"trace_id": trace_id, "spans": spans})
    return traces


def by_service(traces):
    """Spans grouped by service, the way a Collector groups `ResourceSpans`.

    Within a service the spans stay in trace order, which is what the `trace`
    row order preserves and what the `time` row order throws away.
    """
    groups = {}
    for tr in traces:
        for idx, s in enumerate(tr["spans"]):
            groups.setdefault(s["svc"], []).append((tr, idx, s))
    return groups


def renumber(batch):
    """The receiver's numbering, reproduced.

    For each span in request order -- resources in the order the request carries
    them, spans in the order the scope carries them -- its own id is numbered
    first and then its parent's, dense within its own trace. A number is handed
    out on first sight of any id, which is what lets a parent be numbered before
    the span that carries it.
    """
    index, nxt = {}, {}
    def take(trace, sid):
        key = (trace, sid)
        if key not in index:
            index[key] = nxt.get(trace, 0)
            nxt[trace] = index[key] + 1
        return index[key]

    for _svc, members in by_service(batch).items():
        for tr, _i, s in members:
            take(tr["trace_id"], s["span_id"])
            if s["parent"] is not None:
                take(tr["trace_id"], tr["spans"][s["parent"]]["span_id"])
    return index


def ordered(built, order):
    """Put a service's rows in push order.

    `built` is `(time, trace id, encoded record, phase)` in the order the request
    carried them. Every sort is stable, like the receiver's.

      trace_time  what the receiver does: keep a trace's rows together, order the
                  traces by when the first of them happened, and sort within a
                  trace by time. The trace id column is run-length encoded and a
                  trace's rows are the run.
      time        sort the whole batch by timestamp, interleaving the traces.
      trace       leave them alone.
    """
    if order == "time":
        built.sort(key=lambda p: p[0])
    elif order == "trace_time":
        first = {}
        for t, tid, _r, _phase in built:
            if tid not in first:
                first[tid] = (t, len(first))
        built.sort(key=lambda p: (first[p[1]], p[0]))
    return [row[2] for row in built]


def trace_export(traces):
    """`ExportTraceServiceRequest`: what a real tracing SDK sends."""
    out = b""
    for svc, members in by_service(traces).items():
        spans = b""
        for tr, _idx, s in members:
            body = ld(1, tr["trace_id"]) + ld(2, s["span_id"])
            if s["parent"] is not None:
                body += ld(4, tr["spans"][s["parent"]]["span_id"])
            body += ld(5, s["name"].encode())
            body += varint(6, s["kind"])
            body += fixed64(7, s["start"]) + fixed64(8, s["end"])
            body += attributes(9, s["attrs"])
            if s["status"]:
                body += ld(15, ld(2, s["message"].encode()) + varint(3, s["status"]))
            spans += ld(2, body)
        scope_spans = ld(1, ld(1, b"tracer")) + spans
        out += ld(1, ld(1, attributes(1, SERVICES[svc])) + ld(2, scope_spans))
    return out


def log_record(body, ts, obs, sev, attrs, trace_id=b"", span_id=b""):
    r = fixed64(1, ts) + varint(2, sev) + ld(5, ld(1, body.encode()))
    r += attributes(6, attrs)
    if trace_id:
        r += ld(9, trace_id)
    if span_id:
        r += ld(10, span_id)
    r += fixed64(11, obs)
    return r


def logs_export(rows):
    out = b""
    for svc, records in rows.items():
        scope_logs = ld(1, ld(1, b"tracer")) + b"".join(ld(2, r) for r in records)
        out += ld(1, ld(1, attributes(1, SERVICES[svc])) + ld(2, scope_logs))
    return out


def reserved(tr, s, index, ids):
    """The reserved attributes a span row carries, in the receiver's order.

    Order matters: the harness is only comparable while it lands on the same
    bytes as the receiver, and the attribute column is written in the order the
    row gives it.
    """
    trace = tr["trace_id"]
    parent_sid = tr["spans"][s["parent"]]["span_id"] if s["parent"] is not None else None
    attrs = []
    if ids in ("index", "index+original"):
        attrs.append(("logpress.span.index", ("i", index[(trace, s["span_id"])])))
        if parent_sid is not None:
            attrs.append(("logpress.span.parent", ("i", index[(trace, parent_sid)])))
    if ids in ("raw", "index+original"):
        # `raw` puts the span's own id in the record field, which has a column of
        # its own; only the parent has to be an attribute.
        if ids == "index+original":
            attrs.append(("logpress.span.id", ("b", s["span_id"])))
        if parent_sid is not None:
            attrs.append(("logpress.span.parent_id", ("b", parent_sid)))
    attrs.append(("logpress.span.kind", ("i", s["kind"])))
    if s["status"]:
        attrs.append(("logpress.span.status", ("i", s["status"])))
        attrs.append(("logpress.span.status_message", ("s", s["message"])))
    return attrs


def span_row_export(traces, ids="index", order="trace_time"):
    """One row per span: the shipped form, with the id treatment varied."""
    index = renumber(traces)
    rows = {}
    for svc, members in by_service(traces).items():
        built = []
        for tr, _idx, s in members:
            attrs = reserved(tr, s, index, ids) + s["attrs"]
            built.append(
                (
                    s["start"],
                    tr["trace_id"],
                    log_record(
                        s["name"],
                        s["start"],
                        s["end"],
                        17 if s["status"] else 9,
                        attrs,
                        tr["trace_id"],
                        s["span_id"] if ids == "raw" else b"",
                    ),
                    0,
                )
            )
        rows[svc] = ordered(built, order)
    return logs_export(rows)


def event_rows_export(traces, ids="index", order="trace_time"):
    """The enter/exit pair, kept so the number that overturned it stays current."""
    index = renumber(traces)
    rows = {}
    for svc, members in by_service(traces).items():
        built = []
        for tr, _idx, s in members:
            attrs = reserved(tr, s, index, ids)
            enter = [a for a in attrs if a[0] != "logpress.span.status"]
            enter = [a for a in enter if a[0] != "logpress.span.status_message"]
            enter += s["attrs"]
            leave = [a for a in attrs if a[0] in
                     ("logpress.span.index", "logpress.span.status",
                      "logpress.span.status_message")]
            built.append(
                (
                    s["start"],
                    tr["trace_id"],
                    log_record(s["name"] + ":enter", s["start"], s["start"], 9, enter,
                               tr["trace_id"]),
                    0,
                )
            )
            built.append(
                (
                    s["end"],
                    tr["trace_id"],
                    log_record(s["name"] + ":exit", s["end"], s["end"],
                               17 if s["status"] else 9, leave, tr["trace_id"]),
                    1,
                )
            )
        rows[svc] = ordered(built, order)
    return logs_export(rows)


# Driving.

ENV = {
    "LOGPRESS_BLOCK_EVENTS": "65536",
    "LOGPRESS_BLOCK_MAX_AGE_MS": "2000",
    "LOGPRESS_COMPACTION_ENABLED": "false",
    # Where the bytes went, per column role, printed on shutdown. A total alone
    # says which form is cheaper; only this says why.
    "LOGPRESS_BREAKDOWN": "1",
    "LOGPRESS_LOG": "warn",
}


def clean_env(extra=None):
    env = {k: v for k, v in os.environ.items() if not k.startswith("LOGPRESS_")}
    env.update(ENV)
    env.update(extra or {})
    return env


def post(sock_path, path, body):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(180)
    s.connect(sock_path)
    head = (
        f"POST {path} HTTP/1.1\r\nHost: t\r\n"
        f"Content-Type: application/x-protobuf\r\n"
        f"Content-Length: {len(body)}\r\nConnection: close\r\n\r\n"
    ).encode()
    s.sendall(head + body)
    buf = b""
    while b"\r\n\r\n" not in buf:
        chunk = s.recv(65536)
        if not chunk:
            break
        buf += chunk
    s.close()
    status = int(buf.split(b" ")[1])
    if status != 200:
        raise SystemExit(f"{path} returned {status}: {buf[:400]!r}")


def stats(data):
    """`logpress stats --json`, retried.

    The read is against a directory a live agent owns, and a day file being
    replaced underneath the reader shows up as an empty answer rather than an
    error. Retrying is the difference between a measurement and a flake.
    """
    for attempt in range(5):
        out = subprocess.run(
            [BIN, "--data", data, "stats", "--json"],
            capture_output=True,
            text=True,
            env=clean_env(), check=False,
        )
        try:
            return json.loads(out.stdout)
        except json.JSONDecodeError:
            if attempt == 4:
                raise SystemExit(
                    f"stats never answered for {data}: "
                    f"{out.stderr.strip()[:400]}") from None
            time.sleep(0.5)
    return None


def build_store(label, data, path, make_body, traces, batch, expect_events, extra_env=None):
    """Ingest one form into a fresh store and report what it cost."""
    shutil.rmtree(data, ignore_errors=True)
    os.makedirs(data)
    # A unix socket in the system temp dir, not under --work with the
    # store: every byte this file reports is counted in the block after
    # ingest, never on the wire, so a socket on tmpfs cannot move a
    # bytes-per-span figure. `sun_path` is capped at 104 bytes on macOS
    # (108 on Linux), which `--work` plus a key name inside a deep
    # checkout can exceed.
    sock = os.path.join(tempfile.gettempdir(),
                        f"lp-spanform-{os.getpid()}-{os.path.basename(data)}.sock")
    for stale in (sock, sock + ".sdk"):
        if os.path.exists(stale):
            os.unlink(stale)
    log = data + ".stderr"
    agent = subprocess.Popen(
        [BIN, "--data", data, "run", "--socket", sock + ".sdk", "--otlp-listen", "unix:" + sock],
        env=clean_env(extra_env),
        stdout=subprocess.DEVNULL,
        stderr=open(log, "w"),
    )
    for _ in range(600):
        try:
            probe = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            probe.connect(sock)
            probe.close()
            break
        except OSError:
            time.sleep(0.05)
    else:
        agent.kill()
        raise SystemExit("the agent never accepted on its OTLP socket")

    started = time.time()
    last = {}
    try:
        for i in range(0, len(traces), batch):
            post(sock, path, make_body(traces[i : i + batch]))
        ingest_s = time.time() - started

        deadline = time.time() + 900
        while time.time() < deadline:
            last = stats(data)
            if last.get("events", 0) >= expect_events:
                break
            time.sleep(0.25)
        else:
            raise SystemExit(f"{label}: only {last.get('events')} of {expect_events} events sealed")
    finally:
        agent.terminate()
        agent.wait(timeout=120)

    s = stats(data)
    s["columns"] = read_breakdown(log)
    s["fallbacks_reported"] = read_fallbacks(log)
    print(
        f"  {label:<34} {s['events']:>9,} rows  {s['stored_bytes']:>12,} block bytes"
        f"  ({ingest_s:.1f}s)",
        file=sys.stderr,
    )
    return s


def read_fallbacks(log):
    """The last fallback total the agent logged.

    It warns on the first span that keeps its real id and again at each order of
    magnitude, so the real total is at least this and less than ten times it.
    That is all a "did this happen, and roughly how much" question needs; the
    exact rate is measured in Rust, where the counter can be read directly.
    """
    total = 0
    for line in open(log):
        if "kept their original id" in line:
            for word in line.split():
                if word.isdigit():
                    total = max(total, int(word))
    return total


def read_breakdown(log):
    """Stored bytes per column role, from the table the agent prints on exit."""
    cols = {}
    for line in open(log):
        parts = line.split()
        if len(parts) == 5 and parts[3].endswith("x") and parts[4].endswith("%"):
            with contextlib.suppress(ValueError):
                cols[parts[0]] = int(parts[2])
    return dict(sorted(cols.items(), key=lambda kv: -kv[1]))


def report(s, n_spans):
    return {
        "rows": s["events"],
        "blocks": s["blocks"],
        "block_bytes": s["stored_bytes"],
        "on_disk_bytes": s["db_bytes"],
        "templates": s["templates"],
        "block_bytes_per_span": round(s["stored_bytes"] / n_spans, 4),
        "on_disk_bytes_per_span": round(s["db_bytes"] / n_spans, 4),
        "block_bytes_per_row": round(s["stored_bytes"] / s["events"], 4),
        "fallbacks_reported": s["fallbacks_reported"],
        "stored_bytes_by_column": s["columns"],
    }


def bps(measured, key, n_spans):
    return measured[key]["block_bytes_per_span"]


def timestamp_cost(measured, key, n_spans):
    """Block bytes per span spent on the two timestamps a span has."""
    cols = measured[key]["stored_bytes_by_column"]
    return round((cols.get("ts", 0) + cols.get("obs", 0)) / n_spans, 4)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--traces", type=int, default=32768, help="eight spans each")
    ap.add_argument("--batch", type=int, default=256, help="traces per export request")
    ap.add_argument("--out", default=os.path.join(ROOT, "bench", "results", "span-as-events.json"))
    ap.add_argument("--work", default=None,
                    help="where the eight stores go, one per row shape; default "
                         "is bench/out/scratch, which is checked for being a "
                         "real filesystem")
    # All eight arms, 1/128th of the traces, and no result file. Every arm
    # posts to a real agent over OTLP and every arm's row count is
    # asserted below, exercising the receiver, both endpoints and all
    # five span-id settings, everything but the part that makes the bytes
    # mean something: the answer here is a difference in on-disk size
    # down to hundredths of a byte per span, and 256 traces do not fill a
    # block.
    ap.add_argument("--smoke", action="store_true",
                    help="prove the harness still runs; no measurement, no output "
                         "file. Run by scripts/bench-check.py --smoke.")
    a = ap.parse_args()

    if a.smoke:
        a.traces, a.batch = 256, 64

    if not os.path.exists(BIN):
        raise SystemExit(f"{BIN} not found; run cargo build --release first")

    # Eight stores are built under here, never /tmp: the whole answer is
    # a difference between their on-disk sizes, down to hundredths of a
    # byte per span, and on systemd >= 256, Fedora, Arch and any fstab
    # with `tmpfs /tmp`, that is RAM, which would make every
    # `block_bytes_per_span` a measurement of memory. A --work given on
    # the command line gets the same check.
    a.work = a.work or scratch.scratch("span-form")
    scratch.check(a.work)

    traces = corpus(a.traces)
    n_spans = sum(len(t["spans"]) for t in traces)
    print(f"{a.traces:,} traces, {n_spans:,} spans", file=sys.stderr)

    one, two = n_spans, n_spans * 2
    runs = [
        # (key, label, endpoint, body builder, expected rows, extra env)
        ("shipped", "shipped (RECEIVER)", "/v1/traces", trace_export, one, None),
        ("harness_control", "shipped, harness (control)", "/v1/logs",
         lambda t: span_row_export(t), one, None),
        ("raw_ids", "raw span ids", "/v1/logs",
         lambda t: span_row_export(t, ids="raw"), one, None),
        ("originals_kept", "originals kept (RECEIVER)", "/v1/traces", trace_export, one,
         {"LOGPRESS_SPAN_IDS_ORIGINAL": "true"}),
        ("no_ids", "no ids at all", "/v1/logs",
         lambda t: span_row_export(t, ids="none"), one, None),
        ("table_too_small", "table too small (RECEIVER)", "/v1/traces", trace_export, one,
         {"LOGPRESS_SPAN_ID_TRACES": "1"}),
        ("two_rows", "two rows, enter and exit", "/v1/logs",
         lambda t: event_rows_export(t), two, None),
        ("shipped_time_order", "shipped, sorted by time", "/v1/logs",
         lambda t: span_row_export(t, order="time"), one, None),
    ]

    measured = {}
    for key, label, path, make, expect, extra in runs:
        measured[key] = report(
            build_store(
                label, os.path.join(a.work, key), path, make, traces, a.batch, expect, extra
            ),
            n_spans,
        )

    shipped = bps(measured, "shipped", n_spans)
    control = bps(measured, "harness_control", n_spans)
    raw = bps(measured, "raw_ids", n_spans)
    floor = bps(measured, "no_ids", n_spans)
    originals = bps(measured, "originals_kept", n_spans)
    two = bps(measured, "two_rows", n_spans)
    cramped = bps(measured, "table_too_small", n_spans)

    id_cost_now = round(shipped - floor, 4)
    id_cost_before = round(raw - floor, 4)

    host = hostinfo.host()
    result = {
        "question": "What does a span cost, and what does its id cost?",
        "answer": (
            f"A span is {shipped} block bytes, of which the span id and its parent are "
            f"{id_cost_now}. Before renumbering they were {id_cost_before} -- eight random "
            "bytes are neither repeated nor sequential, which is the one thing the column "
            "encodings have no answer to. A counter within the trace is the shape they are "
            f"best at. The two-row enter/exit form is {two}, still dearer than one row, and "
            "still for the same reason: two absolute timestamps in one delta-of-delta stream "
            "against one timestamp and a duration."
        ),
        "date": time.strftime("%Y-%m-%d"),
        # `uname` alone gives sysname, release and arch: no cores, no
        # memory. Ingest seconds are sensitive to core count, and a
        # two-architecture campaign needs to know which machine took a
        # run. hostinfo is the one place that block is built.
        "host": host,
        # Every byte reported here was written under --work, so where that
        # points is part of what the numbers mean.
        "scratch": scratch.describe(),
        # Kept as a string: published result files carry this key, now
        # taken from hostinfo instead of hand-rolled here.
        "machine": host["machine"],
        "method": (
            "Every store is built by the shipped release binary over the shipped OTLP "
            "receiver, from one corpus, with the same block size, compression level and "
            "compaction setting, and every block full. Only the shape of a row varies. The "
            "`raw ids` variant is given the most favourable encoding available to it -- the "
            "span id in the record field, which has a column of its own, and the parent as "
            "raw bytes rather than hex -- because a gate won by handicapping the alternative "
            "has not been won."
        ),
        "corpus": {
            "traces": a.traces,
            "spans": n_spans,
            "spans_per_trace": len(SHAPE),
            "shape": "gateway -> orders-api -> {postgres, redis, payments -> postgres}",
            "concurrency": "two sibling spans overlap in every trace, so the brackets cross",
            "error_rate": 0.02,
            "trace_ids": "16 random bytes, not a counter",
            "batch": a.batch,
            "arrival": "one trace arrives whole, in one request, which is the case the "
            "renumbering table is easiest on -- see `renumbering.fallbacks`",
        },
        "settings": ENV,
        "measured": measured,
        "harness_agreement": {
            "receiver_block_bytes_per_span": shipped,
            "harness_block_bytes_per_span": control,
            "relative_difference": round(abs(control - shipped) / shipped, 6),
            "why": (
                "the harness variants are only comparable if the harness reproduces the "
                "receiver exactly; this is the check that says whether it does"
            ),
        },
        "span_id_cost": {
            "gate": "span id plus parent, under 2 block bytes per span",
            "before_renumbering": id_cost_before,
            "after_renumbering": id_cost_now,
            "reduction": round(1 - id_cost_now / id_cost_before, 4) if id_cost_before else None,
            "met": id_cost_now < 2.0,
            "floor_no_ids_at_all": floor,
            "method": (
                "the difference between a variant and `no ids`, which is the same row with "
                "no span id and no parent -- the only variant here that is not lossless"
            ),
        },
        "originals_flag": {
            "key": "ingest.span_ids_original",
            "default": False,
            "block_bytes_per_span_off": shipped,
            "block_bytes_per_span_on": originals,
            "cost": round(originals - shipped, 4),
            "buys": (
                "finding a span by an id minted somewhere else -- one an application printed "
                "into its own log text. Nothing else: the waterfall, the parent links, "
                "grouping and fingerprinting all work off the trace id and the number, and an "
                "OTLP export derives a valid, stable span id from those two rather than "
                "reading a stored one"
            ),
        },
        "renumbering": {
            "how": (
                "a bounded table from trace id to (arriving span id -> dense index), with a "
                "first-seen queue, an age limit and a bound on total ids. A trace pushed out "
                "of it goes into a pair of bloom filters rotated every ttl, and a span whose "
                "trace is in the filter keeps its real id instead of being renumbered from "
                "zero on top of numbers that already exist"
            ),
            "defaults": {
                "ingest.span_id_traces": 65536,
                "ingest.span_id_ttl_secs": 30,
                "memory_typical": "about 13 MB at eight spans a trace",
                "memory_bound": "about 50 MB, from the backstop on total ids",
                "filters": "two blooms of about 79 KB each",
                "sustained_traces_per_second_before_eviction": round(65536 / 30, 1),
            },
            "fallbacks": {
                "in_this_run": measured["shipped"]["fallbacks_reported"],
                "with_the_table_cut_to_one_trace": measured["table_too_small"][
                    "fallbacks_reported"
                ],
                "cost_when_it_happens": round(cramped - shipped, 4),
                "measured_precisely_by": (
                    "crates/otlp/src/spans.rs::"
                    "a_bound_that_is_too_small_costs_bytes_and_never_correctness, which drives "
                    "160 spans of 20 interleaved traces through a table of 20 (no fallbacks) "
                    "and through a table of 2 (fallbacks, and no number handed out twice). "
                    "This file's figures come from the agent's own log line, which fires on "
                    "the first fallback and at each order of magnitude, so the real total is "
                    "at least the figure shown and less than ten times it"
                ),
                "why_zero_here": (
                    "every trace in this corpus arrives whole in one request and there are "
                    "far fewer live traces than the default bound. A fallback needs a trace "
                    "still arriving after it has been pushed out, which is a function of the "
                    "trace rate against span_id_traces / span_id_ttl_secs"
                ),
            },
            "still_unsafe": (
                "across a restart. The table starts empty, so a trace still arriving is "
                "numbered from zero again on top of numbers already on disk, and nothing can "
                "see that. Bounded by the traces in flight at the moment of a restart"
            ),
        },
        "row_shape": {
            "one_row": shipped,
            "two_rows_enter_and_exit": two,
            "two_rows_cost": round(two / shipped, 4),
            "timestamp_bytes_per_span": {
                "one_row": timestamp_cost(measured, "shipped", n_spans),
                "two_rows": timestamp_cost(measured, "two_rows", n_spans),
            },
            "why_two_rows_lost": (
                "mostly the timestamps. A span row writes its end time as `obs - ts`, a "
                "duration, a small number in a column of its own; two rows write two "
                "absolute timestamps into one delta-of-delta stream where the end time is "
                "both larger and destructive to its neighbours' deltas. The rest is what a "
                "second row costs whatever is on it -- another entry in the attribute "
                "framing, another body, another severity -- and the trace id column is the "
                "one thing that does not change, because its runs are per trace and not per "
                "row. `cost_breakdown` has it column by column."
            ),
            "cost_breakdown_bytes_per_span": {
                "timestamps": round(
                    timestamp_cost(measured, "two_rows", n_spans)
                    - timestamp_cost(measured, "shipped", n_spans),
                    4,
                ),
                "everything_else": round(
                    two
                    - shipped
                    - (
                        timestamp_cost(measured, "two_rows", n_spans)
                        - timestamp_cost(measured, "shipped", n_spans)
                    ),
                    4,
                ),
                "trace_id": round(
                    (
                        measured["two_rows"]["stored_bytes_by_column"].get("traceid", 0)
                        - measured["shipped"]["stored_bytes_by_column"].get("traceid", 0)
                    )
                    / n_spans,
                    4,
                ),
            },
            "and_two_findings_that_pointed_the_same_way": (
                "span names are usually below the miner's token floor, so `name:enter` never "
                "became a template citizen -- the thing the pair was supposed to buy -- and "
                "OpenTelemetry exports a span only once it has finished, so no half-span is "
                "ever received and there is no partial state for two rows to represent"
            ),
            "the_pair_is_now_a_view": (
                "built at read time from the timestamp and the observed time, for a waterfall "
                "or a path fingerprint"
            ),
        },
        "row_order": {
            "grouped_by_trace": shipped,
            "sorted_by_time": bps(measured, "shipped_time_order", n_spans),
            "worth": round(bps(measured, "shipped_time_order", n_spans) - shipped, 4),
            "why": (
                "one request carries many traces and the trace id column is run-length "
                "encoded, so sorting the request by time turns that column from runs into "
                "noise. The traces are still ordered by when they started, which keeps the "
                "block near enough time-ordered for --newest-first"
            ),
        },
        "binary_cost": {
            "where": "bench/results/otlp-binary-cost.json, variant D and `shipped_traces`",
            "trace_message_set_bytes": 18912,
            "whole_traces_receiver_bytes": 146992,
            "percent_of_binary": 1.73,
            "new_packages": 0,
        },
        "kept": {
            "from_span": [
                "trace_id, in the record field",
                "the span's number within its trace, and its parent's, as small integers",
                "name, as the body",
                "start_time_unix_nano as the timestamp, end_time_unix_nano as the observed "
                "time, so the duration is a subtraction and never a stored field",
                "kind, trace_state, flags, dropped_attributes_count, dropped_events_count, "
                "dropped_links_count",
                "every span attribute",
                "status code and status message; an ERROR status also raises the severity to "
                "17 so a failed span answers --min-severity",
            ],
            "from_span_event": ["time, name, attributes, dropped_attributes_count"],
            "from_span_link": [
                "trace_id, span_id, trace_state, flags, attributes, dropped_attributes_count"
            ],
            "checked_by": (
                "crates/otlp/src/spans.rs -- every_span_field_is_kept, "
                "an_exported_span_carries_every_field_it_arrived_with, "
                "an_exported_trace_reimports_to_the_same_tree, and "
                "the_logged_form_replays_to_the_same_export"
            ),
        },
        "dropped": [
            {
                "what": "the arriving span id and parent span id, unless "
                "ingest.span_ids_original is on",
                "why": "replaced by the number, and derived back on export from "
                "(trace id, index) so no OTLP consumer notices. What is lost is starting "
                "from an id minted somewhere else",
            },
            {
                "what": "a producer's own `logpress.`-prefixed attributes, on export only",
                "why": "the prefix is reserved for the reserved fields, and an export cannot "
                "tell the two apart. They are still stored, so the row still answers for them",
            },
            {
                "what": "ResourceSpans.schema_url and ScopeSpans.schema_url",
                "why": "the resource blob has nowhere to put them; the logs path drops the "
                "same two fields and has since it was written",
            },
        ],
    }
    if a.smoke:
        print(f"  smoke OK -- {len(runs)} row shapes, {n_spans:,} spans each, "
              f"every arm's row count as expected")
        return 0
    with open(a.out, "w") as f:
        json.dump(result, f, indent=2)
        f.write("\n")
    print(json.dumps(result["span_id_cost"], indent=2), file=sys.stderr)
    print(f"written to {a.out}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
