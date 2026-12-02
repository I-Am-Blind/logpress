#!/usr/bin/env python3
"""Checks that bench/ stays honest.

Every bench/*/measure.py or measure.sh must declare a smoke mode or say why it
can't; every file under bench/results/ must carry a date and build stamp or be
grandfathered; and no run marked provisional may be published there. A store's
own correctness is checked separately, by bench/common/storecheck.py, at the
point a harness measures against it.

    python3 scripts/bench-check.py           # stamps and inventory, milliseconds
    python3 scripts/bench-check.py --smoke   # run every smoke-mode harness, minutes
"""

import argparse
import glob
import json
import os
import re
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "bench", "common"))
import stamp  # noqa: E402

# Every bench/*/measure.py and measure.sh must appear in HARNESSES below, as
# SMOKE (it takes a --smoke flag) or with a one-sentence reason it cannot.
# check_inventory() verifies the claim both ways: SMOKE with no flag, or a
# flag with no SMOKE, both fail.

SMOKE = "SMOKE"

#: The Loghub-2.0 corpora: 14 GB, gitignored, fetched by scripts/fetch-corpus.sh.
NEEDS_LOGHUB = ("reads the Loghub-2.0 corpora, which are 14 GB, gitignored and "
                "digest-gated; a synthetic stand-in fails the gate by design")

#: bench/data/corpus30: 4.6 GB, gitignored, built by bench/corpus30/gen_corpus30.py.
NEEDS_CORPUS30 = ("reads bench/data/corpus30, which is 4.6 GB and gitignored; "
                  "bench/common/tinyotlp.py is how bench/forward stopped "
                  "needing it")

#: A prebuilt store under bench/data/, gitignored.
NEEDS_STORE = ("measures against a prebuilt store under bench/data/, which is "
               "gitignored; it should assert bench/common/storecheck.py on "
               "whatever it is given")

#: The measurement is an A/B over two binaries; a single-binary run isn't it.
NEEDS_AB = ("its measurement is an A/B over two separately built binaries, so a "
            "one-binary run would not exercise the comparison that is the whole "
            "point")

#: Cannot run on this tree at all today, by anybody.
NEEDS_ABSENT_CODE = ("cannot run in this tree at all -- it drives instrumentation "
                     "or a build script that is not in this repository, so it is "
                     "dead code until that lands")

#: Docker or a cluster. A smoke run would be proving that container images pull.
NEEDS_SERVICE = ("drives a competing store in Docker or on a cluster, so a smoke "
                 "run would test the container registry rather than this project")

HARNESSES = {
    # runs every nightly
    "bench/forward/measure.py": SMOKE,
    "bench/otlp-template/measure.py": SMOKE,
    "bench/span-form/measure.py": SMOKE,
    "bench/waterfall/measure.py": SMOKE,
    "bench/binary-size/measure.py": SMOKE,

    # Loghub-bound
    "bench/ingest/measure.py": NEEDS_LOGHUB,
    "bench/memory/measure.py": NEEDS_LOGHUB,
    "bench/storage/measure.py": NEEDS_LOGHUB,
    "bench/sdk-value/measure.py": NEEDS_LOGHUB,
    "bench/query/measure.py": NEEDS_LOGHUB,
    "bench/block-size/measure.py": NEEDS_LOGHUB,

    # corpus30-bound
    "bench/corpus30/measure.py": NEEDS_CORPUS30,
    "bench/otlp-ingest/measure.py": NEEDS_CORPUS30,

    # store-bound
    "bench/query-cache/measure.py": NEEDS_STORE,
    "bench/query-projection/measure.py": NEEDS_STORE,
    "bench/query-surface/measure.py": NEEDS_STORE,
    "bench/contains-probe/measure.py": NEEDS_STORE,
    "bench/token-bloom/measure.py": NEEDS_STORE,
    "bench/ngram-filter/measure.py": NEEDS_STORE,
    "bench/summary/measure.py": NEEDS_STORE,

    # A/B-bound
    "bench/alert-rollups/measure.py": NEEDS_AB,
    "bench/red-rollups/measure.py": NEEDS_AB,
    "bench/bloom-minutes/measure.py": NEEDS_AB,
    "bench/day-file-atomicity/measure.py": NEEDS_AB,
    "bench/capture/measure.py": NEEDS_AB,
    "bench/log-span-ids/measure.py": NEEDS_AB,
    "bench/refactor-cost/measure.py": NEEDS_AB,

    # cannot run here at all
    "bench/compaction-threaded/measure.py": NEEDS_ABSENT_CODE,
    #   ^ needs a binary whose compaction writes $LOGPRESS_MERGE_TRACE; no such
    #     hook exists in crates/.
    "bench/trace-capture/measure.py": NEEDS_ABSENT_CODE,
    #   ^ needs a build script, /tmp/lp-tc-ab/build.sh, not in this repository.

    # another store, in a container
    "bench/openobserve/measure.py": NEEDS_SERVICE,
    "bench/metrics-baseline/measure.sh": NEEDS_SERVICE,
    "bench/signoz-baseline/measure.sh": NEEDS_SERVICE,

    # one-offs, each with its own reason
    "bench/buffer/measure.py": (
        "needs target/release/examples/loadgen, which is a `cargo build "
        "--example` away rather than in the release binary; its own README puts "
        "a full run at about an hour"),
    "bench/metrics-ingest/measure.py": (
        "needs the canonical metrics corpus from bench/metrics-corpus/, which is "
        "captured by scraping Prometheus targets under docker compose"),
    "bench/obs-column/measure.py": (
        "generates its own corpus but gates on reproducing "
        "bench/results/span-as-events.json byte for byte, which only holds at "
        "the full 32,768 traces"),
}

# Result files that predate stamping and cannot be dated now; any other
# result file must carry a date and build stamp. Remove a name once its file
# is stamped, and once its file is gone.

UNSTAMPED = {
    "ab-harness-bias.json", "alert-rollups.json", "baseline.json",
    "binary-size.json", "bit-reader.json", "block-metadata.json",
    "buffer-ceiling.json", "capture-filter.json", "codec-bloom-minutes.json",
    "compaction-duplication.json", "compaction-in-alert-rollups.json",
    "compaction-threaded.json", "compaction.json",
    "compression-improvements.json", "constant-columns.json", "corpus30.json",
    "day-file-atomicity.json", "declared-anomalies.json", "detect.json",
    "drain-depth.json", "drain-fingerprint.json", "findings.json",
    "format-v5.json", "frozen-dict-membership.json",
    "ingest-parallel-prepare.json", "ingest-parallel.json",
    "ingest-phases.json", "int-delta.json", "layout-and-contexts.json",
    "levers.json", "log-span-ids.json", "memory.json", "metrics-ingest.json",
    "obs-column.json", "openobserve-k8s-corpus.json",
    "openobserve-query-fixes-proven.json", "openobserve-query-k8s.json",
    "openobserve-query-spark.json",
    "otlp-binary-cost.json", "otlp-determinism.json",
    "otlp-durability-throughput.json",
    "otlp-template-fast-path.json", "path-fingerprints.json", "query-api.json",
    "query-baseline.json", "query-bitmask.json", "query-cache.json",
    "query-correctness.json", "query-diff-firstseen-facets.json",
    "query-fast-paths.json", "query-group-by.json",
    "query-groupby-parallel.json", "query-histogram.json",
    "query-host-page.json", "query-newest-first.json",
    "query-predicate-cost.json", "query-pushdown.json",
    "query-startup.json", "query-trace-pivot.json", "query-window-page.json",
    "random-id-cost.json", "real-datasets.json", "realtime-profiles.json",
    "red-rollups.json", "sdk-wire-value.json", "selector.json",
    "signoz-real-corpus.json", "signoz-sort-variants.json",
    "span-as-events.json", "storage-567mb.json", "storage-5gb.json",
    "storage-sdk-path.json", "template-splitting.json", "test-harness.json",
    "trace-capture.json", "trace-id-mechanisms.json", "waterfall.json",
    "wire-vs-stored.json", "workload-correlation.json",
}


# ------------------------------------------------------------------ the checks

def check_stamps():
    """Every result file carries a date and a build, or is a grandfathered one."""
    problems, backlog = [], 0
    seen = set()
    for path in sorted(glob.glob(os.path.join(ROOT, "bench", "results", "*.json"))):
        name = os.path.basename(path)
        seen.add(name)
        try:
            with open(path) as f:
                doc = json.load(f)
        except (OSError, ValueError) as e:
            problems.append(f"{name} is not readable JSON: {e}")
            continue
        if not isinstance(doc, dict):
            problems.append(f"{name} is not a JSON object")
            continue
        bad = stamp.missing(doc)
        if bad and name not in UNSTAMPED:
            problems.append(
                f"{name} has no build stamp and is not one of the "
                f"{len(UNSTAMPED)} files that predate stamping:\n"
                + "\n".join(f"      - {b}" for b in bad)
                + "\n    Write it with `bench/common/stamp.py`: "
                  "`stamp.write(path, doc, binary=<the binary you measured>)` "
                  "fills both in and refuses if it cannot.")
        elif bad:
            backlog += 1
        elif name in UNSTAMPED:
            problems.append(
                f"{name} is stamped now, and is still listed in UNSTAMPED in "
                f"{os.path.relpath(__file__, ROOT)}. Delete the line: the list "
                f"is a backlog to shrink, and an entry that does not describe "
                f"its file makes the count meaningless.")
    for gone in sorted(UNSTAMPED - seen):
        problems.append(
            f"UNSTAMPED lists {gone}, which is not in bench/results/. Remove "
            f"it. An allowlist with dead entries in it stops being a statement "
            f"about the tree.")
    return problems, backlog, len(seen)


# Keys a result file uses to disown its own numbers.
SELF_WARNING_KEYS = (
    "NOT_COMPARABLE", "PROVISIONAL", "not_comparable_to",
    "shapes_not_comparable", "superseded_note", "superseded_claim",
    "superseded_versions", "superseded_digests", "not_comparable_with",
)


def self_warnings():
    """Which published result files disown some of their own numbers, and why."""
    found = []
    for path in sorted(glob.glob(os.path.join(ROOT, "bench", "results", "*.json"))):
        try:
            with open(path) as f:
                doc = json.load(f)
        except (OSError, ValueError):
            continue
        if not isinstance(doc, dict):
            continue
        hits = [k for k in SELF_WARNING_KEYS if k in doc]
        # docs/BENCHMARKS.md's caveat_that_must_appear_... convention counts the same way.
        hits += [k for k in doc
                 if k.startswith("caveat_that_must_appear") or k == "CORRECTION"]
        if hits:
            found.append((os.path.basename(path), sorted(set(hits))))
    return found


def check_provisional():
    """A run the machine was not fit for must not sit in bench/results/."""
    problems = []
    for path in sorted(glob.glob(os.path.join(ROOT, "bench", "results", "*.json"))):
        name = os.path.basename(path)
        try:
            with open(path) as f:
                doc = json.load(f)
        except (OSError, ValueError):
            continue
        if not isinstance(doc, dict):
            continue
        ctx = doc.get("run_context")
        if isinstance(ctx, dict) and ctx.get("provisional"):
            why = ctx.get("why_provisional") or ["no reason recorded"]
            problems.append(
                f"{name} is marked provisional by its own run context and is "
                f"published anyway:\n"
                + "\n".join(f"      - {w}" for w in why)
                + "\n    Re-take it on a warm, quiet machine, or move it to "
                  "bench/out/ until you can.")
    return problems


def check_inventory():
    """Every harness says whether it can be smoke-tested, or why it cannot."""
    problems = []
    found = set()
    for pattern in ("measure.py", "measure.sh"):
        for path in sorted(glob.glob(os.path.join(ROOT, "bench", "*", pattern))):
            rel = os.path.relpath(path, ROOT)
            found.add(rel)
            declared = HARNESSES.get(rel)
            if declared is None:
                problems.append(
                    f"{rel} is a harness and is not in HARNESSES in "
                    f"{os.path.relpath(__file__, ROOT)}.\n"
                    f"    Give it a `--smoke` flag and list it as SMOKE, or say "
                    f"in one sentence what stops it. `bench/forward/measure.py` "
                    f"is the worked example of the first; the second is a real "
                    f"answer and there are "
                    f"{sum(1 for v in HARNESSES.values() if v is not SMOKE)} of "
                    f"them already.")
                continue
            with open(path) as f:
                src = f.read()
            # Matches the flag declaration, not any mention of the word, so a
            # comment explaining the absence of --smoke can't pass this.
            has_flag = bool(re.search(
                r"""add_argument\(\s*["']--smoke["']""", src)) or bool(
                re.search(r"^\s*SMOKE_FLAG\s*=", src, re.M))
            if declared is SMOKE and not has_flag:
                problems.append(
                    f"{rel} is listed SMOKE and has no `--smoke` flag. "
                    f"`--smoke` would fail on it, so the inventory is claiming "
                    f"cover that does not exist.")
            elif declared is not SMOKE and has_flag:
                problems.append(
                    f"{rel} takes `--smoke` and the inventory still excuses it "
                    f"as: {declared!r}\n"
                    f"    Change its entry to SMOKE so it is actually run.")
    for gone in sorted(set(HARNESSES) - found):
        problems.append(
            f"HARNESSES lists {gone}, which does not exist. Remove the entry "
            f"rather than leaving it: a table that describes files that are "
            f"gone cannot be trusted about the ones that are not.")
    return problems, found


# ------------------------------------------------------------------ the runner

def run_smoke(timeout):
    """Runs every harness that declares a smoke mode."""
    names = sorted(k for k, v in HARNESSES.items() if v is SMOKE)
    if not names:
        print("no harness declares a smoke mode, so nothing was run.")
        print("That is itself the finding: see HARNESSES.")
        return 1
    failures = []
    for rel in names:
        path = os.path.join(ROOT, rel)
        cmd = ([sys.executable, path, "--smoke"] if rel.endswith(".py")
               else [path, "--smoke"])
        print(f"::  {rel} --smoke", flush=True)
        try:
            p = subprocess.run(cmd, cwd=ROOT, timeout=timeout,
                               capture_output=True, text=True, check=False)
        except subprocess.TimeoutExpired:
            failures.append(f"{rel} did not finish in {timeout}s")
            print(f"    TIMEOUT after {timeout}s")
            continue
        for line in (p.stdout + p.stderr).splitlines():
            print(f"    {line}")
        if p.returncode != 0:
            failures.append(f"{rel} exited {p.returncode}")
    print()
    if failures:
        for f in failures:
            print(f"  SMOKE FAILED  {f}")
        print("\nA harness that cannot complete a twenty-second synthetic run "
              "cannot complete a real one.")
        return 1
    print(f"  {len(names)} harness{'es' if len(names) != 1 else ''} still run.")
    return 0


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--smoke", action="store_true",
                    help="run every harness that declares a smoke mode. Needs a "
                         "release binary; takes minutes, not milliseconds.")
    ap.add_argument("--timeout", type=int, default=600,
                    help="seconds one harness gets for its smoke run")
    ap.add_argument("--warnings", action="store_true",
                    help="list the result files that disown their own numbers")
    a = ap.parse_args()

    if a.warnings:
        warned = self_warnings()
        for name, keys in warned:
            print(f"  {name}")
            for k in keys:
                print(f"      {k}")
        print(f"\n  {len(warned)} of "
              f"{len(glob.glob(os.path.join(ROOT, 'bench', 'results', '*.json')))} "
              f"files carry at least one self-warning.")
        print("  None of them is refused by this script: they are honest files, "
              "and\n  the risk is a reader quoting one without opening it.")
        return 0

    if a.smoke:
        # Checked first: --smoke running zero harnesses and exiting 0 would be a false green.
        problems, _ = check_inventory()
        if problems:
            for p in problems:
                print(f"  INVENTORY  {p}")
            return 1
        return run_smoke(a.timeout)

    stamp_problems, backlog, total = check_stamps()
    inv_problems, harnesses = check_inventory()
    prov_problems = check_provisional()

    for p in stamp_problems:
        print(f"  STAMP      {p}")
    for p in inv_problems:
        print(f"  INVENTORY  {p}")
    for p in prov_problems:
        print(f"  PROVISIONAL {p}")

    if stamp_problems or inv_problems or prov_problems:
        print()
        print("Three questions are asked here and all of them are cheap:")
        print("  * does every result file say when it was taken and by which")
        print("    build, so that scripts/figures.py can age it?")
        print("  * does every harness say whether it can still be proved to")
        print("    run, or why it cannot?")
        print("  * was the machine fit to measure on -- warm, and quiet enough")
        print("    that the number is about the code and not the box?")
        return 1

    smokeable = sum(1 for v in HARNESSES.values() if v is SMOKE)
    print(f"  {total} result files, {total - backlog} stamped, "
          f"{backlog} grandfathered.")
    print(f"  {len(harnesses)} harnesses, {smokeable} with a smoke mode, "
          f"{len(harnesses) - smokeable} excused with a reason.")

    # Reported, not fatal: a reader quoting one of these without opening it is the risk.
    warned = self_warnings()
    if warned:
        print(f"  {len(warned)} files disown some of their own numbers "
              f"(--warnings to list them).")
    return 0


if __name__ == "__main__":
    sys.exit(main())
