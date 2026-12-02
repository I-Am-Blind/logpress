#!/usr/bin/env python3
"""What a corpus costs to store, and which encodings spent it.

`logpress stats --columns` breaks the stored bytes down by role and
encoding, so a figure like "65x, 88% of it mined variables" can be checked,
not just quoted.

The output carries a date and the identity of the binary that produced it:
a figure on this basis moves when `meta.db` gains a table, so it is only
meaningful with the build it came from beside it.

    python3 bench/storage/measure.py --out bench/out/storage.json
"""

import argparse
import importlib.util
import json
import os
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
stamp = _load("stamp")

#: The five Loghub-2.0 corpora, and the digests two of them must reproduce.
#: `bench/ingest-parallel/digest.py` is the oracle; a page-rounded directory
#: size is not.
CORPORA = [
    ("Spark", "lh2_Spark/Spark/Spark_full.log",
     "8081e6618920d0d71076951ac01918f7721c450c6c1f6db1c8af52c9665925d1"),
    ("Thunderbird", "lh2_Thunderbird/Thunderbird/Thunderbird_full.log",
     "f2472168d93aaaede131bb83de77ab9b459dbd68186037fa6e7e5e439cd0c6fb"),
    ("HDFS", "lh2_HDFS/HDFS/HDFS_full.log", None),
    ("OpenStack", "lh2_OpenStack/OpenStack/OpenStack_full.log", None),
    ("Hadoop", "lh2_Hadoop/Hadoop/Hadoop_full.log", None),
]


def clean_env():
    env = {k: v for k, v in os.environ.items() if not k.startswith("LOGPRESS_")}
    env["LOGPRESS_LOG"] = "error"
    return env


def run(cmd, **kw):
    p = subprocess.run(cmd, capture_output=True, text=True, env=clean_env(), **kw, check=False)
    if p.returncode != 0:
        sys.exit(f"{cmd[:3]} failed:\n{p.stderr[-2000:]}")
    return p


def baseline(path, tool, level):
    """`gzip -6` and `zstd -3` over the same bytes, for the comparison rows."""
    if not any(os.access(os.path.join(d, tool), os.X_OK)
               for d in os.environ.get("PATH", "").split(os.pathsep)):
        return None
    t = time.time()
    p = subprocess.run([tool, level, "-c", path], stdout=subprocess.PIPE,
                       stderr=subprocess.DEVNULL, check=False)
    return {"bytes": len(p.stdout), "seconds": round(time.time() - t, 2)}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--binary", default=os.path.join(ROOT, "target/release/logpress"))
    ap.add_argument("--corpora", default=os.path.join(ROOT, "bench/data"))
    ap.add_argument("--out", default=os.path.join(ROOT, "bench/out/storage.json"))
    ap.add_argument("--skip-baselines", action="store_true",
                    help="gzip and zstd over 5.5 GB take a while")
    ap.add_argument("--skip-advise", action="store_true",
                    help="skip `logpress advise` over the whole Spark file")
    a = ap.parse_args()

    if not os.path.exists(a.binary):
        sys.exit(f"{a.binary} is not built; cargo build --release")

    out = []
    for name, rel, want_digest in CORPORA:
        corpus = os.path.join(a.corpora, rel)
        if not os.path.exists(corpus):
            print(f"  {name:12} SKIPPED, no corpus at {corpus}", flush=True)
            continue
        data = scratch.scratch(f"storage-{name}")
        raw = os.path.getsize(corpus)

        t = time.time()
        # NO --service flag: the `corpus` default is what produced the recorded
        # digests, and the service name lives in every block's resource blob, so
        # a name of a different length moves them by one byte a block.
        p = run([a.binary, "--data", data, "ingest-file", corpus])
        secs = time.time() - t
        summary = p.stdout + p.stderr

        cols = json.loads(run([a.binary, "--data", data,
                               "stats", "--columns", "--json"]).stdout)
        stats = json.loads(run([a.binary, "--data", data, "stats", "--json"]).stdout)
        dg = json.loads(run(["python3",
                             os.path.join(ROOT, "bench/ingest-parallel/digest.py"),
                             data]).stdout)

        records = stats["events"]
        stored = dg["store_bytes"]
        row = {
            "corpus": name,
            "path": os.path.relpath(corpus, ROOT),
            "raw_bytes": raw,
            "records": records,
            "stored_bytes": stored,
            "payload_bytes": dg["payload_bytes"],
            "bytes_per_record": round(stored / records, 3) if records else None,
            "ratio_vs_raw": round(raw / stored, 2) if stored else None,
            "templates": dg["templates"],
            "template_text_bytes": dg["template_text_bytes"],
            "blocks": dg["blocks"],
            "global_dict_chunks": dg["global_dict_chunks"],
            "ingest_seconds": round(secs, 2),
            "payload_sha256": dg["payload_sha256"],
            # What `logpress stats --json` reports about the same store, whose
            # own ratios divide by different quantities (docs/BENCHMARKS.md §0).
            "stats": stats,
            # The "why". Sorted biggest first by the tool itself.
            "by_role": cols["by_role"],
            "by_vtype": cols["by_vtype"],
            "columns": cols["columns"],
            "unaccounted_bytes": cols["unaccounted_bytes"],
            "summary_line": summary.strip().splitlines()[0] if summary.strip() else None,
        }
        if want_digest:
            row["digest_matches_recorded_baseline"] = dg["payload_sha256"] == want_digest
            if not row["digest_matches_recorded_baseline"]:
                sys.exit(f"{name}: digest {dg['payload_sha256']} != recorded {want_digest}.\n"
                         f"Stored bytes moved. Find out why before publishing anything.")
        if name == "Spark" and not a.skip_advise:
            # `advise` over the whole file at the shipped defaults. Its baseline
            # counts the numerator as `ingest-file` does and divides by block
            # payload, so `stored_bytes` here should equal `payload_bytes`.
            adv = json.loads(run([a.binary, "advise", corpus, "--sample-bytes", "0",
                                  "--block-sizes", "262144", "--zstd-levels", "7",
                                  "--json"]).stdout)
            row["advise_baseline"] = adv["baseline"]
            row["advise_baseline_equals_payload"] = (
                adv["baseline"].get("stored_bytes") == dg["payload_bytes"])
        if not a.skip_baselines:
            row["gzip_6"] = baseline(corpus, "gzip", "-6")
            row["zstd_3"] = baseline(corpus, "zstd", "-3")
        out.append(row)
        top = row["by_vtype"][0] if row["by_vtype"] else {}
        print(f"  {name:12} {raw:>13,} -> {stored:>12,}  {row['ratio_vs_raw']:>6}x  "
              f"{row['bytes_per_record']:>6} B/rec  {row['templates']:>6} tpl  "
              f"top encoding {top.get('name','?')} {top.get('pct_of_stored',0):.0f}%", flush=True)

    doc = {
        "question": "What does each corpus cost to store, and which encodings spent it?",
        "harness": "bench/storage/measure.py",
        "date": hostinfo.taken_on(),
        "host": hostinfo.host(),
        "scratch": scratch.describe(),
        # Shape is what scripts/figures.py reads to decide whether this file
        # is older than the code that produced it; not this harness's to
        # redefine.
        "binary": hostinfo.binary_stamp(a.binary),
        "method": (
            "`ingest-file` with NO --service flag, one fresh store per corpus. "
            "TWO size figures, deliberately, because they answer different "
            "questions. `stored_bytes` is the whole data directory -- block "
            "files plus meta.db -- which is what an operator pays for and what "
            "docs/BENCHMARKS.md has always measured; it is page-rounded and "
            "cannot see a change smaller than 4 KiB. `payload_bytes` is the sum "
            "of block payload lengths, and `payload_sha256` over them is the "
            "gate: it sees a single byte, and it is why four different "
            "page-rounded Spark sizes could sit in bench/results/ for months "
            "without anyone noticing they disagreed. Ratios are computed "
            "against `stored_bytes`, the honest one. Attribution from "
            "`logpress stats --columns --json`."),
        "corpora": out,
    }
    # stamp.write, not json.dump: it forces the date and binary fields
    # scripts/figures.py uses to age this file.
    stamp.write(a.out, doc, binary=a.binary)
    print(f"\n  wrote {a.out}")


if __name__ == "__main__":
    main()
