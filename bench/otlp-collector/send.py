#!/usr/bin/env python3
"""Send OTLP/HTTP logs into a collector.

Hand-encoded from the .proto field numbers, not built with an SDK: this is
the collector's input. The collector re-encodes it with its own writer
before logpress sees it, so logpress is tested against the collector's
output, not this.
"""
import argparse
import struct
import urllib.request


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


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", type=int, required=True)
    ap.add_argument("--count", type=int, default=500)
    a = ap.parse_args()

    T = 1_700_000_000_000_000_000
    recs = []
    for i in range(a.count):
        body = f"order {i} shipped to warehouse {i % 7} in {i % 13}ms"
        r = (fx64(1, T + i * 1_000_000) + fx64(11, T + i * 1_000_000)
             + tag(2, 0) + uv(9) + ld(5, anystr(body))
             + ld(6, kv("app.order_id", anystr(str(i))))
             + ld(6, kv("http.route", anystr("/orders"))))
        recs.append(ld(2, r))
    scope = ld(1, ld(1, b"bench.sender"))
    res = ld(1, kv("service.name", anystr("orders"))) + ld(1, kv("host.name", anystr("bench-1")))
    req = ld(1, ld(1, res) + ld(2, scope + b"".join(recs)))

    r = urllib.request.Request(
        f"http://127.0.0.1:{a.port}/v1/logs",
        data=req,
        headers={"Content-Type": "application/x-protobuf"},
    )
    with urllib.request.urlopen(r, timeout=60) as resp:
        print(f"collector accepted: HTTP {resp.status}")


if __name__ == "__main__":
    main()
