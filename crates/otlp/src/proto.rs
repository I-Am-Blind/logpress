//! An OTLP/protobuf logs request, read into records.

use super::*;

/// Decode an `ExportLogsServiceRequest`.
pub fn decode(body: &[u8]) -> Result<Export> {
    Ok(from_request(decode_export(body)?))
}

pub fn from_request(req: ExportLogsServiceRequest) -> Export {
    let mut groups = Vec::new();
    for rl in req.resource_logs {
        let (resource, service) = match &rl.resource {
            Some(r) => resource_blob(&r.attributes),
            // No `Resource` at all is the same as one with no attributes.
            None => resource_blob(&[]),
        };
        for sl in rl.scope_logs {
            let scope = scope_blob(
                sl.scope
                    .as_ref()
                    .map(|s| (s.name.as_str(), s.version.as_str())),
            );
            let events = sl.log_records.into_iter().map(record_from).collect();
            groups.push(Group {
                resource: resource.clone(),
                service: service.clone(),
                scope,
                events,
            });
        }
    }
    Export { groups }
}

pub(super) fn record_from(r: LogRecord) -> Record {
    Record::new(event_from(r))
}

/// Recovers `(template, arguments)` from a record that carries its own
/// template. Returns `None` to fall back to mining the body as plain text.
pub(super) fn detect_template(ev: &Event) -> Option<Templated> {
    let Body::Text(body) = &ev.body else {
        return None;
    };
    match ev
        .attributes
        .iter()
        .find(|(k, _)| k == ORIGINAL_FORMAT)
        .map(|(_, v)| v)
    {
        Some(AttrValue::Str(tmpl)) => from_original_format(ev, body, tmpl),
        // No producer-sent template. A metric point has one anyway, derived
        // from the row it is already storing, and a log line does not.
        _ => metrics::templated(ev, body),
    }
}

/// The producer's own template, checked against the body it rendered.
pub(super) fn from_original_format(ev: &Event, body: &str, tmpl: &str) -> Option<Templated> {
    // Placeholder names in template order. A decorated hole like Serilog's
    // `{@User}` won't match a plain attribute name, so it falls back to mining.
    let mut names = Vec::new();
    for seg in template::segments(tmpl) {
        match seg {
            template::Segment::Placeholder(n) => names.push(n),
            template::Segment::Unterminated(_) => return None,
            template::Segment::Literal(_) => {}
        }
    }
    if names.is_empty() {
        // A constant message; interning a template with no holes buys nothing.
        return None;
    }

    let mut vars = Vec::with_capacity(names.len());
    for n in &names {
        let v = ev.attributes.iter().find(|(k, _)| k == n).map(|(_, v)| v)?;
        vars.push(templates::value_text(v));
    }

    // If the body differs from the template, re-rendering must reproduce it
    // byte for byte or the stored template would not match what was logged.
    if body != tmpl && render(tmpl, &vars) != *body {
        return None;
    }

    let (codec_text, n) = logpress_wire::templates::template_to_codec(tmpl)?;
    if n != vars.len() {
        return None;
    }
    let body_bytes = literal_bytes(tmpl) + vars.iter().map(|v| v.len()).sum::<usize>();
    Some(Templated {
        codec_text,
        vars,
        body_bytes,
    })
}

/// The pair of timestamps a record is stored with, with OTLP's "not recorded"
/// zero resolved.
///
/// OTLP allows either timestamp to be zero, meaning "not recorded". A zero
/// stored here would sort every such record to the epoch and wreck block
/// pruning, so each falls back to the other.
pub(super) fn resolved_timestamps(time: u64, observed: u64) -> (u64, u64) {
    match (time, observed) {
        (0, _) => (observed, observed),
        (_, 0) => (time, time),
        _ => (time, observed),
    }
}

/// True when `severity_text` says only what the severity number already
/// implies, per `severity_name_for`, the one place the six band names are
/// spelled. A vendor's own wording survives this check; the number's own
/// name does not.
pub(super) fn severity_text_is_derivable(text: &str, severity_number: i32) -> bool {
    text.is_empty() || text == logpress_config::severity_name_for(severity_number)
}

pub(super) fn event_from(r: LogRecord) -> Event {
    let (time, observed) = resolved_timestamps(r.time_unix_nano, r.observed_time_unix_nano);

    let severity_number = r.severity_number;
    let severity_text = if severity_text_is_derivable(&r.severity_text, severity_number) {
        String::new()
    } else {
        r.severity_text
    };

    let body = match r.body.and_then(|b| b.value) {
        Some(any_value::Value::StringValue(s)) => Body::Text(s),
        Some(other) => Body::Other(AnyValue { value: Some(other) }.encode_to_vec()),
        None => Body::Text(String::new()),
    };

    let attributes = r.attributes.into_iter().map(attr_from).collect();

    Event {
        time_unix_nano: time,
        observed_time_unix_nano: observed,
        severity_number,
        severity_text,
        body,
        attributes,
        dropped_attributes_count: r.dropped_attributes_count,
        flags: r.flags,
        trace_id: fixed(&r.trace_id),
        span_id: fixed(&r.span_id),
        resource: UNSET,
        scope: UNSET,
        context: None,
    }
}

pub(super) fn attr_from(kv: KeyValue) -> (String, AttrValue) {
    let v = match kv.value.and_then(|v| v.value) {
        Some(any_value::Value::StringValue(s)) => AttrValue::Str(s),
        Some(any_value::Value::IntValue(i)) => AttrValue::Int(i),
        Some(any_value::Value::DoubleValue(d)) => AttrValue::Double(d),
        Some(any_value::Value::BoolValue(b)) => AttrValue::Bool(b),
        Some(any_value::Value::BytesValue(b)) => AttrValue::Bytes(b),
        // Arrays and kvlists. `AttrValue::Other` is documented as an opaque
        // prost-encoded `AnyValue`, which is exactly what this is.
        Some(other) => AttrValue::Other(AnyValue { value: Some(other) }.encode_to_vec()),
        None => AttrValue::Str(String::new()),
    };
    (kv.key, v)
}

/// OTLP sends an unset trace or span id as empty bytes; some SDKs send the
/// all-zero id instead, which the spec calls invalid. Both become `None`, so a
/// query for "has a trace id" does not match records that do not.
pub(super) fn fixed<const N: usize>(b: &[u8]) -> Option<[u8; N]> {
    let id = <[u8; N]>::try_from(b).ok()?;
    if id.iter().all(|&x| x == 0) {
        return None;
    }
    Some(id)
}
