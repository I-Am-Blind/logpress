//! A stored opaque value as the text a person reads.

use super::*;

/// Render a stored opaque body back to something readable.
///
/// `Body::Other` holds a prost-encoded `AnyValue`, the inverse of what
/// `event_from` stored. Uses the same renderer the resource blob uses, so a
/// map body and a map resource attribute read the same way. A body that
/// does not decode shows its byte length instead of nothing, since a blank
/// line is indistinguishable from an empty log.
pub fn render_opaque(bytes: &[u8]) -> String {
    match AnyValue::decode(bytes) {
        Ok(v) => render_value(Some(&v)),
        Err(_) => format!("<{} undecodable bytes>", bytes.len()),
    }
}

/// Render an `AnyValue` as text, for the resource blob.
///
/// Lossy for arrays and kvlists, which become their JSON-ish debug form. That
/// is a limitation of the ad-hoc `key=value` resource encoding.
pub(super) fn render_value(v: Option<&AnyValue>) -> String {
    match v.and_then(|v| v.value.as_ref()) {
        Some(any_value::Value::StringValue(s)) => s.clone(),
        Some(any_value::Value::IntValue(i)) => i.to_string(),
        Some(any_value::Value::DoubleValue(d)) => d.to_string(),
        Some(any_value::Value::BoolValue(b)) => b.to_string(),
        Some(any_value::Value::BytesValue(b)) => b.iter().map(|x| format!("{x:02x}")).collect(),
        Some(any_value::Value::ArrayValue(a)) => {
            let parts: Vec<String> = a.values.iter().map(|x| render_value(Some(x))).collect();
            format!("[{}]", parts.join(","))
        }
        Some(any_value::Value::KvlistValue(k)) => {
            let parts: Vec<String> = k
                .values
                .iter()
                .map(|kv| format!("{}={}", kv.key, render_value(kv.value.as_ref())))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        // An index into a shared string table carried elsewhere in the
        // request; not received here, so nothing to render. Left explicit,
        // not folded into a catch-all, so a future variant is a compile
        // error, not a silent blank.
        Some(any_value::Value::StringValueStrindex(_)) => String::new(),
        None => String::new(),
    }
}
