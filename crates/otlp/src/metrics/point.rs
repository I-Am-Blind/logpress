//! One metric data point: the shapes it is read into, and the row it
//! becomes.

use super::*;

/// One metric's shared header, from either transport.
pub(super) struct Header {
    pub(super) name: String,
    pub(super) description: String,
    pub(super) unit: String,
    pub(super) metadata: Vec<KeyValue>,
    pub(super) kind: i64,
    pub(super) temporality: i32,
    pub(super) monotonic: bool,
}

/// One data point, in the shape [`row`] needs, from either transport.
///
/// The protobuf and JSON readers both produce this and nothing else, so the
/// conversion to a row is written once.
#[derive(Default)]
pub(super) struct Point {
    pub(super) attributes: Vec<(String, AttrValue)>,
    pub(super) start: u64,
    pub(super) time: u64,
    pub(super) flags: u32,
    pub(super) value: Num,
    pub(super) sum: Option<f64>,
    pub(super) min: Option<f64>,
    pub(super) max: Option<f64>,
    pub(super) bounds: Vec<f64>,
    pub(super) buckets: Vec<u64>,
    pub(super) scale: Option<i32>,
    pub(super) zero_count: Option<u64>,
    pub(super) zero_threshold: f64,
    pub(super) positive: Option<(i32, Vec<u64>)>,
    pub(super) negative: Option<(i32, Vec<u64>)>,
    pub(super) quantiles: Vec<(f64, f64)>,
    pub(super) exemplars: Vec<metrics_proto::Exemplar>,
}

/// The one number that becomes the row's body.
///
/// A gauge or sum carries its own value; a histogram or summary carries its
/// `count`, the field a distribution point always has. The sum is kept
/// under [`K_SUM`] instead of the body because it is optional on a
/// histogram and the absence must survive.
pub(super) enum Num {
    Int(i64),
    Double(f64),
    Count(u64),
}

impl Default for Num {
    fn default() -> Self {
        Num::Count(0)
    }
}
/// One data point as one row.
pub(super) fn row(head: &Header, p: Point) -> Record {
    let mut attrs: Vec<(String, AttrValue)> = Vec::with_capacity(p.attributes.len() + 8);
    attrs.push((K_KIND.into(), AttrValue::Int(head.kind)));
    if head.temporality != 0 {
        attrs.push((
            K_TEMPORALITY.into(),
            AttrValue::Int(i64::from(head.temporality)),
        ));
    }
    if head.monotonic {
        attrs.push((K_MONOTONIC.into(), AttrValue::Bool(true)));
    }
    if !head.unit.is_empty() {
        attrs.push((K_UNIT.into(), AttrValue::Str(head.unit.clone())));
    }
    if !head.description.is_empty() {
        attrs.push((
            K_DESCRIPTION.into(),
            AttrValue::Str(head.description.clone()),
        ));
    }
    if !head.metadata.is_empty() {
        attrs.push((K_METADATA.into(), kvlist(head.metadata.clone())));
    }
    if p.start != 0 {
        attrs.push((K_START.into(), AttrValue::Str(p.start.to_string())));
    }
    if let Some(s) = p.sum {
        attrs.push((K_SUM.into(), AttrValue::Str(double_text(s))));
    }
    if let Some(v) = p.min {
        attrs.push((K_MIN.into(), AttrValue::Str(double_text(v))));
    }
    if let Some(v) = p.max {
        attrs.push((K_MAX.into(), AttrValue::Str(double_text(v))));
    }
    if !p.bounds.is_empty() {
        attrs.push((K_BOUNDS.into(), AttrValue::Str(join_doubles(&p.bounds))));
    }
    if !p.buckets.is_empty() {
        attrs.push((K_BUCKETS.into(), AttrValue::Str(join_u64(&p.buckets))));
    }
    if matches!(p.value, Num::Double(_)) {
        attrs.push((K_DOUBLE.into(), AttrValue::Bool(true)));
    }
    if let Some(s) = p.scale {
        attrs.push((K_SCALE.into(), AttrValue::Int(i64::from(s))));
    }
    if let Some(z) = p.zero_count {
        attrs.push((K_ZERO_COUNT.into(), AttrValue::Str(z.to_string())));
    }
    if p.zero_threshold != 0.0 {
        attrs.push((
            K_ZERO_THRESHOLD.into(),
            AttrValue::Str(double_text(p.zero_threshold)),
        ));
    }
    if let Some((off, counts)) = &p.positive {
        attrs.push((
            K_POSITIVE.into(),
            AttrValue::Str(buckets_text(*off, counts)),
        ));
    }
    if let Some((off, counts)) = &p.negative {
        attrs.push((
            K_NEGATIVE.into(),
            AttrValue::Str(buckets_text(*off, counts)),
        ));
    }
    if !p.quantiles.is_empty() {
        attrs.push((
            K_QUANTILES.into(),
            AttrValue::Str(quantiles_text(&p.quantiles)),
        ));
    }
    if p.flags != 0 {
        attrs.push((K_FLAGS.into(), AttrValue::Int(i64::from(p.flags))));
    }
    let (trace_id, span_id) = exemplar_ids(&p.exemplars);
    if !p.exemplars.is_empty() {
        attrs.push((
            K_EXEMPLARS.into(),
            AttrValue::Bytes(pack_exemplars(&p.exemplars)),
        ));
    }
    attrs.extend(p.attributes);

    let ev = Event {
        time_unix_nano: p.time,
        // Equal, so the block's `obs - ts` stream is zeros. The start time
        // is a separate field, stored under `K_START`.
        observed_time_unix_nano: p.time,
        severity_number: INFO,
        severity_text: String::new(),
        body: Body::Text(format!("{} {}", head.name, number_text(&p.value))),
        attributes: attrs,
        dropped_attributes_count: 0,
        flags: 0,
        trace_id,
        span_id,
        resource: UNSET,
        scope: UNSET,
        context: None,
    };
    Record::new(ev)
}

/// The trace and span the first exemplar points at, so a trace-id query
/// finds this point beside the log lines and spans of the same request.
pub(super) fn exemplar_ids(
    exemplars: &[metrics_proto::Exemplar],
) -> (Option<[u8; 16]>, Option<[u8; 8]>) {
    match exemplars.iter().find(|e| e.trace_id.len() == 16) {
        Some(e) => (fixed(&e.trace_id), fixed(&e.span_id)),
        None => (None, None),
    }
}
