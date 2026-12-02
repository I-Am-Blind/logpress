//! Records back into an OTLP logs request.

use super::*;

/// The canonical logs form of a decoded export, and the inverse of
/// [`from_request`]: `from_request(to_logs_request(&e))` is `e`.
///
/// Two things do not round-trip, both from the ad-hoc `key=value` resource
/// blob instead of this function:
/// * A resource attribute key containing `=` splits at the wrong place.
/// * An [`AttrValue::Other`] with no value set comes back as an empty
///   string; OTLP has no encoding for that case.
pub fn to_logs_request(export: &Export) -> ExportLogsServiceRequest {
    let resource_logs = export
        .groups
        .iter()
        .map(|g| ResourceLogs {
            resource: Some(Resource {
                attributes: blob_attributes(&g.resource),
                ..Default::default()
            }),
            scope_logs: vec![ScopeLogs {
                scope: blob_scope(&g.scope),
                log_records: g.events.iter().map(|r| log_record_from(&r.event)).collect(),
                ..Default::default()
            }],
            ..Default::default()
        })
        .collect();
    ExportLogsServiceRequest { resource_logs }
}

pub(super) fn log_record_from(ev: &Event) -> LogRecord {
    LogRecord {
        time_unix_nano: ev.time_unix_nano,
        observed_time_unix_nano: ev.observed_time_unix_nano,
        severity_number: ev.severity_number,
        severity_text: ev.severity_text.clone(),
        body: Some(body_any(&ev.body)),
        attributes: ev
            .attributes
            .iter()
            .map(|(k, v)| KeyValue {
                key: k.clone(),
                value: Some(attr_any(v)),
                ..Default::default()
            })
            .collect(),
        dropped_attributes_count: ev.dropped_attributes_count,
        flags: ev.flags,
        trace_id: ev.trace_id.map(|x| x.to_vec()).unwrap_or_default(),
        span_id: ev.span_id.map(|x| x.to_vec()).unwrap_or_default(),
        ..Default::default()
    }
}

/// `Body::Other` holds a prost-encoded `AnyValue`. A corrupt store reads
/// back an empty value here instead of stopping the process.
pub(super) fn body_any(body: &Body) -> AnyValue {
    match body {
        Body::Text(s) => AnyValue {
            value: Some(any_value::Value::StringValue(s.clone())),
        },
        Body::Other(bytes) => AnyValue::decode(&bytes[..]).unwrap_or_default(),
    }
}

pub(super) fn attr_any(v: &AttrValue) -> AnyValue {
    let value = match v {
        AttrValue::Str(s) => Some(any_value::Value::StringValue(s.clone())),
        AttrValue::Int(i) => Some(any_value::Value::IntValue(*i)),
        AttrValue::Double(d) => Some(any_value::Value::DoubleValue(*d)),
        AttrValue::Bool(b) => Some(any_value::Value::BoolValue(*b)),
        AttrValue::Bytes(b) => Some(any_value::Value::BytesValue(b.clone())),
        AttrValue::Other(b) => AnyValue::decode(&b[..]).unwrap_or_default().value,
    };
    AnyValue { value }
}
