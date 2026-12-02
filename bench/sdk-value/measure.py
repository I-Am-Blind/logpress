#!/usr/bin/env python3
"""What is the SDK wire format actually worth, on real logs?

The README's SDK-path figures come from `examples/loadgen.rs`, a synthetic
workload with few templates, which flatters the SDK path and conflates the
wire format with the storage engine. This isolates the wire format, on real
logs, through the real codec.

Loghub-2.0 ships ground-truth templates, which stand in for what a perfect
template-emitting SDK would have sent. Two ingests of byte-identical content:

  mined     the content as text, through the Drain miner: what happens
            today with no SDK at all
  perfect   the same content as (template id, extracted arguments) over the
            wire protocol: the best an SDK could possibly do

Everything else is held constant: same corpus, same lines, same order, same
block settings, same store.

Extraction is verified lossless per line: re-rendering the template with the
extracted arguments must reproduce the original content byte for byte, or
the line is excluded from both sides. A template path that silently drops
variable bytes is exactly the failure mode that makes an SDK benchmark look
spectacular and wrong.
"""

import argparse
import csv
import importlib.util
import json
import os
import socket
import struct
import subprocess
import sys
import tempfile
import time

csv.field_size_limit(1 << 30)

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))


def _load(name):
    spec = importlib.util.spec_from_file_location(
        name, os.path.join(ROOT, "bench", "common", f"{name}.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


scratch = _load("scratch")

# A second implementation of docs/WIRE.md, for the same reason tests/e2e.rs
# keeps one.

T_HELLO, T_TEMPLATE_REG, T_LOG_BATCH = 0x01, 0x02, 0x04


def uvarint(v):
    o = bytearray()
    while v >= 0x80:
        o.append((v & 0x7F) | 0x80)
        v >>= 7
    o.append(v)
    return bytes(o)


def svarint(v):
    return uvarint((v << 1) ^ (v >> 63) if v >= 0 else ((v << 1) ^ (v >> 63)) & ((1 << 64) - 1))


def wstr(s):
    b = s.encode("utf-8")
    return uvarint(len(b)) + b


def frame(ftype, payload):
    return struct.pack("<I", len(payload) + 2) + bytes([0, ftype]) + payload


def hello(service):
    return frame(T_HELLO, uvarint(3) + wstr(service) + wstr("sdkval") + uvarint(1)
                 + struct.pack("<Q", 1_700_000_000_000_000_000))


def template_reg(site, template, names):
    p = uvarint(site) + wstr(template) + uvarint(len(names))
    for n in names:
        p += wstr(n)
    return frame(T_TEMPLATE_REG, p)


def log_batch(seq, base_ns, records):
    """records: list of (ts_delta_ns, site_id, [str args])"""
    p = struct.pack("<Q", seq) + struct.pack("<Q", base_ns) + uvarint(len(records))
    for dts, site, args in records:
        p += svarint(dts) + bytes([9]) + uvarint(site) + bytes([0]) + uvarint(len(args))
        for a in args:
            p += bytes([4]) + wstr(a)
        p += uvarint(0)  # no attributes
    return frame(T_LOG_BATCH, p)


def split_template(tmpl):
    """`a <*> b <*>` -> (['a ', ' b ', ''], 2)."""
    parts = tmpl.split("<*>")
    return parts, len(parts) - 1


def extract(content, parts):
    """Recover the variable spans, or None if the literals do not line up.

    Greedy left-to-right on the literal anchors. The final literal is matched at
    the end so a trailing variable cannot swallow it.
    """
    if len(parts) == 1:
        return [] if content == parts[0] else None
    if not content.startswith(parts[0]):
        return None
    pos = len(parts[0])
    args = []
    for i in range(1, len(parts)):
        lit = parts[i]
        if i == len(parts) - 1:
            if lit == "":
                args.append(content[pos:])
                pos = len(content)
                break
            if not content.endswith(lit):
                return None
            end = len(content) - len(lit)
            if end < pos:
                return None
            args.append(content[pos:end])
            pos = len(content)
            break
        idx = content.find(lit, pos)
        if idx < 0:
            return None
        args.append(content[pos:idx])
        pos = idx + len(lit)
    return args


def render(parts, args):
    out = parts[0]
    for i, a in enumerate(args):
        out += a + parts[i + 1]
    return out


def bin_path():
    # Off ROOT, so the repository root is spelled once in this file, not
    # here and again beside the scratch loader above.
    return os.path.join(ROOT, "target", "release", "logpress")


sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)),
                                "..", "common"))
import lp  # noqa: E402  (after the path insert)


def data_bytes(d):
    t = 0
    for root, _, files in os.walk(d):
        for f in files:
            t += os.path.getsize(os.path.join(root, f))
    return t


def stats(d):
    """The store's own numbers, through `bench/common/lp.py`."""
    return lp.stats(d, binary=bin_path())


def main():
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--structured", required=True, help="Loghub *_structured.csv")
    ap.add_argument("--out", required=True, help="results json")
    ap.add_argument("--max-lines", type=int, default=0)
    ap.add_argument("--block-events", type=int, default=262144)
    args = ap.parse_args()

    # Read the ground truth.
    tmpl_of = {}
    rows = []
    with open(args.structured, newline="") as f:
        for r in csv.DictReader(f):
            content = r["Content"]
            eid = r["EventId"]
            if eid not in tmpl_of:
                tmpl_of[eid] = split_template(r["EventTemplate"])
            rows.append((eid, content))
            if args.max_lines and len(rows) >= args.max_lines:
                break

    # Extract, verifying losslessness per line.
    extracted, failed = [], 0
    for eid, content in rows:
        parts, _ = tmpl_of[eid]
        a = extract(content, parts)
        if a is None or render(parts, a) != content:
            failed += 1
            continue
        extracted.append((eid, content, a))

    if not extracted:
        sys.exit("no lines extracted losslessly; the ground truth does not line up")
    fail_rate = failed / max(len(rows), 1)
    print(f"lines {len(rows)}, extracted losslessly {len(extracted)}, "
          f"failed {failed} ({fail_rate*100:.2f}%)", file=sys.stderr)
    if fail_rate > 0.05:
        print("WARNING: >5% of lines failed extraction; the comparison excludes them "
              "from BOTH sides, but a high rate means the ground truth is a poor "
              "stand-in for a real SDK on this corpus", file=sys.stderr)

    # Both paths see exactly the lines that extracted losslessly, in order.
    contents = [c for _, c, _ in extracted]

    # One directory for everything this comparison writes, both stores and
    # the corpus that feeds them, never /tmp: on systemd >= 256, Fedora, Arch
    # and any fstab with `tmpfs /tmp`, that path is RAM, which would size and
    # time both sides against memory instead of disk.
    work = scratch.scratch("sdk-value")

    # ---- path A: mined from text
    mined_dir = os.path.join(work, "mined")
    subprocess.run(["rm", "-rf", mined_dir], check=True)
    txt = os.path.join(work, "content.log")
    with open(txt, "w") as f:
        f.write("\n".join(contents) + "\n")
    env = {**os.environ, "LOGPRESS_BLOCK_EVENTS": str(args.block_events), "LOGPRESS_LOG": "error"}
    subprocess.run([bin_path(), "--data", mined_dir, "ingest-file", txt],
                   check=True, capture_output=True, env=env)
    mined_stats = stats(mined_dir)
    mined_total = data_bytes(mined_dir)

    # ---- path B: perfect templates over the wire
    # Beside the mined store, on the same filesystem, so the two sides of the
    # ratio are never sized on different disks.
    sdk_dir = os.path.join(work, "sdk")
    subprocess.run(["rm", "-rf", sdk_dir], check=True)
    # The agent's control socket, in the system temp dir, not under `work`:
    # every measured byte is written into sdk_dir, never through the socket,
    # so tmpfs here cannot move a number. `sun_path` is capped at 104 bytes
    # on macOS and 108 on Linux, which a deep repo-relative path can exceed.
    # The pid keeps two runs from sharing the socket.
    sock_path = os.path.join(tempfile.gettempdir(), f"lp-sdkval-{os.getpid()}.sock")
    subprocess.run(["rm", "-f", sock_path], check=False)
    agent = subprocess.Popen([bin_path(), "--data", sdk_dir, "run", "--socket", sock_path],
                             env={**env, "LOGPRESS_BLOCK_MAX_AGE_MS": "600000"},
                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for _ in range(200):
        if os.path.exists(sock_path):
            break
        time.sleep(0.05)
    time.sleep(0.5)
    s = socket.socket(socket.AF_UNIX)
    s.connect(sock_path)
    s.sendall(hello("hadoop"))

    site_of = {}
    for eid, (parts, n) in tmpl_of.items():
        site = len(site_of)
        site_of[eid] = site
        # `<*>` is the codec's own marker, so the SDK form uses named holes.
        tmpl = parts[0]
        for i in range(n):
            tmpl += "{p%d}" % i + parts[i + 1]
        s.sendall(template_reg(site, tmpl, [f"p{i}" for i in range(n)]))

    base = 1_700_000_000_000_000_000
    seq, sent, BATCH = 1, 0, 2000
    for i in range(0, len(extracted), BATCH):
        chunk = extracted[i:i + BATCH]
        recs = [(1_000_000 if j else 0, site_of[eid], a) for j, (eid, _, a) in enumerate(chunk)]
        s.sendall(log_batch(seq, base + i * 1_000_000, recs))
        seq += 1
        sent += len(chunk)
    s.close()
    time.sleep(2)
    agent.terminate()
    agent.wait(timeout=60)

    sdk_stats = stats(sdk_dir)
    sdk_total = data_bytes(sdk_dir)

    raw = sum(len(c) + 1 for c in contents)
    rec = {
        "question": "What is the SDK wire format worth, isolated, on real logs?",
        "corpus": args.structured,
        "lines_in_corpus": len(rows),
        "lines_compared": len(extracted),
        "extraction_failures": failed,
        "extraction_failure_rate": fail_rate,
        "raw_content_bytes": raw,
        "mined": {"stored_bytes": mined_stats["stored_bytes"], "dir_bytes": mined_total,
                  "templates": mined_stats["templates"], "events": mined_stats["events"]},
        "perfect_templates": {"stored_bytes": sdk_stats["stored_bytes"], "dir_bytes": sdk_total,
                              "templates": sdk_stats["templates"], "events": sdk_stats["events"]},
        "ground_truth_templates": len(tmpl_of),
        "wire_format_gain_stored": mined_stats["stored_bytes"] / max(sdk_stats["stored_bytes"], 1),
        "wire_format_gain_dir": mined_total / max(sdk_total, 1),
    }
    with open(args.out, "w") as f:
        json.dump(rec, f, indent=2)
    print(json.dumps(rec, indent=2))


if __name__ == "__main__":
    main()
