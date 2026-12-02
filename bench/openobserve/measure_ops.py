#!/usr/bin/env python3
"""Operational weight: OpenObserve single-node against logpress.

Mirrors bench/signoz-selfhost/measure_ops.sh, three-way where it can and
two-way where it cannot. What it records:

  - install size: the binary each project ships, and the container image
  - resident memory at idle and under a load
  - process and thread count
  - time from nothing to the first query that returns an ingested record

READ THIS BEFORE QUOTING A MEMORY NUMBER. OpenObserve runs in a Linux
container; logpress runs natively on the host, because it has no Dockerfile in
its own repo and building one would measure my packaging rather than theirs.
Container memory is what the Linux kernel in Docker's VM charges the cgroup;
native memory is macOS RSS. They are close cousins, not the same measurement,
and a difference under about 20% should not be read as real. The binary sizes
and the process counts are exact; the memory numbers are indicative.

The timed phases here are start-up and query latency, so this wants a quiet
machine. Storage does not, which is why storage is a separate script.
"""
import argparse
import base64
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import time
import contextlib

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(os.path.dirname(HERE))
DATA = os.path.join(HERE, "data")
BIN = os.path.join(REPO, "target/release/logpress")
PROJECT = "logpress-openobserve"
OO_URL = "http://127.0.0.1:35080"
AUTH = base64.b64encode(b"bench@logpress.local:Benchmark#2026").decode()


def sh(cmd, check=True, cwd=HERE, env=None):
    return subprocess.run(cmd, shell=True, check=check, cwd=cwd, env=env,
                          capture_output=True, text=True)


def now_ms():
    return int(time.time() * 1000)


def tree_bytes(root):
    t = 0
    for r, _, fs in os.walk(root):
        for f in fs:
            with contextlib.suppress(OSError):
                t += os.path.getsize(os.path.join(r, f))
    return t


# ---------------------------------------------------------------- install size

def install_sizes():
    out = {}
    st = os.stat(BIN)
    out["logpress_binary_bytes"] = st.st_size
    out["logpress_binary_platform"] = sh("file -b %s" % BIN).stdout.strip()
    out["logpress_dockerfile_in_repo"] = any(
        f.lower().startswith("dockerfile")
        for f in os.listdir(REPO))

    # OpenObserve's binary, taken out of the image it ships.
    tmp = os.path.join(HERE, ".oo-bin")
    cid = sh("docker create public.ecr.aws/zinclabs/openobserve:v0.92.2").stdout.strip()
    try:
        sh("docker cp %s:/openobserve %s" % (cid, tmp))
        out["openobserve_binary_bytes"] = os.path.getsize(tmp)
        out["openobserve_binary_platform"] = sh("file -b %s" % tmp).stdout.strip()
    finally:
        sh("docker rm %s" % cid, check=False)
        if os.path.exists(tmp):
            os.remove(tmp)

    # Image on disk, from the Engine API: `docker image inspect .Size` reports
    # content size under the containerd image store, not disk usage.
    for sock in ("/var/run/docker.sock",
                 os.path.expanduser("~/.orbstack/run/docker.sock")):
        if not os.path.exists(sock):
            continue
        r = sh("curl -s --unix-socket %s http://localhost/images/json" % sock,
               check=False)
        try:
            for i in json.loads(r.stdout):
                for t in (i.get("RepoTags") or []):
                    if t.endswith("openobserve:v0.92.2"):
                        out["openobserve_image_on_disk_bytes"] = int(i.get("Size") or 0)
        except Exception:
            pass
        if "openobserve_image_on_disk_bytes" in out:
            break

    r = sh("docker manifest inspect --verbose "
           "public.ecr.aws/zinclabs/openobserve:v0.92.2", check=False)
    try:
        d = json.loads(r.stdout)
        d = d if isinstance(d, list) else [d]
        for m in d:
            p = (m.get("Descriptor") or {}).get("platform") or {}
            if p.get("architecture") == "arm64" and p.get("os") == "linux":
                man = m.get("SchemaV2Manifest") or m.get("OCIManifest") or {}
                out["openobserve_image_compressed_bytes"] = sum(
                    l.get("size", 0) for l in man.get("layers", []))
    except Exception:
        pass

    out["note"] = (
        "The OpenObserve binary embeds its web UI, its query engine "
        "(DataFusion) and its full-text index engine (tantivy). logpress "
        "ships no UI and no query language, so this is a size comparison "
        "between two different amounts of product, not two packagings of the "
        "same one. Platforms differ: OpenObserve's is linux/arm64 out of its "
        "image, logpress's is darwin/arm64 built here.")
    return out


# ------------------------------------------------------------------- sampling

def oo_container():
    return sh("docker compose -p %s --env-file .env ps -q" % PROJECT).stdout.strip()


def sample_container(cid, seconds, interval):
    cpu, mem = [], []
    end = time.time() + seconds
    while time.time() < end:
        r = sh("docker stats --no-stream --no-trunc "
               "--format '{{.CPUPerc}}\t{{.MemUsage}}' %s" % cid, check=False)
        line = r.stdout.strip()
        if line:
            try:
                c, m = line.split("\t")
                cpu.append(float(c.strip().rstrip("%")))
                mem.append(parse_bytes(m.split("/")[0]))
            except Exception:
                pass
        time.sleep(interval)
    return cpu, mem


def parse_bytes(s):
    m = re.match(r"^([0-9.]+)\s*([KMGT]?i?B)$", s.strip(), re.I)
    if not m:
        return 0.0
    v, u = float(m.group(1)), m.group(2).lower()
    mult = {"b": 1, "kib": 1024, "mib": 1024**2, "gib": 1024**3, "tib": 1024**4,
            "kb": 1000, "mb": 1000**2, "gb": 1000**3, "tb": 1000**4}
    return v * mult.get(u, 1)


def sample_pid(pid, seconds, interval):
    """RSS and CPU of a native process, from ps."""
    cpu, mem = [], []
    end = time.time() + seconds
    while time.time() < end:
        r = sh("ps -o rss=,%%cpu= -p %d" % pid, check=False)
        line = r.stdout.strip()
        if line:
            try:
                rss, c = line.split()
                mem.append(int(rss) * 1024)
                cpu.append(float(c))
            except Exception:
                pass
        time.sleep(interval)
    return cpu, mem


def mean(xs):
    return sum(xs) / len(xs) if xs else 0.0


def stat_block(cpu, mem):
    return {
        "ram_bytes_mean": int(mean(mem)),
        "ram_bytes_min": int(min(mem)) if mem else 0,
        "ram_bytes_max": int(max(mem)) if mem else 0,
        "cpu_percent_of_one_core_mean": round(mean(cpu), 2),
        "samples": len(mem),
    }


def oo_procs(cid):
    """Processes and threads. The image is distroless, so there is no shell to
    exec; `docker top` still works because it reads the host's process table."""
    r = sh("docker top %s -eo pid" % cid, check=False)
    procs = max(0, len([l for l in r.stdout.splitlines()[1:] if l.strip()]))
    r = sh("docker top %s -eo nlwp" % cid, check=False)
    threads = 0
    for l in r.stdout.splitlines()[1:]:
        with contextlib.suppress(ValueError):
            threads += int(l.strip())
    return procs, threads


def thread_count(pid):
    """Threads in a native process, or None if neither route answers.

    The `-M` flag of ps(1) is the macOS spelling and a trap on Linux: in
    procps-ng it means "display security context" (SELinux), so the same flag
    returns a different table, exits 0, and the count silently becomes a count
    of the wrong rows. Linux keeps the exact answer in /proc, no subprocess,
    so ask there first. None rather than a guess if neither works -- a missing
    thread count is honest, and json.dump writes it as null; a wrong one would
    sit in the result file looking like a measurement.
    """
    try:
        with open("/proc/%d/status" % pid) as f:
            for line in f:
                if line.startswith("Threads:"):
                    return int(line.split()[1])
    except (OSError, ValueError):
        pass
    if sys.platform == "darwin":
        r = sh("ps -M %d" % pid, check=False)  # portability-ok: the macOS path
        rows = [l for l in r.stdout.splitlines()[1:] if l.strip()]
        if rows:
            return len(rows)
    return None


# ------------------------------------------------------------------ cold start

def oo_cold_start(sample_seconds, interval, settle):
    """From nothing to a query that returns an ingested record."""
    shutil.rmtree(os.path.join(HERE, ".mmdb-stash"), ignore_errors=True)
    sh("./down.sh -v", check=False)
    t0 = now_ms()
    sh("./up.sh", check=False)
    t_up = now_ms()

    t_health = None
    for _ in range(300):
        r = sh("curl -s -o /dev/null -w '%%{http_code}' --max-time 5 %s/healthz"
               % OO_URL, check=False)
        if r.stdout.strip() == "200":
            t_health = now_ms()
            break
        time.sleep(1)

    # One record through the normal ingest path.
    marker = "logpress-coldstart-%d" % int(time.time())
    ts = int(time.time() * 1_000_000)
    rec = json.dumps([{"_timestamp": ts, "body": "%s probe" % marker,
                       "service_name": marker}])
    t_ingest = None
    for _ in range(120):
        r = sh("curl -s -o /dev/null -w '%%{http_code}' --max-time 10 "
               "-X POST '%s/api/default/coldstart/_json' "
               "-H 'Authorization: Basic %s' -H 'Content-Type: application/json' "
               "-d '%s'" % (OO_URL, AUTH, rec), check=False)
        if r.stdout.strip() == "200":
            t_ingest = now_ms()
            break
        time.sleep(1)

    t_query = None
    for _ in range(120):
        q = json.dumps({"query": {
            "sql": "SELECT * FROM coldstart",
            "start_time": ts - 60_000_000, "end_time": ts + 60_000_000,
            "from": 0, "size": 10}})
        r = sh("curl -s --max-time 20 -X POST '%s/api/default/_search?type=logs' "
               "-H 'Authorization: Basic %s' -H 'Content-Type: application/json' "
               "-d '%s'" % (OO_URL, AUTH, q), check=False)
        if marker in r.stdout:
            t_query = now_ms()
            break
        time.sleep(1)

    cold = {
        "mode": "cold (image pre-pulled, data directory deleted)",
        "up_sh_returned_ms": t_up - t0,
        "healthz_200_ms": (t_health - t0) if t_health else None,
        "first_ingest_200_ms": (t_ingest - t0) if t_ingest else None,
        "first_query_returned_the_record_ms": (t_query - t0) if t_query else None,
        "note": ("Image already local; the pull is excluded and reported "
                 "separately as image bytes. The GeoLite2 database is "
                 "downloaded on this path, which is why a first start on a "
                 "cold machine is slower than a later one."),
    }

    time.sleep(settle)
    cid = oo_container()
    cpu, mem = sample_container(cid, sample_seconds, interval)
    procs, threads = oo_procs(cid)
    return cold, stat_block(cpu, mem), procs, threads, cid


def lp_cold_start(sample_seconds, interval, settle):
    store = os.path.join(HERE, ".lpops")
    shutil.rmtree(store, ignore_errors=True)
    os.makedirs(store)
    # A unix socket, not TCP: logpress refuses to bind a network address
    # without `query.auth_token_file`, which is the right default and is worth
    # recording as a difference -- OpenObserve binds 0.0.0.0:5080 out of the box.
    sock = os.path.join(HERE, ".lpops.sock")
    if os.path.exists(sock):
        os.remove(sock)

    t0 = now_ms()
    proc = subprocess.Popen(
        [BIN, "query-server", "--data", store, "--listen", "unix:%s" % sock],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    t_up = now_ms()

    t_health = None
    for _ in range(600):
        r = sh("curl -s -o /dev/null -w '%%{http_code}' --max-time 5 "
               "--unix-socket %s 'http://localhost/v1/query?limit=1'" % sock,
               check=False)
        if r.stdout.strip() in ("200", "400"):
            t_health = now_ms()
            break
        time.sleep(0.2)

    # logpress's file path is a separate process against the same directory.
    marker = "logpress-coldstart-%d" % int(time.time())
    probe = os.path.join(HERE, ".probe.log")
    with open(probe, "w") as f:
        f.write("INFO %s probe\n" % marker)
    t_ingest = None
    r = subprocess.run([BIN, "ingest-file", "--data", store,
                        "--service", marker, probe],
                       capture_output=True, text=True, check=False)
    if r.returncode == 0:
        t_ingest = now_ms()

    t_query = None
    for _ in range(120):
        r = subprocess.run([BIN, "query", "--data", store, "--since", "100000d",
                            "--contains", marker, "--limit", "10"],
                           capture_output=True, text=True, check=False)
        if marker in r.stdout:
            t_query = now_ms()
            break
        time.sleep(0.2)

    cold = {
        "mode": "cold (binary already built, data directory deleted)",
        "process_spawn_returned_ms": t_up - t0,
        "http_query_server_answering_ms": (t_health - t0) if t_health else None,
        "listen": "unix socket; logpress refuses TCP without an auth token file",
        "first_ingest_ms": (t_ingest - t0) if t_ingest else None,
        "first_query_returned_the_record_ms": (t_query - t0) if t_query else None,
        "note": ("No image to pull, no account to create, no network fetch. "
                 "`cargo build --release` is excluded, as the OpenObserve "
                 "image pull is."),
    }

    time.sleep(settle)
    cpu, mem = sample_pid(proc.pid, sample_seconds, interval)
    threads = thread_count(proc.pid)

    proc.send_signal(signal.SIGTERM)
    try:
        proc.wait(timeout=30)
    except subprocess.TimeoutExpired:
        proc.kill()
    for p in (probe, sock):
        if os.path.exists(p):
            os.remove(p)
    shutil.rmtree(store, ignore_errors=True)
    return cold, stat_block(cpu, mem), 1, threads


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--sample-seconds", type=int, default=60)
    ap.add_argument("--interval", type=int, default=5)
    ap.add_argument("--settle", type=int, default=60)
    ap.add_argument("--out", default=os.path.join(
        REPO, "bench/results/openobserve-ops.json"))
    a = ap.parse_args()

    result = {
        "question": "What does each system cost to run, at the deployment "
                    "shape logpress actually targets: one node, one box?",
        "date": time.strftime("%Y-%m-%d"),
        "status": "IN PROGRESS",
        "host": {
            "ncpu": int(sh("docker info --format '{{.NCPU}}'").stdout.strip() or 0),
            "arch": sh("docker version --format '{{.Server.Arch}}'").stdout.strip(),
        },
        "install": install_sizes(),
    }

    print("openobserve: cold start + idle sampling", file=sys.stderr, flush=True)
    cold, idle, procs, threads, cid = oo_cold_start(
        a.sample_seconds, a.interval, a.settle)
    result["openobserve"] = {
        "version": "v0.92.2", "build_type": "opensource",
        "containers_running": 1,
        "processes_in_container": procs,
        "threads_in_container": threads,
        "cold_start": cold,
        "idle": idle,
    }

    print("logpress: cold start + idle sampling", file=sys.stderr, flush=True)
    cold, idle, procs, threads = lp_cold_start(
        a.sample_seconds, a.interval, a.settle)
    result["logpress"] = {
        "containers_running": 0,
        "processes": procs,
        "threads": threads,
        "cold_start": cold,
        "idle": idle,
    }

    result["status"] = "COMPLETE"
    with open(a.out, "w") as f:
        json.dump(result, f, indent=1)
    print("wrote %s" % a.out, file=sys.stderr)


if __name__ == "__main__":
    main()
