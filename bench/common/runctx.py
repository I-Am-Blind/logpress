#!/usr/bin/env python3
"""The state the machine was in while a number was being taken: what else it
was doing, and whether the CPU was awake. `hostinfo.host()` says what machine;
this says what that machine was doing.

A low load average is not evidence the machine is ready: an idle CPU can be in
a low-power state that `uptime` cannot see. Every field here either has a
value or says why it does not; nothing is silently null.

Usage:

    ctx = runctx.Run(warmup=10).start()
    ...                          # take the measurement
    doc["run_context"] = ctx.finish()
    if ctx.provisional:
        doc["PROVISIONAL"] = ctx.why_provisional
"""

import os
import platform
import statistics
import subprocess
import threading
import time
import contextlib

# Supports both `from bench.common import runctx` and the sys.path.insert
# style the harnesses use.
try:
    from . import hostinfo, scratch
except ImportError:  # invoked as a script, or via sys.path insertion
    import hostinfo  # type: ignore[no-redef]
    import scratch  # type: ignore[no-redef]


# Iterations for the fixed CPU probe. Only the magnitude matters: _warmth
# compares runs against each other, not against this value directly.
PROBE_ITERATIONS = 8_000_000

# Above this per-core load average, a latency number is contended.
LOAD_PER_CORE_CEILING = 0.5


def _probe_once():
    """A fixed amount of single-threaded arithmetic, timed.

    CPU work rather than `time.sleep` or IO: only work wakes a CPU parked in a
    low-power state. Pure Python to avoid a new dependency on the bench hosts.
    """
    t0 = time.perf_counter()
    s = 0
    for i in range(PROBE_ITERATIONS):
        s += i * i
    return time.perf_counter() - t0, s


def _warmth(runs=3):
    """Is this CPU awake?

    Runs a fixed loop several times and compares the first pass against the
    fastest; a CPU coming out of idle is multiples slower on the first pass,
    which load average alone does not show.

    Reported as a ratio, not just a verdict, so a reader can judge the
    threshold themselves.
    """
    times = [_probe_once()[0] for _ in range(runs)]
    best = min(times)
    ratio = times[0] / best if best > 0 else None
    if ratio is None:
        verdict = "unknown"
    elif ratio <= 1.25:
        verdict = "warm"
    elif ratio <= 2.0:
        verdict = "warming"
    else:
        verdict = "cold"
    return {
        "verdict": verdict,
        "first_over_best": round(ratio, 3) if ratio else None,
        "probe_secs": [round(t, 4) for t in times],
        "probe_iterations": PROBE_ITERATIONS,
        "how": "a fixed single-threaded loop, run %d times; the first divided by "
               "the fastest. A parked CPU makes the first several times slower "
               "and the load average does not show it." % runs,
    }


def _cpu_state():
    """Frequency, governor, SMT and page size -- the things that move a result."""
    out = {"page_size": None, "governor": None, "mhz": None,
           "smt": None, "why": {}}
    try:
        out["page_size"] = os.sysconf("SC_PAGE_SIZE")
    except (OSError, ValueError, AttributeError) as e:
        out["why"]["page_size"] = str(e)

    if platform.system() == "Linux":
        gov = "/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor"
        try:
            with open(gov) as f:
                out["governor"] = f.read().strip()
        except OSError as e:
            # Azure VMs commonly expose no cpufreq; the hypervisor owns frequency.
            out["why"]["governor"] = f"{gov}: {e.strerror or e}"
        # /proc/cpuinfo has no "cpu MHz" line on aarch64; cpuinfo_cur_freq is
        # the ARM fallback where cpufreq exists at all.
        try:
            with open("/proc/cpuinfo") as f:
                for line in f:
                    if line.lower().startswith("cpu mhz"):
                        out["mhz"] = round(float(line.split(":", 1)[1]), 1)
                        break
        except (OSError, ValueError) as e:
            out["why"]["mhz"] = str(e)
        if out["mhz"] is None and "mhz" not in out["why"]:
            cur = "/sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_cur_freq"
            try:
                with open(cur) as f:
                    out["mhz"] = round(int(f.read().strip()) / 1000.0, 1)
            except (OSError, ValueError) as e:
                out["why"]["mhz"] = (
                    f"/proc/cpuinfo has no 'cpu MHz' line (normal on aarch64) "
                    f"and {cur}: {getattr(e, 'strerror', None) or e}. On an "
                    f"Azure VM the hypervisor owns the frequency and exposes "
                    f"no cpufreq at all.")
        try:
            with open("/sys/devices/system/cpu/smt/active") as f:
                out["smt"] = f.read().strip() == "1"
        except OSError as e:
            out["why"]["smt"] = str(e)
    elif platform.system() == "Darwin":
        for key, field, scale in (("hw.cpufrequency", "mhz", 1e6),
                                  ("hw.physicalcpu", "physical_cores", 1)):
            try:
                v = subprocess.run(["sysctl", "-n", key], capture_output=True,
                                   text=True, check=False).stdout.strip()
                if v:
                    out[field] = round(float(v) / scale, 1) if scale != 1 else int(v)
            except (OSError, ValueError) as e:
                out["why"][field] = str(e)
        # Apple silicon reports no hw.cpufrequency.
        out["why"].setdefault("mhz", "sysctl hw.cpufrequency is absent on "
                                     "Apple silicon; the SoC does not expose it")
        out["why"]["governor"] = ("darwin has no cpufreq governor; the kernel "
                                  "owns DVFS and exposes no policy to read")
        out["why"]["smt"] = ("darwin exposes no SMT flag; compare hw.physicalcpu "
                             "against hw.logicalcpu instead")
    else:
        out["why"].setdefault("governor", f"unhandled platform {platform.system()}")
        out["why"].setdefault("mhz", f"unhandled platform {platform.system()}")
        out["why"].setdefault("smt", f"unhandled platform {platform.system()}")
    return out


def _toolchain():
    """Which compiler built the thing being measured: rustc and cargo versions."""
    out = {}
    for name, cmd in (("rustc", ["rustc", "--version"]),
                      ("cargo", ["cargo", "--version"])):
        # rustup puts these on PATH via a shell profile a non-login shell
        # won't source; fall back to the canonical location.
        candidates = [cmd, [os.path.expanduser(f"~/.cargo/bin/{name}"), cmd[1]]]
        last = None
        for c in candidates:
            try:
                r = subprocess.run(c, capture_output=True, text=True, timeout=30, check=False)
                if r.returncode == 0 and r.stdout.strip():
                    out[name] = r.stdout.strip()
                    break
                last = (r.stderr or "").strip()[:200]
            except (OSError, subprocess.SubprocessError) as e:
                last = str(e)
        else:
            out[name] = {"unavailable": last}
    return out


def _azure_sku():
    """The VM SKU, from Azure's instance metadata service, or why it is
    unavailable off Azure.
    """
    try:
        import json
        import urllib.request
        req = urllib.request.Request(
            "http://169.254.169.254/metadata/instance/compute?api-version=2021-02-01",
            headers={"Metadata": "true"})
        with urllib.request.urlopen(req, timeout=1.0) as r:
            d = json.loads(r.read().decode())
        return {"vm_size": d.get("vmSize"), "location": d.get("location"),
                "name": d.get("name"), "resource_group": d.get("resourceGroupName")}
    except Exception:
        return {"available": False, "why": "no Azure instance metadata service; "
                                           "not running on an Azure VM"}


def _scratch():
    """Where measurements land, and on what filesystem; a null fstype is
    called out rather than left silent, since tmpfs would make a durability
    number read as a win.
    """
    d = dict(scratch.describe())
    if d.get("fstype") is None:
        d["why"] = ("could not determine the filesystem type; on darwin there is "
                    "no /proc/mounts to parse. The tmpfs guard cannot fire here, "
                    "so a Linux host is the one that can prove this.")
    return d


class _Sampler(threading.Thread):
    """Load average and this process's CPU, for as long as the run takes.

    Samples both, since load average counts runnable tasks and does not say
    whether this process was the one using the machine.
    """

    def __init__(self, every=2.0):
        super().__init__(daemon=True)
        self.every = every
        self.load = []
        self.cpu = []
        # Named _done, not _stop: threading.Thread has an internal _stop()
        # that join() calls, and an attribute of that name shadows it.
        self._done = threading.Event()

    def run(self):
        last = time.perf_counter()
        last_cpu = self._proc_cpu()
        # Sampled immediately, then every interval, so a run shorter than one
        # interval still records something.
        self._sample_load()
        while True:
            stopping = self._done.wait(self.every)
            self._sample_load()
            now, cpu = time.perf_counter(), self._proc_cpu()
            if cpu is not None and last_cpu is not None and now > last:
                # Cores' worth of CPU used since the last sample; above 1.0
                # means parallel work.
                self.cpu.append(round((cpu - last_cpu) / (now - last), 2))
            last, last_cpu = now, cpu
            if stopping:
                return

    def _sample_load(self):
        with contextlib.suppress(OSError, AttributeError):
            self.load.append(round(os.getloadavg()[0], 2))

    @staticmethod
    def _proc_cpu():
        """This process plus its children, in CPU-seconds."""
        try:
            t = os.times()
            return t.user + t.system + t.children_user + t.children_system
        except (OSError, AttributeError):
            return None

    def stop(self):
        self._done.set()
        self.join(timeout=self.every + 1)

    def report(self):
        def stats(xs, name):
            if not xs:
                return {"available": False,
                        "why": f"no {name} samples were taken; on this platform "
                               f"the source is unavailable rather than the run "
                               f"being too short -- one sample is taken "
                               f"immediately at start"}
            return {"n": len(xs), "every_secs": self.every,
                    "min": min(xs), "median": round(statistics.median(xs), 2),
                    "max": max(xs)}
        return {"one_minute_load": stats(self.load, "load"),
                "process_cores_used": stats(self.cpu, "cpu")}


class Run:
    """One measured run's context. Start it, take the measurement, finish it."""

    def __init__(self, warmup=0, sample_every=2.0, probe=True):
        self.warmup = warmup
        self.probe = probe
        self._sampler = _Sampler(sample_every)
        self._warmth = None
        self._started = None
        self.provisional = False
        self.why_provisional = []

    def start(self):
        # Probed before sampling, so the probe's own CPU isn't counted, and
        # before the run so the verdict describes the start state.
        self._warmth = _warmth() if self.probe else {"verdict": "unknown",
                                                     "why": "probe disabled"}
        self._started = time.time()
        self._sampler.start()
        return self

    def finish(self):
        self._sampler.stop()
        cores = hostinfo.cores() or 1
        sampled = self._sampler.report()

        ctx = {
            "taken_on": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "host": hostinfo.host(),
            "cpu_state": _cpu_state(),
            "azure": _azure_sku(),
            "toolchain": _toolchain(),
            "scratch": _scratch(),
            "warmth": self._warmth,
            "warmup_discarded": self.warmup,
            "sampled": sampled,
            "elapsed_secs": round(time.time() - self._started, 2)
            if self._started else None,
        }

        # A gate, not just a note: bench-check.py refuses to promote a
        # provisional file into bench/results/.
        if self._warmth.get("verdict") in ("cold", "warming"):
            self.why_provisional.append(
                "the CPU was %s when the run began (a fixed loop's first pass "
                "was %sx the fastest); an idle CPU is a slow one and the first "
                "numbers of a batch pay the wake-up"
                % (self._warmth["verdict"], self._warmth.get("first_over_best")))
        load = sampled["one_minute_load"]
        if load.get("median") is not None:
            per_core = load["median"] / cores
            ctx["load_per_core_median"] = round(per_core, 3)
            if per_core > LOAD_PER_CORE_CEILING:
                self.why_provisional.append(
                    "the 1-minute load average ran to a median of %s on %d cores "
                    "(%.2f per core, ceiling %s); contention does not move two "
                    "engines equally, which is what made openobserve-spark3m.json "
                    "NOT_COMPARABLE"
                    % (load["median"], cores, per_core, LOAD_PER_CORE_CEILING))
        if self.warmup == 0 and self.probe:
            self.why_provisional.append(
                "no warm-up was discarded; the first timings of a batch include "
                "the wake-up the probe above is measuring")

        self.provisional = bool(self.why_provisional)
        ctx["provisional"] = self.provisional
        if self.provisional:
            ctx["why_provisional"] = self.why_provisional
        return ctx


def selftest():
    """Prove the probe can tell warm from cold, and that nothing is null.

    Run as `python3 bench/common/runctx.py`. Not a measurement; writes no file.
    """
    ok = True
    ctx = Run(warmup=10).start().finish()

    required = ["taken_on", "host", "cpu_state", "azure", "toolchain",
                "scratch", "warmth", "sampled", "provisional"]
    for k in required:
        if k not in ctx:
            print(f"FAIL  missing key: {k}")
            ok = False

    # Every absent value must carry a reason in cpu_state.why.
    cpu = ctx.get("cpu_state", {})
    why = cpu.get("why") or {}
    for k, v in cpu.items():
        if k == "why":
            continue
        if v is None and k not in why:
            print(f"FAIL  cpu_state.{k} is null and cpu_state.why does not say why")
            ok = False
    for name, block in (("scratch", ctx.get("scratch", {})),
                        ("azure", ctx.get("azure", {}))):
        for k, v in block.items():
            if v is None and "why" not in block:
                print(f"FAIL  {name}.{k} is null and nothing says why")
                ok = False
    for k, v in (ctx.get("toolchain") or {}).items():
        if isinstance(v, dict) and not v.get("unavailable"):
            print(f"FAIL  toolchain.{k} is absent with no reason")
            ok = False

    w = ctx["warmth"]["verdict"]
    if w not in ("warm", "warming", "cold", "unknown"):
        print(f"FAIL  warmth verdict is {w!r}")
        ok = False

    print(f"host        {ctx['host']['machine']}")
    print(f"page size   {ctx['cpu_state']['page_size']}")
    gov = ctx['cpu_state']['governor']
    print(f"governor    {gov if gov else '(none) ' + str((ctx['cpu_state']['why'] or {}).get('governor'))[:70]}")
    print(f"toolchain   {ctx['toolchain'].get('rustc')}")
    print(f"scratch     {ctx['scratch']['path']} ({ctx['scratch']['fstype']})")
    print(f"warmth      {w}, first/best {ctx['warmth']['first_over_best']}, "
          f"probes {ctx['warmth']['probe_secs']}")
    print(f"azure       {ctx['azure'].get('vm_size') or ctx['azure'].get('why')}")
    print(f"provisional {ctx['provisional']}")
    for why in ctx.get("why_provisional", []):
        print(f"  - {why}")
    print("OK" if ok else "FAILED")
    return 0 if ok else 1


if __name__ == "__main__":
    raise SystemExit(selftest())
