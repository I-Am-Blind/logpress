//! An OTLP/JSON trace request, read into spans.
//!
//! Same three rules as the logs path: 64-bit ints as strings or numbers, ids
//! as hex not base64, lowerCamelCase names. Trace adds `kind` and
//! `status.code`, enums that proto3 JSON permits as either number or name.

use super::*;

const SPAN_KIND_NAMES: [&str; 6] = [
    "SPAN_KIND_UNSPECIFIED",
    "SPAN_KIND_INTERNAL",
    "SPAN_KIND_SERVER",
    "SPAN_KIND_CLIENT",
    "SPAN_KIND_PRODUCER",
    "SPAN_KIND_CONSUMER",
];

const STATUS_CODE_NAMES: [&str; 3] = ["STATUS_CODE_UNSET", "STATUS_CODE_OK", "STATUS_CODE_ERROR"];

/// Decode an `ExportTraceServiceRequest` in OTLP/JSON form.
pub fn decode_json(body: &[u8]) -> Result<Export> {
    let v = parse_json_body(body)?;
    Ok(convert(read_json(&v), &mut lock()))
}

pub(super) fn read_json(v: &J) -> Vec<Pending> {
    let mut pending = Vec::new();
    for rs in arr(v, "resourceSpans", "resource_spans") {
        let (resource, service) = match get(rs, "resource", "resource") {
            Some(r) => json_resource_blob(arr(r, "attributes", "attributes")),
            // No `Resource` is the same as one with an empty attribute set.
            None => json_resource_blob(&[]),
        };
        for ss in arr(rs, "scopeSpans", "scope_spans") {
            let scope = match get(ss, "scope", "scope") {
                Some(s) => scope_blob(Some((
                    str_of(get(s, "name", "name")).unwrap_or_default(),
                    str_of(get(s, "version", "version")).unwrap_or_default(),
                ))),
                None => Vec::new(),
            };
            pending.push(Pending {
                resource: resource.clone(),
                service: service.clone(),
                scope,
                spans: arr(ss, "spans", "spans").iter().map(json_span).collect(),
            });
        }
    }
    pending
}

pub(super) fn json_span(v: &J) -> Span {
    let status = get(v, "status", "status");
    Span {
        trace_id: hex_id(get(v, "traceId", "trace_id")),
        span_id: hex_id(get(v, "spanId", "span_id")),
        parent_span_id: hex_id(get(v, "parentSpanId", "parent_span_id")),
        trace_state: text(get(v, "traceState", "trace_state")),
        flags: u32_of(get(v, "flags", "flags")),
        name: text(get(v, "name", "name")),
        kind: enum_of(get(v, "kind", "kind"), &SPAN_KIND_NAMES),
        start: u64_of(get(v, "startTimeUnixNano", "start_time_unix_nano")),
        end: u64_of(get(v, "endTimeUnixNano", "end_time_unix_nano")),
        attributes: json_attributes(v),
        dropped_attributes_count: u32_of(get(
            v,
            "droppedAttributesCount",
            "dropped_attributes_count",
        )),
        events: arr(v, "events", "events")
            .iter()
            .map(|e| SpanEvent {
                time: u64_of(get(e, "timeUnixNano", "time_unix_nano")),
                name: text(get(e, "name", "name")),
                attributes: json_attributes(e),
                dropped_attributes_count: u32_of(get(
                    e,
                    "droppedAttributesCount",
                    "dropped_attributes_count",
                )),
            })
            .collect(),
        dropped_events_count: u32_of(get(v, "droppedEventsCount", "dropped_events_count")),
        links: arr(v, "links", "links")
            .iter()
            .map(|l| SpanLink {
                trace_id: hex_id(get(l, "traceId", "trace_id")),
                span_id: hex_id(get(l, "spanId", "span_id")),
                trace_state: text(get(l, "traceState", "trace_state")),
                flags: u32_of(get(l, "flags", "flags")),
                attributes: json_attributes(l),
                dropped_attributes_count: u32_of(get(
                    l,
                    "droppedAttributesCount",
                    "dropped_attributes_count",
                )),
            })
            .collect(),
        dropped_links_count: u32_of(get(v, "droppedLinksCount", "dropped_links_count")),
        status_code: status
            .map(|s| enum_of(get(s, "code", "code"), &STATUS_CODE_NAMES))
            .unwrap_or(0),
        status_message: status
            .map(|s| text(get(s, "message", "message")))
            .unwrap_or_default(),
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

pub(super) fn text(v: Option<&J>) -> String {
    str_of(v).unwrap_or_default().to_string()
}
