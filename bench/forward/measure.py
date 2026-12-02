#!/usr/bin/env python3
"""What a collector absorbs when it receives forwarded blocks, and what that costs.

`docs/ARCHITECTURE.md:380` calls reseal "the most expensive thing a collector
does" and `:386-389` says the magnitude is unmeasured. It was: nothing under
`bench/` fed a collector a single block. Every ingest number in the tree is one
agent storing its own events, which is the path a *forwarder* runs, not the one
a collector runs.

Three questions, one instrument each.

  * **What does a collector absorb?** Events/sec, raw bytes/sec, sealed-block
    bytes/sec, blocks/sec, and its peak resident set.
  * **How does that compare with the same process doing ordinary ingest?**
    Same binary, same events, same store, same output -- only the input encoding
    differs: OTLP protobuf over HTTP against sealed blocks over the forward
    protocol. That is the comparison "most expensive thing a collector does"
    is implicitly making, and it had no number on either side.
  * **How much of the receive cost is per block rather than per event?**
    `reseal_peer_block` clones the peer's whole template map, global dictionary,
    stack table and key table once per block, clones the template map a second
    time into `decode_block`, and rebuilds a `KeyDict` from scratch -- all sized
    by the connection's inventory, none of it by what the block cites. No timer
    can be added from out here, so the harness varies the thing those costs are
    paid per: it holds the corpus and the collector fixed and changes the
    *sender's* block size, so the same events arrive as 8k-event blocks instead
    of 262k-event ones and every per-block cost is paid 32 times as often.

### How the receive side is isolated

A forwarding sender and a collector running at once measures the slower of the
two, and there is no way afterwards to say which it was. So the two phases are
separated: the sender is started with its upstream pointing at a port nothing is
listening on, and with a send queue large enough to hold the whole corpus. It
ingests the corpus, sealing and queueing every block in memory, and then goes
idle. Only then is the collector started, and the clock runs from the moment it
accepts its first connection. During the drain the sender does nothing but copy
bytes it already holds into a socket -- so the number that comes out is the
collector's, not the pipeline's.

### The ACK window, which is a ceiling on this and has to be checked

The receiver advertises `max_inflight_blocks = 4` (`ingest/writer.rs:2436`, and
the sender takes the smaller of that and its own), and a block is only
acknowledged after a group commit -- `ingest.fsync_interval_ms`, 100 ms by
default. So no more than 4 blocks can be released per commit interval, which
caps delivery at `4 * 1000 / fsync_interval_ms` blocks/sec whatever reseal
costs. At the default 262k-event block size that ceiling is 10.5M events/sec and
irrelevant. At 8k-event blocks it is 327k events/sec, close to the measured
reseal rate, so the block-size experiment would be measuring the ACK window
rather than the clones. It therefore runs both of its arms with the collector's
commit interval at 10 ms, which lifts the ceiling by 10x at both sizes; the
ceiling is computed and recorded beside every arm so a reader can check the
headroom rather than take this paragraph's word for it.

Counterbalanced `base new new base` per docs/DEVELOPING.md, one block of four
runs per question by default. Usage:

    python3 bench/forward/measure.py --out bench/out/forward.json
    python3 bench/forward/measure.py --days 10 --blocks 3

This writes the numbers. `bench/forward/result.py` turns one of its runs into
`bench/results/forward.json`, which is the file a person reads. They are kept
apart so this one has no opinion, and the published file cannot contain a
figure that was typed rather than measured.
"""

import argparse
import glob
import hashlib
import importlib.util
import json
import os
import shutil
import signal
import socket
import sqlite3
import statistics
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))


def _load(name):
    spec = importlib.util.spec_from_file_location(
        name, os.path.join(ROOT, "bench", "common", f"{name}.py"))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


hostinfo = _load("hostinfo")
scratch = _load("scratch")
otlp = _load("otlp_load")
tinyotlp = _load("tinyotlp")
stamp = _load("stamp")


# ------------------------------------------------------------------ processes

def free_port():
    """A port nothing is listening on right now.

    Racy in principle, as `crates/agent/tests/forward.rs::free_port` says of the
    same trick. A fixed port is worse: this harness runs three processes and is
    itself run beside other work.
    """
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


def sock_path(tag):
    """An AF_UNIX path for an agent's control socket.

    In the system temp directory, not the bench scratch directory: no
    measured byte is ever written through a rendezvous point, so tmpfs
    cannot flatter a number, and the path has a hard kernel limit of 104
    bytes on macOS and 108 on Linux that a repo-relative scratch path under
    a deep checkout can exceed.
    """
    return os.path.join(tempfile.gettempdir(), f"lp-fwd-{os.getpid()}-{tag}.sock")


def child_of(pid):
    """The pid `/usr/bin/time` forked, or None.

    Neither GNU's wrapper nor BSD's forwards signals, so signalling the
    wrapper kills the wrapper. The agent is then orphaned with its port
    still bound, the shutdown path never seals the open block, and the
    wrapper -- dead before its child -- prints no resource line at all,
    which is how the peak-RSS field silently stops existing.
    """
    # Linux first, then BSD. An empty answer from /proc falls through rather
    # than returning: a kernel built without CONFIG_PROC_CHILDREN has the file
    # and leaves it blank, and reading that as "no child" signals the wrapper.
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


class Agent:
    """One agent process under the peak-RSS wrapper, with its log."""

    def __init__(self, argv, logpath, env):
        self.logpath = logpath
        self.log = open(logpath, "w")
        self.proc = subprocess.Popen(argv, env=env, stdout=subprocess.DEVNULL,
                                     stderr=self.log)

    def stop(self, timeout=900):
        """SIGTERM the agent -- not the wrapper in front of it -- and wait.

        SIGTERM rather than SIGKILL because the shutdown path seals the open
        block and writes the counters out. A killed agent loses both, which
        would make the stored bytes depend on how this harness ended.
        """
        if self.proc.poll() is None:
            kid = child_of(self.proc.pid)
            os.kill(kid if kid else self.proc.pid, signal.SIGTERM)
            self.proc.wait(timeout=timeout)
        self.log.close()
        return open(self.logpath).read()


def wait_listening(port, seconds=30):
    deadline = time.time() + seconds
    while time.time() < deadline:
        try:
            s = socket.create_connection(("127.0.0.1", port), timeout=1)
            s.close()
            return True
        except OSError:
            time.sleep(0.02)
    return False


def wait_http(port, seconds=60):
    import http.client
    deadline = time.time() + seconds
    while time.time() < deadline:
        try:
            c = http.client.HTTPConnection("127.0.0.1", port, timeout=600)
            c.connect()
            return c
        except OSError:
            time.sleep(0.05)
    return None


# --------------------------------------------------------------------- probes

def progress(data):
    """Blocks, events and payload bytes a store holds *right now*.

    Read straight out of the day files rather than through `logpress stats`,
    because this is polled ten times a second against a live store and a process
    spawn per poll would be part of what is being measured. Read-only URI on a
    WAL database (`store/mod.rs:199`), so it neither blocks the writer nor is
    blocked by it. `logpress stats --json` still produces every published
    figure; this only decides when the run stopped making progress.
    """
    blocks = events = payload = 0
    for day in glob.glob(os.path.join(data, "logs-*.db")):
        try:
            con = sqlite3.connect(f"file:{day}?mode=ro", uri=True)
        except sqlite3.Error:
            continue
        try:
            row = con.execute(
                "SELECT count(*), coalesce(sum(n_events),0), "
                "coalesce(sum(length(payload)),0) FROM blocks").fetchone()
            blocks += row[0]
            events += row[1]
            payload += row[2]
        except sqlite3.Error:
            # A day file that exists but has no tables yet. Not an error.
            pass
        finally:
            con.close()
    return blocks, events, payload


def watch(data, quiet_secs, limit_secs, poll=0.1):
    """Run the clock until `data` stops growing. Returns what it saw.

    `elapsed` ends at the last poll that saw the store grow, not at the moment
    the quiet period expired, so the idle wait is not charged to the throughput.
    `events` is the count at that same instant. Both refer to the same interval,
    so their ratio is a rate over work that was really done -- what is left out
    is whatever is still in the builder unsealed, and that is reported as
    `tail_events` rather than folded into either.
    """
    t0 = time.time()
    seen_blocks = seen_events = seen_payload = 0
    t_last = t0
    marks = []
    while time.time() - t0 < limit_secs:
        b, e, p = progress(data)
        if e > seen_events:
            marks.append(round(time.time() - t0, 3))
            seen_blocks, seen_events, seen_payload = b, e, p
            t_last = time.time()
        elif seen_events and time.time() - t_last > quiet_secs:
            break
        time.sleep(poll)
    return {
        "elapsed": round(t_last - t0, 3),
        "blocks": seen_blocks,
        "events": seen_events,
        "payload_bytes": seen_payload,
        "seal_marks": marks,
        "poll_secs": poll,
        "timed_out": time.time() - t0 >= limit_secs,
    }


def intervals(marks, block_events):
    """Per-block absorb times, from the moments the collector sealed.

    Every gap between two consecutive seals is one block of exactly
    `block_events` events going in, so the gaps are a series of independent
    measurements of the same quantity rather than one number. That matters more
    than it looks: this machine is shared with other work, and a run that stalls
    for four seconds in its second block still finishes, and still divides a
    whole corpus by a whole wall clock, and comes out 40% slow with nothing in
    the file to say why. The MEDIAN gap is the rate the collector sustains; the
    max beside it is what the interference was.

    The first mark is excluded: it is the time to the first seal, which
    carries process warm-up, the first connection and an empty template
    table. It is recorded separately as `first_seal_secs`.
    """
    gaps = [round(marks[i] - marks[i - 1], 4) for i in range(1, len(marks))]
    if not gaps:
        return None
    med = statistics.median(gaps)
    return {
        "n": len(gaps),
        "block_events": block_events,
        "median_secs": round(med, 4),
        "min_secs": min(gaps),
        "max_secs": max(gaps),
        "secs": gaps,
        "steady_events_per_sec": round(block_events / med),
        "steady_us_per_event": round(med * 1e6 / block_events, 4),
    }


class LoadSampler:
    """The machine's one-minute load average, for as long as the runs take.

    Recorded because every result file in this tree is supposed to say what else
    was happening, and "two other agents were working" is a memory rather than a
    measurement. `os.getloadavg` exists on macOS and Linux; where it does not,
    the field says so instead of being quietly absent.
    """

    def __init__(self, every=5.0):
        import threading
        self.every = every
        self.samples = []
        self.stop = threading.Event()
        self.thread = threading.Thread(target=self._run, daemon=True)

    def _run(self):
        while not self.stop.is_set():
            try:
                self.samples.append(round(os.getloadavg()[0], 2))
            except (OSError, AttributeError):
                return
            self.stop.wait(self.every)

    def start(self):
        self.thread.start()
        return self

    def report(self, cores):
        self.stop.set()
        self.thread.join(timeout=self.every + 1)
        if not self.samples:
            return {"available": False,
                    "why": "os.getloadavg() is not available on this platform"}
        return {
            "available": True,
            "one_minute_load": {
                "n": len(self.samples),
                "every_secs": self.every,
                "min": min(self.samples),
                "median": round(statistics.median(self.samples), 2),
                "max": max(self.samples),
                "samples": self.samples,
            },
            "cores": cores,
            "reading": ("Sampled across the whole schedule. A median well below "
                        "the core count does not mean the machine was idle -- a "
                        "single competing build lands on one run and not the "
                        "others, which is what the per-block seal intervals are "
                        "recorded for."),
        }


def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def dir_bytes(path):
    return sum(os.path.getsize(os.path.join(r, f))
               for r, _, fs in os.walk(path) for f in fs)


# ------------------------------------------------------------------------ auth

def auth_add(binary, collector_data, label):
    """Mint a sender credential in the collector's store. Returns (id, secret).

    Both arms need this, not only the forwarding one, and that is the part that
    is easy to get wrong. The agent refuses to bind a *network* ingest endpoint
    while no credential exists -- the check is on `Endpoint::is_network()`, so
    `tcp:` trips it and a unix socket does not -- and both arms here start
    their collector with `--listen tcp:127.0.0.1:...`. The OTLP arm never
    forwards anything and still cannot start without this.

    Minted into the OTLP arm's collector rather than dropping its `--listen`:
    the whole point of that arm is that it is the same process, the same
    store and the same listeners as the reseal arm with only the input
    encoding changed. A collector configured differently in one arm would
    make the headline A/B a comparison of two configurations.

    **Before the collector starts, never during.** `Store::open_with` takes an
    exclusive `flock` on the data directory, so a mint attempted while the
    collector holds it blocks or fails; `crates/agent/tests/forward.rs:138-142`
    records the same ordering constraint for the same reason.

    `--data` is passed explicitly because it must be. `auth add` resolves its
    directory from `server.data_dir`, which defaults to `./logpress-data`, while
    a bare `logpress collector` uses `./logpress-collector-data` -- so omitting
    it mints a credential into a store the collector will never read, and the
    failure is the collector refusing to bind with a freshly minted credential
    sitting in a different directory.
    """
    p = subprocess.run([binary, "--data", collector_data, "auth", "add",
                        "--label", label],
                       capture_output=True, text=True, env=otlp.clean_env(), check=False)
    if p.returncode != 0:
        sys.exit(f"`logpress auth add` failed in {collector_data}:\n"
                 f"{p.stderr[-2000:]}")
    # Parsed by leading token rather than by column, because the two lines are
    # `println!("sender_id  {}")` and `println!("secret     {}")` and counting
    # their spaces here would break on a change nobody would think to look for.
    fields = {}
    for line in p.stdout.splitlines():
        parts = line.split()
        if len(parts) == 2 and parts[0] in ("sender_id", "secret"):
            fields[parts[0]] = parts[1]
    if len(fields) != 2:
        sys.exit(f"could not read a credential out of `logpress auth add`:\n"
                 f"{p.stdout[:1000]}")
    return fields["sender_id"], fields["secret"]


def sender_credential(binary, collector_data, work, tag):
    """A credential for `tag`'s sender, and the `[forward]` lines that use it.

    The secret goes in a file of its own because there is no other way to give
    it: `docs/CONFIGURATION.md` records that `forward.sender_id` and
    `forward.secret_file` have no environment-variable overrides, so both have
    to come out of the TOML.
    """
    sender_id, secret = auth_add(binary, collector_data,
                                 f"bench/forward {tag}")
    path = os.path.join(work, f"{tag}-forward.secret")
    with open(path, "w") as f:
        f.write(secret)
    return (f'sender_id = "{sender_id}"\n'
            f'secret_file = "{path}"\n')


# ----------------------------------------------------------------------- arms

def post(conn, streams):
    """Every frame of every stream, in order. Returns seconds and byte counts."""
    posted = wire = 0
    started = time.time()
    for stream in streams:
        for body in otlp.frames(stream):
            conn.request("POST", "/v1/logs", body,
                         {"Content-Type": "application/x-protobuf",
                          "Content-Length": str(len(body))})
            resp = conn.getresponse()
            payload = resp.read()
            if resp.status != 200:
                sys.exit(f"the receiver returned {resp.status}: {payload[:200]!r}")
            posted += 1
            wire += len(body)
    # Every 200 means fsynced; the clock stops here, before the shutdown seal.
    return round(time.time() - started, 3), posted, wire


def run_otlp(a, work, wrapper, streams, tag):
    """One collector, fed the corpus over OTLP/HTTP. The ordinary-ingest side."""
    data = os.path.join(work, f"{tag}-collector")
    shutil.rmtree(data, ignore_errors=True)
    os.makedirs(data)
    cport, oport = free_port(), free_port()
    # Nothing forwards into this arm and it still needs a credential: the bind
    # refusal is about the endpoint being reachable, not about anyone using it.
    # See `auth_add` for why the `--listen` is not simply dropped here instead.
    auth_add(a.binary, data, f"bench/forward {tag} (otlp arm, unused)")
    coll = Agent(
        [wrapper[0], wrapper[1], a.binary, "--data", data, "collector",
         "--listen", f"tcp:127.0.0.1:{cport}",
         "--otlp-listen", f"tcp:127.0.0.1:{oport}"],
        os.path.join(work, f"{tag}-collector.log"),
        otlp.clean_env({"LOGPRESS_BLOCK_EVENTS": str(a.collector_block_events),
                        "LOGPRESS_FSYNC_INTERVAL_MS": str(a.fsync_ms)}))
    conn = wait_http(oport)
    if conn is None:
        coll.stop()
        sys.exit(f"the collector never accepted OTLP on {oport}:\n"
                 f"{otlp.tail(coll.logpath)}")

    # The store clock and the post clock start together, so the two arms of the
    # headline A/B are measured by the same instrument.
    import threading
    result = {}
    t = threading.Thread(
        target=lambda: result.update(
            watch(data, a.quiet_secs, a.limit_secs)))
    t.start()
    seconds, posted, wire = post(conn, streams)
    conn.close()
    t.join()

    log = coll.stop()
    return _finish(a, tag, "otlp", result, log, wrapper, data, {
        "post_seconds": seconds,
        "otlp_requests": posted,
        "otlp_wire_bytes": wire,
    })


def run_reseal(a, work, wrapper, streams, tag, sender_block_events, fsync_ms):
    """A sender that queues the whole corpus, then a collector that drains it."""
    sdata = os.path.join(work, f"{tag}-sender")
    cdata = os.path.join(work, f"{tag}-collector")
    for d in (sdata, cdata):
        shutil.rmtree(d, ignore_errors=True)
        os.makedirs(d)
    cport, oport = free_port(), free_port()

    # Minted here, before either process starts, because it is needed by both
    # and by the sender first: the collector will refuse to bind without it, and
    # the sender will refuse to start without the two lines it produces.
    credential = sender_credential(a.binary, cdata, work, tag)

    cfg = os.path.join(work, f"{tag}-sender.toml")
    with open(cfg, "w") as f:
        f.write(f'[forward]\nupstream = "tcp:127.0.0.1:{cport}"\n'
                + credential
                # Large enough that the whole corpus fits: the queue drops its
                # OLDEST entries when full, silently, and a run that lost blocks
                # would look like a fast one rather than a broken one. The
                # delivery gate below is what actually proves nothing was lost.
                + f'max_queued_bytes = {a.queue_bytes}\n'
                # The forwarder is in connect-refused backoff for the whole
                # ingest phase; this bounds how long it waits after the
                # collector appears. That wait is inside the measured interval,
                # so it is a bias, and it is recorded as one.
                f'reconnect_initial_ms = 20\nreconnect_max_ms = {a.reconnect_max_ms}\n')

    # Phase 1: the sender ingests and queues, with nothing listening upstream.
    sender = Agent(
        [wrapper[0], wrapper[1], a.binary, "--config", cfg, "--data", sdata,
         "run", "--socket", sock_path(tag),
         "--otlp-listen", f"tcp:127.0.0.1:{oport}"],
        os.path.join(work, f"{tag}-sender.log"),
        otlp.clean_env({"LOGPRESS_BLOCK_EVENTS": str(sender_block_events)}))
    conn = wait_http(oport)
    if conn is None:
        sender.stop()
        sys.exit(f"the sender never accepted OTLP on {oport}:\n"
                 f"{otlp.tail(sender.logpath)}")
    fill_seconds, posted, wire = post(conn, streams)
    conn.close()

    # The last partial block seals on its age trigger, not on a count, so wait
    # storage.block_max_age_ms out and then until the sender's store is still.
    time.sleep(a.block_max_age_ms / 1000.0 + 0.5)
    stable = 0
    last = -1
    while stable < 10:
        _, e, _ = progress(sdata)
        stable = stable + 1 if e == last else 0
        last = e
        time.sleep(0.1)
    s_blocks, s_events, s_payload = progress(sdata)
    if s_events == 0:
        sender.stop()
        sys.exit(f"the sender sealed nothing:\n{otlp.tail(sender.logpath)}")
    # The queue drops its OLDEST entries when full and says nothing, so a
    # too-small `--queue-bytes` reads downstream as a fast run rather than a
    # broken one. `delivery.complete` catches it after the fact; this catches it
    # here, with the arithmetic, before ten minutes are spent on the drain.
    # Checked rather than assumed because the default is a fixed number and the
    # corpus is a flag -- `--days 30` is three times what it was sized for.
    if s_payload > a.queue_bytes * 0.8:
        sender.stop()
        sys.exit(
            f"the sender sealed {s_payload:,} bytes into a queue of "
            f"{a.queue_bytes:,}. Above 80% the oldest blocks start being "
            f"dropped silently and the drain would measure less work than it "
            f"claims. Raise --queue-bytes, or lower --days -- but note the "
            f"per-setting ceiling from `222904b` is a quarter of this machine's "
            f"memory, so the answer above a few GiB is fewer days.")

    # Phase 2: the collector appears and the queue drains into it. The clock
    # starts once it is accepting, so its process startup is not in the number.
    coll = Agent(
        [wrapper[0], wrapper[1], a.binary, "--data", cdata, "collector",
         "--listen", f"tcp:127.0.0.1:{cport}"],
        os.path.join(work, f"{tag}-collector.log"),
        otlp.clean_env({"LOGPRESS_BLOCK_EVENTS": str(a.collector_block_events),
                        "LOGPRESS_FSYNC_INTERVAL_MS": str(fsync_ms)}))
    if not wait_listening(cport):
        coll.stop()
        sender.stop()
        sys.exit(f"the collector never listened on {cport}:\n"
                 f"{otlp.tail(coll.logpath)}")
    seen = watch(cdata, a.quiet_secs, a.limit_secs)

    clog = coll.stop()
    slog = sender.stop()
    out = _finish(a, tag, "reseal", seen, clog, wrapper, cdata, {
        "sender_block_events": sender_block_events,
        "sender_fill_seconds": fill_seconds,
        "otlp_requests": posted,
        "otlp_wire_bytes": wire,
        "sender_sealed": {"blocks": s_blocks, "events": s_events,
                          "payload_bytes": s_payload},
        "sender_peak_rss_bytes": hostinfo.peak_rss_bytes(slog, wrapper[1]),
        "sender_stats": otlp.agent_stats(a.binary, sdata),
        # The sender's fill is a second, independent OTLP ingest rate for the
        # same corpus and the same binary, in a different process and over every
        # event rather than the first block. It costs nothing to record and it
        # is the check on the OTLP arm of the headline A/B.
        "otlp_fill_events_per_sec": round(s_events / fill_seconds)
        if fill_seconds else None,
    })
    out["fsync_interval_ms"] = fsync_ms
    # The ceiling the ACK window puts on delivery, whatever reseal costs.
    out["ack_window_ceiling"] = {
        "max_inflight_blocks": 4,
        "blocks_per_sec": round(4 * 1000.0 / fsync_ms, 1),
        "events_per_sec": round(4 * 1000.0 / fsync_ms * sender_block_events),
        "headroom_x": round(
            (4 * 1000.0 / fsync_ms * sender_block_events)
            / out["events_per_sec"], 2) if out["events_per_sec"] else None,
    }
    # Every event the sender sealed must arrive. A shortfall means the queue
    # dropped blocks or the drain was cut short, and either makes the rate above
    # a rate for less work than it claims.
    got = out["collector_stats"].get("events")
    out["delivery"] = {
        "sender_events": s_events,
        "collector_events": got,
        "complete": got == s_events,
    }
    # The same events, stored twice: once by the agent that mined them and once
    # by the collector that resealed them. ARCHITECTURE.md:381-384 expects the
    # second to be the smaller. Recorded per run because it is free here and
    # nothing else in the tree has ever put the two side by side.
    ss, cs = out["sender_stats"], out["collector_stats"]
    sb, cb = ss.get("stored_bytes"), cs.get("stored_bytes")
    out["store_comparison"] = {
        "sender_stored_bytes": sb,
        "collector_stored_bytes": cb,
        "collector_over_sender_pct": round((cb / sb - 1) * 100, 3)
        if sb and cb else None,
        "sender_global_dict": ss.get("global_dict"),
        "collector_global_dict": cs.get("global_dict"),
        "sender_templates": ss.get("templates"),
        "collector_templates": cs.get("templates"),
        "sender_attr_keys": ss.get("attr_keys"),
        "collector_attr_keys": cs.get("attr_keys"),
    }
    return out


def _finish(a, tag, kind, seen, log, wrapper, data, extra):
    """The figures every arm reports, from the same fields on both sides."""
    stats = otlp.agent_stats(a.binary, data)
    rss = hostinfo.peak_rss_bytes(log, wrapper[1])
    if rss is None:
        sys.exit(f"{wrapper[0]} {wrapper[1]} reported no peak RSS for {tag}.\n"
                 f"A null here is how this number silently stops existing, so "
                 f"the run stops instead.\nOn Debian or Ubuntu: apt install "
                 f"time.\n{log[-800:]}")
    el = seen["elapsed"] or float("nan")
    # raw_bytes is the uncompressed log text the events came from. It is the one
    # size both arms have in the same units, so it is what a MiB/sec comparison
    # between them has to be built on.
    raw = stats.get("raw_bytes") or 0
    final_events = stats.get("events") or 0
    share = seen["events"] / final_events if final_events else 0
    out = {
        "arm": kind,
        "tag": tag,
        "seconds": seen["elapsed"],
        "events": seen["events"],
        "events_per_sec": round(seen["events"] / el) if el == el else None,
        "collector_blocks": seen["blocks"],
        "collector_blocks_per_sec": round(seen["blocks"] / el, 2) if el == el else None,
        "stored_payload_bytes": seen["payload_bytes"],
        "stored_mib_per_sec": round(seen["payload_bytes"] / el / (1 << 20), 3)
        if el == el else None,
        "raw_mib_per_sec": round(raw * share / el / (1 << 20), 3) if el == el else None,
        "first_seal_secs": seen["seal_marks"][0] if seen["seal_marks"] else None,
        "block_interval": intervals(seen["seal_marks"], a.collector_block_events),
        "tail_events": final_events - seen["events"],
        "peak_rss_bytes": rss,
        "seal_marks": seen["seal_marks"],
        "poll_secs": seen["poll_secs"],
        "timed_out": seen["timed_out"],
        "collector_stats": stats,
        "collector_dir_bytes": dir_bytes(data),
    }
    out.update(extra)
    if kind == "reseal":
        s = extra["sender_sealed"]
        # Peer blocks the collector took in, and the sealed bytes it took in
        # with them -- the "MiB/sec of sealed blocks" the question asks for.
        # Prorated by the share of the sender's events that had landed when the
        # clock stopped, because peer blocks are not individually observable
        # from outside: the collector re-seals on its own boundaries.
        peer_share = seen["events"] / s["events"] if s["events"] else 0
        out["peer_blocks_absorbed"] = round(s["blocks"] * peer_share, 1)
        out["peer_blocks_per_sec"] = round(s["blocks"] * peer_share / el, 2) \
            if el == el else None
        out["sealed_bytes_absorbed"] = round(s["payload_bytes"] * peer_share)
        out["sealed_mib_per_sec"] = round(
            s["payload_bytes"] * peer_share / el / (1 << 20), 3) if el == el else None
        out["us_per_peer_block"] = round(el * 1e6 / (s["blocks"] * peer_share), 1) \
            if peer_share and el == el else None
    out["us_per_event"] = round(el * 1e6 / seen["events"], 4) \
        if seen["events"] and el == el else None
    # Promoted out of block_interval so every summary can key on it. This is the
    # figure to quote: a whole-run mean on a shared machine is a mean over
    # whatever else was running.
    if out["block_interval"]:
        out["steady_events_per_sec"] = out["block_interval"]["steady_events_per_sec"]
        out["steady_us_per_event"] = out["block_interval"]["steady_us_per_event"]
    return out


# --------------------------------------------------------------------- smoke

def smoke(a):
    """One minimal reseal run, to prove this harness still works at all.

    Hardening elsewhere can silently break this harness at startup -- a
    collector refusing to bind with no credential, or a memory ceiling under
    `forward.max_queued_bytes` -- and a run that gets as far as delivering one
    block has already proved those parts still work.

    So this is not a measurement and must never be read as one. The block sizes
    are wrong, the corpus is synthetic and tiny, and the whole thing takes about
    twenty seconds. What it asserts is exactly the set of things that were
    silently false yesterday:

      * the binary starts as a collector on a TCP endpoint, which needs a minted
        credential;
      * the sender's generated config passes `Config::validate`, which needs
        `sender_id`, `secret_file`, and a queue under the ceiling;
      * a sender authenticates to a collector and blocks arrive;
      * every event the sender sealed reaches the collector.

    It synthesises its own corpus rather than reading `bench/data/corpus30`,
    which is gitignored and 4.6 GB. A smoke test that needs the corpus is a
    smoke test that never runs in CI, which is the one place it earns its keep.
    """
    wrapper = hostinfo.time_wrapper()
    if wrapper is None:
        sys.exit("no /usr/bin/time that reports peak RSS was found. The harness "
                 "needs it for every run, so the smoke check needs it too.\n"
                 "On Debian or Ubuntu: apt install time.")
    work = scratch.scratch("forward-smoke")
    stream = tinyotlp.write_stream(
        os.path.join(work, "corpus", "smoke.otlpstream"), a.smoke_events)
    print(f"smoke: {a.smoke_events:,} synthetic events, "
          f"{os.path.getsize(stream):,} bytes of OTLP protobuf\n"
          f"binary: {a.binary}\nwork:   {work}\n", flush=True)

    # Small enough to seal several blocks out of a corpus this size, so the
    # per-block receive path really is exercised rather than skipped.
    a.collector_block_events = a.smoke_events // 4 or 1
    a.queue_bytes = 64 << 20
    a.quiet_secs = 1.0
    a.limit_secs = 180.0

    r = run_reseal(a, work, wrapper, [stream], "smoke",
                   a.smoke_events // 4 or 1, 10)

    d = r["delivery"]
    if not d["complete"]:
        sys.exit(f"smoke FAILED: the sender sealed {d['sender_events']} events "
                 f"and the collector holds {d['collector_events']}.")
    print(f"\n  smoke OK -- {d['collector_events']:,} events delivered through "
          f"{r['peer_blocks_absorbed']:.0f} peer blocks in {r['seconds']:.1f}s, "
          f"collector peak RSS {r['peak_rss_bytes'] / 1e6:.0f} MB")
    return 0


# ---------------------------------------------------------------------- main

def schedule(base, new, blocks):
    """`base new new base`, repeated. docs/DEVELOPING.md's ordering.

    Alternating is not enough on its own: this machine's speed wanders by
    several percent over minutes, so the second run of a pair carries whatever
    happened during the first, and running base first every round hands all of
    it to new.
    """
    return [base, new, new, base] * blocks


def summarise(runs, base, new, key="steady_events_per_sec"):
    """Both sides of an A/B, compared on medians.

    Median rather than mean: four runs a side on a machine shared with other
    work, and one stalled run drags a mean somewhere no run went. Both are
    written out so a reader can see whether the choice mattered.
    """
    b = [r[key] for r in runs if r["tag"].startswith(base) and r.get(key)]
    n = [r[key] for r in runs if r["tag"].startswith(new) and r.get(key)]
    if not b or not n:
        return None

    def side(v):
        return {"median": round(statistics.median(v)),
                "mean": round(statistics.mean(v)),
                "runs": v,
                "spread_pct": round((max(v) - min(v)) / statistics.median(v) * 100, 2)}

    mb, mn = statistics.median(b), statistics.median(n)
    return {
        base: side(b),
        new: side(n),
        "new_over_base": round(mn / mb, 4),
        "change_pct": round((mn / mb - 1) * 100, 2),
        # What this run could have resolved: the wider of the two sides' own
        # spreads. A difference smaller than it has not been measured.
        "resolution_pct": round(max((max(b) - min(b)) / mb,
                                    (max(n) - min(n)) / mn) * 100, 2),
    }


def split_per_block(runs, big, small):
    """Solve the two-point line for the per-block and per-event terms.

    Receiving `E` events as blocks of `B` costs `E * (per_event + per_block/B)`
    seconds if the cost is linear in both, which is the model the code supports:
    every clone, the `KeyDict` rebuild and `decode_block`'s own setup happen once
    a block, and everything in the `repack` loop happens once an event. Two block
    sizes then determine both terms:

        t(small) - t(big) = per_block * (1/small - 1/big)

    What this CANNOT do is say which per-block cost it found. The four peer-table
    clones, the fifth into `decode_block` and the `KeyDict` rebuild are in it,
    and so are `decode_block`'s header and column-directory parse, a zstd frame
    per column, and `intern_resource`/`intern_scope`/`intern_context` in the
    builder. Only a timer inside the process separates those.
    """
    def side(tag):
        return sorted(r["steady_us_per_event"] for r in runs
                      if r["tag"].startswith(tag) and r.get("steady_us_per_event"))

    b, s = side("big"), side("small")
    if not b or not s:
        return None
    lever = 1.0 / small - 1.0 / big
    tb, ts = statistics.median(b), statistics.median(s)
    per_block_us = (ts - tb) / lever
    # The same solve at the two extremes the runs actually reached. A single
    # number here would hide that this A/B's own spread is nearly as wide as the
    # effect it is measuring, which is the fact a reader most needs.
    lo = (min(s) - max(b)) / lever
    hi = (max(s) - min(b)) / lever
    return {
        "model": "us_per_event_observed = per_event + per_block / block_events",
        "per_block_us": round(per_block_us, 1),
        "per_block_us_range": [round(lo, 1), round(hi, 1)],
        "per_event_us": round(tb - per_block_us / big, 4),
        "steady_us_per_event": {"big": round(tb, 4), "small": round(ts, 4),
                                "big_runs": b, "small_runs": s},
        "share_of_receive_cost_at": {
            str(big): round(per_block_us / big / tb * 100, 2),
            str(small): round(per_block_us / small / ts * 100, 2),
            f"{big}_range_pct": [round(lo / big / tb * 100, 2),
                                 round(hi / big / tb * 100, 2)],
        },
        "reading": ("What fraction of the receive side is paid per block rather "
                    "than per event, at each block size. It is an upper bound on "
                    "what removing the peer-table clones could win, because "
                    "decode_block's own per-block work is inside the same term."),
    }


def main():
    ap = argparse.ArgumentParser(
        description="Measure a collector receiving forwarded blocks.",
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog="Two counterbalanced A/Bs: how the collector is fed (OTLP against "
               "forwarded blocks), and how big the sender's blocks are (per-block "
               "cost against per-event cost).")
    ap.add_argument("--binary", default=os.path.join(ROOT, "target/release/logpress"))
    ap.add_argument("--corpus", default=os.path.join(ROOT, "bench/data/corpus30/otlp"))
    ap.add_argument("--days", type=int, default=10,
                    help="how many .otlpstream days to send (default 10, "
                         "about 4M events)")
    ap.add_argument("--blocks", type=int, default=1,
                    help="counterbalanced blocks of four runs per question")
    ap.add_argument("--collector-block-events", type=int, default=262144,
                    help="the collector's own seal size. Identical in every "
                         "arm, so it is never what an A/B is measuring.")
    ap.add_argument("--big", type=int, default=262144,
                    help="the sender's block size, big arm")
    ap.add_argument("--small", type=int, default=8192,
                    help="the sender's block size, small arm")
    ap.add_argument("--fsync-ms", type=int, default=100,
                    help="the collector's group-commit interval for the "
                         "headline A/B (the shipped default)")
    ap.add_argument("--sweep-fsync-ms", type=int, default=10,
                    help="the same for the block-size A/B, where the ACK window "
                         "would otherwise be the ceiling at the small size")
    ap.add_argument("--block-max-age-ms", type=int, default=5000,
                    help="storage.block_max_age_ms as the agent defaults it; "
                         "how long the harness waits for the sender's tail")
    # No single memory setting may ask for more than a quarter of the
    # machine's physical memory, so this has to actually fit the sealed
    # payload the sender queues rather than just being "large enough".
    # 512 MiB comfortably covers the default ten-day run and leaves headroom
    # even on a machine that reports no memory at all. The check after the
    # fill phase is what makes this a bound rather than a guess.
    ap.add_argument("--queue-bytes", type=int, default=1 << 29)
    ap.add_argument("--reconnect-max-ms", type=int, default=100)
    ap.add_argument("--quiet-secs", type=float, default=4.0,
                    help="a store still for this long is finished")
    ap.add_argument("--limit-secs", type=float, default=900.0)
    ap.add_argument("--skip-feed", action="store_true",
                    help="only the block-size A/B")
    ap.add_argument("--skip-sweep", action="store_true",
                    help="only the OTLP-against-forwarded A/B")
    ap.add_argument("--out", default=os.path.join(ROOT, "bench/out/forward.json"))
    ap.add_argument("--smoke", action="store_true",
                    help="prove the harness still runs -- one tiny reseal over a "
                         "synthetic corpus, no measurement, no result file. This "
                         "is what scripts/bench-check.py --smoke invokes.")
    ap.add_argument("--smoke-events", type=int, default=20000,
                    help="events the smoke run synthesises (default 20,000)")
    a = ap.parse_args()

    if not os.path.exists(a.binary):
        sys.exit(f"{a.binary} is not built; cargo build --release")
    if a.smoke:
        return smoke(a)
    if not os.path.isdir(a.corpus):
        sys.exit(f"no corpus at {a.corpus}")
    streams = [os.path.join(a.corpus, n)
               for n in sorted(os.listdir(a.corpus))
               if n.endswith(".otlpstream")][:a.days]
    if not streams:
        sys.exit(f"no .otlpstream files under {a.corpus}")

    # Before any run rather than after them: a missing wrapper is a missing
    # measurement, and finding that out at the end costs the whole campaign.
    wrapper = hostinfo.time_wrapper()
    if wrapper is None:
        sys.exit("no /usr/bin/time that reports peak RSS was found, so the "
                 "collector's memory cannot be measured.\n"
                 "On Debian or Ubuntu: apt install time.")

    host = hostinfo.host()
    work = scratch.scratch("forward")
    # Copied, not referenced: three other agents are editing this tree, and a
    # rebuild between run one and run four would silently make the A/B a
    # comparison of two binaries.
    binary_sha = sha256_file(a.binary)
    pinned = os.path.join(work, "logpress")
    shutil.copy2(a.binary, pinned)
    a.binary = pinned
    binary_version = subprocess.run([a.binary, "--version"], capture_output=True,
                                    text=True, check=False).stdout.strip()

    corpus_bytes = sum(os.path.getsize(s) for s in streams)
    # Read the corpus once before anything is timed. Otherwise the first run of
    # the schedule pays for pulling 800 MiB off the disk and the other seven get
    # it out of the page cache -- and `base new new base` puts that cost on
    # whichever side happens to go first, which is exactly the bias the ordering
    # exists to remove.
    for s in streams:
        with open(s, "rb") as f:
            while f.read(1 << 22):
                pass
    print(f"corpus: {len(streams)} days, {corpus_bytes / (1 << 20):.0f} MiB of "
          f"OTLP protobuf\nbinary: {binary_sha[:12]}\nwork:   {work}\n",
          flush=True)

    feed_runs, sweep_runs = [], []
    load = LoadSampler().start()

    if not a.skip_feed:
        print("A/B 1 -- how the collector is fed, at shipped defaults", flush=True)
        for i, arm in enumerate(schedule("otlp", "reseal", a.blocks)):
            tag = f"{arm}-{i}"
            if arm == "otlp":
                r = run_otlp(a, work, wrapper, streams, tag)
            else:
                r = run_reseal(a, work, wrapper, streams, tag, a.big, a.fsync_ms)
            feed_runs.append(r)
            bi = r["block_interval"]
            print(f"  {arm:7} {r['seconds']:7.2f}s  "
                  f"{r['steady_events_per_sec']:>9} ev/s steady  "
                  f"({r['events_per_sec']:>7} whole-run)  "
                  f"blk {bi['median_secs']:.2f}s med / {bi['max_secs']:.2f}s max  "
                  f"{r['peak_rss_bytes'] / 1e6:6.1f} MB rss", flush=True)

    if not a.skip_sweep:
        print(f"\nA/B 2 -- sender block size, collector committing every "
              f"{a.sweep_fsync_ms}ms", flush=True)
        for i, arm in enumerate(schedule("big", "small", a.blocks)):
            size = a.big if arm == "big" else a.small
            r = run_reseal(a, work, wrapper, streams, f"{arm}-{i}", size,
                           a.sweep_fsync_ms)
            sweep_runs.append(r)
            bi = r["block_interval"]
            print(f"  {arm:7} {size:>7} ev/blk  "
                  f"{r['steady_events_per_sec']:>9} ev/s steady  "
                  f"{r['steady_us_per_event']:7.3f} us/ev  "
                  f"blk {bi['median_secs']:.2f}s med / {bi['max_secs']:.2f}s max  "
                  f"headroom {r['ack_window_ceiling']['headroom_x']}x", flush=True)

    out = {
        "question": "What does a collector absorb when it receives forwarded "
                    "blocks, how does that compare with the same process "
                    "ingesting the same events over OTLP, and how much of the "
                    "receive cost is paid per block rather than per event?",
        "harness": "bench/forward/measure.py",
        "date": time.strftime("%Y-%m-%d"),
        "machine": host["machine"],
        "host": host,
        "scratch": scratch.describe(),
        "machine_load_during_the_run": load.report(host["cores"]),
        # The binary's own version string, not `git rev-parse HEAD`. HEAD is
        # where the tree is when the file is written, which is not where the
        # binary came from the moment anyone else commits -- and on this tree
        # somebody else did, between the build and the run.
        "binary": {"sha256": binary_sha, "version": binary_version,
                   "head_when_written": subprocess.run(
                       ["git", "-C", ROOT, "rev-parse", "HEAD"],
                       capture_output=True, text=True, check=False).stdout.strip()},
        "corpus": {"path": a.corpus, "days": len(streams),
                   "otlp_wire_bytes": corpus_bytes},
        "settings": {
            "collector_block_events": a.collector_block_events,
            "sender_block_events": {"big": a.big, "small": a.small},
            "fsync_interval_ms": {"feed_ab": a.fsync_ms,
                                  "blocksize_ab": a.sweep_fsync_ms},
            "forward_max_queued_bytes": a.queue_bytes,
            "forward_reconnect_max_ms": a.reconnect_max_ms,
            "quiet_secs": a.quiet_secs,
        },
        "schedule": f"base new new base x{a.blocks}, per docs/DEVELOPING.md.",
        "the_statistic": (
            "steady_events_per_sec is the primary figure: the collector's own "
            f"seal size ({a.collector_block_events} events) divided by the "
            "MEDIAN interval between two of its seals, over the 13 or so "
            "intervals a run produces. The whole-run figure is beside it. They "
            "differ because this machine is shared -- a run that stalls for four "
            "seconds in its second block still finishes and still divides a "
            "whole corpus by a whole wall clock, and comes out slow with "
            "nothing in the number to say why. block_interval.secs on every run "
            "is the raw series, so the stalls are visible rather than averaged "
            "away."),
        "how_the_receive_side_is_isolated": (
            "The sender ingests the whole corpus with its upstream pointing at "
            "a dead port and a send queue big enough to hold every sealed "
            "block. Only when it is idle does the collector start, and the "
            "clock runs from the moment the collector accepts. So the drain is "
            "one process decoding and re-encoding blocks another process "
            "already holds in memory -- the collector is the only thing "
            "working, which is what makes the rate its own rather than the "
            "pipeline's."),
        "feed_ab": {
            "what": "The same collector binary, the same events, the same "
                    "store, fed two ways: OTLP protobuf over HTTP, and sealed "
                    "blocks over the forward protocol.",
            "runs": feed_runs,
            "steady_events_per_sec": summarise(feed_runs, "otlp", "reseal"),
            "whole_run_events_per_sec": summarise(feed_runs, "otlp", "reseal",
                                                  "events_per_sec"),
            "peak_rss_bytes": summarise(feed_runs, "otlp", "reseal",
                                        "peak_rss_bytes"),
        },
        "blocksize_ab": {
            "what": "The same corpus and the same collector, delivered as "
                    f"{a.big}-event blocks and as {a.small}-event ones. Every "
                    "per-block cost on the receive side is paid "
                    f"{a.big // a.small}x as often in the small arm, and every "
                    "per-event cost is unchanged, so the difference sizes the "
                    "per-block term.",
            "runs": sweep_runs,
            "steady_events_per_sec": summarise(sweep_runs, "big", "small"),
            "whole_run_events_per_sec": summarise(sweep_runs, "big", "small",
                                                  "events_per_sec"),
            "derived": split_per_block(sweep_runs, a.big, a.small),
        },
        "otlp_ingest_cross_check": {
            "what": "Every reseal run fills its sender over OTLP first. That "
                    "fill is a second OTLP ingest rate for the same corpus and "
                    "the same binary, in a different process and taken over "
                    "every event rather than over the first sealed block. If it "
                    "disagrees with the OTLP arm above, the OTLP arm is "
                    "measuring the harness. Only the fills that sealed at the "
                    "default block size are listed: a sender told to seal every "
                    f"{a.small} events pays for {a.big // a.small}x the seals, "
                    "and that is its cost, not the receive side's.",
            "events_per_sec": sorted(
                r["otlp_fill_events_per_sec"]
                for r in feed_runs + sweep_runs
                if r.get("otlp_fill_events_per_sec")
                and r.get("sender_block_events") == a.big),
        },
        "what_this_does_not_tell_you": [
            "It does not split the receive side into named functions. No timer "
            "can be added from outside the process, so what is measured is the "
            "whole receive path per block and per event; the four peer-table "
            "clones, the fifth into decode_block and the KeyDict rebuild are "
            "inside the per-block term along with decode_block's own per-block "
            "work and the builder's per-block interning, and nothing here "
            "separates them from each other.",
            "Nothing about the per-event cost of local_template_id on its own. "
            "It is paid once per repackable event and is inside the per-event "
            "term, which no external instrument can subdivide.",
            "Nothing about many senders. One forwarder feeds one collector "
            "here, so the compression gain ARCHITECTURE.md:386-389 asks about "
            "-- merging N hosts into one block -- is still unmeasured.",
            "Nothing about a network. Both hops are loopback, so the wire is "
            "not the bottleneck and a real deployment's may be.",
            "Nothing about the forwarding handshake as it will be after "
            "a8cc7b3. That adds a round trip inside handshake_timeout_ms and a "
            "per-connection auth step; this measures one connection carrying "
            "the whole corpus, so a per-connection cost is divided by the "
            "whole run here and would not be in a fleet of short-lived "
            "senders.",
            "The OTLP arm is driven by one synchronous HTTP connection: a "
            "request goes out, the agent fsyncs, the 200 comes back, and only "
            "then does the next go out. Any per-request round trip is inside "
            "its number. The forward protocol has a four-block window and is "
            "not exposed the same way, so the OTLP side is a floor rather than "
            "that path's ceiling. otlp_ingest_cross_check is the check on how "
            "much that costs.",
            "Nothing about storage efficiency against another store. corpus30 "
            "is synthetic -- see bench/corpus30/README.md.",
        ],
    }
    os.makedirs(os.path.dirname(a.out), exist_ok=True)
    with open(a.out, "w") as f:
        json.dump(out, f, indent=1)
    print(f"\nwrote {a.out}")

    bad = [r for r in feed_runs + sweep_runs
           if r.get("delivery") and not r["delivery"]["complete"]]
    if bad:
        for r in bad:
            print(f"  {r['tag']}: sender sealed {r['delivery']['sender_events']} "
                  f"events, collector holds {r['delivery']['collector_events']}")
        sys.exit("a run did not deliver every block; its rate is a rate for "
                 "less work than it claims")
    if any(r["timed_out"] for r in feed_runs + sweep_runs):
        sys.exit("a run hit --limit-secs; its elapsed time is a timeout, not a "
                 "measurement")
    return None


if __name__ == "__main__":
    sys.exit(main())
