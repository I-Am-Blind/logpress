#!/usr/bin/env python3
"""OpenObserve's own benchmark corpus, logpress against OpenObserve.

Runs on the store VM. Both stores get the same 107 GB file, one at a time, on
the same hardware -- which is a stronger control than the two-machine setup
OpenObserve used against Elasticsearch, because there is no cross-VM variance
left to argue about.

The OpenObserve load is driven from the generator VM over SSH, so that the box
being measured is running the store and nothing else. logpress reads the file
locally, because `ingest-file` is a local bulk path. That asymmetry is why this
script records each side's ingest rate but never divides one by the other: they
are both the bulk path each store offers, and they are not the same path.

    python3 k8s_measure.py --corpus /mnt/bench/k8s-100g.jsonl --gen-host 10.0.0.5
"""
import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
sys.path.insert(0, HERE)
from measure import (DATA, api, assert_empty_store, breakdown, settle,  # noqa: E402
                     tree_bytes)


def sh(cmd, check=True):
    r = subprocess.run(cmd, shell=True, capture_output=True, text=True, check=False)
    if check and r.returncode:
        raise SystemExit("failed: %s\n%s\n%s" % (cmd, r.stdout[-2000:], r.stderr[-2000:]))
    return r


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--corpus", default="/mnt/bench/k8s-100g.jsonl")
    ap.add_argument("--gen-host", default="10.0.0.5")
    ap.add_argument("--gen-corpus", default="/mnt/bench/gen/k8s-100g.jsonl")
    ap.add_argument("--store-host", default="10.0.0.4")
    ap.add_argument("--stream", default="logs_bench")
    ap.add_argument("--lp-data", default="/mnt/bench/lp-k8s")
    ap.add_argument("--url", default="http://127.0.0.1:35080")
    ap.add_argument("--user", default="bench@logpress.local")
    ap.add_argument("--password", default="Benchmark#2026")
    ap.add_argument("--out", default=os.path.join(ROOT, "bench", "out", "oo-k8s.json"))
    ap.add_argument("--poll", type=int, default=30)
    ap.add_argument("--stable-polls", type=int, default=4)
    ap.add_argument("--min-seconds", type=int, default=900)
    ap.add_argument("--settle-max", type=int, default=10800)
    ap.add_argument("--skip-logpress", action="store_true")
    ap.add_argument("--skip-openobserve", action="store_true")
    a = ap.parse_args()

    def log(m):
        print("[%s] %s" % (time.strftime("%H:%M:%S"), m), flush=True)

    raw_bytes = os.path.getsize(a.corpus)
    result = {"measured_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
              "raw_bytes": raw_bytes, "corpus": a.corpus}
    if os.path.exists(a.out):
        result.update(json.load(open(a.out)))     # resume-friendly

    # --- logpress -----------------------------------------------------------
    if not a.skip_logpress:
        log("logpress: template pre-flight on 100k lines")
        sample = "/mnt/bench/k8s-sample.jsonl"
        sh("head -100000 %s > %s" % (a.corpus, sample))
        adv = sh("%s/target/release/logpress advise %s --json" % (ROOT, sample), check=False)
        try:
            result["logpress_advise"] = json.loads(adv.stdout)
        except Exception:
            result["logpress_advise_text"] = adv.stdout[-4000:]

        log("logpress: ingesting %d bytes" % raw_bytes)
        shutil.rmtree(a.lp_data, ignore_errors=True)
        t0 = time.time()
        r = sh("/usr/bin/time -v %s/target/release/logpress --data %s "
               "ingest-file %s --service k8s" % (ROOT, a.lp_data, a.corpus))
        secs = time.time() - t0
        out = r.stdout + r.stderr
        lp_bytes, lp_files = tree_bytes(a.lp_data)
        m = re.search(r"ingested (\d+) records \((\d+) raw bytes\) into (\d+) blocks", out)
        recs = int(m.group(1)) if m else None
        mt = re.search(r"templates (\d+)", out)
        mr = re.search(r"Maximum resident set size \(kbytes\): (\d+)", out)
        result["records"] = recs
        result["logpress"] = {
            "data_dir_bytes": lp_bytes,
            "data_dir_files": lp_files,
            "blocks": int(m.group(3)) if m else None,
            "templates": int(mt.group(1)) if mt else None,
            "ingest_seconds": round(secs, 2),
            "ingest_records_per_sec": round(recs / secs) if recs else None,
            "peak_rss_bytes": int(mr.group(1)) * 1024 if mr else None,
            "bytes_per_record": round(lp_bytes / recs, 3) if recs else None,
            "ratio_vs_raw": round(raw_bytes / lp_bytes, 2),
            "summary_line": m.group(0) if m else out[-500:],
        }
        log("logpress: %d bytes, %.3f B/rec, %.2fx, %d templates, %.0f rec/s"
            % (lp_bytes, result["logpress"]["bytes_per_record"],
               result["logpress"]["ratio_vs_raw"],
               result["logpress"]["templates"] or -1,
               result["logpress"]["ingest_records_per_sec"] or 0))
        json.dump(result, open(a.out, "w"), indent=2)

    # --- OpenObserve --------------------------------------------------------
    if not a.skip_openobserve:
        log("OpenObserve: fresh store, bound to the VNet")
        sh("cd %s && OO_BIND=0.0.0.0 ./down.sh -v" % HERE)
        sh("cd %s && OO_BIND=0.0.0.0 ./up.sh" % HERE)
        time.sleep(5)
        empty = assert_empty_store(log)

        log("OpenObserve: loading from the generator VM")
        t0 = time.time()
        r = sh("ssh -n -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null "
               "bench@%s 'cd /mnt/bench/gen && python3 k8s_load.py %s "
               "--stream %s --url http://%s:35080 --workers 8'"
               % (a.gen_host, a.gen_corpus, a.stream, a.store_host))
        loaded = json.loads(r.stdout.strip().splitlines()[-1])
        log("OpenObserve: %d records in %.0fs (%d rec/s)"
            % (loaded["records"], loaded["seconds"], loaded["records_per_sec"]))

        log("OpenObserve: settling")
        settle_s, ok = settle(a, log)

        total, files = tree_bytes(DATA)
        mmdb, _ = tree_bytes(os.path.join(DATA, "mmdb"))
        # `wal/` is NOT storage. OpenObserve pre-allocates write-ahead files at
        # the full ZO_MAX_FILE_SIZE_ON_DISK (512 MiB stock), so an idle node
        # sitting on two of them shows 1 GB of "storage" that is empty space and
        # is exactly the same size for one record as for a billion. Charging it
        # to the corpus would nearly double OpenObserve's footprint on a small
        # one. Measured on the Loghub run: wal/ held 1,090,200,993 bytes of
        # which the corpus was nothing -- stream/ held all 1,030,760,451 bytes
        # of it.
        wal, _ = tree_bytes(os.path.join(DATA, "wal"))
        db, _ = tree_bytes(os.path.join(DATA, "db"))
        stream, _ = tree_bytes(os.path.join(DATA, "stream"))
        by_dir, by_ext = breakdown(DATA)
        rows = api(a, "/api/default/_search?type=logs", {
            "query": {"sql": 'SELECT count(*) AS n FROM "%s"' % a.stream,
                      "start_time": 1_600_000_000_000_000,
                      "end_time": 1_800_000_000_000_000, "from": 0, "size": 1}})
        readable = int(rows["hits"][0]["n"])
        result["openobserve"] = {
            "empty_store_bytes": empty,
            "data_dir_bytes": total,
            "data_dir_files": files,
            "geolite_mmdb_bytes": mmdb,
            "wal_preallocated_bytes": wal,
            "metastore_bytes": db,
            # The headline: what the corpus actually costs. Everything under
            # stream/ -- parquet, the tantivy inverted index, and the metadata
            # streams -- and nothing that is fixed overhead.
            "stored_bytes": stream,
            "stored_bytes_incl_fixed_overhead": total - mmdb,
            "bytes_by_dir": by_dir,
            "bytes_by_ext": by_ext,
            "rows_readable": readable,
            "records_sent": loaded["records"],
            "ingest_seconds": loaded["seconds"],
            "ingest_records_per_sec": loaded["records_per_sec"],
            "settle_seconds": settle_s,
            "settled": ok,
            "bytes_per_record": round(stream / loaded["records"], 3),
            "ratio_vs_raw": round(raw_bytes / stream, 2),
        }
        log("OpenObserve: %d bytes, %.3f B/rec, %.2fx, rows %d/%d"
            % (result["openobserve"]["stored_bytes"],
               result["openobserve"]["bytes_per_record"],
               result["openobserve"]["ratio_vs_raw"], readable, loaded["records"]))
        json.dump(result, open(a.out, "w"), indent=2)
        if readable != loaded["records"]:
            raise SystemExit("row count mismatch: %d readable, %d sent"
                             % (readable, loaded["records"]))

    if "logpress" in result and "openobserve" in result:
        result["delta"] = {
            "logpress_smaller_by": round(result["openobserve"]["stored_bytes"]
                                         / result["logpress"]["data_dir_bytes"], 2),
            "bytes_saved": result["openobserve"]["stored_bytes"]
            - result["logpress"]["data_dir_bytes"],
        }
        log("logpress is %.2fx smaller" % result["delta"]["logpress_smaller_by"])
    json.dump(result, open(a.out, "w"), indent=2)
    log("wrote %s" % a.out)


if __name__ == "__main__":
    main()
