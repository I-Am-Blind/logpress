#!/usr/bin/env python3
"""What machine a measurement was taken on, in one shape every harness shares:
uname, arch, cores, memory.

Named `hostinfo` rather than `platform` so it does not shadow the stdlib module
of that name when imported from this directory.
"""

import hashlib
import os
import platform
import shutil
import subprocess
import time


def host():
    """A machine block: uname, arch, cores, memory."""
    return {
        "os": platform.system().lower(),
        "release": platform.release(),
        "arch": platform.machine(),
        "cpu": _cpu_model(),
        "cores": cores(),
        "memory_bytes": _memory_bytes(),
        # The one-line form the older result files use, so a reader comparing
        # against them is comparing like with like.
        "machine": f"{platform.system().lower()} {platform.release()}, "
                   f"{platform.machine()}, {cores()} cores",
    }


def cores():
    """Cores this process may actually use, which can be fewer than the host has
    inside a container or on a quota'd VM.

    `sched_getaffinity` is what the scheduler honours; `os.cpu_count()` reports
    the machine's total instead.
    """
    try:
        return len(os.sched_getaffinity(0))
    except AttributeError:
        # Not on macOS; no cgroup there to disagree with us.
        return os.cpu_count()


def _cpu_model():
    """The CPU model string, on either architecture.

    `/proc/cpuinfo` has no `model name` line on aarch64; `lscpu`'s `Model name`
    is the fallback there.
    """
    try:
        if platform.system() == "Darwin":
            return subprocess.run(["sysctl", "-n", "machdep.cpu.brand_string"],
                                  capture_output=True, text=True, check=False).stdout.strip()
        with open("/proc/cpuinfo") as f:
            for line in f:
                if line.startswith("model name"):
                    return line.split(":", 1)[1].strip()
    except OSError:
        pass
    try:
        out = subprocess.run(["lscpu"], capture_output=True, text=True,
                             env={"LC_ALL": "C", "PATH": os.environ.get("PATH", "")}, check=False)
        for line in out.stdout.splitlines():
            if line.lower().startswith("model name"):
                return line.split(":", 1)[1].strip()
    except (OSError, FileNotFoundError):
        pass
    return None


def _memory_bytes():
    try:
        if platform.system() == "Darwin":
            out = subprocess.run(["sysctl", "-n", "hw.memsize"],
                                 capture_output=True, text=True, check=False).stdout.strip()
            return int(out)
        return os.sysconf("SC_PAGE_SIZE") * os.sysconf("SC_PHYS_PAGES")
    except (OSError, ValueError):
        return None


def binary_stamp(path):
    """Which build produced a number: the binary's path, its sha256, and the
    version string it prints, which carries the commit.

    The version string rather than `git rev-parse HEAD`: HEAD can move between
    the build and the run, but the version is what the measured binary itself
    says it is.
    """
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return {
        "path": path,
        "sha256": h.hexdigest(),
        "version": subprocess.run([path, "--version"], capture_output=True,
                                  text=True, check=False).stdout.strip(),
    }


def taken_on():
    """The date a run happened, in the format `scripts/figures.py` parses."""
    return time.strftime("%Y-%m-%d")


def time_wrapper():
    """Path to `/usr/bin/time` and the flag for peak RSS (`-v` GNU, `-l` BSD),
    or None.

    GNU reports kilobytes, BSD reports bytes; a caller must use the flavour to
    tell which.
    """
    path = shutil.which("time") or "/usr/bin/time"
    if not os.path.exists(path):
        return None
    # GNU time exits non-zero on an unknown flag; BSD accepts -l.
    probe = subprocess.run([path, "-v", "true"], capture_output=True, text=True, check=False)
    if "Maximum resident set size" in probe.stderr:
        return (path, "-v")
    probe = subprocess.run([path, "-l", "true"], capture_output=True, text=True, check=False)
    if "maximum resident set size" in probe.stderr:
        return (path, "-l")
    return None


def peak_rss_bytes(stderr, flavour):
    """Peak RSS in bytes from a `/usr/bin/time` run, or None."""
    import re
    if flavour == "-v":
        m = re.search(r"Maximum resident set size \(kbytes\):\s*(\d+)", stderr)
        return int(m.group(1)) * 1024 if m else None
    m = re.search(r"^\s*(\d+)\s+maximum resident set size", stderr, re.M)
    return int(m.group(1)) if m else None
