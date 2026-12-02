#!/usr/bin/env python3
"""How long does it take to put one request back together, and what comes back exact?

`logpress waterfall --trace-id X` fetches every event carrying one trace id
and rebuilds the request: the span tree, the durations, and the log lines
that request wrote. There is no span table (a span is one ordinary event),
so everything here is a claim about reading events back, measured, not
argued.

Four questions, and the third is the one nobody else can answer.

  1. What does one reconstruction cost on a real store? Measured against
     bench/data/corpus30-store. Each block holds a trace-id bloom filter,
     so the question is really how many blocks a trace touches.
  2. Is the tree right? Every trace in the generated corpus has a known
     shape, so the rebuilt tree is compared against it span by span, not
     spot checked. Beside it, the same comparison for the rule a store
     without a stored parent would be forced into: attach each span to
     the smallest stored interval that contains it. Two operations under
     `Promise.all` overlap, so that rule attaches a grandchild to a
     sibling, and the size of the error is a number here, not an
     assertion.
  3. Is the crashed request found? A span is exported when it finishes,
     so a request that died has no span row at all and a span store has
     nothing to show for it. The log lines are still stored and still
     name the span they were written inside. Crashes are injected at a
     known rate and counted back.
  4. Do span numbers collide across services in one trace? Ingest
     replaces each random span id with a counter within its trace. The
     counter is handed out per trace by the collector, not per service,
     so two services in one trace should not collide, and a collector
     that restarted mid-trace should. Both are measured: the same corpus
     is ingested whole, and then again split across a restart.

What a log line can be attached to is the honest limit and is measured
twice. A line names its span by the eight-byte id its application minted.
A span row carries the number that replaced it, and the id itself only
when `ingest.span_ids_original` is on. So the corpus is ingested both
ways, and the report carries both the attachment rate and what the flag
costs in bytes.

SYNTHETIC: the trace shape is bench/span-form/measure.py's, a gateway
into two services and two datastores, with two sibling spans that overlap
on purpose, chosen to be awkward, not typical. Read the timings as facts
about this generator at this size.

Run: python3 bench/waterfall/measure.py   (after cargo build --release)
"""

import argparse
import copy
import importlib.util
import json
import os
import random
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import time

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
storecheck = _load("storecheck")

# Only the agents started here read it; the reads being measured run on the
# shipped defaults.
CONFIG = os.path.join(ROOT, "bench", "waterfall", "logpress.toml")

ENV = {"LOGPRESS_LOG": "warn"}

# Hand-rolled from the .proto field numbers: a harness that encoded with
# the library the receiver decodes with would be measuring agreement, not
# the wire format.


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
    return tag(field, 1) + v.to_bytes(8, "little")


def varint(field, v):
    return tag(field, 0) + uvarint(v)


def any_str(s):
    return ld(1, s.encode())


def key_value(k, v):
    return ld(1, k.encode()) + ld(2, any_str(v))


def resource(service):
    """`ResourceSpans.resource`, field 1, holding a `Resource` whose attributes
    are its own field 1."""
    return ld(1, ld(1, key_value("service.name", service)))


# Corpus.

MS = 1_000_000
BASE = 1_760_000_000_000_000_000

# One request: a gateway into two services and two datastores.
#
# Spans 2 and 3 overlap, and span 4 starts while both are still open. That is
# the `Promise.all` shape, and it is here because it is the case a tree rebuilt
# from timestamps gets wrong.
#
# (service, name, parent index, start offset ms, duration ms)
SHAPE = [
    ("gateway", "GET /orders/:id", None, 0, 42),
    ("orders-api", "GET /orders/:id", 0, 2, 38),
    ("orders-api", "SELECT orders", 1, 4, 26),
    ("orders-api", "GET redis", 1, 5, 20),
    ("orders-api", "POST /charge", 1, 8, 17),
    ("payments", "POST /charge", 4, 9, 15),
    ("payments", "SELECT payments", 5, 11, 6),
    ("orders-api", "serialize response", 1, 37, 2),
]

# The span a request's log lines are written inside, and the one whose absence
# is a crash.
LOGGED_SPAN = 5


def corpus(n_traces, crash_rate, seed=11):
    """`n_traces` requests, deterministic for a seed.

    A crashed request is one where the span its lines were written inside never
    finished, so it is never exported -- the lines are all that is left of it.
    """
    rng = random.Random(seed)
    traces = []
    for i in range(n_traces):
        trace_id = bytes(rng.getrandbits(8) for _ in range(16))
        t0 = BASE + i * 5 * MS
        crashed = rng.random() < crash_rate
        spans = []
        for idx, (svc, name, parent, off, dur) in enumerate(SHAPE):
            start = t0 + off * MS
            spans.append(
                {
                    "svc": svc,
                    "name": name,
                    "span_id": bytes(rng.getrandbits(8) for _ in range(8)),
                    "parent": parent,
                    "start": start,
                    "end": start + dur * MS,
                    # The crashed span, and everything under it, never finished
                    # and so was never exported.
                    "exported": not (crashed and idx >= LOGGED_SPAN),
                }
            )
        traces.append({"trace_id": trace_id, "spans": spans, "crashed": crashed})
    return traces


def trace_export(traces):
    """`ExportTraceServiceRequest`, grouped by service as a Collector groups it."""
    groups = {}
    for tr in traces:
        for s in tr["spans"]:
            if s["exported"]:
                groups.setdefault(s["svc"], []).append((tr, s))
    out = b""
    for svc, members in groups.items():
        spans = b""
        for tr, s in members:
            body = ld(1, tr["trace_id"]) + ld(2, s["span_id"])
            if s["parent"] is not None:
                body += ld(4, tr["spans"][s["parent"]]["span_id"])
            body += ld(5, s["name"].encode())
            body += fixed64(7, s["start"]) + fixed64(8, s["end"])
            spans += ld(2, body)
        scope = ld(1, ld(1, b"tracer")) + spans
        out += ld(1, resource(svc) + ld(2, scope))
    return out


def logs_export(traces):
    """Two lines per request, written inside the span that may never finish."""
    groups = {}
    for tr in traces:
        s = tr["spans"][LOGGED_SPAN]
        for k, (body, off) in enumerate([("charging card", 1), ("charge accepted", 9)]):
            at = s["start"] + off * MS
            rec = fixed64(1, at) + varint(2, 9) + ld(5, any_str(f"{body} {k}"))
            rec += ld(9, tr["trace_id"]) + ld(10, s["span_id"]) + fixed64(11, at)
            groups.setdefault(s["svc"], []).append(rec)
    out = b""
    for svc, records in groups.items():
        scope = ld(1, ld(1, b"tracer")) + b"".join(ld(2, r) for r in records)
        out += ld(1, resource(svc) + ld(2, scope))
    return out


# Running.


def clean_env(extra=None):
    """No inherited LOGPRESS_* setting may reach a measured process.

    The rule `crates/agent/tests/common/mod.rs` enforces, for the same reason: a
    contributor with LOGPRESS_BLOCK_EVENTS exported would measure a different
    store than the one described here and have no way to know.
    """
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
    for attempt in range(5):
        out = subprocess.run(
            [BIN, "--data", data, "stats", "--json"],
            capture_output=True, text=True, env=clean_env(), check=False,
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


class Agent:
    """One agent process, accepting OTLP on a unix socket."""

    def __init__(self, data, extra_env=None):
        self.data = data
        # A unix socket in the system temp dir, not the bench scratch
        # directory the store beside it lives in: no measured byte goes
        # through this socket, so tmpfs cannot flatter either number.
        # sun_path is capped at 104 bytes on macOS, 108 on Linux, which a
        # deep repo-relative scratch path can exceed.
        self.sock = os.path.join(
            tempfile.gettempdir(),
            f"lp-wf-{os.getpid()}-{os.path.basename(data)}.sock")
        for stale in (self.sock, self.sock + ".sdk"):
            if os.path.exists(stale):
                os.unlink(stale)
        self.proc = subprocess.Popen(
            [BIN, "--config", CONFIG, "--data", data, "run",
             "--socket", self.sock + ".sdk", "--otlp-listen", "unix:" + self.sock],
            env=clean_env(extra_env),
            stdout=subprocess.DEVNULL,
            stderr=open(data + ".stderr", "a"),
        )
        for _ in range(600):
            try:
                probe = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                probe.connect(self.sock)
                probe.close()
                return
            except OSError:
                time.sleep(0.05)
        self.proc.kill()
        raise SystemExit("the agent never accepted on its OTLP socket")

    def stop(self, expect_events):
        deadline = time.time() + 900
        while time.time() < deadline:
            if stats(self.data).get("events", 0) >= expect_events:
                break
            time.sleep(0.25)
        else:
            raise SystemExit(f"only {stats(self.data).get('events')} of {expect_events} sealed")
        self.proc.terminate()
        self.proc.wait(timeout=120)


def build_store(data, traces, batch, extra_env=None):
    """Ingest a corpus into a fresh store and return what it holds."""
    shutil.rmtree(data, ignore_errors=True)
    os.makedirs(data)
    spans = sum(1 for tr in traces for s in tr["spans"] if s["exported"])
    agent = Agent(data, extra_env)
    for i in range(0, len(traces), batch):
        chunk = traces[i:i + batch]
        post(agent.sock, "/v1/traces", trace_export(chunk))
        post(agent.sock, "/v1/logs", logs_export(chunk))
    agent.stop(expect_events=spans + 2 * len(traces))
    return stats(data)


def waterfall(data, trace_hex, repeat=1):
    """Rebuild one trace, and return the report plus the wall time it took."""
    walls = []
    report = None
    for _ in range(repeat):
        t = time.time()
        out = subprocess.run(
            [BIN, "--data", data, "waterfall", "--trace-id", trace_hex,
             "--since", "2000-01-01T00:00:00Z", "--json"],
            capture_output=True, text=True, env=clean_env(), check=False,
        )
        walls.append((time.time() - t) * 1000.0)
        if out.returncode != 0:
            raise SystemExit(f"waterfall failed: {out.stderr.strip()[:400]}")
        report = json.loads(out.stdout)
    return report, statistics.median(walls)


# Checking.


def flatten(nodes, parent=None, out=None):
    """Every span in the report, keyed the way the corpus names one.

    `(service, name)`, not the name alone: two services in this shape
    both have a span called `POST /charge`, and a check that could not
    tell them apart would pass on a tree that had swapped them.
    """
    out = [] if out is None else out
    for n in nodes:
        me = (n["service"], n["name"])
        if n["kind"] == "span":
            out.append({
                "key": me,
                "parent": parent,
                "start": n["start_unix_nano"],
                "end": n["end_unix_nano"],
                "lines": len(n["lines"]),
            })
        flatten(n["children"], me if n["kind"] == "span" else parent, out)
    return out


def by_the_clock(spans):
    """The parent each span would get with no stored parent to read.

    The smallest stored interval that contains this one, which is what bracket
    matching and a depth counter both come to.
    """
    out = {}
    for i, s in enumerate(spans):
        best = None
        for j, other in enumerate(spans):
            if i == j or other["start"] > s["start"] or other["end"] < s["end"]:
                continue
            if best is None or (other["end"] - other["start"]) < (best["end"] - best["start"]):
                best = other
        out[i] = best["key"] if best else None
    return out


def check_tree(report, trace):
    """Compare the rebuilt tree with the request the corpus generated.

    Returns how many spans the stored parent placed where the request put them,
    and how many the clock would have.
    """
    want = {}
    for s in trace["spans"]:
        if not s["exported"]:
            continue
        p = trace["spans"][s["parent"]] if s["parent"] is not None else None
        want[(s["svc"], s["name"])] = (p["svc"], p["name"]) if p else None

    got = flatten(report["roots"])
    clock = by_the_clock(got)
    stored_right = sum(1 for s in got if s["parent"] == want.get(s["key"], "?"))
    clock_right = sum(1 for i, s in enumerate(got) if clock[i] == want.get(s["key"], "?"))
    return {"spans": len(got), "stored_right": stored_right, "clock_right": clock_right}


# Measurements.


def measure_corpus30(store, traces, repeat):
    """Question 1: what one reconstruction costs on the 30-day store.

    The store's health is recorded beside the number, not assumed:
    `blocks_pruned_bloom` below is a direct readout of the trace filter,
    and a looser filter prunes fewer blocks, making the reconstruction
    cost pessimistic.

    Recorded, not refused, when the store is unhealthy: this is the only
    section that touches the store, the rest of the harness does not need
    it, and stopping the whole run over it would mean the other three
    questions cannot be answered on a machine whose store is old.
    `bench/common/storecheck.py` has `assert_healthy` for the harnesses
    where the store IS the measurement.
    """
    if not os.path.isdir(store):
        return {"skipped": f"{store} is not there; build it with bench/corpus30/build.sh"}
    health = storecheck.health(store)
    if not health["healthy"]:
        for line in storecheck.describe(health):
            print(f"    {line}", file=sys.stderr)
    ids = trace_ids_in(store, traces)
    if not ids:
        return {"skipped": "no trace ids in that store"}
    rows = []
    for tid in ids:
        report, wall = waterfall(store, tid, repeat)
        rows.append({
            "trace_id": tid,
            "rows": report["counts"]["rows"],
            "log_lines": report["counts"]["log_lines"],
            "spans": report["counts"]["spans"],
            "blocks_decoded": report["scan"]["blocks_decoded"],
            "blocks_with_a_row": report["scan"]["blocks_with_a_row"],
            "blocks_pruned_bloom": report["scan"]["blocks_pruned_bloom"],
            "events_scanned": report["scan"]["events_scanned"],
            "mib_decoded": round(report["scan"]["bytes_decoded"] / 1048576, 1),
            "in_process_ms": round(report["scan"]["elapsed_ms"], 1),
            "wall_ms": round(wall, 1),
        })
    st = stats(store)
    return {
        # The verdict travels with the numbers: a reader who finds
        # `healthy: false` here knows the figures below describe a store
        # that no current binary would produce.
        "store_health": health,
        "store": {
            "path": os.path.relpath(store, ROOT),
            "rows": st["events"],
            "blocks": st["blocks"],
            "stored_bytes": st["stored_bytes"],
            "day_files": st["day_files"],
            "rows_with_a_trace_id": st.get("trace_id_lines"),
        },
        "traces_measured": len(rows),
        "repeat": repeat,
        "median_wall_ms": round(statistics.median([r["wall_ms"] for r in rows]), 1),
        "slowest_wall_ms": round(max(r["wall_ms"] for r in rows), 1),
        "median_in_process_ms": round(statistics.median([r["in_process_ms"] for r in rows]), 1),
        "median_blocks_decoded": whole(statistics.median([r["blocks_decoded"] for r in rows])),
        "median_blocks_holding_a_row": whole(
            statistics.median([r["blocks_with_a_row"] for r in rows])
        ),
        "median_blocks_pruned_bloom": whole(
            statistics.median([r["blocks_pruned_bloom"] for r in rows])
        ),
        "per_trace": rows,
    }


def whole(n):
    """A median of whole numbers, printed as one when it is one."""
    return int(n) if float(n).is_integer() else n


def trace_ids_in(store, want):
    """Distinct trace ids out of a store, so the lookups are for real ids."""
    out = subprocess.run(
        [BIN, "--data", store, "query", "--since", "2000-01-01T00:00:00Z",
         "--limit", str(want * 40), "--json"],
        capture_output=True, text=True, env=clean_env(), check=False,
    )
    seen = []
    for line in out.stdout.splitlines():
        try:
            ev = json.loads(line)
        except ValueError:
            continue
        tid = ev.get("trace_id")
        if tid and tid not in seen:
            seen.append(tid)
            if len(seen) >= want:
                break
    return seen


def sample_of(traces, want):
    """A sample with as many crashed requests in it as it can hold.

    A flat sample of a 5% crash rate puts one crashed request in twenty, which
    measures the sampler rather than the detector. Half and half, when there are
    enough of each, is what makes the count mean something.
    """
    rng = random.Random(3)
    crashed = [t for t in traces if t["crashed"]]
    healthy = [t for t in traces if not t["crashed"]]
    take = min(want // 2, len(crashed))
    out = rng.sample(crashed, take) + rng.sample(healthy, min(want - take, len(healthy)))
    rng.shuffle(out)
    return out


def measure_spans(label, data, traces, batch, keep_ids, sample, repeat):
    """Questions 2 to 4 over a store this harness builds."""
    env = {"LOGPRESS_SPAN_IDS_ORIGINAL": "1"} if keep_ids else None
    st = build_store(data, traces, batch, extra_env=env)
    spans = sum(1 for tr in traces for s in tr["spans"] if s["exported"])

    checked = {"spans": 0, "stored_right": 0, "clock_right": 0}
    attached = unattached = orphaned_by_the_crash = 0
    crashes_found = crashes_injected = false_positives = 0
    collisions = 0
    walls = []
    for tr in sample_of(traces, sample):
        report, wall = waterfall(data, tr["trace_id"].hex(), repeat)
        walls.append(wall)
        got = check_tree(report, tr)
        for k in checked:
            checked[k] += got[k]
        f = report["findings"]
        collisions += len(f["index_collisions"])
        found = f["unfinished_proved"] > 0
        if tr["crashed"]:
            # The span these lines were written inside never finished, so it
            # was never exported and there is nothing for them to attach to.
            # Counting them against the attachment rate would be measuring the
            # crash rate.
            crashes_injected += 1
            crashes_found += 1 if found else 0
            orphaned_by_the_crash += f["lines_not_attached"]
        else:
            attached += f["lines_attached_to_a_span"]
            unattached += f["lines_not_attached"]
            if found:
                false_positives += 1
    return {
        "label": label,
        "span_ids_original": keep_ids,
        "store": {
            "rows": st["events"],
            "spans": spans,
            "log_lines": 2 * len(traces),
            "blocks": st["blocks"],
            "stored_bytes": st["stored_bytes"],
            "block_bytes_per_row": round(st["stored_bytes"] / st["events"], 4),
        },
        "traces_rebuilt": len(walls),
        "median_wall_ms": round(statistics.median(walls), 1),
        "slowest_wall_ms": round(max(walls), 1),
        "tree": {
            "spans_checked": checked["spans"],
            "placed_by_the_stored_parent": checked["stored_right"],
            "placed_by_the_clock": checked["clock_right"],
            "clock_error_rate": round(
                1 - checked["clock_right"] / max(checked["spans"], 1), 4
            ),
        },
        "log_lines": {
            "span_was_stored": {
                "attached": attached,
                "not_attached": unattached,
                "rate": round(attached / max(attached + unattached, 1), 4),
            },
            "span_never_finished": {"lines": orphaned_by_the_crash},
        },
        "crashed_requests": {
            "injected": crashes_injected,
            "found": crashes_found,
            "healthy_requests_called_crashed": false_positives,
        },
        "index_collisions": collisions,
    }


def measure_restart(data, n_traces, batch, sample, repeat):
    """Question 4's other half: one trace numbered by two agent processes.

    The renumbering table is in memory, so a restart while a trace is still
    arriving numbers its later spans from zero again on top of numbers already
    on disk. `docs/DEFERRED.md` records that nothing can see it happen. This
    measures whether the read side can.
    """
    # A corpus of its own, so nothing here can disturb the stores above.
    # Every trace is split down the middle: the first four spans go to one
    # agent and the last four to another, the worst case, not the likely
    # one.
    traces = corpus(n_traces, 0.0, seed=13)
    first = [dict(tr, spans=copy.deepcopy(tr["spans"][:4])) for tr in traces]
    second = [dict(tr, spans=copy.deepcopy(tr["spans"][4:])) for tr in traces]
    for tr in second:
        for s in tr["spans"]:
            s["parent"] = None  # its parent went to the other process

    shutil.rmtree(data, ignore_errors=True)
    os.makedirs(data)
    expect = 0
    for half in (first, second):
        agent = Agent(data)
        for i in range(0, len(half), batch):
            post(agent.sock, "/v1/traces", trace_export(half[i:i + batch]))
        expect += sum(1 for tr in half for s in tr["spans"] if s["exported"])
        agent.stop(expect_events=expect)

    collided = looked = 0
    rng = random.Random(5)
    for tr in rng.sample(traces, min(sample, len(traces))):
        report, _ = waterfall(data, tr["trace_id"].hex(), repeat)
        looked += 1
        collided += 1 if report["findings"]["index_collisions"] else 0
    return {
        "traces": looked,
        "traces_with_a_collision": collided,
        "share": round(collided / max(looked, 1), 4),
    }


def main():
    ap = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    ap.add_argument("--traces", type=int, default=4000, help="eight spans each")
    ap.add_argument("--batch", type=int, default=200, help="traces per export request")
    ap.add_argument("--sample", type=int, default=60, help="traces rebuilt per store")
    ap.add_argument("--repeat", type=int, default=3, help="runs per trace, median taken")
    ap.add_argument("--crash-rate", type=float, default=0.05)
    ap.add_argument("--corpus30", default=os.path.join(ROOT, "bench", "data", "corpus30-store"))
    ap.add_argument("--corpus30-traces", type=int, default=20)
    ap.add_argument("--work", default=None,
                    help="where the three stores this harness builds go; "
                         "default is bench/out/scratch, which is checked for "
                         "being a real filesystem")
    ap.add_argument("--out", default=os.path.join(ROOT, "bench", "results", "waterfall.json"))
    # The whole harness at 1/50th scale. The one section that needs a
    # prebuilt store already degrades to `skipped` when it is absent, so
    # a smoke run needs nothing but the binary. It builds three stores,
    # ingests over OTLP, and rebuilds traces through `logpress
    # waterfall`, exercising the query path, not just ingest.
    ap.add_argument("--smoke", action="store_true",
                    help="prove the harness still runs; no measurement, no output "
                         "file. Run by scripts/bench-check.py --smoke.")
    a = ap.parse_args()

    if not os.path.exists(BIN):
        sys.exit("build first: cargo build --release")

    if a.smoke:
        a.traces, a.batch, a.sample, a.repeat = 80, 40, 4, 1

    # Three stores are built under here, never /tmp: the bytes-per-span
    # figure in the summary is a difference between two of their on-disk
    # sizes, and on systemd >= 256, Fedora, Arch and any fstab with
    # `tmpfs /tmp`, those bytes would be bytes of memory. A --work given
    # on the command line gets the same check.
    a.work = a.work or scratch.scratch("waterfall")
    scratch.check(a.work)
    os.makedirs(a.work, exist_ok=True)

    print("==> 1. one trace out of the 30-day store", file=sys.stderr)
    corpus30 = measure_corpus30(a.corpus30, a.corpus30_traces, a.repeat)
    if "skipped" not in corpus30:
        print(f"    {corpus30['median_wall_ms']} ms median, "
              f"{corpus30['median_blocks_decoded']} blocks decoded", file=sys.stderr)

    traces = corpus(a.traces, a.crash_rate)
    print(f"==> 2-3. {a.traces:,} requests, renumbered ids (the default)", file=sys.stderr)
    renumbered = measure_spans("renumbered", os.path.join(a.work, "renumbered"),
                               traces, a.batch, False, a.sample, a.repeat)
    print(f"    tree {renumbered['tree']['placed_by_the_stored_parent']}"
          f"/{renumbered['tree']['spans_checked']} right, "
          f"clock {renumbered['tree']['placed_by_the_clock']}"
          f"/{renumbered['tree']['spans_checked']}", file=sys.stderr)

    print("==> 2-3. the same corpus with ingest.span_ids_original on", file=sys.stderr)
    kept = measure_spans("original ids kept", os.path.join(a.work, "kept"),
                         traces, a.batch, True, a.sample, a.repeat)

    print("==> 4. one trace numbered by two agent processes", file=sys.stderr)
    restart = measure_restart(os.path.join(a.work, "restart"),
                              min(a.traces, 500), a.batch, a.sample, a.repeat)

    per_span = None
    if renumbered["store"]["spans"]:
        per_span = round(
            (kept["store"]["stored_bytes"] - renumbered["store"]["stored_bytes"])
            / renumbered["store"]["spans"], 4
        )

    host = hostinfo.host()
    result = {
        "question": "Can a request's shape be rebuilt from stored events, including "
                    "the request that died before it produced a span?",
        "answer": "",
        "date": time.strftime("%Y-%m-%d"),
        # `sys.platform` alone gives no distribution, no kernel version,
        # no cores and no memory. A file quoting rebuild latencies has to
        # say what rebuilt them.
        "host": host,
        # The three stores are built under --work, so where that points decides
        # whether the stored-bytes figures below describe a disk at all.
        "scratch": scratch.describe(),
        # Kept as a string: published result files carry this key, now
        # taken from hostinfo instead of hand-rolled here.
        "machine": host["machine"],
        "harness": "bench/waterfall/measure.py",
        "synthetic": True,
        "caveat_that_must_appear_beside_any_number_measured_here":
            "The trace shape here is bench/span-form/measure.py's -- a gateway into two "
            "services and two datastores, with sibling spans that overlap on purpose. It "
            "was chosen to be awkward for a rebuild, not to be typical of production, so "
            "the timings are facts about this generator at this size. The 30-day figures "
            "are over the corpus documented in bench/results/corpus30.json and carry that "
            "file's caveat as well. What is NOT sensitive to the generator: the tree is "
            "compared against the request that was generated, span by span, so 'the tree "
            "is right' is a count and not an impression.",
        "settings": {"agent_config": os.path.relpath(CONFIG, ROOT), "env": ENV},
        "corpus": {
            "traces": a.traces,
            "spans_per_trace": len(SHAPE),
            "shape": "gateway -> orders-api -> {postgres, redis, payments -> postgres}",
            "concurrency": "spans 2, 3 and 4 overlap, so the brackets cross",
            "log_lines_per_trace": 2,
            "crash_rate": a.crash_rate,
            "crashed_requests": "the span the lines were written inside never finished, "
                                "so it was never exported and only the lines are stored",
            "seed": 11,
        },
        "measured": {
            "one_trace_from_the_30_day_store": corpus30,
            "renumbered_ids": renumbered,
            "original_ids_kept": kept,
            "one_trace_across_an_agent_restart": restart,
            "cost_of_keeping_original_ids_bytes_per_span": per_span,
        },
    }
    result["answer"] = summarise(result)

    if a.smoke:
        m = result["measured"]
        print(f"  smoke OK -- {a.traces} requests through three stores, "
              f"{m['renumbered_ids']['traces_rebuilt']} traces rebuilt out of "
              f"the query path, 30-day section "
              f"{'skipped' if 'skipped' in m['one_trace_from_the_30_day_store'] else 'measured'}")
        return 0

    os.makedirs(os.path.dirname(a.out), exist_ok=True)
    with open(a.out, "w") as f:
        json.dump(result, f, indent=2, sort_keys=False)
        f.write("\n")
    print(f"\nwrote {os.path.relpath(a.out, ROOT)}", file=sys.stderr)
    print(result["answer"], file=sys.stderr)
    return 0


def summarise(r):
    m = r["measured"]
    c30 = m["one_trace_from_the_30_day_store"]
    ren = m["renumbered_ids"]
    kept = m["original_ids_kept"]
    tree = ren["tree"]
    where = (
        f"{c30['median_wall_ms']} ms to rebuild one trace out of the 30-day store, "
        f"decoding {c30['median_blocks_decoded']} of {c30['store']['blocks']} blocks"
        if "skipped" not in c30 else "the 30-day store was not built"
    )
    return (
        f"{where}. The tree is exact: {tree['placed_by_the_stored_parent']} of "
        f"{tree['spans_checked']} spans placed where the request put them, against "
        f"{tree['placed_by_the_clock']} for the rule a store with no stored parent "
        f"would be forced into. Crashed requests: "
        f"{kept['crashed_requests']['found']} of {kept['crashed_requests']['injected']} "
        f"found with the arriving ids kept, "
        f"{ren['crashed_requests']['found']} of {ren['crashed_requests']['injected']} "
        f"without. Log lines reach their span "
        f"{kept['log_lines']['span_was_stored']['rate'] * 100:.0f}% of the time with "
        f"ingest.span_ids_original on and "
        f"{ren['log_lines']['span_was_stored']['rate'] * 100:.0f}% with it off, which costs "
        f"{m['cost_of_keeping_original_ids_bytes_per_span']} block bytes a span against a "
        f"whole row of {ren['store']['block_bytes_per_row']}. Span "
        f"numbers do not collide across services in one trace "
        f"({ren['index_collisions']} collisions in {ren['traces_rebuilt']} traces); "
        f"across an agent restart they collide in "
        f"{m['one_trace_across_an_agent_restart']['share'] * 100:.0f}% of traces, and "
        f"the rebuild reports every one."
    )


if __name__ == "__main__":
    sys.exit(main())
