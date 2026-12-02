#!/usr/bin/env python3
"""Bytes on disk for the same corpus in logpress and in OpenObserve.

Storage only. Deterministic, so it is safe to run on a machine that is doing
other things -- which is why it runs first. Nothing here is a latency number.

For each corpus and each OpenObserve variant:

  1. logpress: fresh data dir, `logpress ingest-file`, sum the directory.
     That is the same basis as bench/results/storage.json -- sealed block
     files plus meta.db.
  2. OpenObserve: fresh data dir, load the same records through `_multi`,
     restart the node so the write-ahead log ages out into parquet, wait until
     the directory stops moving, then sum it by category.

Two things are held out of OpenObserve's corpus-attributable total and reported
separately, because neither is a function of the corpus:

  - `data/mmdb`, a GeoLite2 city database fetched at first start. It is the
    same size whether one record has been ingested or a billion.
  - the fixed part of `data/db`, measured from an empty node and subtracted.

Holding them out is the reading that favours OpenObserve. The raw totals are in
the output too, so either reading can be taken from the same run.
"""
import argparse
import json
import os
import shutil
import subprocess
import sys
import time
import contextlib

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(os.path.dirname(HERE))
DATA = os.path.join(HERE, "data")

CORPORA = {
    "hadoop": {
        "path": "bench/data/lh2_Hadoop/Hadoop/Hadoop_full.log",
        "kind": "real",
        "source": "Loghub-2.0 Hadoop, full corpus",
    },
    "openstack": {
        "path": "bench/data/lh2_OpenStack/OpenStack/OpenStack_full.log",
        "kind": "real",
        "source": "Loghub-2.0 OpenStack, full corpus",
    },
    "corpus30d1": {
        "path": "bench/data/corpus30/text/20260701.log",
        "kind": "synthetic",
        "source": "bench/data/corpus30, day 1 of 30. SYNTHETIC -- see "
                  "bench/corpus30/README.md. Every number measured on it is a "
                  "fact about its generator, not about production logs.",
    },
}

VARIANTS = {
    "stock": {},
    "noindex": {"OO_INVERTED_INDEX": "false", "OO_BLOOM_FILTER": "false"},
}


def sh(cmd, **kw):
    return subprocess.run(cmd, shell=True, check=True, cwd=kw.pop("cwd", HERE),
                          capture_output=True, text=True, **kw)


def tree_bytes(root):
    """Apparent bytes of every regular file under root."""
    total = 0
    for r, _, fs in os.walk(root):
        for f in fs:
            p = os.path.join(r, f)
            with contextlib.suppress(OSError):
                total += os.path.getsize(p)
    return total


def oo_breakdown():
    """Bytes per category in the OpenObserve data directory."""
    cat = {}
    for name, rel in (
        ("parquet_logs", "stream/files/default/logs"),
        ("index_fts", "stream/files/default/index"),
        ("parquet_metadata", "stream/files/default/metadata"),
        ("wal", "wal"),
        ("db_sqlite", "db"),
        ("mmdb", "mmdb"),
        ("cache", "cache"),
        ("tmp", "tmp"),
    ):
        p = os.path.join(DATA, rel)
        cat[name + "_bytes"] = tree_bytes(p) if os.path.isdir(p) else 0
    cat["total_bytes"] = tree_bytes(DATA)
    return cat


def oo_reset(env, keep_mmdb=True):
    """Fresh node. The GeoLite2 database is carried over so that a reset does
    not re-download 75 MB; its size is measured once, in the empty baseline."""
    stash = None
    mm = os.path.join(DATA, "mmdb")
    if keep_mmdb and os.path.isdir(mm):
        stash = os.path.join(HERE, ".mmdb-stash")
        shutil.rmtree(stash, ignore_errors=True)
        shutil.move(mm, stash)
    sh("./down.sh -v")
    if stash:
        os.makedirs(DATA, exist_ok=True)
        shutil.move(stash, mm)
    e = dict(os.environ)
    e.update(env)
    subprocess.run("./up.sh", shell=True, check=True, cwd=HERE, env=e,
                   capture_output=True, text=True)


def oo_flush_and_settle(env, poll=20, stable_for=3, cap=40):
    """Restart so the WAL ages into parquet, then wait for the directory to
    stop moving. Restart is what forces it: OpenObserve does not flush the WAL
    on a graceful stop, and the stock ZO_MAX_FILE_RETENTION_TIME is 600s."""
    e = dict(os.environ)
    e.update(env)
    subprocess.run("docker compose -p logpress-openobserve --env-file .env stop -t 120",
                   shell=True, check=True, cwd=HERE, capture_output=True, text=True)
    subprocess.run("./up.sh", shell=True, check=True, cwd=HERE, env=e,
                   capture_output=True, text=True)
    last, same, waited = None, 0, 0
    while waited < poll * cap:
        time.sleep(poll)
        waited += poll
        now = tree_bytes(DATA)
        same = same + 1 if now == last else 0
        last = now
        if same >= stable_for:
            return {"settled": True, "settle_seconds": waited}
    return {"settled": False, "settle_seconds": waited}


def logpress_run(name, path):
    store = os.path.join(HERE, ".lpstore")
    shutil.rmtree(store, ignore_errors=True)
    os.makedirs(store)
    binp = os.path.join(REPO, "target/release/logpress")
    t0 = time.time()
    out = subprocess.run(
        [binp, "ingest-file", "--data", store, "--service", "corpus",
         os.path.join(REPO, path)],
        capture_output=True, text=True, check=True).stdout
    wall = time.time() - t0
    records = raw = blocks = templates = None
    for _tok in out.split():
        pass
    import re
    m = re.search(r"ingested (\d+) records \((\d+) raw bytes\) into (\d+) blocks", out)
    if m:
        records, raw, blocks = int(m.group(1)), int(m.group(2)), int(m.group(3))
    m = re.search(r"templates (\d+)", out)
    if m:
        templates = int(m.group(1))
    per = {}
    for r, _, fs in os.walk(store):
        for f in fs:
            per[f] = os.path.getsize(os.path.join(r, f))
    total = sum(per.values())
    shutil.rmtree(store, ignore_errors=True)
    return {
        "records": records, "raw_bytes": raw, "blocks": blocks,
        "templates": templates, "on_disk_bytes": total,
        "files": per, "ingest_wall_seconds": round(wall, 2),
        "ratio_vs_raw": round(raw / total, 2) if raw and total else None,
    }


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--corpora", default="hadoop,openstack,corpus30d1")
    ap.add_argument("--variants", default="stock,noindex")
    ap.add_argument("--out", default=os.path.join(REPO, "bench/results/openobserve-storage.json"))
    a = ap.parse_args()

    corpora = [c for c in a.corpora.split(",") if c]
    variants = [v for v in a.variants.split(",") if v]

    result = {
        "question": "For identical records, how many bytes does each store keep?",
        "date": time.strftime("%Y-%m-%d"),
        "status": "IN PROGRESS",
        "corpora": {k: CORPORA[k] for k in corpora},
        "runs": {},
    }

    # logpress side, once per corpus. Nothing about it varies with the
    # OpenObserve variant.
    result["logpress"] = {}
    for c in corpora:
        print("logpress: %s" % c, file=sys.stderr, flush=True)
        result["logpress"][c] = logpress_run(c, CORPORA[c]["path"])
        print("  %d bytes" % result["logpress"][c]["on_disk_bytes"],
              file=sys.stderr, flush=True)

    for v in variants:
        env = VARIANTS[v]
        result["runs"][v] = {}
        # Empty baseline: what the node costs before a record is ingested.
        print("openobserve/%s: empty baseline" % v, file=sys.stderr, flush=True)
        oo_reset(env)
        time.sleep(20)
        base = oo_breakdown()
        result["runs"][v]["_empty_baseline"] = base
        for c in corpora:
            print("openobserve/%s: %s" % (v, c), file=sys.stderr, flush=True)
            oo_reset(env)
            load = subprocess.run(
                [sys.executable, os.path.join(HERE, "load.py"),
                 os.path.join(REPO, CORPORA[c]["path"]), "--stream", c],
                capture_output=True, text=True, check=True).stdout
            load = json.loads(load)
            settle = oo_flush_and_settle(env)
            b = oo_breakdown()
            attributable = (b["parquet_logs_bytes"] + b["index_fts_bytes"]
                            + b["parquet_metadata_bytes"] + b["wal_bytes"]
                            + max(0, b["db_sqlite_bytes"] - base["db_sqlite_bytes"]))
            b["corpus_attributable_bytes"] = attributable
            b["db_sqlite_over_empty_bytes"] = b["db_sqlite_bytes"] - base["db_sqlite_bytes"]
            b.update(settle)
            b["load"] = load
            lp = result["logpress"][c]
            b["ratio_vs_raw"] = round(load["raw_bytes"] / attributable, 2) if attributable else None
            b["parquet_only_ratio_vs_raw"] = (
                round(load["raw_bytes"] / b["parquet_logs_bytes"], 2)
                if b["parquet_logs_bytes"] else None)
            b["vs_logpress"] = {
                "logpress_bytes": lp["on_disk_bytes"],
                "openobserve_attributable_bytes": attributable,
                "openobserve_over_logpress": round(attributable / lp["on_disk_bytes"], 2),
                "openobserve_parquet_only_over_logpress": (
                    round(b["parquet_logs_bytes"] / lp["on_disk_bytes"], 2)
                    if b["parquet_logs_bytes"] else None),
                "records_match": load["records"] == lp["records"],
                "raw_bytes_match": load["raw_bytes"] == lp["raw_bytes"],
            }
            result["runs"][v][c] = b
            print("  %d bytes attributable (%s)" % (attributable, b["vs_logpress"]["openobserve_over_logpress"]),
                  file=sys.stderr, flush=True)
            with open(a.out, "w") as f:
                json.dump(result, f, indent=1)

    result["status"] = "COMPLETE"
    with open(a.out, "w") as f:
        json.dump(result, f, indent=1)
    print("wrote %s" % a.out, file=sys.stderr)


if __name__ == "__main__":
    main()
