//! An OTLP/protobuf metrics request, read into points.

use super::*;

/// Decode an `ExportMetricsServiceRequest`.
pub fn decode(body: &[u8]) -> Result<Export> {
    Ok(from_request(decode_export(body)?))
}

pub fn from_request(req: ExportMetricsServiceRequest) -> Export {
    let mut groups = Vec::new();
    for rm in req.resource_metrics {
        let (resource, service) = match &rm.resource {
            Some(r) => resource_blob(&r.attributes),
            // No `Resource` at all is the same as one with no attributes.
            None => resource_blob(&[]),
        };
        for sm in rm.scope_metrics {
            let scope = scope_blob(
                sm.scope
                    .as_ref()
                    .map(|s| (s.name.as_str(), s.version.as_str())),
            );
            let mut events = Vec::new();
            for m in sm.metrics {
                read_metric(m, &mut events);
            }
            groups.push(Group {
                resource: resource.clone(),
                service: service.clone(),
                scope,
                events: in_series_order(events),
            });
        }
    }
    Export { groups }
}

pub(super) fn read_metric(m: metrics_proto::Metric, out: &mut Vec<Record>) {
    let Some(data) = m.data else { return };
    let (kind, temporality, monotonic) = match &data {
        metrics_proto::metric::Data::Gauge(_) => (KIND_GAUGE, 0, false),
        metrics_proto::metric::Data::Sum(s) => {
            (KIND_SUM, s.aggregation_temporality, s.is_monotonic)
        }
        metrics_proto::metric::Data::Histogram(h) => {
            (KIND_HISTOGRAM, h.aggregation_temporality, false)
        }
        metrics_proto::metric::Data::ExponentialHistogram(h) => {
            (KIND_EXPONENTIAL_HISTOGRAM, h.aggregation_temporality, false)
        }
        metrics_proto::metric::Data::Summary(_) => (KIND_SUMMARY, 0, false),
    };
    let head = Header {
        name: m.name,
        description: m.description,
        unit: m.unit,
        metadata: m.metadata,
        kind,
        temporality,
        monotonic,
    };
    match data {
        metrics_proto::metric::Data::Gauge(g) => {
            for p in g.data_points {
                out.push(row(&head, number_point(p)));
            }
        }
        metrics_proto::metric::Data::Sum(s) => {
            for p in s.data_points {
                out.push(row(&head, number_point(p)));
            }
        }
        metrics_proto::metric::Data::Histogram(h) => {
            for p in h.data_points {
                out.push(row(&head, histogram_point(p)));
            }
        }
        metrics_proto::metric::Data::ExponentialHistogram(h) => {
            for p in h.data_points {
                out.push(row(&head, exponential_point(p)));
            }
        }
        metrics_proto::metric::Data::Summary(s) => {
            for p in s.data_points {
                out.push(row(&head, summary_point(p)));
            }
        }
    }
}

pub(super) fn number_point(p: metrics_proto::NumberDataPoint) -> Point {
    Point {
        attributes: p.attributes.into_iter().map(attr_from).collect(),
        start: p.start_time_unix_nano,
        time: p.time_unix_nano,
        flags: p.flags,
        value: match p.value {
            Some(metrics_proto::number_data_point::Value::AsInt(i)) => Num::Int(i),
            Some(metrics_proto::number_data_point::Value::AsDouble(d)) => Num::Double(d),
            // OTLP calls a point with neither field invalid. Stored as
            // double zero instead of refused: dropping it would report a
            // loss the producer cannot see.
            None => Num::Double(0.0),
        },
        exemplars: p.exemplars,
        ..Default::default()
    }
}

pub(super) fn histogram_point(p: metrics_proto::HistogramDataPoint) -> Point {
    Point {
        attributes: p.attributes.into_iter().map(attr_from).collect(),
        start: p.start_time_unix_nano,
        time: p.time_unix_nano,
        flags: p.flags,
        value: Num::Count(p.count),
        sum: p.sum,
        min: p.min,
        max: p.max,
        bounds: p.explicit_bounds,
        buckets: p.bucket_counts,
        exemplars: p.exemplars,
        ..Default::default()
    }
}

pub(super) fn exponential_point(p: metrics_proto::ExponentialHistogramDataPoint) -> Point {
    Point {
        attributes: p.attributes.into_iter().map(attr_from).collect(),
        start: p.start_time_unix_nano,
        time: p.time_unix_nano,
        flags: p.flags,
        value: Num::Count(p.count),
        sum: p.sum,
        min: p.min,
        max: p.max,
        scale: Some(p.scale),
        zero_count: Some(p.zero_count),
        zero_threshold: p.zero_threshold,
        positive: p.positive.map(|b| (b.offset, b.bucket_counts)),
        negative: p.negative.map(|b| (b.offset, b.bucket_counts)),
        exemplars: p.exemplars,
        ..Default::default()
    }
}

pub(super) fn summary_point(p: metrics_proto::SummaryDataPoint) -> Point {
    Point {
        attributes: p.attributes.into_iter().map(attr_from).collect(),
        start: p.start_time_unix_nano,
        time: p.time_unix_nano,
        flags: p.flags,
        value: Num::Count(p.count),
        sum: Some(p.sum),
        quantiles: p
            .quantile_values
            .into_iter()
            .map(|q| (q.quantile, q.value))
            .collect(),
        ..Default::default()
    }
}
