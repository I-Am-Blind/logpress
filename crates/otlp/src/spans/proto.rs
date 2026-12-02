//! An OTLP/protobuf trace request, read into spans.

use super::*;

/// Decode an `ExportTraceServiceRequest`.
pub fn decode(body: &[u8]) -> Result<Export> {
    Ok(from_request(decode_export(body)?))
}

pub fn from_request(req: ExportTraceServiceRequest) -> Export {
    convert(read_request(req), &mut lock())
}

pub(super) fn read_request(req: ExportTraceServiceRequest) -> Vec<Pending> {
    let mut pending = Vec::new();
    for rs in req.resource_spans {
        let (resource, service) = match &rs.resource {
            Some(r) => resource_blob(&r.attributes),
            // No `Resource` is the same as one with an empty attribute set.
            None => resource_blob(&[]),
        };
        for ss in rs.scope_spans {
            let scope = scope_blob(
                ss.scope
                    .as_ref()
                    .map(|s| (s.name.as_str(), s.version.as_str())),
            );
            pending.push(Pending {
                resource: resource.clone(),
                service: service.clone(),
                scope,
                spans: ss.spans.into_iter().map(span_from).collect(),
            });
        }
    }
    pending
}

/// One span, in the shape the converter needs, from either transport.
///
/// Both protobuf and JSON readers produce this, so the conversion is written
/// once.
#[derive(Debug, Clone, Default)]
pub(super) struct Span {
    pub(super) trace_id: Option<[u8; 16]>,
    pub(super) span_id: Option<[u8; 8]>,
    pub(super) parent_span_id: Option<[u8; 8]>,
    pub(super) trace_state: String,
    pub(super) flags: u32,
    pub(super) name: String,
    pub(super) kind: i32,
    pub(super) start: u64,
    pub(super) end: u64,
    pub(super) attributes: Vec<(String, AttrValue)>,
    pub(super) dropped_attributes_count: u32,
    pub(super) events: Vec<SpanEvent>,
    pub(super) dropped_events_count: u32,
    pub(super) links: Vec<SpanLink>,
    pub(super) dropped_links_count: u32,
    pub(super) status_code: i32,
    pub(super) status_message: String,
}

#[derive(Debug, Clone, Default)]
pub(super) struct SpanEvent {
    pub(super) time: u64,
    pub(super) name: String,
    pub(super) attributes: Vec<(String, AttrValue)>,
    pub(super) dropped_attributes_count: u32,
}

#[derive(Debug, Clone, Default)]
pub(super) struct SpanLink {
    pub(super) trace_id: Option<[u8; 16]>,
    pub(super) span_id: Option<[u8; 8]>,
    pub(super) trace_state: String,
    pub(super) flags: u32,
    pub(super) attributes: Vec<(String, AttrValue)>,
    pub(super) dropped_attributes_count: u32,
}

/// One `ResourceSpans`/`ScopeSpans` pair before its spans have been numbered.
pub(super) struct Pending {
    pub(super) resource: Vec<u8>,
    pub(super) service: String,
    pub(super) scope: Vec<u8>,
    pub(super) spans: Vec<Span>,
}

pub(super) fn span_from(s: trace_proto::Span) -> Span {
    let (status_code, status_message) = match s.status {
        Some(st) => (st.code, st.message),
        None => (0, String::new()),
    };
    Span {
        trace_id: fixed(&s.trace_id),
        span_id: fixed(&s.span_id),
        parent_span_id: fixed(&s.parent_span_id),
        trace_state: s.trace_state,
        flags: s.flags,
        name: s.name,
        kind: s.kind,
        start: s.start_time_unix_nano,
        end: s.end_time_unix_nano,
        attributes: s.attributes.into_iter().map(attr_from).collect(),
        dropped_attributes_count: s.dropped_attributes_count,
        events: s
            .events
            .into_iter()
            .map(|e| SpanEvent {
                time: e.time_unix_nano,
                name: e.name,
                attributes: e.attributes.into_iter().map(attr_from).collect(),
                dropped_attributes_count: e.dropped_attributes_count,
            })
            .collect(),
        dropped_events_count: s.dropped_events_count,
        links: s
            .links
            .into_iter()
            .map(|l| SpanLink {
                trace_id: fixed(&l.trace_id),
                span_id: fixed(&l.span_id),
                trace_state: l.trace_state,
                flags: l.flags,
                attributes: l.attributes.into_iter().map(attr_from).collect(),
                dropped_attributes_count: l.dropped_attributes_count,
            })
            .collect(),
        dropped_links_count: s.dropped_links_count,
        status_code,
        status_message,
    }
}
