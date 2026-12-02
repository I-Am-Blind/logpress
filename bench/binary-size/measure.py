#!/usr/bin/env python3
"""How large the shipped binary is, measured rather than remembered.

No hand-typed figures: the machine block comes from `bench/common/
hostinfo.py`, the size from `os.path.getsize`, and the build identity from the
binary's own sha256 and mtime.

    python3 bench/binary-size/measure.py --out bench/out/binary-size.json
    python3 bench/binary-size/measure.py --binary target/ab/base/logpress \\
                                         --binary target/ab/new/logpress

Does NOT build. Measures whatever is in target/, and records when it was
linked.
"""

import argparse
import hashlib
import importlib.util
import json
import os
import shutil
import subprocess
import sys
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

#: The file this harness replaces. Read, never written, so the drift
#: comparison stays visible.
RECORDED = os.path.join(ROOT, "bench/results/binary-size.json")


def tool_path(name):
    """`name` on PATH, falling back to ~/.cargo/bin.

    A non-login shell often has not sourced rustup's PATH addition.
    """
    return shutil.which(name) or shutil.which(
        name, path=os.path.join(os.path.expanduser("~"), ".cargo", "bin"))


def run(cmd, **kw):
    """Capture a command, returning stdout or None. Never fatal.

    Used only for provenance fields; a missing toolchain should null the
    field, not abort the measurement.
    """
    try:
        p = subprocess.run(cmd, capture_output=True, text=True, **kw, check=False)
    except OSError:
        return None
    return p.stdout.strip() if p.returncode == 0 else None


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def stripped_bytes(path, work):
    """Size of `path` with its symbols removed, without touching `path`.

    Strips a copy: other harnesses digest `target/release/logpress` to prove
    an A/B pair differs, and stripping in place would change that artifact
    under them. Invoked as bare `strip <file>`, the one spelling GNU binutils
    and Apple's cctools agree on. Returns `(bytes, tool, note)`; bytes is None
    when there is no strip tool, not zero.
    """
    tool = tool_path("strip")
    if not tool:
        return None, None, "no `strip` on PATH; install binutils (Linux) or the Xcode command line tools"
    copy = os.path.join(work, os.path.basename(path) + ".stripped")
    shutil.copyfile(path, copy)
    p = subprocess.run([tool, copy], capture_output=True, text=True, check=False)
    if p.returncode != 0:
        return None, tool, f"strip failed: {p.stderr.strip()[:300]}"
    return os.path.getsize(copy), tool, None


def crate_breakdown(skip):
    """Per-crate bytes from `cargo bloat`, or an explicit statement of absence.

    Returned as a dict either way, so a missing tool reads as "not measured"
    rather than "zero". `cargo bloat` triggers a cargo build of its own; on a
    fresh `target/release` that's a no-op, but on a dirty tree it would relink
    and describe a different binary than the sizes above -- `--skip-bloat` is
    the escape hatch.
    """
    if skip:
        return {"available": False,
                "why": "--skip-bloat was passed"}
    cargo = tool_path("cargo")
    if not cargo:
        return {"available": False,
                "why": "no `cargo` on PATH or in ~/.cargo/bin"}
    probe = subprocess.run([cargo, "bloat", "--version"],
                           capture_output=True, text=True, check=False)
    if probe.returncode != 0:
        return {"available": False,
                "why": "cargo-bloat is not installed. Nothing was installed to "
                       "get it: `cargo install cargo-bloat`, then re-run. This "
                       "field is null rather than absent so the file cannot be "
                       "mistaken for a complete answer.",
                "probe_stderr": probe.stderr.strip().splitlines()[:2]}

    out = run([cargo, "bloat", "--release", "--crates", "-n", "0",
               "--message-format", "json"], cwd=ROOT)
    if not out:
        return {"available": False,
                "why": "cargo bloat is installed but the run produced nothing"}
    try:
        doc = json.loads(out.splitlines()[-1])
    except ValueError:
        return {"available": False,
                "why": "cargo bloat output was not the JSON shape expected",
                "raw_head": out[:400]}
    return {"available": True,
            "version": probe.stdout.strip(),
            "file_bytes": doc.get("file-size"),
            "text_bytes": doc.get("text-section-size"),
            "crates": doc.get("crates", [])}


def profile():
    """The `[profile.release]` block, read from Cargo.toml rather than recited
    as prose that goes stale when the profile changes.
    """
    keys = {}
    try:
        with open(os.path.join(ROOT, "Cargo.toml")) as f:
            inside = False
            for line in f:
                s = line.strip()
                if s.startswith("["):
                    inside = s == "[profile.release]"
                    continue
                if inside and "=" in s and not s.startswith("#"):
                    k, v = s.split("=", 1)
                    keys[k.strip()] = v.strip().strip('"')
    except OSError:
        return None
    return keys


def recorded():
    """The hand-maintained figures, for the drift comparison. None if gone."""
    try:
        with open(RECORDED) as f:
            doc = json.load(f)
    except (OSError, ValueError):
        return None
    return {
        "path": os.path.relpath(RECORDED, ROOT),
        "date": doc.get("date"),
        "machine": doc.get("machine"),
        "current_bytes": doc.get("current_bytes"),
        "current_stripped_bytes": doc.get("current_stripped_bytes"),
    }


def measure(path, work, skip_bloat):
    if not os.path.exists(path):
        sys.exit(f"{path} is not built; cargo build --release")
    size = os.path.getsize(path)
    st_mtime = os.stat(path).st_mtime
    sbytes, stool, snote = stripped_bytes(path, work)
    row = {
        "path": os.path.relpath(path, ROOT),
        # os.path.getsize, not stat -f%z (BSD) or -c%s (GNU): either is a
        # hard error on the other platform.
        "bytes": size,
        "stripped_bytes": sbytes,
        "symbol_bytes": size - sbytes if sbytes is not None else None,
        "strip_tool": stool,
        "strip_note": snote,
        "sha256": sha256(path),
        # When this binary was linked, so a stale target/ after an edit is visible.
        "mtime_epoch": round(st_mtime, 3),
        "mtime_iso": time.strftime("%Y-%m-%dT%H:%M:%S", time.localtime(st_mtime)),
        "age_seconds_at_measurement": round(time.time() - st_mtime),
    }
    row["crate_breakdown"] = crate_breakdown(skip_bloat)
    return row


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--binary", action="append", default=None,
                    help="repeatable; defaults to target/release/logpress")
    ap.add_argument("--out", default=os.path.join(ROOT, "bench/out/binary-size.json"))
    ap.add_argument("--skip-bloat", action="store_true",
                    help="do not invoke cargo bloat even if it is installed")
    # The full run is already fast, so smoke mode is the full run minus
    # cargo bloat and the output file.
    ap.add_argument("--smoke", action="store_true",
                    help="prove the harness still runs; no output file. Run by "
                         "scripts/bench-check.py --smoke.")
    a = ap.parse_args()

    if a.smoke:
        a.skip_bloat = True

    binaries = a.binary or [os.path.join(ROOT, "target/release/logpress")]
    work = scratch.scratch("binary-size")

    builds = []
    for path in binaries:
        row = measure(os.path.abspath(path), work, a.skip_bloat)
        builds.append(row)
        strip_col = f"{row['stripped_bytes']:>12,}" if row["stripped_bytes"] is not None \
            else f"{'no strip':>12}"
        print(f"  {row['path']:<28} {row['bytes']:>12,} bytes  "
              f"{strip_col} stripped  linked {row['mtime_iso']}", flush=True)

    rec = recorded()
    # Only the shipped binary is comparable to the recorded figure; an A/B
    # pair's base/new are different binaries, not drift.
    shipped = next((b for b in builds if b["path"] == "target/release/logpress"), None)
    if rec and rec.get("current_bytes") and shipped:
        d = shipped["bytes"] - rec["current_bytes"]
        print(f"\n  recorded in {rec['path']}: {rec['current_bytes']:,} bytes "
              f"on {rec['date']} ({rec['machine']})\n"
              f"  measured now:  {shipped['bytes']:,} bytes  "
              f"-> drift {d:+,} bytes ({d / rec['current_bytes']:+.1%})")

    doc = {
        "question": "How large is the shipped binary, on this machine, right now?",
        "host": hostinfo.host(),
        "scratch": scratch.describe(),
        "rustc_version": run([tool_path("rustc") or "rustc", "--version"]),
        "cargo_version": run([tool_path("cargo") or "cargo", "--version"]),
        "git_commit": run(["git", "-C", ROOT, "rev-parse", "--short", "HEAD"]),
        # A size from a dirty tree can't be tied to a commit.
        "git_dirty": bool(run(["git", "-C", ROOT, "status", "--porcelain"])),
        "profile_release": profile(),
        "method": (
            "No build is performed. Sizes are `os.path.getsize` over whatever "
            "is in target/, with each binary's sha256 and link mtime recorded "
            "so a figure can be tied to the artifact that produced it. "
            "`stripped_bytes` comes from running bare `strip` over a COPY in "
            "scratch -- the original is never modified, because other harnesses "
            "digest it to prove an A/B pair differs. The machine block is "
            "`bench/common/hostinfo.py`, not a typed string: the file this "
            "replaces carried `darwin 25.5.0, arm64` as a literal, which is the "
            "field that goes stale first when the campaign moves to Linux."),
        "recorded_baseline": rec,
        "drift_vs_recorded_bytes": (
            shipped["bytes"] - rec["current_bytes"]
            if rec and rec.get("current_bytes") and shipped else None),
        "builds": builds,
    }
    if a.smoke:
        print(f"\n  smoke OK -- {len(builds)} build(s) measured")
        return 0
    os.makedirs(os.path.dirname(a.out), exist_ok=True)
    with open(a.out, "w") as f:
        json.dump(doc, f, indent=1)
    print(f"\n  wrote {a.out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
