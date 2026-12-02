//! Points of one request, grouped by series.

use super::*;

/// Points of one request, grouped by series, in arrival order within a
/// series.
///
/// The grouping key is `(name, attributes)` hashed, the series identity
/// OTLP defines. A hash collision merges two series' rows, costing the
/// delta encoder its neighbours and nothing else.
pub(super) fn in_series_order(records: Vec<Record>) -> Vec<Record> {
    let mut slot: HashMap<u64, usize> = HashMap::new();
    let mut ordered: Vec<Vec<Record>> = Vec::new();
    for r in records {
        let h = series_hash(&r.event);
        let n = *slot.entry(h).or_insert_with(|| {
            ordered.push(Vec::new());
            ordered.len() - 1
        });
        ordered[n].push(r);
    }
    ordered.into_iter().flatten().collect()
}

/// Everything that identifies the series this row belongs to: the metric name,
/// which is the body up to the value, and the attributes.
pub(super) fn series_hash(ev: &Event) -> u64 {
    let mut h = match &ev.body {
        Body::Text(t) => fnv1a64(t.rsplit_once(' ').map(|(n, _)| n).unwrap_or(t).as_bytes()),
        Body::Other(b) => fnv1a64(b),
    };
    for (k, v) in &ev.attributes {
        h = mix(h, fnv1a64(k.as_bytes()));
        h = mix(h, attr_hash(v));
    }
    h
}

pub(super) fn mix(a: u64, b: u64) -> u64 {
    (a ^ b).wrapping_mul(0x100_0000_01b3)
}

pub(super) fn attr_hash(v: &AttrValue) -> u64 {
    let tag = u64::from(v.tag());
    let body = match v {
        AttrValue::Str(s) => fnv1a64(s.as_bytes()),
        AttrValue::Int(i) => fnv1a64(&i.to_le_bytes()),
        AttrValue::Double(d) => fnv1a64(&d.to_bits().to_le_bytes()),
        AttrValue::Bool(b) => u64::from(*b),
        AttrValue::Bytes(b) | AttrValue::Other(b) => fnv1a64(b),
    };
    mix(tag, body)
}
