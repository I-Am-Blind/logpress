#!/usr/bin/env python3
"""Build and measure every schema change that could realistically land in
SigNoz today, from one staging table so the comparison is exact.

Each variant changes ONE thing relative to stock logs_v2 (except the two
combined ones), so the delta is attributable rather than a bundle.
"""
import subprocess
import sys

CH = "http://localhost:18123"

BASE_COLS = """
    ts_bucket_start UInt64 CODEC(DoubleDelta, LZ4),
    resource_fingerprint String CODEC(ZSTD(1)),
    timestamp UInt64 CODEC(DoubleDelta, LZ4),
    observed_timestamp UInt64 CODEC(DoubleDelta, LZ4),
    {ID_COL},
    trace_id String CODEC(ZSTD(1)),
    span_id String CODEC(ZSTD(1)),
    trace_flags UInt32,
    severity_text LowCardinality(String) CODEC(ZSTD(1)),
    severity_number UInt8,
    {BODY_COL}{TPL_COL},
    attributes_string Map(LowCardinality(String), String) CODEC(ZSTD(1)),
    attributes_number Map(LowCardinality(String), Float64) CODEC(ZSTD(1)),
    attributes_bool Map(LowCardinality(String), Bool) CODEC(ZSTD(1)),
    resources_string Map(LowCardinality(String), String) CODEC(ZSTD(1)),
    scope_name String CODEC(ZSTD(1)),
    scope_version String CODEC(ZSTD(1)),
    scope_string Map(LowCardinality(String), String) CODEC(ZSTD(1)),
    _retention_days UInt16 DEFAULT 15,
    _retention_days_cold UInt16 DEFAULT 0,
    INDEX id_minmax id TYPE minmax GRANULARITY 1,
    INDEX severity_number_idx severity_number TYPE set(25) GRANULARITY 4,
    INDEX severity_text_idx severity_text TYPE set(25) GRANULARITY 4,
    INDEX trace_flags_idx trace_flags TYPE bloom_filter GRANULARITY 4,
    {BODY_IDX}
    INDEX scope_name_idx scope_name TYPE tokenbf_v1(10240, 3, 0) GRANULARITY 4,
    INDEX attributes_string_idx_key mapKeys(attributes_string) TYPE tokenbf_v1(1024, 2, 0) GRANULARITY 1,
    INDEX attributes_string_idx_val mapValues(attributes_string) TYPE ngrambf_v1(4, 5000, 2, 0) GRANULARITY 1,
    INDEX attributes_number_idx_key mapKeys(attributes_number) TYPE tokenbf_v1(1024, 2, 0) GRANULARITY 1,
    INDEX attributes_number_idx_val mapValues(attributes_number) TYPE bloom_filter GRANULARITY 1,
    INDEX attributes_bool_idx_key mapKeys(attributes_bool) TYPE tokenbf_v1(1024, 2, 0) GRANULARITY 1
"""

ID_STR = "id String CODEC(ZSTD(1))"
ID_BIN = "id FixedString(16) CODEC(ZSTD(1))"
BODY_STD = "body String CODEC(ZSTD(2))"
BODY_Z9 = "body String CODEC(ZSTD(9))"
BODY_VARS = "vars Array(String) CODEC(ZSTD(1))"

def body_idx(expr, gran):
    return (f"INDEX body_index_v2_token lower({expr}) TYPE tokenbf_v1(10000, 2, 0) GRANULARITY {gran},\n"
            f"    INDEX body_index_v2_ngram lower({expr}) TYPE ngrambf_v1(4, 15000, 3, 0) GRANULARITY {gran},")

ORDER_STOCK = "(ts_bucket_start, resource_fingerprint, severity_text, timestamp, id)"
ORDER_TPL = "(ts_bucket_start, resource_fingerprint, severity_text, template_id, timestamp, id)"

VARIANTS = [
    # name, what changed, id col, body col, template col, body index, order by, select id expr,
    # select body expr
    ("v0_stock", "stock SigNoz logs_v2 (baseline)",
     ID_STR, BODY_STD, "", body_idx("body", 1), ORDER_STOCK, "id", "body"),
    ("v1_idbin", "id stored as FixedString(16) instead of 26-char base32",
     ID_BIN, BODY_STD, "", body_idx("body", 1), ORDER_STOCK, "unhex(id_hex)", "body"),
    ("v2_gran4", "body skip indexes at GRANULARITY 4 instead of 1",
     ID_STR, BODY_STD, "", body_idx("body", 4), ORDER_STOCK, "id", "body"),
    ("v3_zstd9", "body CODEC(ZSTD(9)) instead of ZSTD(2)",
     ID_STR, BODY_Z9, "", body_idx("body", 1), ORDER_STOCK, "id", "body"),
    ("v4_tplsort", "template_id added to ORDER BY; body untouched",
     ID_STR, BODY_STD, ",\n    template_id UInt32 CODEC(ZSTD(1))", body_idx("body", 1), ORDER_TPL, "id", "body"),
    ("v5_tplbody", "template_id in ORDER BY; body replaced by vars array",
     ID_STR, BODY_VARS, ",\n    template_id UInt32 CODEC(ZSTD(1))",
     body_idx("arrayStringConcat(vars, ' ')", 1), ORDER_TPL, "id", "vars"),
    ("v6_safe_combo", "id binary + template_id sort + ZSTD(9) + granularity 4; body untouched",
     ID_BIN, BODY_Z9, ",\n    template_id UInt32 CODEC(ZSTD(1))", body_idx("body", 4), ORDER_TPL,
     "unhex(id_hex)", "body"),
    ("v8_safe_only", "GRANULARITY 4 + ZSTD(9) body; sort key untouched",
     ID_STR, BODY_Z9, "", body_idx("body", 4), ORDER_STOCK, "id", "body"),
    ("v9_tplcol", "template_id carried as a column but NOT in the sort key",
     ID_STR, BODY_STD, ",\n    template_id UInt32 CODEC(ZSTD(1))", body_idx("body", 1), ORDER_STOCK,
     "id", "body"),
    ("v10_noid", "per-row ULID removed entirely (upper bound on that change)",
     "id String CODEC(ZSTD(1))", BODY_STD, "", body_idx("body", 1),
     "(ts_bucket_start, resource_fingerprint, severity_text, timestamp)", "''", "body"),
    ("v11_best", "no ULID + GRANULARITY 4 + ZSTD(9); everything else stock",
     "id String CODEC(ZSTD(1))", BODY_Z9, "", body_idx("body", 4),
     "(ts_bucket_start, resource_fingerprint, severity_text, timestamp)", "''", "body"),
    ("v7_full_combo", "all of the above plus body replaced by vars array",
     ID_BIN, BODY_VARS, ",\n    template_id UInt32 CODEC(ZSTD(1))",
     body_idx("arrayStringConcat(vars, ' ')", 4), ORDER_TPL, "unhex(id_hex)", "vars"),
]


def q(sql, timeout=3000):
    r = subprocess.run(["curl", "-sS", "--max-time", str(timeout), CH + "/", "--data-binary", sql],
                       capture_output=True, text=True, check=False)
    if r.returncode != 0 or "Exception" in r.stdout:
        print("QUERY FAILED:\n%s\n%s" % (sql[:300], r.stdout[:600]))
        sys.exit(1)
    return r.stdout


def main():
    only = sys.argv[1:] or None
    for (name, desc, idcol, bodycol, tplcol, bidx, order, idsel, bodysel) in VARIANTS:
        if only and name not in only:
            continue
        print("building %-16s %s" % (name, desc), flush=True)
        cols = BASE_COLS.format(ID_COL=idcol, BODY_COL=bodycol, TPL_COL=tplcol, BODY_IDX=bidx)
        q("DROP TABLE IF EXISTS signoz_logs.%s" % name)
        q("""CREATE TABLE signoz_logs.%s (%s)
             ENGINE = MergeTree
             PARTITION BY (toDate(timestamp / 1000000000), _retention_days, _retention_days_cold)
             ORDER BY %s
             SETTINGS index_granularity = 8192, ttl_only_drop_parts = 1""" % (name, cols, order))
        bodyname = "vars" if bodycol is BODY_VARS else "body"
        tplname = ", template_id" if tplcol else ""
        tplsel = ", template_id" if tplcol else ""
        q("""INSERT INTO signoz_logs.%s
             (ts_bucket_start, resource_fingerprint, timestamp, observed_timestamp, id,
              severity_text, severity_number, %s%s, resources_string)
             SELECT ts_bucket_start, resource_fingerprint, timestamp, observed_timestamp, %s,
                    severity_text, severity_number, %s%s,
                    map('service.name', 'synthetic')
             FROM signoz_logs.staging""" % (name, bodyname, tplname, idsel, bodysel, tplsel))
        q("OPTIMIZE TABLE signoz_logs.%s FINAL" % name)
    print("\ndone")


if __name__ == "__main__":
    main()
