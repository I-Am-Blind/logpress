#!/usr/bin/env python3
"""All five Loghub corpora against OpenObserve and logpress, in one pass.

Why one pass rather than five: OpenObserve's WAL rolls at the stock 600 s and
the compactor then has to quiesce, so a per-corpus run pays that wait five
times for no extra information. Loading the five corpora as five streams into
one instance pays it once.

The price of doing that is attribution -- the sqlite metastore and the GeoLite2
asset are now shared across five corpora instead of one. That is handled by
attributing bytes per stream from the directory tree and then *checking the
accounting closes*: per-stream bytes plus shared bytes must equal the total
data directory, and the shared remainder is reported rather than quietly
divided up.

    python3 measure_all.py --corpora-dir bench/data
"""
import argparse
import json
import os
import shutil
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
sys.path.insert(0, HERE)
from measure import (DATA, api, assert_empty_store, breakdown, settle, sh,  # noqa: E402
                     tree_bytes)
sys.path.insert(0, os.path.join(ROOT, "bench", "common"))
import hostinfo  # noqa: E402

CORPORA = [
    ("hadoop", "lh2_Hadoop/Hadoop/Hadoop_full.log"),
    ("openstack", "lh2_OpenStack/OpenStack/OpenStack_full.log"),
    ("spark", "lh2_Spark/Spark/Spark_full.log"),
    ("hdfs", "lh2_HDFS/HDFS/HDFS_full.log"),
    ("thunderbird", "lh2_Thunderbird/Thunderbird/Thunderbird_full.log"),
]


def per_stream_bytes(root, names):
    """Split every file under `root` between the streams and a shared pot.

    A file belongs to a stream when one of its path components is that stream's
    name, or contains it delimited by underscores -- which covers OpenObserve's
    `distinct_values_logs_<stream>` and index directories. Anything that matches
    no stream, or more than one, stays shared and is reported as such.
    """
    per = dict.fromkeys(names, 0)
    # The same bytes again, split by file extension and by the directory that
    # names the stream, so a corpus's parquet and its inverted index can be
    # told apart.
    per_ext = {n: {} for n in names}
    per_dir = {n: {} for n in names}
    shared, ambiguous = 0, 0
    for dirpath, _, files in os.walk(root):
        rel = os.path.relpath(dirpath, root)
        parts = set()
        for comp in rel.split(os.sep):
            for n in names:
                if comp == n or n in comp.split("_"):
                    parts.add(n)
        for f in files:
            try:
                sz = os.lstat(os.path.join(dirpath, f)).st_size
            except FileNotFoundError:
                continue
            if len(parts) == 1:
                owner = next(iter(parts))
                per[owner] += sz
                ext = os.path.splitext(f)[1] or "(none)"
                per_ext[owner][ext] = per_ext[owner].get(ext, 0) + sz
                named = [c for c in rel.split(os.sep)
                         if c == owner or owner in c.split("_")]
                key = "%s/%s" % (rel.split(os.sep)[0], named[0])
                per_dir[owner][key] = per_dir[owner].get(key, 0) + sz
            elif len(parts) > 1:
                ambiguous += sz
            else:
                shared += sz
    return per, shared, ambiguous, per_ext, per_dir


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--corpora-dir", default=os.path.join(ROOT, "bench", "data"))
    ap.add_argument("--url", default="http://127.0.0.1:35080")
    ap.add_argument("--user", default="bench@logpress.local")
    ap.add_argument("--password", default="Benchmark#2026")
    ap.add_argument("--out", default=os.path.join(ROOT, "bench", "out", "oo-loghub.json"))
    ap.add_argument("--poll", type=int, default=20)
    ap.add_argument("--stable-polls", type=int, default=3)
    ap.add_argument("--settle-max", type=int, default=7200)
    ap.add_argument("--min-seconds", type=int, default=900)
    ap.add_argument("--workers", type=int, default=8)
    ap.add_argument("--variant", default="")
    ap.add_argument("--only", default="", help="comma-separated subset of corpus names")
    ap.add_argument("--skip-logpress", action="store_true")
    a = ap.parse_args()

    corpora = [(n, p) for n, p in CORPORA
               if not a.only or n in a.only.split(",")]
    missing = [p for _, p in corpora
               if not os.path.exists(os.path.join(a.corpora_dir, p))]
    if missing:
        sys.exit("missing corpora: %s" % missing)

    def log(m):
        print("[%s] %s" % (time.strftime("%H:%M:%S"), m), flush=True)

    result = {"measured_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
              "variant": a.variant or "stock", "corpora": {}}

    env = "OO_INVERTED_INDEX=false OO_BLOOM_FILTER=false " if a.variant == "noindex" else ""
    log("resetting the store (%s)" % result["variant"])
    subprocess.run("cd %s && %s./down.sh -v" % (HERE, env), shell=True,
                   check=True, capture_output=True, text=True)
    subprocess.run("cd %s && %s./up.sh" % (HERE, env), shell=True, check=True,
                   capture_output=True, text=True)
    time.sleep(5)
    empty = assert_empty_store(log)
    mmdb_bytes, _ = tree_bytes(os.path.join(DATA, "mmdb"))
    log("empty store %d bytes (%d of it the GeoLite2 asset)" % (empty, mmdb_bytes))

    # --- load every corpus, one stream each --------------------------------
    for name, rel in corpora:
        path = os.path.join(a.corpora_dir, rel)
        log("loading %s" % name)
        out = sh("python3 %s/load.py %s --stream %s --service %s --url %s --workers %d"
                 % (HERE, path, name, name, a.url, a.workers))
        loaded = json.loads(out.strip().splitlines()[-1])
        result["corpora"][name] = {
            "corpus_file": rel,
            "records": loaded["records"],
            "raw_bytes": loaded["raw_bytes"],
            "openobserve": {"ingest_seconds": loaded["seconds"],
                            "ingest_records_per_sec": loaded["records_per_sec"]},
        }
        log("  %s: %d records, %d raw bytes, %d rec/s"
            % (name, loaded["records"], loaded["raw_bytes"], loaded["records_per_sec"]))

    # --- settle ------------------------------------------------------------
    #
    # No restart here. An earlier version stopped and started the node first, on
    # the theory that this would age the Arrow WAL out early. Measured, it does
    # not: wal/ held a flat 46,056,009 bytes from t+180 s to t+500 s and only
    # drained at t+600 s, which is the stock ZO_MAX_FILE_RETENTION_TIME. The
    # restart only restarts that clock. What the wait buys is real though --
    # when the roll happened the data directory went UP, 2,193,151,862 ->
    # 2,251,311,861, as files moved into stream/ and were indexed. Measuring
    # before it would have understated OpenObserve by 2.6%.
    log("settling")
    settle_s, ok = settle(a, log)
    result["settle_seconds"], result["settled"] = settle_s, ok
    staged, _ = tree_bytes(os.path.join(DATA, "wal"))
    result["staged_in_wal_bytes"] = staged
    if not ok:
        log("WARNING: did not settle within %d s; numbers below are a floor" % a.settle_max)

    # --- attribute, then check the attribution closes -----------------------
    names = [n for n, _ in corpora]
    per, shared, ambiguous, per_ext, per_dir = per_stream_bytes(DATA, names)
    total, files = tree_bytes(DATA)
    by_dir, by_ext = breakdown(DATA)
    accounted = sum(per.values()) + shared + ambiguous
    # Break the fixed overheads out by name. `wal/` in particular is not
    # storage: OpenObserve pre-allocates write-ahead files at the full
    # ZO_MAX_FILE_SIZE_ON_DISK (512 MiB stock), so a settled node sits on ~1 GB
    # of empty WAL that is the same size for one record as for a billion.
    # Counting it would nearly double OpenObserve's footprint on this corpus.
    # The per-stream attribution above already excludes it -- the five streams
    # sum to exactly the stream/ directory -- and this records the number so a
    # reader can see what was left out and disagree if they want to.
    wal_bytes, _ = tree_bytes(os.path.join(DATA, "wal"))
    db_bytes, _ = tree_bytes(os.path.join(DATA, "db"))
    stream_bytes, _ = tree_bytes(os.path.join(DATA, "stream"))
    result["openobserve_total"] = {
        "data_dir_bytes": total, "data_dir_files": files,
        "stream_bytes": stream_bytes,
        "wal_preallocated_bytes": wal_bytes,
        "metastore_bytes": db_bytes,
        "per_stream_sum_equals_stream_dir":
            sum(per.values()) == stream_bytes,
        "empty_store_bytes": empty, "geolite_mmdb_bytes": mmdb_bytes,
        "shared_bytes": shared, "ambiguous_bytes": ambiguous,
        "attribution_closes": accounted == total,
        "bytes_by_dir": by_dir, "bytes_by_ext": by_ext,
    }
    log("total %d bytes, %d shared, %d ambiguous, attribution closes: %s"
        % (total, shared, ambiguous, accounted == total))

    for name, _rel in corpora:
        c = result["corpora"][name]
        b = per[name]
        c["openobserve"].update({
            "stream_bytes": b,
            "stream_bytes_by_ext": dict(sorted(per_ext[name].items(),
                                               key=lambda kv: -kv[1])),
            "stream_bytes_by_dir": dict(sorted(per_dir[name].items(),
                                               key=lambda kv: -kv[1])),
            "bytes_per_record": round(b / c["records"], 2),
            "ratio_vs_raw": round(c["raw_bytes"] / b, 2) if b else None,
        })
        rows = api(a, "/api/default/_search?type=logs", {
            "query": {"sql": 'SELECT count(*) AS n FROM "%s"' % name,
                      "start_time": 1_600_000_000_000_000,
                      "end_time": 1_800_000_000_000_000, "from": 0, "size": 1}})
        c["openobserve"]["rows_readable"] = int(rows["hits"][0]["n"])
        log("  %s: oo %d bytes, %.2f B/rec, %.2fx, rows %d/%d"
            % (name, b, c["openobserve"]["bytes_per_record"],
               c["openobserve"]["ratio_vs_raw"] or 0,
               c["openobserve"]["rows_readable"], c["records"]))

    # --- logpress, same corpora, same box ----------------------------------
    if not a.skip_logpress and not a.variant:
        for name, rel in corpora:
            path = os.path.join(a.corpora_dir, rel)
            d = os.path.join(ROOT, "bench", "out", "lp-%s" % name)
            shutil.rmtree(d, ignore_errors=True)
            log("logpress: %s" % name)
            t0 = time.time()
            sh("%s/target/release/logpress --data %s ingest-file %s --service %s"
               % (ROOT, d, path, name))
            secs = time.time() - t0
            b, nf = tree_bytes(d)
            c = result["corpora"][name]
            c["logpress"] = {
                "data_dir_bytes": b, "data_dir_files": nf,
                "ingest_seconds": round(secs, 2),
                "ingest_records_per_sec": round(c["records"] / secs),
                "bytes_per_record": round(b / c["records"], 2),
                "ratio_vs_raw": round(c["raw_bytes"] / b, 2),
            }
            c["logpress_smaller_by"] = round(c["openobserve"]["stream_bytes"] / b, 2)
            log("  %s: lp %d bytes, %.2f B/rec, %.2fx  -> logpress %.2fx smaller"
                % (name, b, c["logpress"]["bytes_per_record"],
                   c["logpress"]["ratio_vs_raw"], c["logpress_smaller_by"]))

    # The logpress build the bytes above came from, and the day, which
    # report.py carries into the published file.
    result["date"] = hostinfo.taken_on()
    result["binary"] = hostinfo.binary_stamp(
        os.path.join(ROOT, "target", "release", "logpress"))
    result["host"] = hostinfo.host()
    os.makedirs(os.path.dirname(a.out), exist_ok=True)
    with open(a.out, "w") as f:
        json.dump(result, f, indent=2)
    log("wrote %s" % a.out)

    bad = [n for n, c in result["corpora"].items()
           if c["openobserve"]["rows_readable"] != c["records"]]
    if bad:
        sys.exit("row count mismatch in: %s" % bad)


if __name__ == "__main__":
    main()
