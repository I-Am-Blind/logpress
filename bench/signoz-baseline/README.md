# SigNoz storage baseline

This is the *comparison baseline* for the logpress platform. It was originally built to
pitch changes at SigNoz; that phase is archived on the `archive/signoz-pitch` branch,
along with the twelve schema variants it used. What remains here is what the product
is measured against.

Measures what SigNoz actually stores, and what realistic changes to SigNoz's
own code would buy, on real ClickHouse 25.5.6 (the version SigNoz pins).

## Why it is trustworthy

`logs_v2.sql` is transcribed from SigNoz's authoritative migration
(`signoz-otel-collector`, `cmd/signozschemamigrator/schema_migrator/v2_squashed_logs_migration.go`).
`check_schema.py` re-parses that Go source and fails if any column, CODEC, skip
index, expression or granularity has drifted — so the baseline cannot quietly
stop being SigNoz's schema.

Two deliberate, storage-neutral deviations, both because this is a single node:
plain `MergeTree` rather than `Replicated*`/`Distributed`, and no TTL.
Replication changes how many copies exist, not the bytes one node stores; TTL
governs retention, not the size of live data.

## Running it

```bash
docker run -d --name lp-ch -p 18123:8123 clickhouse/clickhouse-server:25.5.6
python3 check_schema.py <path-to-v2_squashed_logs_migration.go> logs_v2.sql
./apply_schema.sh
python3 ../gen_synthetic.py -n 3000000 -o ../data/syn3m.log --seed 4242
cargo run --release -p logpress-codec --example emit_rows -- \
  ../data/syn3m.log ../out/rows3m.jsonl ../out/tpl3m.jsonl synthetic
cat ../out/rows3m.jsonl | docker exec -i lp-ch clickhouse-client \
  --query "INSERT INTO signoz_logs.staging FORMAT JSONEachRow"
python3 variants_run.py
```

Every variant is built from one staging table, so differences are attributable
to the schema change and not to a different load.

## What each variant changes

`variants_run.py` defines these inline and creates them directly; the older hand-written
`variants*.sql` files live on `archive/signoz-pitch`.

| variant | change |
|---|---|
| `v0_stock` | stock SigNoz `logs_v2` — the baseline |
| `v1_idbin` | per-row ULID as `FixedString(16)` instead of 26-char base32 |
| `v2_gran4` | body skip indexes at `GRANULARITY 4` instead of `1` |
| `v3_zstd9` | body `CODEC(ZSTD(9))` instead of `ZSTD(2)` |
| `v4_tplsort` | `template_id` added to `ORDER BY`; body untouched |
| `v5_tplbody` | `template_id` in `ORDER BY`; body replaced by `vars Array(String)` |
| `v8_safe_only` | `v2` + `v3`, sort key untouched |
| `v9_tplcol` | `template_id` carried as a column but *not* in the sort key |
| `v10_noid` | per-row ULID removed entirely (upper bound on that change) |
| `v11_best` | `v10` + `v2` + `v3` |
