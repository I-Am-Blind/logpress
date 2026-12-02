#!/usr/bin/env python3
"""A handful of OTLP log records, for a smoke run that must not need a corpus.

`bench/data/` is gitignored and runs to gigabytes, which a smoke test cannot
depend on. So a smoke run synthesises its own input instead: a handful of
templates with no distribution worth the name, enough to prove the binary
starts, the config validates, the listener binds, and events posted at one
end arrive at the other. Never measure on this.

A third hand-rolled protobuf encoder, alongside `bench/corpus30/gen_corpus30.py`
and `bench/otlp-collector/send.py`, rather than importing the first: its output
is pinned by a committed SHA256SUMS, and sharing the encoder would risk that
digest.
"""

import os
import struct

SCOPE_NAME = "logpress/smoke"


def uv(v):
    out = bytearray()
    while v >= 0x80:
        out.append((v & 0x7F) | 0x80)
        v >>= 7
    out.append(v)
    return bytes(out)


def tag(field, wire):
    return uv((field << 3) | wire)


def ld(field, payload):
    return tag(field, 2) + uv(len(payload)) + payload


def fx64(field, value):
    return tag(field, 1) + struct.pack("<Q", value)


def any_str(s):
    return ld(1, s.encode("utf-8"))


def key_value(k, v):
    return ld(1, k.encode("utf-8")) + ld(2, any_str(v))


def log_record(ts_nanos, severity, body):
    """One `LogRecord`, as field 2 of a `ScopeLogs`.

    Leaves out `observed_time_unix_nano` and `severity_text`, matching
    `gen_corpus30.py`: the receiver falls back to `time_unix_nano` for the
    first and drops the second when it agrees with the number.
    """
    return ld(2, fx64(1, ts_nanos) + tag(2, 0) + uv(severity) + ld(5, any_str(body)))


def request(service, records):
    """One `ExportLogsServiceRequest` holding a single `ResourceLogs`."""
    res = ld(1, key_value("service.name", service))
    scope = ld(1, ld(1, SCOPE_NAME.encode("utf-8")))
    return ld(1, ld(1, res) + ld(2, scope + b"".join(records)))


def frames(events, service="smoke", per_request=256, start_nanos=None):
    """`events` records, as a list of complete length-prefixed frames.

    Bodies vary by index so the miner has something to template rather than a
    thousand identical lines.
    """
    if start_nanos is None:
        # Fixed instant, not time.time(), so a smoke failure means the
        # harness changed, not the clock.
        start_nanos = 1_782_000_000 * 1_000_000_000
    out, batch = [], []
    for i in range(events):
        batch.append(log_record(
            start_nanos + i * 1_000_000,
            9 if i % 8 else 17,
            f"request {i} completed in {i % 97} ms for tenant t{i % 13}"))
        if len(batch) == per_request:
            out.append(batch)
            batch = []
    if batch:
        out.append(batch)
    return [_frame(request(service, b)) for b in out]


def _frame(body):
    return struct.pack(">I", len(body)) + body


def write_stream(path, events, service="smoke"):
    """Write one `.otlpstream` file and return its path."""
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "wb") as f:
        for fr in frames(events, service):
            f.write(fr)
    return path
