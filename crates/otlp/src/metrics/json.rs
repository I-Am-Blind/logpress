//! An OTLP/JSON metrics request, read into points.
//!
//! Shares the logs and traces readers' rules (64-bit integers as strings or
//! numbers, ids as hex, both camelCase and snake_case field names accepted)
//! plus one metrics-only rule: proto3 spells a non-finite double as the
//! strings "NaN", "Infinity" and "-Infinity".

use super::*;

/// `AggregationTemporality`, by value.
const TEMPORALITY_NAMES: [&str; 3] = [
    "AGGREGATION_TEMPORALITY_UNSPECIFIED",
    "AGGREGATION_TEMPORALITY_DELTA",
    "AGGREGATION_TEMPORALITY_CUMULATIVE",
];

/// Decode an `ExportMetricsServiceRequest` in OTLP/JSON form.
pub fn decode_json(body: &[u8]) -> Result<Export> {
    let v = parse_json_body(body)?;
    let mut groups = Vec::new();
    for rm in arr(&v, "resourceMetrics", "resource_metrics") {
        let (resource, service) = match get(rm, "resource", "resource") {
            Some(r) => json_resource_blob(arr(r, "attributes", "attributes")),
            // No `Resource` at all is the same as one with no attributes.
            None => json_resource_blob(&[]),
        };
        for sm in arr(rm, "scopeMetrics", "scope_metrics") {
            let scope = match get(sm, "scope", "scope") {
                Some(s) => scope_blob(Some((
                    str_of(get(s, "name", "name")).unwrap_or_default(),
                    str_of(get(s, "version", "version")).unwrap_or_default(),
                ))),
                None => Vec::new(),
            };
            let mut events = Vec::new();
            for m in arr(sm, "metrics", "metrics") {
                json_metric(m, &mut events);
            }
            groups.push(Group {
                resource: resource.clone(),
                service: service.clone(),
                scope,
                events: in_series_order(events),
            });
        }
    }
    Ok(Export { groups })
}

pub(super) fn json_metric(m: &J, out: &mut Vec<Record>) {
    let head = |kind: i64, temporality: i32, monotonic: bool| Header {
        name: str_of(get(m, "name", "name"))
            .unwrap_or_default()
            .to_string(),
        description: str_of(get(m, "description", "description"))
            .unwrap_or_default()
            .to_string(),
        unit: str_of(get(m, "unit", "unit"))
            .unwrap_or_default()
            .to_string(),
        metadata: json_key_values(arr(m, "metadata", "metadata")),
        kind,
        temporality,
        monotonic,
    };
    if let Some(g) = get(m, "gauge", "gauge") {
        let h = head(KIND_GAUGE, 0, false);
        for p in arr(g, "dataPoints", "data_points") {
            out.push(row(&h, json_number_point(p)));
        }
    } else if let Some(s) = get(m, "sum", "sum") {
        let h = head(
            KIND_SUM,
            json_temporality(s),
            get(s, "isMonotonic", "is_monotonic").and_then(|v| v.as_bool()) == Some(true),
        );
        for p in arr(s, "dataPoints", "data_points") {
            out.push(row(&h, json_number_point(p)));
        }
    } else if let Some(x) = get(m, "histogram", "histogram") {
        let h = head(KIND_HISTOGRAM, json_temporality(x), false);
        for p in arr(x, "dataPoints", "data_points") {
            out.push(row(&h, json_histogram_point(p)));
        }
    } else if let Some(x) = get(m, "exponentialHistogram", "exponential_histogram") {
        let h = head(KIND_EXPONENTIAL_HISTOGRAM, json_temporality(x), false);
        for p in arr(x, "dataPoints", "data_points") {
            out.push(row(&h, json_exponential_point(p)));
        }
    } else if let Some(s) = get(m, "summary", "summary") {
        let h = head(KIND_SUMMARY, 0, false);
        for p in arr(s, "dataPoints", "data_points") {
            out.push(row(&h, json_summary_point(p)));
        }
    }
}

pub(super) fn json_temporality(v: &J) -> i32 {
    enum_of(
        get(v, "aggregationTemporality", "aggregation_temporality"),
        &TEMPORALITY_NAMES,
    )
}

pub(super) fn json_common(p: &J) -> Point {
    Point {
        attributes: json_attributes(p),
        start: u64_of(get(p, "startTimeUnixNano", "start_time_unix_nano")),
        time: u64_of(get(p, "timeUnixNano", "time_unix_nano")),
        flags: u32_of(get(p, "flags", "flags")),
        exemplars: arr(p, "exemplars", "exemplars")
            .iter()
            .map(json_exemplar)
            .collect(),
        ..Default::default()
    }
}

pub(super) fn json_number_point(p: &J) -> Point {
    let value = if get(p, "asInt", "as_int").is_some() {
        Num::Int(i64_of(get(p, "asInt", "as_int")))
    } else {
        Num::Double(f64_of(get(p, "asDouble", "as_double")))
    };
    Point {
        value,
        ..json_common(p)
    }
}

pub(super) fn json_histogram_point(p: &J) -> Point {
    Point {
        value: Num::Count(u64_of(get(p, "count", "count"))),
        sum: opt_f64(p, "sum", "sum"),
        min: opt_f64(p, "min", "min"),
        max: opt_f64(p, "max", "max"),
        bounds: arr(p, "explicitBounds", "explicit_bounds")
            .iter()
            .map(|v| f64_of(Some(v)))
            .collect(),
        buckets: arr(p, "bucketCounts", "bucket_counts")
            .iter()
            .map(|v| u64_of(Some(v)))
            .collect(),
        ..json_common(p)
    }
}

pub(super) fn json_exponential_point(p: &J) -> Point {
    Point {
        value: Num::Count(u64_of(get(p, "count", "count"))),
        sum: opt_f64(p, "sum", "sum"),
        min: opt_f64(p, "min", "min"),
        max: opt_f64(p, "max", "max"),
        scale: Some(i64_of(get(p, "scale", "scale")) as i32),
        zero_count: Some(u64_of(get(p, "zeroCount", "zero_count"))),
        zero_threshold: f64_of(get(p, "zeroThreshold", "zero_threshold")),
        positive: get(p, "positive", "positive").map(json_buckets),
        negative: get(p, "negative", "negative").map(json_buckets),
        ..json_common(p)
    }
}

pub(super) fn json_summary_point(p: &J) -> Point {
    Point {
        value: Num::Count(u64_of(get(p, "count", "count"))),
        sum: Some(f64_of(get(p, "sum", "sum"))),
        quantiles: arr(p, "quantileValues", "quantile_values")
            .iter()
            .map(|q| {
                (
                    f64_of(get(q, "quantile", "quantile")),
                    f64_of(get(q, "value", "value")),
                )
            })
            .collect(),
        ..json_common(p)
    }
}

pub(super) fn json_buckets(v: &J) -> (i32, Vec<u64>) {
    (
        i64_of(get(v, "offset", "offset")) as i32,
        arr(v, "bucketCounts", "bucket_counts")
            .iter()
            .map(|c| u64_of(Some(c)))
            .collect(),
    )
}

pub(super) fn json_exemplar(v: &J) -> metrics_proto::Exemplar {
    let value = if get(v, "asInt", "as_int").is_some() {
        metrics_proto::exemplar::Value::AsInt(i64_of(get(v, "asInt", "as_int")))
    } else {
        metrics_proto::exemplar::Value::AsDouble(f64_of(get(v, "asDouble", "as_double")))
    };
    metrics_proto::Exemplar {
        filtered_attributes: json_key_values(arr(v, "filteredAttributes", "filtered_attributes")),
        time_unix_nano: u64_of(get(v, "timeUnixNano", "time_unix_nano")),
        span_id: hex_id::<8>(get(v, "spanId", "span_id"))
            .map(|b| b.to_vec())
            .unwrap_or_default(),
        trace_id: hex_id::<16>(get(v, "traceId", "trace_id"))
            .map(|b| b.to_vec())
            .unwrap_or_default(),
        value: Some(value),
    }
}

pub(super) fn json_attributes(v: &J) -> Vec<(String, AttrValue)> {
    arr(v, "attributes", "attributes")
        .iter()
        .filter_map(|kv| {
            let k = str_of(get(kv, "key", "key"))?.to_string();
            Some((k, json_attr(get(kv, "value", "value"))))
        })
        .collect()
}

pub(super) fn json_key_values(items: &[J]) -> Vec<KeyValue> {
    items
        .iter()
        .filter_map(|kv| {
            Some(KeyValue {
                key: str_of(get(kv, "key", "key"))?.to_string(),
                value: get(kv, "value", "value").map(crate::json_any_value),
                ..Default::default()
            })
        })
        .collect()
}

/// A `double` field, which proto3's JSON mapping permits as a number or as one
/// of the three strings a JSON number cannot express.
pub(super) fn f64_of(v: Option<&J>) -> f64 {
    match v {
        Some(J::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(J::String(s)) => match s.as_str() {
            "NaN" => f64::NAN,
            "Infinity" => f64::INFINITY,
            "-Infinity" => f64::NEG_INFINITY,
            other => other.parse().unwrap_or(0.0),
        },
        _ => 0.0,
    }
}

/// An optional `double`, where absence is what the OTLP field means and must
/// not be read back as zero.
pub(super) fn opt_f64(v: &J, camel: &str, snake: &str) -> Option<f64> {
    get(v, camel, snake).map(|x| f64_of(Some(x)))
}
