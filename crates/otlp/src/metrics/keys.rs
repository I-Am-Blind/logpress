//! The reserved attribute names a metric row is written with, and the
//! numbering of the five instruments.

/// Prefix reserved for the fields the event model has no place for. Shared with
/// [`crate::spans`], which reserves `logpress.span.` under the same rule.
pub const RESERVED_PREFIX: &str = "logpress.metric.";

/// Which of OTLP's five instruments this point came from, and the marker
/// that says a row is a metric point at all.
///
/// Numbered 1..=5 instead of by the `Metric.data` field numbers (5, 7, 9,
/// 10, 11), which would put four unused values in an otherwise one-byte
/// column.
pub const K_KIND: &str = "logpress.metric.kind";
/// `AggregationTemporality`, when it is not `UNSPECIFIED`.
pub(super) const K_TEMPORALITY: &str = "logpress.metric.temporality";
/// `Sum.is_monotonic`, when it is true.
pub(super) const K_MONOTONIC: &str = "logpress.metric.monotonic";
/// `Metric.unit`, when it is not empty.
pub(super) const K_UNIT: &str = "logpress.metric.unit";
/// `Metric.description`, when it is not empty.
pub(super) const K_DESCRIPTION: &str = "logpress.metric.description";
/// `Metric.metadata`, as an opaque `AnyValue` holding a kvlist.
pub(super) const K_METADATA: &str = "logpress.metric.metadata";
/// `start_time_unix_nano`, when it is not zero.
pub(super) const K_START: &str = "logpress.metric.start";
/// `sum`, when the point has one. Optional on a histogram, always present on a
/// summary, and the absence is what the OTLP field means.
pub(super) const K_SUM: &str = "logpress.metric.sum";
/// `min` and `max`, when the point has them.
pub(super) const K_MIN: &str = "logpress.metric.min";
pub(super) const K_MAX: &str = "logpress.metric.max";
/// `explicit_bounds`, comma separated. Constant for the life of a series, so
/// it costs one constant column instead of a copy per row.
pub(super) const K_BOUNDS: &str = "logpress.metric.bounds";
/// `bucket_counts`, comma separated.
pub(super) const K_BUCKETS: &str = "logpress.metric.buckets";
/// `ExponentialHistogramDataPoint::scale`.
pub(super) const K_SCALE: &str = "logpress.metric.scale";
/// `zero_count`, and `zero_threshold` when it is not zero.
pub(super) const K_ZERO_COUNT: &str = "logpress.metric.zero_count";
pub(super) const K_ZERO_THRESHOLD: &str = "logpress.metric.zero_threshold";
/// The positive and negative bucket runs, as `offset:c1,c2,...`.
pub(super) const K_POSITIVE: &str = "logpress.metric.positive";
pub(super) const K_NEGATIVE: &str = "logpress.metric.negative";
/// `quantile_values`, as `quantile=value,...`.
pub(super) const K_QUANTILES: &str = "logpress.metric.quantiles";
/// `DataPointFlags`, when they are not zero.
pub(super) const K_FLAGS: &str = "logpress.metric.flags";
/// Present, and true, when a gauge or sum point carried `as_double`.
///
/// A separate field instead of a mark on the number: spelling an integral
/// double as `41231.0` would put the column on the decimal encoding, which
/// has no delta form. Present only when true, so an integer point pays
/// nothing.
pub(super) const K_DOUBLE: &str = "logpress.metric.double";

/// The point's exemplars, each length-prefixed and concatenated.
///
/// Opaque bytes: an `Exemplar` is not an `AnyValue`, so there is no lossless
/// place for one in the event model. The first exemplar's trace and span
/// ids are also lifted into the record's own id fields, so a trace-id query
/// finds the metric point beside the log lines and spans of the request.
/// The bytes remain the source of truth on export.
pub(super) const K_EXEMPLARS: &str = "logpress.metric.exemplars";

pub(super) const KIND_GAUGE: i64 = 1;
pub(super) const KIND_SUM: i64 = 2;
pub(super) const KIND_HISTOGRAM: i64 = 3;
pub(super) const KIND_EXPONENTIAL_HISTOGRAM: i64 = 4;
pub(super) const KIND_SUMMARY: i64 = 5;

/// OTel severity for INFO. A metric has no severity; using this keeps
/// severity filtering consistent across all three signals.
pub(super) const INFO: i32 = 9;
