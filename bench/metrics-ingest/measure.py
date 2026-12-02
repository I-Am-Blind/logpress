#!/usr/bin/env python3
"""What does an OTLP metric data point cost, once it is actually stored?

READ THIS FIRST. **A time-series database stores a metric point in fewer bytes
than logpress does.** On this repo's own harness, biased toward us,
VictoriaMetrics stored a point in 1.852 bytes and this receiver stores it in
4.955 -- **VictoriaMetrics wins by 2.68x**, and by 1.95x against the best layout
measured here. Nothing in this file closes that gap and nothing measured here
should ever be quoted as if it did.

An earlier version of this header said 46%, from the 2.711 figure in
`bench/metrics-poc`. That crate's own header calls itself a codec ceiling: it
pays none of the write-ahead log, SQLite, block header or filter overhead the
real store pays. Quoting it as a shipped result understated the gap by more
than half. The 1.852 figure is printed beside every number this harness produces,
in the results file and on the terminal, for exactly that reason.

What is being measured is what the third signal costs the store it is joining,
and one design question the receiver actually controls.

THE DESIGN QUESTION. Successive points of one series are the same counter read
at successive moments, which is the premise delta encoding needs. In time-major
order -- every series at t, then every series at t+1 -- those readings are N rows
apart and the delta between neighbours is noise. `crates/otlp/src/metrics.rs`
therefore regroups the points of one export request by series before handing
them over. That does nothing at all when a request carries one point per series,
which is what a periodic exporter sends, and everything when it carries many.
So the arms sweep exactly that: how many scrapes ride in one request.

The last arm sends one series at a time, whole. That is the layout a block
would have if the block builder grouped rows by series at seal time instead of
by template, so the gap between it and the first arm is what such a change
would be worth. The receiver cannot reach it on its own: a periodic exporter's
requests are one instant each, and nothing below the receiver reorders rows.

THE OTHER GATE. Metrics must not cost the log path anything. `--log-gate`
ingests a log-only corpus through two binaries -- this build and a control built
from the same tree with the metrics receiver removed -- and reports the
difference in stored bytes, which must be zero.

CORPORA. Both are the repo's canonical form (`series.jsonl` + `corpus.jsonl`),
so this reads whatever `bench/metrics-corpus/build_corpus.py` and
`bench/metrics-poc/gen_metrics.py` produce and nothing has to agree twice.

  real       a six-hour capture of node_exporter and cadvisor at 15s. Every
             headline number comes from here.
  synthetic  the generated corpus VictoriaMetrics was measured on. Quoted only
             against that VictoriaMetrics number, because comparing our real
             capture to their synthetic one would be comparing two corpora and
             calling it a comparison of two stores.

Run:  python3 bench/metrics-ingest/measure.py --corpus <canonical-dir>
"""

import argparse
import importlib.util
import json
import os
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


scratch = _load("scratch")

# What VictoriaMetrics stored a point in, on this repo's own harness, on the
# synthetic corpus, at commit 1e54dbe. Printed beside every number below.
VICTORIA_METRICS_BYTES_PER_POINT = 1.852
LOGPRESS_POC_BYTES_PER_POINT = 2.711

# ------------------------------------------------------------------ protobuf
#
# Hand-rolled, like the encoders in `crates/agent/tests/`. A bench that encoded
# with the same library the receiver decodes with would be measuring agreement
# rather than the wire format.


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


def double(field, v):
    return tag(field, 1) + struct.pack("<d", v)


def varint(field, v):
    return tag(field, 0) + uvarint(v)


def key_value(k, v):
    """`KeyValue { key = 1, value = 2 }` over `AnyValue { string_value = 1 }`."""
    return ld(1, k.encode()) + ld(2, ld(1, v.encode()))


def number_point(attrs, start_ns, at_ns, value):
    """`NumberDataPoint`: start = 2, time = 3 (fixed64), as_double = 4,
    attributes = 7."""
    out = fixed64(2, start_ns) + fixed64(3, at_ns) + double(4, value)
    for a in attrs:
        out += ld(7, a)
    return out


def metric_message(name, unit, is_counter, points):
    """`Metric`: name = 1, unit = 3, gauge = 5, sum = 7.
    `Sum`: data_points = 1, aggregation_temporality = 2, is_monotonic = 3."""
    body = b"".join(ld(1, p) for p in points)
    if is_counter:
        body += varint(2, 2) + varint(3, 1)  # CUMULATIVE, monotonic
        data = ld(7, body)
    else:
        data = ld(5, body)
    out = ld(1, name.encode())
    if unit:
        out += ld(3, unit.encode())
    return out + data


def resource_metrics(resource_attrs, metrics):
    """`ResourceMetrics`: resource = 1, scope_metrics = 2.
    `ScopeMetrics`: scope = 1, metrics = 2. `Resource`: attributes = 1."""
    res = b"".join(ld(1, a) for a in resource_attrs)
    scope = ld(1, ld(1, b"prometheus")) + b"".join(ld(2, m) for m in metrics)
    return ld(1, res) + ld(2, scope)


def export_request(rms):
    """`ExportMetricsServiceRequest`: resource_metrics = 1."""
    return b"".join(ld(1, r) for r in rms)


# -------------------------------------------------------------------- corpus


class Corpus:
    """The canonical corpus, read exactly as `bench/metrics-poc/src/corpus.rs`
    reads it: arrival order preserved, values from the IEEE-754 bit pattern.

    The decimal `v` field is never parsed. Two different f64 values can print
    identically, and a harness comparing printed forms would report a lossy
    store as lossless.
    """

    def __init__(self, path, ticks=0):
        self.series = self._series(os.path.join(path, "series.jsonl"))
        self.points = self._points(os.path.join(path, "corpus.jsonl"), ticks)

    @staticmethod
    def _series(path):
        out = {}
        with open(path) as f:
            for line in f:
                if line.strip():
                    s = json.loads(line)
                    out[s["sid"]] = s
        return out

    @staticmethod
    def _points(path, ticks):
        pts = []
        seen_ts = set()
        with open(path) as f:
            for line in f:
                if not line.strip():
                    continue
                p = json.loads(line)
                if ticks:
                    seen_ts.add(p["t"])
                    if len(seen_ts) > ticks:
                        break
                pts.append((p["sid"], p["t"], struct.unpack(">d", bytes.fromhex(p["b"][2:]))[0]))
        return pts

    def resource_attrs(self, target):
        return [
            key_value("service.name", target),
            key_value("host.name", "capture-host"),
        ]


class Encoded:
    """One point, encoded once and reused by every arm.

    Encoding once is what makes the arms comparable: they differ only in which
    requests these identical bytes are packed into, never in the points.
    """

    __slots__ = ("target", "name", "unit", "counter", "sid", "t_ms", "body")

    def __init__(self, target, name, unit, counter, sid, t_ms, body):
        self.target = target
        self.name = name
        self.unit = unit
        self.counter = counter
        self.sid = sid
        self.t_ms = t_ms
        self.body = body


def encoded_points(corpus):
    starts = {}
    for sid, t_ms, _ in corpus.points:
        if sid not in starts:
            starts[sid] = t_ms
    attrs = {
        sid: [key_value(k, v) for k, v in sorted(s.get("labels", {}).items())]
        for sid, s in corpus.series.items()
    }
    out = []
    for sid, t_ms, value in corpus.points:
        s = corpus.series[sid]
        out.append(
            Encoded(
                s.get("target", "synthetic"),
                s["name"],
                s.get("unit", ""),
                s.get("k") == "c",
                sid,
                t_ms,
                number_point(attrs[sid], starts[sid] * 1_000_000, t_ms * 1_000_000, value),
            )
        )
    return out


# How large a request this harness will build.
#
# Well under the receiver's 16 MiB, and the reason is worth recording. The
# receiver logs a metrics export to its write-ahead log as the *converted
# events*, and a row is several times the size of the compact `NumberDataPoint`
# it came from -- every reserved key is a full string on every record, where in
# a block the key dictionary stores it once. So the real ceiling on a metrics
# request is 16 MiB divided by that inflation, and `ceiling()` below measures
# where it actually falls rather than guessing.
MAX_REQUEST_BYTES = 1 << 20


def scrapes(points):
    """The arrival stream, split back into the scrapes it came from.

    A scrape is a run of points sharing one timestamp, which is what the
    capture recorded: every sample of one pass carries that pass's clock.
    """
    out = []
    at = None
    for p in points:
        if p.t_ms != at:
            at = p.t_ms
            out.append([])
        out[-1].append(p)
    return out


def requests_by_tick(points, scrapes_per_request):
    """Time-major batches: whole scrapes, in arrival order.

    What a periodic exporter and a batching collector both produce. At one
    scrape per request it is one point per series, which is the case the
    receiver's regrouping cannot improve.
    """
    ticks = scrapes(points)
    out = []
    for i in range(0, len(ticks), scrapes_per_request):
        batch = [p for tick in ticks[i : i + scrapes_per_request] for p in tick]
        out.extend(pack(batch, keep_series_whole=False))
    return out


def requests_by_series(points):
    """Series-major: one series' whole history, then the next.

    The layout a block would have if rows were grouped by series at seal time.
    Legal OTLP -- a `Metric` carries a repeated `data_points` and nothing says
    they are one instant -- but not what any exporter sends.
    """
    by_series = {}
    for p in points:
        by_series.setdefault(p.sid, []).append(p)
    flat = [p for sid in sorted(by_series) for p in by_series[sid]]
    return pack(flat, keep_series_whole=True)


def pack(points, keep_series_whole):
    """Points into requests, in the order given, under the size ceiling.

    `keep_series_whole` stops the ceiling from cutting a series in half, which
    would put its two halves in different blocks and measure a layout nobody
    asked for.
    """
    out = []
    batch, size, prev_sid = [], 0, None
    for p in points:
        n = len(p.body) + 6
        may_cut = not keep_series_whole or p.sid != prev_sid
        if size + n > MAX_REQUEST_BYTES and batch and may_cut:
            out.append(build(batch))
            batch, size = [], 0
        batch.append(p)
        size += n
        prev_sid = p.sid
    if batch:
        out.append(build(batch))
    return out


def build(batch):
    """One request, its points grouped the way OTLP nests them.

    Grouping is by `(target, metric name)` and preserves the order the points
    were given in, so a series-major batch stays series-major inside
    `data_points` and a time-major one stays time-major.
    """
    by_target = {}
    for p in batch:
        by_target.setdefault(p.target, {}).setdefault((p.name, p.unit, p.counter), []).append(
            p.body
        )
    rms = []
    for target, metrics in by_target.items():
        rms.append(
            resource_metrics(
                RESOURCE_ATTRS[target],
                [metric_message(n, u, c, pts) for (n, u, c), pts in metrics.items()],
            )
        )
    return export_request(rms)


RESOURCE_ATTRS = {}
LAST_CEILING = {}


# ------------------------------------------------------------------- driving

ENV = {
    "LOGPRESS_BLOCK_EVENTS": "262144",
    # Blocks seal on count, never on age. With an age limit the number of
    # blocks -- and so the stored bytes -- would depend on how fast this
    # harness happened to push, which is not a property of the layout being
    # measured.
    "LOGPRESS_BLOCK_MAX_AGE_MS": "86400000",
    "LOGPRESS_COMPACTION_ENABLED": "false",
    # Where the bytes went, per column role, printed on shutdown. A total alone
    # says which layout is cheaper; only this says why.
    "LOGPRESS_BREAKDOWN": "1",
    "LOGPRESS_LOG": "warn",
}


def clean_env(extra=None):
    env = {k: v for k, v in os.environ.items() if not k.startswith("LOGPRESS_")}
    env.update(ENV)
    env.update(extra or {})
    return env


def post(sock_path, path, body, content_type="application/x-protobuf"):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(300)
    s.connect(sock_path)
    head = (
        f"POST {path} HTTP/1.1\r\nHost: t\r\nContent-Type: {content_type}\r\n"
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


def stats(data, binary=BIN):
    for attempt in range(5):
        out = subprocess.run(
            [binary, "--data", data, "stats", "--json"],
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


def read_breakdown(log):
    """Stored bytes per column role, from the table the agent prints on exit."""
    cols = {}
    with open(log) as f:
        for line in f:
            parts = line.split()
            if len(parts) == 5 and parts[3].endswith("x") and parts[4].endswith("%"):
                with contextlib.suppress(ValueError):
                    cols[parts[0]] = int(parts[2])
    return dict(sorted(cols.items(), key=lambda kv: -kv[1]))


def ingest(label, data, path, bodies, expect_rows, binary=BIN, content_type="application/x-protobuf"):
    """Push one arm's requests into a fresh store and report what it cost."""
    shutil.rmtree(data, ignore_errors=True)
    os.makedirs(data)
    # The system temp dir, and deliberately not the scratch directory the
    # store above goes in. portability-ok: the requests really do cross this
    # socket, but a socket file holds no bytes -- the transfer is kernel memory
    # whatever filesystem the name sits on -- so /tmp being tmpfs cannot move
    # the ingest seconds or the stored size, which the store's own filesystem
    # decides. The name is the part that matters: `sun_path` takes 104 bytes on
    # macOS, this one carries a layout label, and ".sdk" adds four more below.
    sock = os.path.join(tempfile.gettempdir(),
                        f"lp-mi-{os.getpid()}-{os.path.basename(data)}.sock")
    for stale in (sock, sock + ".sdk"):
        if os.path.exists(stale):
            os.unlink(stale)
    log = data + ".stderr"
    agent = subprocess.Popen(
        [binary, "--data", data, "run", "--socket", sock + ".sdk", "--otlp-listen", "unix:" + sock],
        env=clean_env(),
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
    try:
        for body in bodies:
            post(sock, path, body, content_type)
        ingest_s = time.time() - started
    finally:
        # A 200 means fsynced and applied, so everything posted is in the open
        # block by now; shutdown seals it. Waiting for a count instead would be
        # waiting for an age limit that is deliberately not set.
        agent.terminate()
        agent.wait(timeout=300)

    s = stats(data, binary)
    if expect_rows and s["events"] != expect_rows:
        raise SystemExit(f"{label}: stored {s['events']} rows, expected {expect_rows}")
    s["columns"] = read_breakdown(log)
    s["ingest_seconds"] = round(ingest_s, 1)
    s["requests"] = len(bodies)
    s["wire_bytes"] = sum(len(b) for b in bodies)
    print(
        f"  {label:<38} {s['events']:>10,} rows  {s['stored_bytes']:>12,} block bytes"
        f"  {s['stored_bytes'] / max(s['events'], 1):>7.4f} B/point  ({ingest_s:.0f}s)",
        file=sys.stderr,
    )
    return s


def report(s, n_points):
    return {
        "rows": s["events"],
        "blocks": s["blocks"],
        "requests": s["requests"],
        "wire_bytes": s["wire_bytes"],
        "block_bytes": s["stored_bytes"],
        "on_disk_bytes": s["db_bytes"],
        "templates": s["templates"],
        "block_bytes_per_point": round(s["stored_bytes"] / max(n_points, 1), 4),
        "on_disk_bytes_per_point": round(s["db_bytes"] / max(n_points, 1), 4),
        "victoriametrics_bytes_per_point": VICTORIA_METRICS_BYTES_PER_POINT,
        "ingest_seconds": s["ingest_seconds"],
        "stored_bytes_by_column": s["columns"],
    }


def ceiling(tmp, points):
    """The largest metrics request this receiver accepts, measured.

    Bisects on the number of data points in one request. Worth measuring rather
    than assuming: the documented limit is 16 MiB of request, and what is
    actually enforced is 16 MiB of the *events* the request becomes.
    """
    data = os.path.join(tmp, "ceiling")
    shutil.rmtree(data, ignore_errors=True)
    os.makedirs(data)
    # The system temp dir, for the reasons `ingest` gives above.
    # portability-ok: what this bisection finds is the size the receiver
    # refuses, and no filesystem has an opinion about that.
    sock = os.path.join(tempfile.gettempdir(),
                        f"lp-mi-ceiling-{os.getpid()}.sock")
    for stale in (sock, sock + ".sdk"):
        if os.path.exists(stale):
            os.unlink(stale)
    agent = subprocess.Popen(
        [BIN, "--data", data, "run", "--socket", sock + ".sdk", "--otlp-listen", "unix:" + sock],
        env=clean_env(),
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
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

    def accepted(n):
        body = build(points[:n])
        try:
            post(sock, "/v1/metrics", body)
            return True, len(body)
        except SystemExit as e:
            if "413" not in str(e):
                raise
            return False, len(body)
        except (BrokenPipeError, ConnectionResetError):
            # The receiver refuses an over-length body from the head alone and
            # closes, so the write never completes. Still a refusal.
            return False, len(body)

    # The wire limit is 16 MiB whatever the conversion does, so the search
    # starts below it: what is being found is where the *conversion* bites.
    # `i` is read after the loop, as the upper bound of the bisection below --
    # which is why it cannot become `_`. Ruff's B007 looks only inside the loop
    # body and called it unused; taking that at face value turned it into an
    # undefined name, and F821 in the same run is what caught it.
    wire_cap = 0
    i = 0
    for i, p in enumerate(points):
        wire_cap += len(p.body) + 6
        if wire_cap > (15 << 20):
            break
    try:
        lo, hi = 1, i
        ok_bytes = 0
        while lo < hi:
            mid = (lo + hi + 1) // 2
            good, n_bytes = accepted(mid)
            if good:
                lo, ok_bytes = mid, n_bytes
            else:
                hi = mid - 1
        return {
            "largest_accepted_points": lo,
            "largest_accepted_request_bytes": ok_bytes,
            "documented_limit_bytes": 16 << 20,
            "wal_inflation": round((16 << 20) / max(ok_bytes, 1), 2),
            "otel_default_max_export_batch": 8192,
        }
    finally:
        agent.terminate()
        agent.wait(timeout=120)


# ------------------------------------------------------ the log-storage gate


def otlp_stream(path, max_bytes):
    """Frames from a `.otlpstream` file: a 4-byte big-endian length, then an
    `ExportLogsServiceRequest`. The corpus30 generator's format, read here
    rather than regenerated."""
    out, total = [], 0
    with open(path, "rb") as f:
        while True:
            head = f.read(4)
            if len(head) < 4:
                return out
            n = struct.unpack(">I", head)[0]
            body = f.read(n)
            if len(body) < n:
                return out
            out.append(body)
            total += n
            if max_bytes and total >= max_bytes:
                return out


def log_gate(control_bin, stream, tmp, max_bytes):
    """A log-only corpus through both binaries. The delta must be zero.

    Over `/v1/logs` rather than `ingest-file` on purpose: the OTLP logs decode
    is the path the metrics work actually edited, so it is the path that has to
    be shown unchanged. `ingest-file` never reaches it.
    """
    frames = otlp_stream(stream, max_bytes)
    rows = None
    arms = {}
    for label, binary in (("control", control_bin), ("with metrics", BIN)):
        s = ingest(
            f"log corpus, {label}",
            os.path.join(tmp, "loggate-" + label.replace(" ", "-")),
            "/v1/logs",
            frames,
            0,
            binary=binary,
        )
        if rows is None:
            rows = s["events"]
        arms[label] = s
    a, b = arms["control"], arms["with metrics"]
    if a["events"] != b["events"]:
        raise SystemExit(f"the two arms stored different row counts: {a['events']} vs {b['events']}")
    return {
        "corpus": os.path.relpath(stream, ROOT),
        "requests": len(frames),
        "rows": a["events"],
        "control_block_bytes": a["stored_bytes"],
        "with_metrics_block_bytes": b["stored_bytes"],
        "delta_bytes": b["stored_bytes"] - a["stored_bytes"],
        "control_on_disk_bytes": a["db_bytes"],
        "with_metrics_on_disk_bytes": b["db_bytes"],
        "on_disk_delta_bytes": b["db_bytes"] - a["db_bytes"],
        "control_templates": a["templates"],
        "with_metrics_templates": b["templates"],
    }


# --------------------------------------------------------------------- main


def arms_for(points, layouts):
    for label, kind, n in layouts:
        if kind == "tick":
            yield label, requests_by_tick(points, n)
        else:
            yield label, requests_by_series(points)


LAYOUTS = [
    ("1 scrape per request", "tick", 1),
    ("8 scrapes per request", "tick", 8),
    ("32 scrapes per request", "tick", 32),
    ("series-major, whole corpus", "series", 0),
]


def measure_corpus(name, path, tmp, ticks, layouts):
    corpus = Corpus(path, ticks)
    RESOURCE_ATTRS.clear()
    for s in corpus.series.values():
        target = s.get("target", "synthetic")
        RESOURCE_ATTRS.setdefault(target, corpus.resource_attrs(target))
    points = encoded_points(corpus)
    n = len(points)
    print(f"\n{name}: {n:,} points over {len(corpus.series):,} series", file=sys.stderr)
    if name == "real":
        global LAST_CEILING
        LAST_CEILING = ceiling(tmp, points)
        print(
            f"  request ceiling: {LAST_CEILING['largest_accepted_points']:,} points "
            f"({LAST_CEILING['largest_accepted_request_bytes']:,} wire bytes), "
            f"{LAST_CEILING['wal_inflation']}x inflation into the write-ahead log",
            file=sys.stderr,
        )
    out = {
        "corpus": os.path.relpath(path, ROOT),
        "points": n,
        "series": len(corpus.series),
        "layouts": {},
    }
    for label, bodies in arms_for(points, layouts):
        data = os.path.join(tmp, f"{name}-{label}".replace(" ", "-").replace(",", ""))
        s = ingest(label, data, "/v1/metrics", bodies, n)
        out["layouts"][label] = report(s, n)
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--corpus", required=True, help="canonical dir for the real capture")
    ap.add_argument("--synthetic", help="canonical dir for the generated corpus")
    ap.add_argument("--ticks", type=int, default=0, help="stop after N scrapes; 0 means all")
    ap.add_argument("--tmp", default=None,
                    help="where every store measured here is built; default "
                         "is bench/out/scratch, which is checked for being a "
                         "real filesystem")
    ap.add_argument("--bin", help="override the binary under measurement")
    ap.add_argument(
        "--control-bin",
        help="a build of this tree with the metrics receiver removed. It MUST come from "
        "the same snapshot as --bin: three agents were editing this tree while this was "
        "measured, and a control built minutes earlier reported a 66,898-byte log-storage "
        "regression that was somebody else's mining change, not this one.",
    )
    ap.add_argument("--log-stream", help="a .otlpstream log corpus for the log-storage gate")
    ap.add_argument("--log-bytes", type=int, default=90 << 20)
    ap.add_argument("--out", default=os.path.join(ROOT, "bench/results/metrics-ingest.json"))
    args = ap.parse_args()

    if args.bin:
        global BIN
        BIN = args.bin

    # Every store this file reports on lives under here: each layout, the
    # ceiling bisection, and both arms of the log gate. The headline is bytes
    # per point read off `db_bytes`, and the old default was
    # /tmp/lp-metrics-ingest -- RAM on systemd >= 256 and anywhere with
    # `tmpfs /tmp` in fstab. The number against VictoriaMetrics would then be
    # the size of a store that never reached a disk, and the log gate would
    # decide a zero-delta claim on memory. A --tmp given on the command line
    # gets the same check.
    args.tmp = args.tmp or scratch.scratch("metrics-ingest")
    scratch.check(args.tmp)
    os.makedirs(args.tmp, exist_ok=True)
    measured = {"real": measure_corpus("real", args.corpus, args.tmp, args.ticks, LAYOUTS)}
    measured["request_ceiling"] = LAST_CEILING
    if args.synthetic:
        measured["synthetic"] = measure_corpus(
            "synthetic", args.synthetic, args.tmp, args.ticks, LAYOUTS[:1] + LAYOUTS[-1:]
        )
    if args.control_bin and args.log_stream:
        measured["log_storage_gate"] = log_gate(
            args.control_bin, args.log_stream, args.tmp, args.log_bytes
        )

    with open(args.out, "w") as f:
        json.dump(measured, f, indent=2)
    print(f"\nwrote {args.out}", file=sys.stderr)
    print(
        f"VictoriaMetrics, same repo's harness, synthetic corpus: "
        f"{VICTORIA_METRICS_BYTES_PER_POINT} B/point. It wins.",
        file=sys.stderr,
    )


if __name__ == "__main__":
    main()
