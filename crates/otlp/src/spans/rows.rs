//! One span as the rows it becomes: the span itself, its events and its
//! links.

use super::*;

/// What one span's ids became. `None` means the number was not available and
/// the arriving id has to be stored instead.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Numbering {
    pub(super) index: Option<u32>,
    pub(super) parent: Option<u32>,
}

pub(super) fn convert(pending: Vec<Pending>, ids: &mut Renumber) -> Export {
    let newest = pending
        .iter()
        .flat_map(|p| p.spans.iter())
        .map(|s| s.start.max(s.end))
        .max()
        .unwrap_or(0);
    let now = ids.advance(newest);
    ids.sweep(now);
    let keep_originals = ids.settings.keep_original_ids;

    let mut groups = Vec::with_capacity(pending.len());
    for p in pending {
        let mut rows = Vec::with_capacity(p.spans.len());
        for span in &p.spans {
            let trace = span.trace_id.unwrap_or_default();
            // The span's own id first, then its parent's: numbering follows
            // the request order, not the tree.
            let n = Numbering {
                index: span.span_id.and_then(|id| ids.index(now, trace, id)),
                parent: span.parent_span_id.and_then(|id| ids.index(now, trace, id)),
            };
            if span.span_id.is_some() {
                if n.index.is_some() {
                    ids.renumbered += 1;
                } else {
                    ids.fallbacks += 1;
                }
            }
            push_rows(span, &n, keep_originals, &mut rows);
        }
        groups.push(Group {
            resource: p.resource,
            service: p.service,
            scope: p.scope,
            events: in_push_order(rows),
        });
    }
    report_fallbacks(ids.fallbacks + ids.line_fallbacks);
    Export { groups }
}

/// Warn the first time a row keeps a real id, and again at each order of
/// magnitude. `total` counts spans and log lines together.
pub(super) fn report_fallbacks(total: u64) {
    if total == 0 {
        return;
    }
    let mut step = 1u64;
    while step * 10 <= total {
        step *= 10;
    }
    if REPORTED.swap(step, Ordering::Relaxed) < step {
        tracing::warn!(
            "{total} row(s) kept their original id because their trace had fallen out of \
             the renumbering table; raise ingest.span_id_traces or ingest.span_id_ttl_secs \
             if this keeps rising"
        );
    }
}

/// Put a group's events in the order they will be pushed into the block.
///
/// A trace's events stay together, in the order the first of them happened.
/// `ROLE_TRACEID` is run-length encoded, and a trace's events are the run.
/// Ordering traces by their own start, not arrival order, keeps
/// `--newest-first` true to within the length of one trace.
pub(super) fn in_push_order(mut events: Vec<Record>) -> Vec<Record> {
    let mut rank: HashMap<Option<[u8; 16]>, (u64, usize)> = HashMap::new();
    for r in &events {
        let next = rank.len();
        rank.entry(r.event.trace_id)
            .and_modify(|(first, _)| *first = (*first).min(r.event.time_unix_nano))
            .or_insert((r.event.time_unix_nano, next));
    }
    events.sort_by_key(|r| (rank[&r.event.trace_id], r.event.time_unix_nano));
    events
}

pub(super) fn push_rows(s: &Span, n: &Numbering, keep_originals: bool, out: &mut Vec<Record>) {
    let (start, end) = timestamps(s);
    out.push(Record::new(span_row(s, n, keep_originals, start, end)));
    for e in &s.events {
        out.push(Record::new(event_row(s, e, n)));
    }
    for l in &s.links {
        out.push(Record::new(link_row(s, l, n, start)));
    }
}

/// OTLP allows either end of a span to be zero. A zero stored here would sort
/// the span to the epoch and wreck block pruning, so each end falls back to
/// the other.
pub(super) fn timestamps(s: &Span) -> (u64, u64) {
    match (s.start, s.end) {
        (0, end) => (end, end),
        (start, 0) => (start, start),
        pair => pair,
    }
}

/// The span itself: name as the body, start as the timestamp, end as the
/// observed time. The block writes `observed - timestamp`, so the duration goes
/// to disk as the small number it is.
pub(super) fn span_row(
    s: &Span,
    n: &Numbering,
    keep_originals: bool,
    start: u64,
    end: u64,
) -> Event {
    let mut attributes = Vec::with_capacity(s.attributes.len() + 8);
    if let Some(i) = n.index {
        attributes.push((K_INDEX.to_string(), AttrValue::Int(i64::from(i))));
    }
    if let Some(p) = n.parent {
        attributes.push((K_PARENT.to_string(), AttrValue::Int(i64::from(p))));
    }
    // The arriving id when the number is not there to replace it, or when the
    // operator asked for both.
    if let Some(id) = s.span_id.filter(|_| keep_originals || n.index.is_none()) {
        attributes.push((K_SPAN_ID.to_string(), AttrValue::Bytes(id.to_vec())));
    }
    if let Some(id) = s
        .parent_span_id
        .filter(|_| keep_originals || n.parent.is_none())
    {
        attributes.push((K_PARENT_SPAN_ID.to_string(), AttrValue::Bytes(id.to_vec())));
    }
    if s.kind != 0 {
        attributes.push((K_KIND.to_string(), AttrValue::Int(i64::from(s.kind))));
    }
    if !s.trace_state.is_empty() {
        attributes.push((
            K_TRACE_STATE.to_string(),
            AttrValue::Str(s.trace_state.clone()),
        ));
    }
    if s.status_code != 0 {
        attributes.push((
            K_STATUS.to_string(),
            AttrValue::Int(i64::from(s.status_code)),
        ));
    }
    if !s.status_message.is_empty() {
        attributes.push((
            K_STATUS_MESSAGE.to_string(),
            AttrValue::Str(s.status_message.clone()),
        ));
    }
    if s.dropped_events_count != 0 {
        attributes.push((
            K_DROPPED_EVENTS.to_string(),
            AttrValue::Int(i64::from(s.dropped_events_count)),
        ));
    }
    if s.dropped_links_count != 0 {
        attributes.push((
            K_DROPPED_LINKS.to_string(),
            AttrValue::Int(i64::from(s.dropped_links_count)),
        ));
    }
    attributes.extend(s.attributes.iter().cloned());

    Event {
        time_unix_nano: start,
        observed_time_unix_nano: end,
        severity_number: if s.status_code == STATUS_CODE_ERROR {
            ERROR
        } else {
            INFO
        },
        body: Body::Text(s.name.clone()),
        attributes,
        dropped_attributes_count: s.dropped_attributes_count,
        ..skeleton(s)
    }
}

pub(super) fn event_row(s: &Span, e: &SpanEvent, n: &Numbering) -> Event {
    let mut attributes = Vec::with_capacity(e.attributes.len() + 1);
    attributes.push((K_WITHIN.to_string(), belongs_to(s, n)));
    attributes.extend(e.attributes.iter().cloned());
    Event {
        time_unix_nano: e.time,
        observed_time_unix_nano: e.time,
        // The event's own name, unprefixed: an ordinary point event whose span
        // is already on the row.
        body: Body::Text(e.name.clone()),
        attributes,
        dropped_attributes_count: e.dropped_attributes_count,
        ..skeleton(s)
    }
}

/// A link, as an event at the span's start.
///
/// Links carry no timestamp of their own; the span's start is the only time
/// true of them.
pub(super) fn link_row(s: &Span, l: &SpanLink, n: &Numbering, start: u64) -> Event {
    let mut attributes = Vec::with_capacity(l.attributes.len() + 5);
    attributes.push((K_LINK_OF.to_string(), belongs_to(s, n)));
    if let Some(id) = l.trace_id {
        attributes.push((K_LINK_TRACE_ID.to_string(), AttrValue::Bytes(id.to_vec())));
    }
    if let Some(id) = l.span_id {
        attributes.push((K_LINK_SPAN_ID.to_string(), AttrValue::Bytes(id.to_vec())));
    }
    if !l.trace_state.is_empty() {
        attributes.push((
            K_LINK_TRACE_STATE.to_string(),
            AttrValue::Str(l.trace_state.clone()),
        ));
    }
    if l.flags != 0 {
        attributes.push((K_LINK_FLAGS.to_string(), AttrValue::Int(i64::from(l.flags))));
    }
    attributes.extend(l.attributes.iter().cloned());
    Event {
        time_unix_nano: start,
        observed_time_unix_nano: start,
        body: Body::Text(format!("{}{LINK}", s.name)),
        attributes,
        dropped_attributes_count: l.dropped_attributes_count,
        ..skeleton(s)
    }
}

/// How a child row names the span it belongs to: the number when there is one,
/// and the arriving id when there is not.
pub(super) fn belongs_to(s: &Span, n: &Numbering) -> AttrValue {
    match (n.index, s.span_id) {
        (Some(i), _) => AttrValue::Int(i64::from(i)),
        (None, Some(id)) => AttrValue::Bytes(id.to_vec()),
        (None, None) => AttrValue::Int(-1),
    }
}
