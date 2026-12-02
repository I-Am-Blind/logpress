//! Stored rows back into an OTLP trace request.

use super::*;

/// The span id a stored span exports as, derived from its trace and its number.
///
/// Deterministic: the same span derives the same id on every query and across
/// restarts, so a child's `parent_span_id` still resolves. A 64-bit hash
/// truncated to 8 bytes; a thousand spans in one trace collide with
/// probability about 3 in 10^14, checked by
/// `synthesised_ids_do_not_collide_within_a_trace`.
#[allow(dead_code)]
pub(super) fn synth_span_id(trace_id: &[u8; 16], index: u32) -> [u8; 8] {
    let mut buf = [0u8; 20];
    buf[..16].copy_from_slice(trace_id);
    buf[16..].copy_from_slice(&index.to_be_bytes());
    let h = fnv1a64(&buf);
    // OTLP calls an all-zero span id invalid and a consumer may refuse one.
    // One value in 2^64 lands here.
    if h == 0 { 1u64 } else { h }.to_be_bytes()
}

/// Rebuild an `ExportTraceServiceRequest` from stored events. The inverse of
/// [`from_request`].
#[allow(dead_code)]
pub fn to_trace_request(export: &Export) -> ExportTraceServiceRequest {
    let resource_spans = export
        .groups
        .iter()
        .map(|g| trace_proto::ResourceSpans {
            resource: Some(Resource {
                attributes: crate::blob_attributes(&g.resource),
                ..Default::default()
            }),
            scope_spans: vec![trace_proto::ScopeSpans {
                scope: crate::blob_scope(&g.scope),
                spans: rebuild_spans(g),
                ..Default::default()
            }],
            ..Default::default()
        })
        .collect();
    ExportTraceServiceRequest { resource_spans }
}

/// How a child row named its span, in the form the two can be matched on.
#[derive(PartialEq, Eq, Hash, Clone)]
pub(super) enum Owner {
    Index(i64),
    Id(Vec<u8>),
}

pub(super) fn owner(v: &AttrValue) -> Option<Owner> {
    match v {
        AttrValue::Int(i) => Some(Owner::Index(*i)),
        AttrValue::Bytes(b) => Some(Owner::Id(b.clone())),
        _ => None,
    }
}

pub(super) fn rebuild_spans(g: &Group) -> Vec<trace_proto::Span> {
    let mut events: HashMap<Owner, Vec<trace_proto::span::Event>> = HashMap::new();
    let mut links: HashMap<Owner, Vec<trace_proto::span::Link>> = HashMap::new();
    for r in &g.events {
        let ev = &r.event;
        if let Some(o) = find(ev, K_WITHIN).and_then(owner) {
            events.entry(o).or_default().push(trace_proto::span::Event {
                time_unix_nano: ev.time_unix_nano,
                name: body_text(ev),
                attributes: plain_attributes(ev),
                dropped_attributes_count: ev.dropped_attributes_count,
            });
        } else if let Some(o) = find(ev, K_LINK_OF).and_then(owner) {
            links.entry(o).or_default().push(trace_proto::span::Link {
                trace_id: bytes_of(ev, K_LINK_TRACE_ID),
                span_id: bytes_of(ev, K_LINK_SPAN_ID),
                trace_state: str_attr(ev, K_LINK_TRACE_STATE),
                flags: int_attr(ev, K_LINK_FLAGS) as u32,
                attributes: plain_attributes(ev),
                dropped_attributes_count: ev.dropped_attributes_count,
            });
        }
    }

    g.events
        .iter()
        .map(|r| &r.event)
        .filter(|ev| find(ev, K_WITHIN).is_none() && find(ev, K_LINK_OF).is_none())
        .map(|ev| {
            let trace = ev.trace_id.unwrap_or_default();
            let index = find(ev, K_INDEX).and_then(|v| match v {
                AttrValue::Int(i) => Some(*i),
                _ => None,
            });
            let own = match (bytes_of(ev, K_SPAN_ID), index) {
                (id, _) if !id.is_empty() => id,
                (_, Some(i)) => synth_span_id(&trace, i as u32).to_vec(),
                _ => Vec::new(),
            };
            let parent = match (bytes_of(ev, K_PARENT_SPAN_ID), find(ev, K_PARENT)) {
                (id, _) if !id.is_empty() => id,
                (_, Some(AttrValue::Int(p))) => synth_span_id(&trace, *p as u32).to_vec(),
                _ => Vec::new(),
            };
            let key = match index {
                Some(i) => Owner::Index(i),
                None => Owner::Id(own.clone()),
            };
            let status = trace_proto::Status {
                code: int_attr(ev, K_STATUS) as i32,
                message: str_attr(ev, K_STATUS_MESSAGE),
            };
            trace_proto::Span {
                trace_id: ev.trace_id.map(|t| t.to_vec()).unwrap_or_default(),
                span_id: own,
                parent_span_id: parent,
                trace_state: str_attr(ev, K_TRACE_STATE),
                flags: ev.flags,
                name: body_text(ev),
                kind: int_attr(ev, K_KIND) as i32,
                start_time_unix_nano: ev.time_unix_nano,
                end_time_unix_nano: ev.observed_time_unix_nano,
                attributes: plain_attributes(ev),
                dropped_attributes_count: ev.dropped_attributes_count,
                events: events.get(&key).cloned().unwrap_or_default(),
                dropped_events_count: int_attr(ev, K_DROPPED_EVENTS) as u32,
                links: links.get(&key).cloned().unwrap_or_default(),
                dropped_links_count: int_attr(ev, K_DROPPED_LINKS) as u32,
                status: (status != trace_proto::Status::default()).then_some(status),
            }
        })
        .collect()
}

pub(super) fn find<'a>(ev: &'a Event, key: &str) -> Option<&'a AttrValue> {
    ev.attributes.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

pub(super) fn int_attr(ev: &Event, key: &str) -> i64 {
    match find(ev, key) {
        Some(AttrValue::Int(i)) => *i,
        _ => 0,
    }
}

pub(super) fn str_attr(ev: &Event, key: &str) -> String {
    match find(ev, key) {
        Some(AttrValue::Str(s)) => s.clone(),
        _ => String::new(),
    }
}

pub(super) fn bytes_of(ev: &Event, key: &str) -> Vec<u8> {
    match find(ev, key) {
        Some(AttrValue::Bytes(b)) => b.clone(),
        _ => Vec::new(),
    }
}

pub(super) fn body_text(ev: &Event) -> String {
    match &ev.body {
        Body::Text(s) => s.clone(),
        Body::Other(_) => String::new(),
    }
}

/// The producer's own attributes: everything not under the reserved prefix.
///
/// A producer's own `logpress.`-prefixed key is dropped here; the stored row
/// still keeps it.
pub(super) fn plain_attributes(ev: &Event) -> Vec<KeyValue> {
    ev.attributes
        .iter()
        .filter(|(k, _)| !k.starts_with(RESERVED_PREFIX))
        .map(|(k, v)| KeyValue {
            key: k.clone(),
            value: Some(crate::attr_any(v)),
            ..Default::default()
        })
        .collect()
}
