#!/usr/bin/env python3
"""What the crate-splitting refactor has cost, measured rather than asserted.

`scripts/refactor-guard.sh` checks each commit against the one before it;
small per-commit regressions can still add up across a whole refactor. This
checks the other end: the same probe table, run against a binary built from
before the refactor began and one built from the tree as it stands.

    scripts/ab-build.sh <pre-refactor ref>   # leaves target/ab/{base,new}/logpress
    python3 bench/refactor-cost/measure.py

Both sides are built today from one shared target directory, so the
difference is the code, not the toolchain. The two binaries are measured
interleaved, round by round, so the ratio survives a machine that gets busy
halfway through; the absolute milliseconds are worth less than the ratio
beside them.
"""

import argparse
import os
import shutil
import statistics as st
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, os.path.join(ROOT, "bench", "common"))
import probes  # noqa: E402
import runctx  # noqa: E402
import stamp  # noqa: E402
import storecheck  # noqa: E402


def scratch_copy(store, into):
    """A throwaway copy, so a probe cannot leave a cache in the fixture."""
    if os.path.exists(into):
        shutil.rmtree(into)
    os.makedirs(os.path.dirname(into), exist_ok=True)
    shutil.copytree(store, into)
    for junk in ("query-cache", "lock"):
        path = os.path.join(into, junk)
        if os.path.isdir(path):
            shutil.rmtree(path)
        elif os.path.exists(path):
            os.remove(path)
    for name in os.listdir(into):
        if name.endswith(("-shm", "-wal")):
            os.remove(os.path.join(into, name))
    return into


def version_of(binary):
    p = subprocess.run([binary, "--version"], capture_output=True, text=True,
                       check=True)
    return p.stdout.strip()


def main():
    data = os.path.join(ROOT, "bench", "data")
    ap = argparse.ArgumentParser()
    ap.add_argument("--store", default=os.path.join(data, "spark3m-store"))
    ap.add_argument("--traces", default=os.path.join(data, "guard-traces", "store"))
    ap.add_argument("--text", default=os.path.join(data, "guard-traces", "corpus", "text",
                                                   "20260701.log"))
    ap.add_argument("--base", default=os.path.join(ROOT, "target", "ab", "base", "logpress"))
    ap.add_argument("--new", default=os.path.join(ROOT, "target", "ab", "new", "logpress"))
    ap.add_argument("--rounds", type=int, default=probes.ROUNDS)
    ap.add_argument("--out", default=os.path.join(ROOT, "bench", "results", "refactor-cost.json"))
    a = ap.parse_args()

    for path in (a.base, a.new):
        if not os.access(path, os.X_OK):
            raise SystemExit("no %s. Run scripts/ab-build.sh <pre-refactor ref> first."
                             % path)
    if not (os.path.isdir(a.traces) and os.path.isfile(a.text)):
        raise SystemExit("no %s or no %s. python3 bench/refactor-cost/fixture.py "
                         "builds both." % (a.traces, a.text))
    # A defective store makes every number here a measurement of the store.
    storecheck.assert_healthy(a.store)
    storecheck.assert_healthy(a.traces)
    scratch = os.path.join(ROOT, "bench", "out", "scratch")
    fx = probes.Fixtures(
        store=scratch_copy(a.store, os.path.join(scratch, "refactor-cost-store")),
        traces=scratch_copy(a.traces, os.path.join(scratch, "refactor-cost-traces")),
        text=a.text,
        scratch=os.path.join(scratch, "refactor-cost-ingest"),
    )

    sides = {"base": a.base, "new": a.new}
    # `probes.warm` discards warm-up passes before anything is recorded;
    # runctx is told, so it does not mark the run provisional for them.
    run = runctx.Run(warmup=probes.WARM).start()

    for binary in sides.values():
        probes.warm(binary, fx)

    samples = {side: {n: [] for n in probes.TIMED} for side in sides}
    for _ in range(a.rounds):
        for name in probes.TIMED:
            for side, binary in sides.items():        # interleaved, per round
                samples[side][name].append(
                    probes.stats_of(binary, fx, name)["elapsed_ms"])

    timed = {}
    for name in probes.TIMED:
        med = {s: st.median(samples[s][name]) for s in sides}
        timed[name] = {
            "base_ms": round(med["base"], 3),
            "new_ms": round(med["new"], 3),
            "ratio": round(med["new"] / med["base"], 3),
        }

    answers = {}
    for name in probes.ANSWERED:
        sha = {s: probes.answer_sha256(b, fx, name) for s, b in sides.items()}
        answers[name] = {
            "base_sha256": sha["base"],
            "new_sha256": sha["new"],
            "identical": sha["base"] == sha["new"],
        }

    ctx = run.finish()
    doc = {
        "what": "Every probe in bench/common/probes.py, run against a binary "
                "from before the crate-splitting refactor and one from the tree "
                "as it stands. Binaries interleaved round by round.",
        "base": version_of(a.base),
        "new": version_of(a.new),
        "store": os.path.basename(a.store),
        "traces": os.path.relpath(a.traces, data),
        "text": os.path.relpath(a.text, data),
        "rounds": a.rounds,
        "timed": timed,
        "answers": answers,
        "ratio_note": "new / base on the median. Below 1.00 is faster than "
                      "before the refactor. The ratio is the number worth "
                      "quoting; the absolute milliseconds are this machine's.",
        "run_context": ctx,
    }

    # The same rule bench-check.py enforces, actionable here: a provisional
    # run does not belong in bench/results/.
    if ctx.get("provisional") and os.path.dirname(a.out).endswith("results"):
        raise SystemExit(
            "refusing to write %s: this run is provisional (%s).\n"
            "Re-take it on a warm, quiet machine, or pass --out into bench/out/."
            % (a.out, "; ".join(ctx.get("why_provisional") or ["no reason recorded"])))

    stamp.write(a.out, doc, binary=a.new)
    slow = [n for n, v in timed.items() if v["ratio"] > 1.20]
    moved = [n for n, v in answers.items() if not v["identical"]]
    for name in probes.TIMED:
        print("  %-19s %8.3f -> %8.3f ms   %.3fx"
              % (name, timed[name]["base_ms"], timed[name]["new_ms"],
                 timed[name]["ratio"]))
    for name in probes.ANSWERED:
        print("  %-19s %8s          %s"
              % (name, "answer", "identical" if answers[name]["identical"] else "MOVED"))
    print("\nwrote %s" % os.path.relpath(a.out, ROOT))
    if slow or moved:
        raise SystemExit("REGRESSED since %s: %s"
                         % (a.base, ", ".join(slow + moved)))


main()
