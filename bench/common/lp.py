#!/usr/bin/env python3
"""Running the logpress binary the same way from every harness: a clean
environment, the subprocess call, and `stats --json` with retry.
"""

import json
import os
import subprocess
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BIN = os.path.join(ROOT, "target", "release", "logpress")


def clean_env(**extra):
    """The inherited environment with every `LOGPRESS_*` stripped, plus `extra`.

    Defaults to `LOGPRESS_LOG=error` so a harness parsing stdout does not get
    info-level logging mixed in; pass `LOGPRESS_LOG=...` to override.
    """
    env = {k: v for k, v in os.environ.items() if not k.startswith("LOGPRESS_")}
    env.setdefault("LOGPRESS_LOG", "error")
    env.update({k: str(v) for k, v in extra.items()})
    return env


def run(args, env=None, check=True, timeout=None, binary=None):
    """Run the release binary and return the CompletedProcess.

    `check=True` raises with the binary's own stderr in the message.
    """
    cmd = [binary or BIN] + [str(a) for a in args]
    r = subprocess.run(cmd, capture_output=True, text=True,
                       env=env if env is not None else clean_env(),
                       timeout=timeout, check=False)
    if check and r.returncode != 0:
        raise RuntimeError(
            "logpress %s exited %d\n%s"
            % (" ".join(str(a) for a in args), r.returncode,
               (r.stderr or "").strip()[:2000]))
    return r


def stats(data_dir, attempts=5, delay=0.5, binary=None):
    """`logpress stats --json` for a store, retrying since a store written
    moments ago may still be sealing its last block.
    """
    last = None
    for i in range(attempts):
        r = subprocess.run([binary or BIN, "--data", str(data_dir), "stats", "--json"],
                           capture_output=True, text=True, env=clean_env(), check=False)
        if r.returncode == 0 and r.stdout.strip():
            try:
                return json.loads(r.stdout)
            except ValueError as e:
                last = f"stats printed unparseable JSON: {e}\n{r.stdout[:400]}"
        else:
            last = (r.stderr or "").strip()[:400] or f"exit {r.returncode}, no output"
        if i + 1 < attempts:
            time.sleep(delay)
    raise RuntimeError(
        f"logpress stats --json on {data_dir} failed {attempts} times.\n{last}")


def have_binary(binary=None):
    """Whether the release binary exists and is executable, without building it."""
    p = binary or BIN
    return os.path.isfile(p) and os.access(p, os.X_OK)
