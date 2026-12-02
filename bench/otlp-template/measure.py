#!/usr/bin/env python3
"""What is the OTLP template fast path actually worth?

`crates/otlp/src/lib.rs` routes a record carrying its own `{OriginalFormat}`
to `push_templated`, skipping the regex mask and the Drain tree. This
measures the two claims made for that, on identical records, through the
shipped binary:

  ingest CPU         whether OTLP gets any of the SDK path's speedup, since
                     OTLP still pays protobuf decode, HTTP framing and an
                     fsync wait the SDK path does not.
  template identity  a producer that sends its own template cannot
                     over-split the way the miner can.

Both sides receive byte-identical rendered bodies. The templated side also
carries the arguments and `{OriginalFormat}` as attributes, which is what a
real OTel .NET producer sends and makes its payload strictly larger, so the
storage comparison here is reported as a fact about payloads, not as a
compression result.
"""

import argparse
import concurrent.futures
import importlib.util
import json
import os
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


def uv(v):
    o = bytearray()
    while v >= 0x80:
        o.append((v & 0x7F) | 0x80)
        v >>= 7
    o.append(v)
    return bytes(o)


def tag(f, w):
    return uv((f << 3) | w)


def ld(f, b):
    return tag(f, 2) + uv(len(b)) + b


def fx64(f, v):
    return tag(f, 1) + struct.pack("<Q", v)


def anystr(s):
    return ld(1, s.encode())


def kv(k, v):
    return ld(1, k.encode()) + ld(2, v)


T = 1_700_000_000_000_000_000
TEMPLATE = "User {UserId} logged in from {Ip} after {Ms}ms"


def body_for(i):
    return f"User {i} logged in from 10.0.0.{i % 251} after {i % 997}ms"


def record(i, templated):
    r = fx64(1, T + i * 1_000_000) + fx64(11, T + i * 1_000_000) + tag(2, 0) + uv(9)
    r += ld(5, anystr(body_for(i)))
    if templated:
        r += ld(6, kv("UserId", anystr(str(i))))
        r += ld(6, kv("Ip", anystr(f"10.0.0.{i % 251}")))
        r += ld(6, kv("Ms", anystr(str(i % 997))))
        r += ld(6, kv("{OriginalFormat}", anystr(TEMPLATE)))
    return ld(2, r)


def batch(lo, hi, templated):
    scope = ld(1, ld(1, b"bench"))
    recs = b"".join(record(i, templated) for i in range(lo, hi))
    res = ld(1, kv("service.name", anystr("app")))
    return ld(1, ld(1, res) + ld(2, scope + recs))


def post(sock_path, payload):
    s = socket.socket(socket.AF_UNIX)
    s.settimeout(120)
    s.connect(sock_path)
    head = (
        b"POST /v1/logs HTTP/1.1\r\nHost: b\r\n"
        b"Content-Type: application/x-protobuf\r\n"
        b"Content-Length: %d\r\n\r\n" % len(payload)
    )
    s.sendall(head + payload)
    resp = s.recv(4096)
    s.close()
    if b"200 OK" not in resp:
        sys.exit(f"export refused: {resp[:200]!r}")


def dir_bytes(d):
    return sum(
        os.path.getsize(os.path.join(r, f)) for r, _, fs in os.walk(d) for f in fs
    )


def run(name, n, per_batch, templated, concurrency, fast_path=True):
    # Store directory, never /tmp: on systemd >= 256, Fedora, Arch and any
    # fstab with `tmpfs /tmp`, that is RAM, which would make `stored_bytes`
    # and `dir_bytes` a measurement of memory. scratch() already refuses a
    # memory filesystem.
    data = scratch.scratch(f"otlp-template-{name}")
    # Both unix sockets go to the system temp dir, not the scratch directory
    # above: nothing measured runs through either socket, so tmpfs cannot
    # flatter anything. `sun_path` is capped at 104 bytes on macOS and 108 on
    # Linux, which a deep repo-relative scratch path can exceed.
    sock = os.path.join(tempfile.gettempdir(), f"lp-otlptpl-{name}.sock")
    otlp = os.path.join(tempfile.gettempdir(), f"lp-otlptpl-{name}-h.sock")
    for p in (sock, otlp):
        with contextlib.suppress(FileNotFoundError):
            os.unlink(p)

    env = {k: v for k, v in os.environ.items() if not k.startswith("LOGPRESS_")}
    env["LOGPRESS_LOG"] = "error"
    env["LOGPRESS_OTLP_TEMPLATES"] = "1" if fast_path else "0"
    agent = subprocess.Popen(
        [BIN, "--data", data, "run", "--socket", sock, "--otlp-listen", f"unix:{otlp}"],
        env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    for _ in range(400):
        try:
            socket.socket(socket.AF_UNIX).connect(otlp)
            break
        except OSError:
            time.sleep(0.05)

    # Payloads built before the clock starts, so this measures the agent, not
    # the generator.
    payloads = [batch(i, min(i + per_batch, n), templated) for i in range(0, n, per_batch)]
    wire = sum(len(p) for p in payloads)

    # Concurrent, not serial: a 200 is held until the batch is durable, so a
    # serial client waits a full `ingest.fsync_interval_ms` per request, and
    # group commit never gets several requests in flight, the shape a real
    # exporter fleet has.
    t0 = time.perf_counter()
    with concurrent.futures.ThreadPoolExecutor(max_workers=concurrency) as pool:
        list(pool.map(lambda p: post(otlp, p), payloads))
    elapsed = time.perf_counter() - t0

    agent.terminate()
    agent.wait(timeout=120)
    st = json.loads(
        subprocess.run([BIN, "--data", data, "stats", "--json"],
                       capture_output=True, text=True, env=env, check=False).stdout
    )
    return {
        "events": st["events"],
        "templates": st["templates"],
        "stored_bytes": st["stored_bytes"],
        "dir_bytes": dir_bytes(data),
        "wire_bytes": wire,
        "seconds": elapsed,
        "events_per_sec": st["events"] / elapsed if elapsed else 0,
    }


def main():
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--count", type=int, default=200_000)
    ap.add_argument("--batch", type=int, default=2000)
    ap.add_argument("--concurrency", type=int, default=16,
                    help="requests in flight; 1 measures the fsync wait, not ingest")
    ap.add_argument("--out", default="")
    # A smoke run is the same three arms over a thousandth of the records: it
    # proves the binary starts, both payload shapes are accepted, the fast
    # path can be switched, and every posted event comes back out of
    # `stats`. At 2,000 records the rates are dominated by process startup,
    # so nothing is written or printed as a measurement.
    ap.add_argument("--smoke", action="store_true",
                    help="prove the harness still runs; no measurement, no output "
                         "file. Run by scripts/bench-check.py --smoke.")
    a = ap.parse_args()

    if a.smoke:
        a.count, a.batch, a.concurrency, a.out = 2000, 500, 4, ""

    # Three arms, because two cannot separate the two variables.
    #
    #   plain          a bare body, no template attribute: the shape a
    #                  Go/Python/Rust OTel producer sends
    #   templated_off  the same payload a .NET producer sends, fast path
    #                  disabled, so the body is masked and mined
    #   templated_on   that payload with the fast path enabled
    #
    # `templated_on` against `templated_off` isolates the fast path.
    # `templated_off` against `plain` is what the extra attributes cost.
    plain = run("plain", a.count, a.batch, False, a.concurrency)
    tmpl_off = run("tmploff", a.count, a.batch, True, a.concurrency, fast_path=False)
    tmpl_on = run("tmplon", a.count, a.batch, True, a.concurrency, fast_path=True)
    for r in (plain, tmpl_off, tmpl_on):
        if r["events"] != a.count:
            sys.exit(f"ingest mismatch: {r['events']} of {a.count}")
    if tmpl_off["wire_bytes"] != tmpl_on["wire_bytes"]:
        sys.exit("the two templated arms must receive identical payloads")

    rec = {
        "question": "What is the OTLP template fast path worth, isolated?",
        "records": a.count,
        "records_per_request": a.batch,
        "concurrency": a.concurrency,
        "arms": {
            "plain": plain,
            "templated_fast_path_off": tmpl_off,
            "templated_fast_path_on": tmpl_on,
        },
        "fast_path_throughput_gain": (
            tmpl_on["events_per_sec"] / max(tmpl_off["events_per_sec"], 1e-9)
        ),
        "fast_path_stored_gain": (
            tmpl_off["stored_bytes"] / max(tmpl_on["stored_bytes"], 1)
        ),
        "cost_of_the_extra_attributes": (
            plain["events_per_sec"] / max(tmpl_off["events_per_sec"], 1e-9)
        ),
        "templates": {
            "plain": plain["templates"],
            "templated_fast_path_off": tmpl_off["templates"],
            "templated_fast_path_on": tmpl_on["templates"],
        },
        "caveat": (
            "A .NET producer's payload carries three argument attributes and "
            "{OriginalFormat} per record on top of the rendered body, so it is "
            "2.66x the wire bytes of a plain one. That is a fact about the "
            "producer, not about the fast path, which is why the two templated "
            "arms exist and receive byte-identical payloads."
        ),
    }
    if a.smoke:
        print(f"  smoke OK -- three arms, {a.count:,} records each, "
              f"{rec['templates']['templated_fast_path_on']} template(s) on the "
              f"fast path")
        return 0
    text = json.dumps(rec, indent=2)
    print(text)
    if a.out:
        open(a.out, "w").write(text + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
