#!/usr/bin/env python3
"""Head-to-head storage measurement: OpenObserve vs logpress, one corpus per run.

Both stores are given the same records -- see load.py for the three rules that
define "the same" -- and both are measured the same way: every byte under the
store's own data directory, because quoting only the data files would understate
either store and would be dishonest by omission.

The whole point of the settle phase is that OpenObserve's on-disk size is not
final when the last HTTP 200 comes back. Rows sit in an Arrow write-ahead log
until ZO_MAX_FILE_RETENTION_TIME (600 s stock) rolls the file, then the compactor
merges the resulting parquet files on a 10 s tick. A number taken before that has
finished is not OpenObserve's storage, it is OpenObserve mid-flush, so this waits
for the WAL to drain and then for the total to stop moving.
"""
import argparse
import base64
import json
import os
import shutil
import stat as statmod
import subprocess
import sys
import time
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
DATA = os.path.join(HERE, "data")


def tree_bytes(path):
    """Apparent bytes of every regular file below `path`, following no symlinks."""
    total, files = 0, 0
    for dirpath, _, names in os.walk(path):
        for n in names:
            p = os.path.join(dirpath, n)
            try:
                st = os.lstat(p)
            except FileNotFoundError:      # compactor deleted it mid-walk
                continue
            if statmod.S_ISREG(st.st_mode):
                total += st.st_size
                files += 1
    return total, files


def breakdown(path):
    """Bytes by top-level subdirectory and by file extension."""
    by_dir, by_ext = {}, {}
    for dirpath, _, names in os.walk(path):
        rel = os.path.relpath(dirpath, path)
        top = rel.split(os.sep)[0] if rel != "." else "."
        for n in names:
            p = os.path.join(dirpath, n)
            try:
                sz = os.lstat(p).st_size
            except FileNotFoundError:
                continue
            by_dir[top] = by_dir.get(top, 0) + sz
            ext = os.path.splitext(n)[1] or "(none)"
            by_ext[ext] = by_ext.get(ext, 0) + sz
    return (dict(sorted(by_dir.items(), key=lambda kv: -kv[1])),
            dict(sorted(by_ext.items(), key=lambda kv: -kv[1])))


def sh(cmd, **kw):
    return subprocess.run(cmd, shell=True, check=True, capture_output=True,
                          text=True, **kw).stdout


def compose(args, env=""):
    return sh("cd %s && %sdocker compose -p logpress-openobserve --env-file .env %s"
              % (HERE, env, args))


def api(a, path, payload=None):
    auth = base64.b64encode(("%s:%s" % (a.user, a.password)).encode()).decode()
    req = urllib.request.Request(
        a.url + path,
        data=json.dumps(payload).encode() if payload is not None else None,
        method="POST" if payload is not None else "GET",
        headers={"Content-Type": "application/json",
                 "Authorization": "Basic " + auth})
    return json.loads(urllib.request.urlopen(req, timeout=600).read())


def wal_bytes():
    b, _ = tree_bytes(os.path.join(DATA, "wal", "files"))
    return b


def assert_empty_store(log):
    """Refuse to measure a store that still has data in it.

    This is the assertion that was missing when a `down.sh -v` silently failed
    to delete a root-owned data directory: the run then loaded five corpora on
    top of five corpora and reported roughly double the bytes, with every row
    present exactly twice. The row-count check at the end did catch it, but only
    after 18 minutes. Checking here costs nothing and fails in the first second.
    """
    stream = os.path.join(DATA, "stream")
    if os.path.isdir(stream):
        raise SystemExit(
            "reset failed: %s still exists, so the store is not empty. On Linux "
            "OpenObserve writes root-owned files and `rm -rf data` needs sudo."
            % stream)
    total, _ = tree_bytes(DATA)
    # A genuinely fresh store is the sqlite metastore plus the GeoLite2 asset,
    # which is ~77 MB on Linux. Anything much past that is leftover data.
    if total > 200 * 1024 * 1024:
        raise SystemExit(
            "reset failed: empty store is %d bytes, which is too big to be "
            "just the metastore and the GeoLite2 asset" % total)
    log("reset verified: no stream data, %d bytes of fixed overhead" % total)
    return total


def settle(a, log):
    """Wait until the directory stops moving.

    The first version of this gate also required `wal/` to be empty, on the
    assumption that it holds the write-ahead log. It does not, or not only:
    OpenObserve converts the Arrow WAL into parquet *in place* under
    `wal/files/<org>/logs/<stream>/...` and a background job then moves those
    parquet files into `stream/files/`. So `wal/` legitimately holds finished
    data for a while, an empty-WAL gate never fires, and the run spins until
    its cap.

    What matters for a storage number is not which directory the bytes are in
    but whether they have stopped changing -- files still staged in `wal/` get
    merged into larger ones by the compactor after the move, and merging makes
    OpenObserve *smaller*, so measuring early would overstate its storage.

    Hence two conditions, both required: the total has not moved for
    `stable_polls` consecutive polls, and at least `min_seconds` have elapsed,
    which must exceed the stock ZO_MAX_FILE_RETENTION_TIME of 600 s or a WAL
    file that is simply still open can look like a settled store.
    """
    t0 = time.time()
    stable, last = 0, -1
    while time.time() - t0 < a.settle_max:
        time.sleep(a.poll)
        total, _ = tree_bytes(DATA)
        wal = wal_bytes()
        stable = stable + 1 if total == last else 0
        last = total
        elapsed = int(time.time() - t0)
        log("settle t+%5ds  total=%-12d staged_in_wal=%-10d stable=%d"
            % (elapsed, total, wal, stable))
        if stable >= a.stable_polls and elapsed >= a.min_seconds:
            return elapsed, True
    return int(time.time() - t0), False


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("corpus", help="path to the raw log file")
    ap.add_argument("--name", required=True, help="corpus name, also the stream name")
    ap.add_argument("--url", default="http://127.0.0.1:35080")
    ap.add_argument("--user", default="bench@logpress.local")
    ap.add_argument("--password", default="Benchmark#2026")
    ap.add_argument("--out", default=None)
    ap.add_argument("--poll", type=int, default=60, help="settle poll interval, seconds")
    ap.add_argument("--stable-polls", type=int, default=5,
                    help="consecutive unchanged polls required")
    ap.add_argument("--settle-max", type=int, default=5400)
    ap.add_argument("--min-seconds", type=int, default=900,
                    help="floor on settle time; must exceed the stock 600 s "
                         "ZO_MAX_FILE_RETENTION_TIME")
    ap.add_argument("--workers", type=int, default=6)
    ap.add_argument("--limit", type=int, default=0)
    ap.add_argument("--skip-logpress", action="store_true")
    ap.add_argument("--variant", default="",
                    help="'noindex' turns OpenObserve's inverted index and bloom "
                         "filters off, the way bench/signoz-baseline's variants "
                         "tune SigNoz. Empty means stock.")
    a = ap.parse_args()

    def log(m):
        print("[%s] %s" % (a.name, m), flush=True)

    result = {"corpus": a.name, "corpus_file": os.path.relpath(a.corpus, ROOT),
              "measured_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())}

    # --- a store with nothing in it, so fixed overhead is attributable -------
    env = ""
    if a.variant == "noindex":
        env = "OO_INVERTED_INDEX=false OO_BLOOM_FILTER=false "
    elif a.variant:
        sys.exit("unknown variant: %s" % a.variant)
    result["variant"] = a.variant or "stock"
    log("resetting the store (%s)" % result["variant"])
    subprocess.run("cd %s && %s./down.sh -v" % (HERE, env), shell=True,
                   capture_output=True, text=True, check=False)
    subprocess.run("cd %s && %s./up.sh" % (HERE, env), shell=True, check=True,
                   capture_output=True, text=True)
    time.sleep(5)
    empty, empty_files = tree_bytes(DATA)
    mmdb_empty, _ = tree_bytes(os.path.join(DATA, "mmdb"))
    log("empty store: %d bytes in %d files (%d of them the GeoLite2 asset)"
        % (empty, empty_files, mmdb_empty))
    result["openobserve"] = {"empty_store_bytes": empty,
                             "empty_store_files": empty_files}

    # --- load ---------------------------------------------------------------
    log("loading")
    cmd = ("python3 %s/load.py %s --stream %s --service %s --url %s --workers %d"
           % (HERE, a.corpus, a.name, a.name, a.url, a.workers))
    if a.limit:
        cmd += " --limit %d" % a.limit
    loaded = json.loads(sh(cmd).strip().splitlines()[-1])
    log("loaded %d records, %d raw bytes, %.0f rec/s"
        % (loaded["records"], loaded["raw_bytes"], loaded["records_per_sec"]))
    result["records"] = loaded["records"]
    result["raw_bytes"] = loaded["raw_bytes"]
    result["openobserve"]["ingest_seconds"] = loaded["seconds"]
    result["openobserve"]["ingest_records_per_sec"] = loaded["records_per_sec"]

    # --- settle -------------------------------------------------------------
    log("settling (WAL rolls at the stock 600 s, so this takes a while)")
    settle_s, ok = settle(a, log)
    result["openobserve"]["settle_seconds"] = settle_s
    result["openobserve"]["settled"] = ok
    if not ok:
        log("WARNING: did not settle within %d s; the number below is a floor"
            % a.settle_max)

    # --- count, so a partial load cannot masquerade as good compression -----
    rows = api(a, "/api/default/_search?type=logs", {
        "query": {"sql": "SELECT count(*) AS n FROM \"%s\"" % a.name,
                  "start_time": 1_600_000_000_000_000,
                  "end_time": 1_800_000_000_000_000, "from": 0, "size": 1}})
    stored_rows = int(rows["hits"][0]["n"])
    result["openobserve"]["rows_readable"] = stored_rows
    log("rows readable: %d of %d loaded" % (stored_rows, loaded["records"]))

    total, files = tree_bytes(DATA)
    mmdb, _ = tree_bytes(os.path.join(DATA, "mmdb"))
    by_dir, by_ext = breakdown(DATA)
    oo = result["openobserve"]
    oo.update({
        "data_dir_bytes": total,
        "data_dir_files": files,
        "geolite_mmdb_bytes": mmdb,
        "stored_bytes": total - mmdb,
        "corpus_attributable_bytes": total - empty,
        "bytes_by_dir": by_dir,
        "bytes_by_ext": by_ext,
        "bytes_per_record": round((total - mmdb) / loaded["records"], 2),
        "ratio_vs_raw": round(loaded["raw_bytes"] / (total - mmdb), 2),
    })
    log("openobserve stored %d bytes (%.2f bytes/record, %.2fx vs raw)"
        % (oo["stored_bytes"], oo["bytes_per_record"], oo["ratio_vs_raw"]))

    # --- logpress, same corpus, same machine, same session ------------------
    if not a.skip_logpress and not a.variant:
        lp_dir = os.path.join(ROOT, "bench", "out", "lp-oo-%s" % a.name)
        shutil.rmtree(lp_dir, ignore_errors=True)
        log("ingesting into logpress")
        t0 = time.time()
        out = sh("%s/target/release/logpress --data %s ingest-file %s --service %s"
                 % (ROOT, lp_dir, a.corpus, a.name))
        lp_secs = time.time() - t0
        lp_bytes, lp_files = tree_bytes(lp_dir)
        result["logpress"] = {
            "data_dir_bytes": lp_bytes,
            "data_dir_files": lp_files,
            "ingest_seconds": round(lp_secs, 2),
            "ingest_records_per_sec": round(loaded["records"] / lp_secs),
            "bytes_per_record": round(lp_bytes / loaded["records"], 2),
            "ratio_vs_raw": round(loaded["raw_bytes"] / lp_bytes, 2),
            "summary": out.strip().splitlines()[-1] if out.strip() else "",
        }
        log("logpress stored %d bytes (%.2f bytes/record, %.2fx vs raw)"
            % (lp_bytes, result["logpress"]["bytes_per_record"],
               result["logpress"]["ratio_vs_raw"]))
        result["delta"] = {
            "logpress_smaller_by": round(oo["stored_bytes"] / lp_bytes, 2),
            "bytes_saved": oo["stored_bytes"] - lp_bytes,
        }

    suffix = "-%s" % a.variant if a.variant else ""
    out_path = a.out or os.path.join(ROOT, "bench", "out",
                                     "openobserve-%s%s.json" % (a.name, suffix))
    os.makedirs(os.path.dirname(out_path), exist_ok=True)
    with open(out_path, "w") as f:
        json.dump(result, f, indent=2)
    log("wrote %s" % out_path)
    if stored_rows != loaded["records"]:
        sys.exit("row count mismatch: %d readable, %d loaded"
                 % (stored_rows, loaded["records"]))


if __name__ == "__main__":
    main()
