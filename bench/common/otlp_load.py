#!/usr/bin/env python3
"""Drive a running agent over OTLP/HTTP, the way a deployment feeds it.

Frames are pre-encoded `.otlpstream` files -- length-prefixed
`ExportLogsServiceRequest` bodies -- so this measures the agent rather than a
Python protobuf encoder.
"""

import http.client
import json
import os
import shutil
import signal
import struct
import subprocess
import tempfile
import sqlite3
import sys
import time


def clean_env(extra=None):
    """No inherited LOGPRESS_* setting may reach a measured process."""
    env = {k: v for k, v in os.environ.items() if not k.startswith("LOGPRESS_")}
    env["LOGPRESS_LOG"] = "error"
    if extra:
        env.update(extra)
    return env


def frames(path):
    """Each length-prefixed OTLP request in one `.otlpstream` file."""
    with open(path, "rb") as f:
        while True:
            head = f.read(4)
            if len(head) < 4:
                return
            (n,) = struct.unpack(">I", head)
            body = f.read(n)
            if len(body) < n:
                raise SystemExit(f"{path} ends mid-request")
            yield body


def write_config(path, threads, extra=""):
    """A config that pins the one variable this harness turns."""
    with open(path, "w") as f:
        f.write(f"[ingest]\nthreads = {threads}\n{extra}")
    return path


def load(binary, data, config, port, streams, sock=None):
    """Start an agent, post every frame in order, stop it cleanly.

    Returns wall seconds, request and byte counts, and the agent's own summary.
    Stops with SIGTERM rather than SIGKILL so the shutdown path seals the open
    block and writes the counters out.
    """
    shutil.rmtree(data, ignore_errors=True)
    os.makedirs(data, exist_ok=True)
    # In the system temp dir, not the bench scratch dir: a unix socket path has
    # a hard kernel limit (104 bytes macOS, 108 Linux) that a repo-relative
    # scratch path can exceed. portability-ok: no measured byte goes through it.
    sock = sock or os.path.join(
        tempfile.gettempdir(), f"lp-otlp-{os.getpid()}-{port}.sock")
    if os.path.exists(sock):
        os.unlink(sock)
    logpath = data + ".agent.log"
    log = open(logpath, "w")
    agent = subprocess.Popen(
        [binary, "--config", config, "--data", data, "run",
         "--socket", sock, "--otlp-listen", f"tcp:127.0.0.1:{port}"],
        env=clean_env(), stdout=subprocess.DEVNULL, stderr=log)

    conn = None
    for _ in range(400):
        if agent.poll() is not None:
            log.close()
            sys.exit(f"the agent exited during startup:\n{tail(logpath)}")
        try:
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=600)
            conn.connect()
            break
        except OSError:
            time.sleep(0.05)
    if conn is None:
        sys.exit(f"the agent never accepted on port {port}")

    posted = wire_bytes = 0
    started = time.time()
    for stream in streams:
        for body in frames(stream):
            conn.request("POST", "/v1/logs", body,
                         {"Content-Type": "application/x-protobuf",
                          "Content-Length": str(len(body))})
            resp = conn.getresponse()
            payload = resp.read()
            if resp.status != 200:
                sys.exit(f"the receiver returned {resp.status}: {payload[:200]!r}")
            posted += 1
            wire_bytes += len(body)
    # Every 200 means fsynced; the clock stops here, before the shutdown seal.
    seconds = time.time() - started
    conn.close()

    agent.send_signal(signal.SIGTERM)
    agent.wait(timeout=900)
    log.close()
    return {
        "requests": posted,
        "wire_bytes": wire_bytes,
        "seconds": round(seconds, 3),
        "agent_log_tail": tail(logpath, 4),
    }


def stored(data):
    """Block payload digest, count and bytes, and the id tables beside them."""
    import glob
    import hashlib
    h = hashlib.sha256()
    blocks = payload_bytes = 0
    for day in sorted(glob.glob(os.path.join(data, "logs-*.db"))):
        con = sqlite3.connect(f"file:{day}?mode=ro", uri=True)
        try:
            for (payload,) in con.execute("SELECT payload FROM blocks ORDER BY id"):
                h.update(payload)
                blocks += 1
                payload_bytes += len(payload)
        finally:
            con.close()
    out = {"payload_sha256": h.hexdigest(), "blocks": blocks,
           "payload_bytes": payload_bytes}
    meta = sqlite3.connect(f"file:{os.path.join(data, 'meta.db')}?mode=ro", uri=True)
    try:
        for name, table in (("templates", "templates"),
                            ("attr_keys", "attr_keys"),
                            ("global_dict_chunks", "global_dict")):
            try:
                out[name] = meta.execute(f"SELECT count(*) FROM {table}").fetchone()[0]
            except sqlite3.OperationalError:
                out[name] = None
    finally:
        meta.close()
    out["data_dir_bytes"] = sum(
        os.path.getsize(os.path.join(r, f))
        for r, _, fs in os.walk(data) for f in fs)
    return out


def agent_stats(binary, data):
    p = subprocess.run([binary, "--data", data, "stats", "--json"],
                       capture_output=True, text=True, env=clean_env(), check=False)
    if p.returncode != 0:
        return {"error": p.stderr[-400:]}
    return json.loads(p.stdout)


def tail(path, lines=15):
    try:
        with open(path) as f:
            return "".join(f.readlines()[-lines:])
    except OSError:
        return ""
