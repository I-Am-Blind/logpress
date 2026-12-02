#!/usr/bin/env python3
"""Fail if logs_v2.sql has drifted from SigNoz's authoritative migration.

The whole SigNoz comparison rests on the baseline really being SigNoz's
schema. Rather than trust a transcription, this re-parses the Go migration
source and asserts that every column (with its CODEC) and every skip index
(with its expression, type and granularity) appears in our DDL.

Usage: check_schema.py <path-to-v2_squashed_logs_migration.go> <logs_v2.sql>
Downloads the Go source if given a URL instead of a path.
"""
import re
import sys
import urllib.request

GO_TYPES = {
    "ColumnTypeUInt64": "UInt64",
    "ColumnTypeUInt32": "UInt32",
    "ColumnTypeUInt16": "UInt16",
    "ColumnTypeUInt8": "UInt8",
    "ColumnTypeInt64": "Int64",
    "ColumnTypeString": "String",
    "ColumnTypeFloat64": "Float64",
    "ColumnTypeBool": "Bool",
}


def go_type(raw):
    raw = raw.strip()
    if raw in GO_TYPES:
        return GO_TYPES[raw]
    m = re.match(r"LowCardinalityColumnType\{(\w+)\}", raw)
    if m:
        return "LowCardinality(%s)" % GO_TYPES[m.group(1)]
    m = re.match(r"MapColumnType\{(.+?), *(\w+)\}$", raw)
    if m:
        return "Map(%s, %s)" % (go_type(m.group(1)), GO_TYPES[m.group(2)])
    return raw


def parse_go(src, table):
    """Columns and indexes of the first CreateTableOperation for `table`."""
    i = src.index('Table:    "%s"' % table)
    block = src[i:i + 8000]
    # Line-oriented on purpose: the Go type expressions nest braces, so a
    # non-greedy regex for the type happily stops at the first inner "},".
    cols = []
    for line in block.split("\n"):
        line = line.strip()
        m = re.match(r'\{Name: "(\w+)", Type: (.*)\},$', line)
        if not m:
            continue
        name, rest = m.group(1), m.group(2)
        codec = None
        cm = re.search(r', Codec: "([^"]*)"', rest)
        if cm:
            codec = cm.group(1)
            rest = rest[:cm.start()]
        rest = re.sub(r', Default: "[^"]*"$', "", rest)
        cols.append((name, go_type(rest), codec))
    idxs = re.findall(
        r'\{Name: "(\w+)", Expression: "([^"]+)", Type: "([^"]+)", Granularity: (\d+)\}', block
    )
    return cols, idxs


def main():
    go_src, sql_path = sys.argv[1], sys.argv[2]
    if go_src.startswith("http"):
        src = urllib.request.urlopen(go_src, timeout=60).read().decode()
    else:
        src = open(go_src, encoding="utf-8").read()
    sql = open(sql_path, encoding="utf-8").read()
    # Compare ignoring whitespace runs.
    flat = re.sub(r"\s+", " ", sql)

    problems = []
    for table in ("logs_v2", "logs_v2_resource"):
        cols, idxs = parse_go(src, table)
        if not cols:
            problems.append("%s: no columns parsed from Go source" % table)
        for name, typ, codec in cols:
            want = "%s %s" % (name, typ)
            if codec:
                want += " CODEC(%s)" % codec
            if want not in flat:
                problems.append("%s: missing or changed column -> %s" % (table, want))
        for name, expr, typ, gran in idxs:
            want = "INDEX %s %s TYPE %s GRANULARITY %s" % (name, expr, typ, gran)
            if want not in flat:
                problems.append("%s: missing or changed index -> %s" % (table, want))

    if problems:
        print("SCHEMA DRIFT -- the baseline is no longer SigNoz's schema:")
        for p in problems:
            print("  " + p)
        sys.exit(1)
    print("schema matches SigNoz migration (%d checks)" % (
        sum(len(parse_go(src, t)[0]) + len(parse_go(src, t)[1])
            for t in ("logs_v2", "logs_v2_resource"))))


if __name__ == "__main__":
    main()
