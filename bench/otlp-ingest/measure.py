#!/usr/bin/env python3
"""What the OTLP writer ingests per second: the path a deployment runs.

Every ingest figure in `bench/` comes from `ingest-file`, which hands two
stores the same raw bytes for a storage comparison; it is not the path a
deployment uses. Production reaches the writer over OTLP, and the two are
different code.

Three questions, one run each:

  * throughput, at one thread and at the machine's, over a real OTLP corpus
  * whether the stored bytes are the same at both, which is the gate the
    `ingest-file` path already has and this one did not
  * what the agent's peak resident set was at each thread count, because
    `threads = cores` buys its speed with per-worker buffers and a throughput
    number alone cannot say whether the fast setting fits on a small node

Counterbalanced `base new new base` per docs/DEVELOPING.md, since the machine
drifts. Usage:

    python3 bench/otlp-ingest/measure.py --out bench/out/otlp-ingest.json
"""

import argparse
import importlib.util
import json
import os
import statistics
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))


def _load(name):
    spec = importlib.util.spec_from_file_location(
        name, os.path.join(ROOT, "bench", "common", f"{name}.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


hostinfo = _load("hostinfo")
otlp = _load("otlp_load")


# Peak RSS matters because `threads = cores` gives every worker its own
# buffers; throughput alone cannot say whether that memory fits a small
# node.
#
# `otlp_load.load()` takes no wrapper argument and is shared with other
# harnesses, so this rebinds the `Popen` name it looks up, in this process
# only, to put `/usr/bin/time` in front of the one process it spawns. The
# wrapper forks and waits, so it adds no measured time: `load()` starts its
# clock after the agent is already accepting on the port.


def _child_of(pid):
    """The pid `/usr/bin/time` forked, or None.

    The wrapper forwards no signals, so SIGTERM must reach the agent itself,
    not the wrapper: otherwise the agent is orphaned with the port still
    bound and never seals its open block.
    """
    # Linux first, then BSD. An empty /proc answer still falls through: a
    # kernel without CONFIG_PROC_CHILDREN leaves the file blank, and treating
    # that as "no child" would signal the wrapper.
    try:
        with open(f"/proc/{pid}/task/{pid}/children") as f:
            kids = f.read().split()
        if kids:
            return int(kids[0])
    except OSError:
        pass
    p = subprocess.run(["pgrep", "-P", str(pid)], capture_output=True, text=True, check=False)
    kids = p.stdout.split()
    return int(kids[0]) if kids else None


class _Timed:
    """A Popen handle for the wrapper that signals the agent underneath it."""

    def __init__(self, proc):
        self._proc = proc

    def __getattr__(self, name):
        return getattr(self._proc, name)

    def send_signal(self, sig):
        # Resolved at call time, not at spawn: by the time anything signals
        # the agent it has long since forked, so there is no race to lose.
        kid = _child_of(self._proc.pid)
        os.kill(kid if kid else self._proc.pid, sig)


class _WrapAgent:
    """A stand-in for `subprocess` inside otlp_load. Only Popen differs."""

    def __init__(self, prefix):
        self._prefix = prefix

    def __getattr__(self, name):
        return getattr(subprocess, name)

    def Popen(self, argv, **kw):
        return _Timed(subprocess.Popen(self._prefix + list(argv), **kw))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--binary", default=os.path.join(ROOT, "target/release/logpress"))
    ap.add_argument("--corpus", default=os.path.join(ROOT, "bench/data/corpus30/otlp"))
    ap.add_argument("--days", type=int, default=30,
                    help="how many .otlpstream days to post")
    ap.add_argument("--threads", type=int, default=0,
                    help="the 'many' arm; 0 means the machine's parallelism")
    ap.add_argument("--port", type=int, default=4399)
    ap.add_argument("--out", default=os.path.join(ROOT, "bench/out/otlp-ingest.json"))
    a = ap.parse_args()

    if not os.path.exists(a.binary):
        sys.exit(f"{a.binary} is not built; cargo build --release")
    streams = [os.path.join(a.corpus, n)
               for n in sorted(os.listdir(a.corpus))[:a.days]]
    if not streams:
        sys.exit(f"no .otlpstream files under {a.corpus}")

    host = hostinfo.host()
    many = a.threads or host["cores"]
    work = os.path.join(ROOT, "bench/out/otlp-ingest-work")
    os.makedirs(work, exist_ok=True)

    # Checked before the four runs, not after: a missing wrapper means a
    # missing measurement, and finding that out at the end costs an hour.
    wrapper = hostinfo.time_wrapper()
    if wrapper is None:
        sys.exit("no /usr/bin/time that reports peak RSS was found, so the "
                 "agent's memory cannot be measured.\n"
                 "On Debian or Ubuntu: apt install time.")
    otlp.subprocess = _WrapAgent([wrapper[0], wrapper[1]])

    runs = []
    # base new new base: a drift in the machine lands on both arms equally,
    # not on whichever ran second.
    for arm in ("one", "many", "many", "one"):
        threads = 1 if arm == "one" else many
        data = os.path.join(work, f"data-{arm}")
        cfg = otlp.write_config(os.path.join(work, f"{arm}.toml"), threads)
        r = otlp.load(a.binary, data, cfg, a.port, streams)
        r["arm"] = arm
        r["threads"] = threads
        # The wrapper writes its report to the agent's stderr, which `load()`
        # points at this file. Read whole, not via `agent_log_tail`: GNU's -v
        # prints enough lines that a four-line tail would cut off the one
        # that matters. `peak_rss_bytes` normalises GNU's kilobytes to bytes,
        # so the two platforms are comparable.
        with open(data + ".agent.log") as f:
            log = f.read()
        r["peak_rss_bytes"] = hostinfo.peak_rss_bytes(log, wrapper[1])
        if r["peak_rss_bytes"] is None:
            sys.exit(f"{wrapper[0]} {wrapper[1]} reported no peak RSS for the "
                     f"{arm} arm.\nA null here is how this number silently "
                     f"stops existing, so the run stops instead.\n"
                     f"On Debian or Ubuntu: apt install time.\n"
                     f"{data}.agent.log tail:\n{log[-800:]}")
        r["stored"] = otlp.stored(data)
        r["stats"] = otlp.agent_stats(a.binary, data)
        events = r["stats"].get("events")
        if events:
            r["events"] = events
            r["events_per_sec"] = round(events / r["seconds"])
            r["bytes_per_event"] = round(
                r["stored"]["data_dir_bytes"] / events, 3)
        runs.append(r)
        print(f"  {arm:5} threads={threads:2}  {r['seconds']:8.2f}s  "
              f"{r.get('events_per_sec', '?'):>9} ev/s  "
              f"{r['peak_rss_bytes'] / 1e6:8.1f} MB  "
              f"{r['stored']['payload_sha256'][:12]}", flush=True)

    def arm(name, key):
        return [r[key] for r in runs if r["arm"] == name]

    digests = {r["stored"]["payload_sha256"] for r in runs}
    one, mny = statistics.mean(arm("one", "seconds")), statistics.mean(arm("many", "seconds"))

    out = {
        "question": "What does the OTLP writer ingest per second, and do its "
                    "stored bytes depend on the thread count?",
        "host": host,
        "corpus": {"path": a.corpus, "days": len(streams),
                   "requests": runs[0]["requests"],
                   "wire_bytes": runs[0]["wire_bytes"],
                   "events": runs[0].get("events")},
        "schedule": "one, many, many, one -- counterbalanced.",
        "runs": runs,
        "speedup": round(one / mny, 3) if mny else None,
        "peak_rss_bytes": {
            "one": round(statistics.mean(arm("one", "peak_rss_bytes"))),
            "many": round(statistics.mean(arm("many", "peak_rss_bytes"))),
            "measured_with": f"{wrapper[0]} {wrapper[1]}",
            "note": "the agent process at its peak, in BYTES on both platforms "
                    "-- BSD time reports bytes and GNU reports kilobytes, and a "
                    "harness that parses one and believes the other is wrong by "
                    "1024 and still looks plausible. This is what says whether "
                    "the thread count that wins on throughput is affordable on "
                    "a small node; it covers the whole process, so the buffers "
                    "are in it and so is everything else.",
        },
        "byte_identity": {
            "digests_seen": sorted(digests),
            "identical": len(digests) == 1,
            "reading": ("The thread count does not reach the stored bytes."
                        if len(digests) == 1 else
                        "THREAD COUNT CHANGED THE STORED BYTES. This is the "
                        "invariant the whole ingest path is built on; stop and "
                        "find out why before quoting any number in this file."),
        },
        "what_this_does_not_tell_you": [
            "Nothing about gRPC. This posts OTLP/HTTP protobuf.",
            "Nothing about a network: the sender is a local socket, so the wire "
            "is not the bottleneck and a real deployment's may be.",
            "Nothing about storage efficiency against another store -- corpus30 "
            "is synthetic. Use the Loghub corpora and `ingest-file` for that.",
        ],
    }
    os.makedirs(os.path.dirname(a.out), exist_ok=True)
    with open(a.out, "w") as f:
        json.dump(out, f, indent=1)
    print(f"\n  one={one:.2f}s  many={mny:.2f}s  speedup={out['speedup']}")
    print(f"  bytes identical across thread counts: {out['byte_identity']['identical']}")
    print(f"  wrote {a.out}")
    if not out["byte_identity"]["identical"]:
        sys.exit("stored bytes differ by thread count")


if __name__ == "__main__":
    main()
