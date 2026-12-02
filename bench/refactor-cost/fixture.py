#!/usr/bin/env python3
"""Build `bench/data/guard-traces`, the fixture the refactor guard's
`waterfall`, `advise` and `ingest` probes read.

    python3 bench/refactor-cost/fixture.py      # needs target/release/logpress

Both halves come from `bench/corpus30/gen_corpus30.py` at the fixed parameters
in `GENERATE`, so every build starts from the same corpus:

  store/   three days of the OTLP form, loaded through `logpress run` over
           OTLP/HTTP with `fixture.toml`. `waterfall` reads it.
  corpus/  the first day of the text form, with the generator's manifest and
           SHA256SUMS. `ingest-file` stores it and `advise` samples it.

The OTLP form is written to `bench/out/scratch` and deleted once loaded.

`fixture.toml` seals a block only on its event count or at shutdown, so a
build with the same binary stores the same blocks. The build verifies the
store against the manifest and `storecheck`, checks that `waterfall` rebuilds
`probes.TRACE_ID` to `probes.TRACE_ROWS` rows, and prints the payload digest
so two builds can be compared.
"""

import argparse
import glob
import json
import os
import shutil
import socket
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, os.path.join(ROOT, "bench", "common"))
import otlp_load  # noqa: E402
import probes  # noqa: E402
import scratch  # noqa: E402
import storecheck  # noqa: E402

GEN = os.path.join(ROOT, "bench", "corpus30", "gen_corpus30.py")
CONFIG = os.path.join(ROOT, "bench", "refactor-cost", "fixture.toml")
OUT = os.path.join(ROOT, "bench", "data", "guard-traces")

#: Days in the store, from the generator's `--start`. `probes.TRACE_WIN` is
#: this window.
DAYS = 3

#: Generator arguments both forms share; `--block-events` matches
#: `fixture.toml`'s `storage.block_events`, used only to check the quietest
#: day exceeds one block.
GENERATE = ["--seed", "1729", "--start", "2026-07-01", "--events-per-day", "100000",
            "--block-events", "32768"]


def generate(out, fmt, days):
    """Run the generator, and return the manifest it wrote."""
    subprocess.run([sys.executable, GEN, "--out", out, "--format", fmt,
                    "--days", str(days)] + GENERATE, check=True)
    with open(os.path.join(out, "manifest.json")) as f:
        return json.load(f)


def free_port():
    """A TCP port nothing is listening on, chosen by the kernel."""
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def check(binary, store, manifest):
    """Refuse a store that is not the fixture the probes were written against."""
    stats = otlp_load.agent_stats(binary, store)
    want = manifest["measured"]["records"]
    if stats.get("events") != want:
        sys.exit("the store holds %s events and the corpus declares %d"
                 % (stats.get("events"), want))
    storecheck.assert_healthy(store)

    declared = {s["trace_id"]: s["records"]
                for s in manifest["measured"].get("sample_trace_ids", [])}
    if declared.get(probes.TRACE_ID) != probes.TRACE_ROWS:
        sys.exit("the corpus declares %s rows for trace %s and the probe expects %d"
                 % (declared.get(probes.TRACE_ID), probes.TRACE_ID, probes.TRACE_ROWS))
    p = subprocess.run(
        [binary, "--data", store, "waterfall", "--trace-id", probes.TRACE_ID]
        + probes.TRACE_WIN + ["--json"],
        capture_output=True, text=True, env=otlp_load.clean_env(), check=False)
    if p.returncode != 0:
        sys.exit("waterfall failed on the new store:\n%s" % p.stderr[:800])
    rows = json.loads(p.stdout)["counts"]["rows"]
    if rows != probes.TRACE_ROWS:
        sys.exit("waterfall rebuilt %d rows of trace %s, not %d"
                 % (rows, probes.TRACE_ID, probes.TRACE_ROWS))
    return stats


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--binary", default=os.path.join(ROOT, "target", "release", "logpress"))
    ap.add_argument("--out", default=OUT)
    a = ap.parse_args()
    if not os.access(a.binary, os.X_OK):
        sys.exit("no %s. cargo build --release first." % a.binary)

    shutil.rmtree(a.out, ignore_errors=True)
    store = os.path.join(a.out, "store")
    corpus = os.path.join(a.out, "corpus")
    otlp = scratch.scratch("guard-traces-otlp")

    manifest = generate(otlp, "otlp", DAYS)
    generate(corpus, "text", 1)
    streams = sorted(glob.glob(os.path.join(otlp, "otlp", "*.otlpstream")))
    loaded = otlp_load.load(a.binary, store, CONFIG, free_port(), streams)
    shutil.rmtree(otlp)

    stats = check(a.binary, store, manifest)
    held = otlp_load.stored(store)
    print("%s: %d records in %d blocks over %d day files, %d stored bytes, "
          "loaded in %.1f s"
          % (os.path.relpath(store, ROOT), stats["events"], held["blocks"],
             stats["day_files"], held["payload_bytes"], loaded["seconds"]))
    print("%s: %d records"
          % (os.path.relpath(os.path.join(corpus, "text"), ROOT),
             json.load(open(os.path.join(corpus, "manifest.json")))["measured"]["records"]))
    print("payload sha256 %s" % held["payload_sha256"])


if __name__ == "__main__":
    main()
