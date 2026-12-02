//! An OTLP/JSON logs request, read into records.
//!
//! Hand-written because OTLP/JSON has three rules a derive gets wrong: a
//! 64-bit integer field may be a JSON number or a decimal string; `traceId`
//! and `spanId` are hex, not base64; and both lowerCamelCase and the proto's
//! snake_case field names are accepted.

use super::*;

use serde_json::Value as J;

/// Reads an OTLP/JSON body, under the size ceiling the protobuf path
/// enforces.
pub(super) fn parse_json_body(body: &[u8]) -> Result<J> {
    guard_body_size(body)?;
    serde_json::from_slice(body).map_err(|e| anyhow::anyhow!("not valid OTLP/JSON: {e}"))
}

/// Decode an `ExportLogsServiceRequest` in OTLP/JSON form.
pub fn decode_json(body: &[u8]) -> Result<Export> {
    let v = parse_json_body(body)?;
    let mut groups = Vec::new();
    for rl in arr(&v, "resourceLogs", "resource_logs") {
        let res = get(rl, "resource", "resource");
        let (resource, service) = match res {
            Some(r) => json_resource_blob(arr(r, "attributes", "attributes")),
            // No `Resource` at all is the same as one with no attributes.
            None => json_resource_blob(&[]),
        };
        for sl in arr(rl, "scopeLogs", "scope_logs") {
            let scope = match get(sl, "scope", "scope") {
                Some(s) => scope_blob(Some((
                    str_of(get(s, "name", "name")).unwrap_or_default(),
                    str_of(get(s, "version", "version")).unwrap_or_default(),
                ))),
                None => Vec::new(),
            };
            let events = arr(sl, "logRecords", "log_records")
                .iter()
                .map(json_record)
                .collect();
            groups.push(Group {
                resource: resource.clone(),
                service: service.clone(),
                scope,
                events,
            });
        }
    }
    Ok(Export { groups })
}

/// Look up a field by its JSON name, falling back to the proto name.
pub(super) fn get<'a>(v: &'a J, camel: &str, snake: &str) -> Option<&'a J> {
    let o = v.as_object()?;
    o.get(camel)
        .or_else(|| o.get(snake))
        .filter(|x| !x.is_null())
}

pub(super) fn arr<'a>(v: &'a J, camel: &str, snake: &str) -> &'a [J] {
    get(v, camel, snake)
        .and_then(|x| x.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[])
}

pub(super) fn str_of(v: Option<&J>) -> Option<&str> {
    v.and_then(|x| x.as_str())
}

/// A 64-bit integer field. OTLP/JSON permits it as a JSON number or a decimal
/// string; a number beyond 2^53 loses precision as a JSON number.
pub(super) fn u64_of(v: Option<&J>) -> u64 {
    match v {
        Some(J::String(s)) => s.parse().unwrap_or(0),
        Some(J::Number(n)) => n.as_u64().unwrap_or(0),
        _ => 0,
    }
}

pub(super) fn i64_of(v: Option<&J>) -> i64 {
    match v {
        Some(J::String(s)) => s.parse().unwrap_or(0),
        Some(J::Number(n)) => n.as_i64().unwrap_or(0),
        _ => 0,
    }
}

pub(super) fn i32_of(v: Option<&J>) -> i32 {
    i64_of(v) as i32
}

/// An enum field. Proto3's JSON mapping allows either the number or the
/// name; shared with [`spans`] for `kind` and `status.code`.
///
/// An unknown name resolves to the zero value (each enum's "not set"
/// member), same as the field being absent.
pub(super) fn enum_of(v: Option<&J>, names: &[&str]) -> i32 {
    if let Some(J::String(s)) = v {
        if let Some(i) = names.iter().position(|n| n == s) {
            return i as i32;
        }
    }
    i32_of(v)
}

/// `SeverityNumber`, by value. The four-way `TRACE..TRACE4` repetition is the
/// proto's, not a mistake here.
const SEVERITY_NUMBER_NAMES: [&str; 25] = [
    "SEVERITY_NUMBER_UNSPECIFIED",
    "SEVERITY_NUMBER_TRACE",
    "SEVERITY_NUMBER_TRACE2",
    "SEVERITY_NUMBER_TRACE3",
    "SEVERITY_NUMBER_TRACE4",
    "SEVERITY_NUMBER_DEBUG",
    "SEVERITY_NUMBER_DEBUG2",
    "SEVERITY_NUMBER_DEBUG3",
    "SEVERITY_NUMBER_DEBUG4",
    "SEVERITY_NUMBER_INFO",
    "SEVERITY_NUMBER_INFO2",
    "SEVERITY_NUMBER_INFO3",
    "SEVERITY_NUMBER_INFO4",
    "SEVERITY_NUMBER_WARN",
    "SEVERITY_NUMBER_WARN2",
    "SEVERITY_NUMBER_WARN3",
    "SEVERITY_NUMBER_WARN4",
    "SEVERITY_NUMBER_ERROR",
    "SEVERITY_NUMBER_ERROR2",
    "SEVERITY_NUMBER_ERROR3",
    "SEVERITY_NUMBER_ERROR4",
    "SEVERITY_NUMBER_FATAL",
    "SEVERITY_NUMBER_FATAL2",
    "SEVERITY_NUMBER_FATAL3",
    "SEVERITY_NUMBER_FATAL4",
];

pub(super) fn u32_of(v: Option<&J>) -> u32 {
    u64_of(v) as u32
}

/// `traceId` and `spanId` are hex in OTLP/JSON, not base64 like every other
/// bytes field. A value of the wrong hex length is treated as absent instead
/// of padded into a valid-looking id.
pub(super) fn hex_id<const N: usize>(v: Option<&J>) -> Option<[u8; N]> {
    let s = v?.as_str()?;
    if s.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    if out.iter().all(|&x| x == 0) {
        return None;
    }
    Some(out)
}

pub(super) fn json_record(r: &J) -> Record {
    let (time, observed) = resolved_timestamps(
        u64_of(get(r, "timeUnixNano", "time_unix_nano")),
        u64_of(get(r, "observedTimeUnixNano", "observed_time_unix_nano")),
    );

    let severity_number = enum_of(
        get(r, "severityNumber", "severity_number"),
        &SEVERITY_NUMBER_NAMES,
    );
    let sev_text = str_of(get(r, "severityText", "severity_text")).unwrap_or("");
    let severity_text = if severity_text_is_derivable(sev_text, severity_number) {
        String::new()
    } else {
        sev_text.to_string()
    };

    let body = match get(r, "body", "body") {
        Some(b) => match json_any(b) {
            JsonAny::Text(s) => Body::Text(s),
            JsonAny::Other(bytes) => Body::Other(bytes),
        },
        None => Body::Text(String::new()),
    };

    let attributes: Vec<(String, AttrValue)> = arr(r, "attributes", "attributes")
        .iter()
        .filter_map(|kv| {
            let k = str_of(get(kv, "key", "key"))?.to_string();
            Some((k, json_attr(get(kv, "value", "value"))))
        })
        .collect();

    let ev = Event {
        time_unix_nano: time,
        observed_time_unix_nano: observed,
        severity_number,
        severity_text,
        body,
        attributes,
        dropped_attributes_count: u32_of(get(
            r,
            "droppedAttributesCount",
            "dropped_attributes_count",
        )),
        flags: u32_of(get(r, "flags", "flags")),
        trace_id: hex_id(get(r, "traceId", "trace_id")),
        span_id: hex_id(get(r, "spanId", "span_id")),
        resource: UNSET,
        scope: UNSET,
        context: None,
    };
    Record::new(ev)
}

pub(super) enum JsonAny {
    Text(String),
    Other(Vec<u8>),
}

/// An `AnyValue` from JSON. Non-string kinds are re-encoded as the protobuf
/// `AnyValue` that `Body::Other` and `AttrValue::Other` hold, so JSON and
/// protobuf producers land in the same store shape.
pub(super) fn json_any(v: &J) -> JsonAny {
    if let Some(s) = str_of(get(v, "stringValue", "string_value")) {
        return JsonAny::Text(s.to_string());
    }
    JsonAny::Other(json_any_value(v).encode_to_vec())
}

pub(super) fn json_attr(v: Option<&J>) -> AttrValue {
    let Some(v) = v else {
        return AttrValue::Str(String::new());
    };
    let o = match v.as_object() {
        Some(o) => o,
        None => return AttrValue::Str(String::new()),
    };
    if let Some(s) = str_of(get(v, "stringValue", "string_value")) {
        return AttrValue::Str(s.to_string());
    }
    if o.contains_key("intValue") || o.contains_key("int_value") {
        return AttrValue::Int(i64_of(get(v, "intValue", "int_value")));
    }
    if let Some(d) = get(v, "doubleValue", "double_value").and_then(|x| x.as_f64()) {
        return AttrValue::Double(d);
    }
    if let Some(b) = get(v, "boolValue", "bool_value").and_then(|x| x.as_bool()) {
        return AttrValue::Bool(b);
    }
    if let Some(s) = str_of(get(v, "bytesValue", "bytes_value")) {
        return AttrValue::Bytes(b64(s));
    }
    // Arrays and kvlists, and anything a newer OTLP adds.
    AttrValue::Other(json_any_value(v).encode_to_vec())
}

/// Rebuild a protobuf `AnyValue` from its JSON form, so the opaque bytes stored
/// for a container value are identical whichever transport delivered it.
// Clippy reads the kvlist arm as a manual `Option::map`; rewriting just that
// arm would break the if/else chain's uniform shape.
#[allow(clippy::manual_map)]
pub(super) fn json_any_value(v: &J) -> AnyValue {
    let val = if let Some(s) = str_of(get(v, "stringValue", "string_value")) {
        Some(any_value::Value::StringValue(s.to_string()))
    } else if v
        .as_object()
        .is_some_and(|o| o.contains_key("intValue") || o.contains_key("int_value"))
    {
        Some(any_value::Value::IntValue(i64_of(get(
            v,
            "intValue",
            "int_value",
        ))))
    } else if let Some(d) = get(v, "doubleValue", "double_value").and_then(|x| x.as_f64()) {
        Some(any_value::Value::DoubleValue(d))
    } else if let Some(b) = get(v, "boolValue", "bool_value").and_then(|x| x.as_bool()) {
        Some(any_value::Value::BoolValue(b))
    } else if let Some(s) = str_of(get(v, "bytesValue", "bytes_value")) {
        Some(any_value::Value::BytesValue(b64(s)))
    } else if let Some(a) = get(v, "arrayValue", "array_value") {
        Some(any_value::Value::ArrayValue(
            opentelemetry_proto::tonic::common::v1::ArrayValue {
                values: arr(a, "values", "values")
                    .iter()
                    .map(json_any_value)
                    .collect(),
            },
        ))
    } else if let Some(k) = get(v, "kvlistValue", "kvlist_value") {
        Some(any_value::Value::KvlistValue(
            opentelemetry_proto::tonic::common::v1::KeyValueList {
                values: arr(k, "values", "values")
                    .iter()
                    .filter_map(|kv| {
                        Some(KeyValue {
                            key: str_of(get(kv, "key", "key"))?.to_string(),
                            value: get(kv, "value", "value").map(json_any_value),
                            ..Default::default()
                        })
                    })
                    .collect(),
            },
        ))
    } else {
        None
    };
    AnyValue { value: val }
}

/// Standard base64 decode, written out instead of a dependency: it is twenty
/// lines, only ever fed a `bytesValue`, and an unrecognised character yields
/// an empty vector instead of a panic.
pub(super) fn b64(s: &str) -> Vec<u8> {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut rev = [255u8; 256];
    for (i, &c) in T.iter().enumerate() {
        rev[c as usize] = i as u8;
    }
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let mut acc = 0u32;
    let mut bits = 0u32;
    for &c in s.as_bytes() {
        if c == b'=' || c == b'\n' || c == b'\r' {
            continue;
        }
        let d = rev[c as usize];
        if d == 255 {
            return Vec::new();
        }
        acc = (acc << 6) | d as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

/// The resource blob, from JSON attributes. Reads the pairs and hands them to
/// [`blob_of`], which is where the ordering rule and the escaping live, so the
/// same resource interns to one table entry whichever transport it arrived on.
pub(super) fn json_resource_blob(attrs: &[J]) -> (Vec<u8>, String) {
    let mut service = String::new();
    let mut rest: Vec<(String, String)> = Vec::with_capacity(attrs.len());
    for kv in attrs {
        let Some(k) = str_of(get(kv, "key", "key")) else {
            continue;
        };
        let v = render_value(Some(&json_any_value(
            get(kv, "value", "value").unwrap_or(&J::Null),
        )));
        if k == "service.name" {
            service = v;
        } else {
            rest.push((k.to_string(), v));
        }
    }
    blob_of(service, rest)
}
