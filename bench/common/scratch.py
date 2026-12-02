#!/usr/bin/env python3
"""A scratch working directory that is guaranteed not to be backed by memory.

On many Linux distros `/tmp` is tmpfs (RAM), which would make a durability or
on-disk-size benchmark measure memory and come out faster, looking like a win.
This puts scratch under the repo by default and raises if the resulting
filesystem is tmpfs or ramfs; `LOGPRESS_BENCH_SCRATCH` overrides the location
and gets the same check.
"""

import os
import shutil

ENV = "LOGPRESS_BENCH_SCRATCH"

#: Filesystems that are memory. A measurement taken on one of these is not a
#: measurement of storage.
MEMORY_FS = {"tmpfs", "ramfs"}


def pick(mounts, real):
    """The filesystem type holding `real`, given `(mount_point, type)` pairs.

    Longest matching mount point wins, so a nested mount beats its parent.
    Split out from file reading so it can be tested off Linux.
    """
    best = None
    for point, kind in mounts:
        point = point.replace("\\040", " ")
        # Longest containing mount wins: /mnt/bench over /mnt.
        if ((real == point or real.startswith(point.rstrip("/") + "/"))
                and (best is None or len(point) > len(best[0]))):
            best = (point, kind)
    return best[1] if best else None


def fstype(path):
    """The filesystem backing `path`, or None if it cannot be determined
    (macOS has no /proc/mounts, but its /tmp is a real filesystem anyway).
    """
    try:
        with open("/proc/mounts") as f:
            mounts = [tuple(ln.split()[1:3]) for ln in f if len(ln.split()) >= 3]
    except OSError:
        return None
    return pick(mounts, os.path.realpath(path))


def check(path):
    """Raise if `path` is backed by memory. Returns the filesystem type."""
    kind = fstype(path)
    if kind in MEMORY_FS:
        raise SystemExit(
            f"{path} is on {kind}, which is memory, not disk.\n"
            f"Every durability and stored-size number measured there would be "
            f"wrong -- and wrong in the flattering direction, so it would read "
            f"as a win.\nSet {ENV} to a directory on a real filesystem."
        )
    return kind


def root():
    """The repository root, from this file's location."""
    return os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))


def scratch(name, clean=True):
    """A directory for a harness to work in, guaranteed not to be memory.

    Defaults under `bench/out/`, on the same filesystem as the corpora, so a
    run measures one disk rather than two.
    """
    base = os.environ.get(ENV) or os.path.join(root(), "bench", "out", "scratch")
    os.makedirs(base, exist_ok=True)
    check(base)
    d = os.path.join(base, name)
    if clean:
        shutil.rmtree(d, ignore_errors=True)
    os.makedirs(d, exist_ok=True)
    return d


def describe():
    """What a result file should record about where it was measured."""
    base = os.environ.get(ENV) or os.path.join(root(), "bench", "out", "scratch")
    return {"path": base, "fstype": fstype(base), "from_env": ENV in os.environ}


MOUNTS_FIXTURE = [
    ("/", "ext4"), ("/tmp", "tmpfs"), ("/dev/shm", "tmpfs"),
    ("/mnt", "ext4"), ("/mnt/bench", "xfs"), ("/persist", "ext4"),
]

CASES = [
    ("/tmp/lp-buffer-base", "tmpfs", "the classic hard-coded path"),
    ("/tmp", "tmpfs", "the mount point itself"),
    ("/tmpfoo", "ext4", "must NOT match /tmp by prefix"),
    ("/mnt/bench/logpress/bench/out", "xfs", "nested mount beats its parent"),
    ("/mnt/other", "ext4", "parent when no nested mount matches"),
    ("/persist/stores/lp-k8s", "ext4", "the archive disk"),
    ("/home/x", "ext4", "falls back to root"),
]


def selftest():
    """Prove the matching logic off Linux, where the real table can't be read.

    Run by `scripts/bench-portability-check.sh`.
    """
    bad = 0
    for path, want, why in CASES:
        got = pick(MOUNTS_FIXTURE, path)
        if got != want:
            bad += 1
            print(f"  FAIL {path} -> {got}, want {want}  ({why})")
    if bad:
        raise SystemExit(f"scratch.pick is wrong in {bad} of {len(CASES)} cases")
    print(f"scratch.pick: {len(CASES)}/{len(CASES)} cases pass")


if __name__ == "__main__":
    selftest()
    print("scratch:", describe())
