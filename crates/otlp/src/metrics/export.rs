//! Stored rows back into an OTLP metrics request.

use super::*;

/// The metrics form of a decoded export, and the inverse of [`from_request`]:
/// `from_request(to_metrics_request(&e))` is `e`.
///
/// One thing does not survive, the same case [`crate::spans`] has: a
/// producer's own attribute whose key begins with [`RESERVED_PREFIX`] and
/// arrives before any other attribute is read as one of this module's and
/// dropped on export.
#[allow(dead_code)]
pub fn to_metrics_request(export: &Export) -> ExportMetricsServiceRequest {
    let resource_metrics = export
        .groups
        .iter()
        .map(|g| metrics_proto::ResourceMetrics {
            resource: Some(Resource {
                attributes: crate::blob_attributes(&g.resource),
                ..Default::default()
            }),
            scope_metrics: vec![metrics_proto::ScopeMetrics {
                scope: crate::blob_scope(&g.scope),
                metrics: rebuild_metrics(g),
                ..Default::default()
            }],
            ..Default::default()
        })
        .collect();
    ExportMetricsServiceRequest { resource_metrics }
}

/// True when this row is a metric point, not a log line or a span.
pub fn is_metric(ev: &Event) -> bool {
    ev.attributes.iter().any(|(k, _)| k == K_KIND)
}

/// A stored metric row's series name and its value as a number.
///
/// The body is `"<name> <value>"` and nothing else. Returns `None` if the
/// row is not a metric, its body is not text, or the value will not parse.
pub fn name_and_value(ev: &Event) -> Option<(&str, f64)> {
    if !is_metric(ev) {
        return None;
    }
    let Body::Text(body) = &ev.body else {
        return None;
    };
    let (name, value) = body.rsplit_once(' ')?;
    let n = parse_double(value);
    n.is_finite().then_some((name, n))
}

/// One row, read back into the header it belongs to and the point it carries.
pub(super) struct Read {
    pub(super) head: Header,
    pub(super) point: Point,
}

pub(super) fn rebuild_metrics(g: &Group) -> Vec<metrics_proto::Metric> {
    let mut order: Vec<(u64, metrics_proto::Metric)> = Vec::new();
    for rec in &g.events {
        let Some(r) = read_row(&rec.event) else {
            continue;
        };
        let key = header_key(&r.head);
        let i = match order.iter().position(|(k, _)| *k == key) {
            Some(i) => i,
            None => {
                order.push((key, new_metric(&r.head)));
                order.len() - 1
            }
        };
        append_point(&mut order[i].1, r.point);
    }
    order.into_iter().map(|(_, m)| m).collect()
}

pub(super) fn header_key(h: &Header) -> u64 {
    let mut k = fnv1a64(h.name.as_bytes());
    k = mix(k, h.kind as u64);
    k = mix(k, h.temporality as u64);
    k = mix(k, u64::from(h.monotonic));
    k = mix(k, fnv1a64(h.unit.as_bytes()));
    k = mix(k, fnv1a64(h.description.as_bytes()));
    for kv in &h.metadata {
        k = mix(k, fnv1a64(kv.key.as_bytes()));
    }
    k
}

pub(super) fn new_metric(h: &Header) -> metrics_proto::Metric {
    let data = match h.kind {
        KIND_GAUGE => metrics_proto::metric::Data::Gauge(metrics_proto::Gauge::default()),
        KIND_SUM => metrics_proto::metric::Data::Sum(metrics_proto::Sum {
            aggregation_temporality: h.temporality,
            is_monotonic: h.monotonic,
            ..Default::default()
        }),
        KIND_HISTOGRAM => metrics_proto::metric::Data::Histogram(metrics_proto::Histogram {
            aggregation_temporality: h.temporality,
            ..Default::default()
        }),
        KIND_EXPONENTIAL_HISTOGRAM => {
            metrics_proto::metric::Data::ExponentialHistogram(metrics_proto::ExponentialHistogram {
                aggregation_temporality: h.temporality,
                ..Default::default()
            })
        }
        _ => metrics_proto::metric::Data::Summary(metrics_proto::Summary::default()),
    };
    metrics_proto::Metric {
        name: h.name.clone(),
        description: h.description.clone(),
        unit: h.unit.clone(),
        metadata: h.metadata.clone(),
        data: Some(data),
    }
}

/// The instrument was chosen by [`new_metric`] from the same header, so the
/// point follows the variant already there instead of deciding again from
/// `kind`.
pub(super) fn append_point(m: &mut metrics_proto::Metric, p: Point) {
    match &mut m.data {
        Some(metrics_proto::metric::Data::Gauge(g)) => g.data_points.push(number_out(p)),
        Some(metrics_proto::metric::Data::Sum(s)) => s.data_points.push(number_out(p)),
        Some(metrics_proto::metric::Data::Histogram(x)) => x.data_points.push(histogram_out(p)),
        Some(metrics_proto::metric::Data::ExponentialHistogram(x)) => {
            x.data_points.push(exponential_out(p))
        }
        Some(metrics_proto::metric::Data::Summary(s)) => s.data_points.push(summary_out(p)),
        None => {}
    }
}

pub(super) fn out_attributes(p: &Point) -> Vec<KeyValue> {
    p.attributes
        .iter()
        .map(|(k, v)| KeyValue {
            key: k.clone(),
            value: Some(crate::attr_any(v)),
            ..Default::default()
        })
        .collect()
}

pub(super) fn number_out(p: Point) -> metrics_proto::NumberDataPoint {
    metrics_proto::NumberDataPoint {
        attributes: out_attributes(&p),
        start_time_unix_nano: p.start,
        time_unix_nano: p.time,
        flags: p.flags,
        exemplars: p.exemplars,
        value: Some(match p.value {
            Num::Int(i) => metrics_proto::number_data_point::Value::AsInt(i),
            Num::Double(d) => metrics_proto::number_data_point::Value::AsDouble(d),
            Num::Count(c) => metrics_proto::number_data_point::Value::AsInt(c as i64),
        }),
    }
}

pub(super) fn count_of(n: &Num) -> u64 {
    match n {
        Num::Count(c) => *c,
        Num::Int(i) => *i as u64,
        Num::Double(d) => *d as u64,
    }
}

pub(super) fn histogram_out(p: Point) -> metrics_proto::HistogramDataPoint {
    metrics_proto::HistogramDataPoint {
        attributes: out_attributes(&p),
        start_time_unix_nano: p.start,
        time_unix_nano: p.time,
        count: count_of(&p.value),
        sum: p.sum,
        bucket_counts: p.buckets,
        explicit_bounds: p.bounds,
        exemplars: p.exemplars,
        flags: p.flags,
        min: p.min,
        max: p.max,
    }
}

pub(super) fn exponential_out(p: Point) -> metrics_proto::ExponentialHistogramDataPoint {
    metrics_proto::ExponentialHistogramDataPoint {
        attributes: out_attributes(&p),
        start_time_unix_nano: p.start,
        time_unix_nano: p.time,
        count: count_of(&p.value),
        sum: p.sum,
        scale: p.scale.unwrap_or(0),
        zero_count: p.zero_count.unwrap_or(0),
        positive: p.positive.map(|(offset, bucket_counts)| {
            metrics_proto::exponential_histogram_data_point::Buckets {
                offset,
                bucket_counts,
            }
        }),
        negative: p.negative.map(|(offset, bucket_counts)| {
            metrics_proto::exponential_histogram_data_point::Buckets {
                offset,
                bucket_counts,
            }
        }),
        flags: p.flags,
        exemplars: p.exemplars,
        min: p.min,
        max: p.max,
        zero_threshold: p.zero_threshold,
    }
}

pub(super) fn summary_out(p: Point) -> metrics_proto::SummaryDataPoint {
    metrics_proto::SummaryDataPoint {
        attributes: out_attributes(&p),
        start_time_unix_nano: p.start,
        time_unix_nano: p.time,
        count: count_of(&p.value),
        sum: p.sum.unwrap_or(0.0),
        quantile_values: p
            .quantiles
            .into_iter()
            .map(
                |(quantile, value)| metrics_proto::summary_data_point::ValueAtQuantile {
                    quantile,
                    value,
                },
            )
            .collect(),
        flags: p.flags,
    }
}

/// One stored row, read back into a header and a point.
///
/// The reserved attributes are a contiguous run at the front of the list, which
/// is how [`row`] writes them, so the point's own attributes are everything
/// from the first non-reserved key onwards.
pub(super) fn read_row(ev: &Event) -> Option<Read> {
    if !is_metric(ev) {
        return None;
    }
    let Body::Text(body) = &ev.body else {
        return None;
    };
    let (name, value) = body.rsplit_once(' ')?;
    let n_reserved = ev
        .attributes
        .iter()
        .take_while(|(k, _)| k.starts_with(RESERVED_PREFIX))
        .count();
    let (reserved, own) = ev.attributes.split_at(n_reserved);
    let find = |key: &str| reserved.iter().find(|(k, _)| k == key).map(|(_, v)| v);
    let text = |key: &str| match find(key) {
        Some(AttrValue::Str(s)) => Some(s.as_str()),
        _ => None,
    };
    let int = |key: &str| match find(key) {
        Some(AttrValue::Int(i)) => Some(*i),
        _ => None,
    };

    let kind = int(K_KIND)?;
    let head = Header {
        name: name.to_string(),
        description: text(K_DESCRIPTION).unwrap_or_default().to_string(),
        unit: text(K_UNIT).unwrap_or_default().to_string(),
        metadata: match find(K_METADATA) {
            Some(AttrValue::Other(bytes)) => unpack_kvlist(bytes),
            _ => Vec::new(),
        },
        kind,
        temporality: int(K_TEMPORALITY).unwrap_or(0) as i32,
        monotonic: matches!(find(K_MONOTONIC), Some(AttrValue::Bool(true))),
    };
    let point = Point {
        attributes: own.to_vec(),
        start: text(K_START).and_then(|s| s.parse().ok()).unwrap_or(0),
        time: ev.time_unix_nano,
        flags: int(K_FLAGS).unwrap_or(0) as u32,
        value: match kind {
            KIND_GAUGE | KIND_SUM if find(K_DOUBLE).is_some() => Num::Double(parse_double(value)),
            KIND_GAUGE | KIND_SUM => Num::Int(value.parse().unwrap_or(0)),
            _ => Num::Count(value.parse().unwrap_or(0)),
        },
        sum: text(K_SUM).map(parse_double),
        min: text(K_MIN).map(parse_double),
        max: text(K_MAX).map(parse_double),
        bounds: text(K_BOUNDS).map(split_doubles).unwrap_or_default(),
        buckets: text(K_BUCKETS).map(split_u64).unwrap_or_default(),
        scale: int(K_SCALE).map(|s| s as i32),
        zero_count: text(K_ZERO_COUNT).and_then(|s| s.parse().ok()),
        zero_threshold: text(K_ZERO_THRESHOLD).map(parse_double).unwrap_or(0.0),
        positive: text(K_POSITIVE).map(|t| {
            let b = parse_buckets(t);
            (b.offset, b.bucket_counts)
        }),
        negative: text(K_NEGATIVE).map(|t| {
            let b = parse_buckets(t);
            (b.offset, b.bucket_counts)
        }),
        quantiles: text(K_QUANTILES)
            .map(|t| {
                parse_quantiles(t)
                    .into_iter()
                    .map(|q| (q.quantile, q.value))
                    .collect()
            })
            .unwrap_or_default(),
        exemplars: match find(K_EXEMPLARS) {
            Some(AttrValue::Bytes(b)) => unpack_exemplars(b),
            _ => Vec::new(),
        },
    };
    Some(Read { head, point })
}

pub(super) fn unpack_kvlist(bytes: &[u8]) -> Vec<KeyValue> {
    match AnyValue::decode(bytes).ok().and_then(|v| v.value) {
        Some(any_value::Value::KvlistValue(k)) => k.values,
        _ => Vec::new(),
    }
}
