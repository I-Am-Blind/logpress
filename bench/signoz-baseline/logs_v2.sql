-- SigNoz log storage schema, for use as a storage-footprint baseline.
--
-- Transcribed from signoz-otel-collector,
-- cmd/signozschemamigrator/schema_migrator/v2_squashed_logs_migration.go
-- (migrations 7 and 9). check_schema.py re-parses that Go source and fails if
-- this file has drifted from it, so the baseline cannot quietly stop being
-- SigNoz's schema.
--
-- Two deliberate, storage-neutral deviations, both because this is a
-- single-node measurement rather than a cluster:
--   1. MergeTree / ReplacingMergeTree instead of the Replicated* variants, and
--      no ON CLUSTER or Distributed wrapper. Replication changes how many
--      copies exist, not how many bytes one node stores.
--   2. TTL omitted. It governs retention, not the compressed size of live
--      data, and with a fixed dataset it would only risk deleting rows
--      mid-measurement.
-- Column types, CODECs, skip indexes, ORDER BY, PARTITION BY and
-- index_granularity -- everything that determines size -- are unchanged.

CREATE DATABASE IF NOT EXISTS signoz_logs;

DROP TABLE IF EXISTS signoz_logs.logs_v2;
CREATE TABLE signoz_logs.logs_v2
(
    ts_bucket_start UInt64 CODEC(DoubleDelta, LZ4),
    resource_fingerprint String CODEC(ZSTD(1)),
    timestamp UInt64 CODEC(DoubleDelta, LZ4),
    observed_timestamp UInt64 CODEC(DoubleDelta, LZ4),
    id String CODEC(ZSTD(1)),
    trace_id String CODEC(ZSTD(1)),
    span_id String CODEC(ZSTD(1)),
    trace_flags UInt32,
    severity_text LowCardinality(String) CODEC(ZSTD(1)),
    severity_number UInt8,
    body String CODEC(ZSTD(2)),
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
    INDEX body_index_v2_token lower(body) TYPE tokenbf_v1(10000, 2, 0) GRANULARITY 1,
    INDEX body_index_v2_ngram lower(body) TYPE ngrambf_v1(4, 15000, 3, 0) GRANULARITY 1,
    INDEX scope_name_idx scope_name TYPE tokenbf_v1(10240, 3, 0) GRANULARITY 4,
    INDEX attributes_string_idx_key mapKeys(attributes_string) TYPE tokenbf_v1(1024, 2, 0) GRANULARITY 1,
    INDEX attributes_string_idx_val mapValues(attributes_string) TYPE ngrambf_v1(4, 5000, 2, 0) GRANULARITY 1,
    INDEX attributes_number_idx_key mapKeys(attributes_number) TYPE tokenbf_v1(1024, 2, 0) GRANULARITY 1,
    INDEX attributes_number_idx_val mapValues(attributes_number) TYPE bloom_filter GRANULARITY 1,
    INDEX attributes_bool_idx_key mapKeys(attributes_bool) TYPE tokenbf_v1(1024, 2, 0) GRANULARITY 1
)
ENGINE = MergeTree
PARTITION BY (toDate(timestamp / 1000000000), _retention_days, _retention_days_cold)
ORDER BY (ts_bucket_start, resource_fingerprint, severity_text, timestamp, id)
SETTINGS index_granularity = 8192, ttl_only_drop_parts = 1;

DROP TABLE IF EXISTS signoz_logs.logs_v2_resource;
CREATE TABLE signoz_logs.logs_v2_resource
(
    labels String CODEC(ZSTD(5)),
    fingerprint String CODEC(ZSTD(1)),
    seen_at_ts_bucket_start Int64 CODEC(Delta(8), ZSTD(1)),
    _retention_days UInt16 DEFAULT 15,
    _retention_days_cold UInt16 DEFAULT 0,
    INDEX idx_labels lower(labels) TYPE ngrambf_v1(4, 1024, 3, 0) GRANULARITY 1,
    INDEX idx_labels_v1 labels TYPE ngrambf_v1(4, 1024, 3, 0) GRANULARITY 1
)
ENGINE = ReplacingMergeTree
PARTITION BY (toDate(seen_at_ts_bucket_start), _retention_days, _retention_days_cold)
ORDER BY (labels, fingerprint, seen_at_ts_bucket_start)
SETTINGS index_granularity = 8192, ttl_only_drop_parts = 1;
