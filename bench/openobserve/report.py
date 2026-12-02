#!/usr/bin/env python3
"""Turn the raw runs into bench/results/openobserve-real-corpus.json.

Reads the stock run written by measure_all.py, and the noindex run if it
exists, and emits one result file in the shape the other files in
bench/results/ use.

Aggregates are sums over corpora, never averages of ratios: a mean of
per-corpus ratios weights a 32 MB corpus the same as a 2.5 GB one and is not a
fact about anything.

    python3 report.py ../out/oo-loghub-stock.json [../out/oo-loghub-noindex.json]
"""
import json
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
sys.path.insert(0, os.path.join(ROOT, "bench", "common"))
import stamp  # noqa: E402

ORDER = ["openstack", "hadoop", "hdfs", "spark", "thunderbird"]


def main():
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    stock = json.load(open(sys.argv[1]))
    noindex = json.load(open(sys.argv[2])) if len(sys.argv) > 2 else None

    datasets = []
    names = [n for n in ORDER if n in stock["corpora"]]
    names += [n for n in stock["corpora"] if n not in names]
    for name in names:
        c = stock["corpora"][name]
        oo, lp = c["openobserve"], c.get("logpress")
        d = {
            "name": name,
            "records": c["records"],
            "raw_bytes": c["raw_bytes"],
            "openobserve_bytes": oo["stream_bytes"],
            "openobserve_ratio_vs_raw": oo["ratio_vs_raw"],
            "openobserve_bytes_per_record": oo["bytes_per_record"],
            "openobserve_rows_readable": oo["rows_readable"],
        }
        by_ext = oo.get("stream_bytes_by_ext")
        if by_ext:
            # Parquet is the data, `.ttv` is the tantivy inverted index, and
            # the rest is the stream's metadata; the three sum to its bytes.
            parquet = by_ext.get(".parquet", 0)
            index = by_ext.get(".ttv", 0)
            d["openobserve_breakdown"] = {
                "parquet_bytes": parquet,
                "inverted_index_bytes": index,
                "metadata_bytes": oo["stream_bytes"] - parquet - index,
                "index_share_pct": round(100 * index / oo["stream_bytes"], 1),
                "bytes_by_ext": by_ext,
                "bytes_by_dir": oo.get("stream_bytes_by_dir"),
            }
        if lp:
            d.update({
                "logpress_bytes": lp["data_dir_bytes"],
                "logpress_ratio_vs_raw": lp["ratio_vs_raw"],
                "logpress_bytes_per_record": lp["bytes_per_record"],
                "logpress_smaller_by": c["logpress_smaller_by"],
            })
        if noindex and name in noindex["corpora"]:
            nb = noindex["corpora"][name]["openobserve"]["stream_bytes"]
            d["openobserve_noindex_bytes"] = nb
            d["openobserve_noindex_ratio_vs_raw"] = \
                noindex["corpora"][name]["openobserve"]["ratio_vs_raw"]
            if lp:
                d["logpress_smaller_by_vs_noindex"] = \
                    round(nb / lp["data_dir_bytes"], 2)
        datasets.append(d)

    raw = sum(d["raw_bytes"] for d in datasets)
    recs = sum(d["records"] for d in datasets)
    oob = sum(d["openobserve_bytes"] for d in datasets)
    lpb = sum(d.get("logpress_bytes", 0) for d in datasets)
    agg = {
        "corpora": len(datasets),
        "records": recs,
        "raw_bytes": raw,
        "openobserve_bytes": oob,
        "openobserve_ratio_vs_raw": round(raw / oob, 2),
        "openobserve_bytes_per_record": round(oob / recs, 2),
    }
    if lpb:
        agg.update({
            "logpress_bytes": lpb,
            "logpress_ratio_vs_raw": round(raw / lpb, 2),
            "logpress_bytes_per_record": round(lpb / recs, 2),
            "logpress_smaller_by": round(oob / lpb, 2),
            "bytes_saved": oob - lpb,
        })
    if all("openobserve_breakdown" in d for d in datasets):
        pq = sum(d["openobserve_breakdown"]["parquet_bytes"] for d in datasets)
        ix = sum(d["openobserve_breakdown"]["inverted_index_bytes"] for d in datasets)
        agg.update({
            "openobserve_parquet_bytes": pq,
            "openobserve_inverted_index_bytes": ix,
            "openobserve_index_share_pct": round(100 * ix / oob, 1),
        })
        if lpb:
            agg["logpress_smaller_by_vs_parquet_only"] = round(pq / lpb, 2)
    if noindex:
        nib = sum(d.get("openobserve_noindex_bytes", 0) for d in datasets)
        if nib:
            agg["openobserve_noindex_bytes"] = nib
            agg["openobserve_noindex_ratio_vs_raw"] = round(raw / nib, 2)
            if lpb:
                agg["logpress_smaller_by_vs_noindex"] = round(nib / lpb, 2)

    tot = stock["openobserve_total"]
    out = {
        "note": "Five Loghub-2.0 corpora, real production logs, the same records "
                "to both stores. Measured on one Azure Standard_E8pds_v5 "
                "(8 vCPU, 64 GB, local NVMe, aarch64) so neither store gets a "
                "different machine.",
        "source": "https://zenodo.org/records/8275861",
        "measured_utc": stock["measured_utc"],
        "openobserve_version": "v0.92.2",
        "openobserve_image_digest":
            "sha256:88fb692ac791d3eaff69653a4a4686f1c7eceb9e105491d58d29ac2739560b3b",
        "basis": "Bytes are every regular file under each store's own data "
                 "directory. For OpenObserve, per-stream attribution from the "
                 "directory tree; the shared metastore and the GeoLite2 asset "
                 "are reported separately rather than charged to a corpus.",
        "datasets": datasets,
        "aggregate": agg,
        "openobserve_overheads": {
            "data_dir_bytes": tot["data_dir_bytes"],
            "empty_store_bytes": tot["empty_store_bytes"],
            "geolite_mmdb_bytes": tot["geolite_mmdb_bytes"],
            "shared_bytes": tot["shared_bytes"],
            "ambiguous_bytes": tot["ambiguous_bytes"],
            "attribution_closes": tot["attribution_closes"],
            "staged_in_wal_bytes": stock.get("staged_in_wal_bytes"),
            "settled": stock["settled"],
            "settle_seconds": stock["settle_seconds"],
        },
    }
    # The day and the logpress build of the run, as measure_all.py recorded
    # them on the machine that ran it.
    for key in ("date", "binary", "host"):
        if stock.get(key):
            out[key] = stock[key]
    path = os.path.join(ROOT, "bench", "results", "openobserve-real-corpus.json")
    stamp.write(path, out, indent=2)
    print(json.dumps(out["aggregate"], indent=2))
    print("wrote %s" % path, file=sys.stderr)


if __name__ == "__main__":
    main()
