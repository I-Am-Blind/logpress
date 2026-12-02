//! One stored row of a trace: how it names its span, what class of row
//! it is, and reading the fields off an event's attributes.

use super::*;

/// How a row names the span it belongs to.
///
/// Two forms because a span that could not be numbered keeps the id it arrived
/// with, and its own events and links then have to name it that way too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum SpanRef {
    Index(u32),
    Id([u8; 8]),
}

/// What one stored row of the trace is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Class {
    Span,
    /// A `Span.Event`: a point event stored beside its span.
    SpanEvent,
    Link,
    /// A log line, which is every row that is none of the above.
    Line,
}

/// One stored row, with everything the rebuild reads off it.
pub(super) struct Row {
    pub(super) time: u64,
    pub(super) observed: u64,
    pub(super) severity: i32,
    pub(super) body: String,
    pub(super) service: String,
    /// The record's own span-id field. A log line names its span here; a span
    /// row leaves it unset, because eight random bytes are the one shape the
    /// column encodings cannot compress.
    pub(super) span_id: Option<[u8; 8]>,
    pub(super) index: Option<u32>,
    pub(super) parent: Option<u32>,
    /// The id this span arrived with, stored only when asked for or when the
    /// span could not be numbered.
    pub(super) original: Option<[u8; 8]>,
    pub(super) within: Option<SpanRef>,
    pub(super) link_of: Option<SpanRef>,
    /// The span a log line was written inside, as the receiver numbered it.
    pub(super) log_within: Option<SpanRef>,
    pub(super) kind: Option<i64>,
    pub(super) status: Option<i64>,
    pub(super) status_message: Option<String>,
    pub(super) link_trace: Option<String>,
}

impl Row {
    /// `shared` is the event's context: attributes it holds jointly with
    /// other events, which the codec hands over separately, not joined
    /// onto every row. The full set is the context's followed by the
    /// event's own.
    pub(super) fn read(ev: &Event, service: &str, shared: &[(&str, &AttrValue)]) -> Row {
        let get = |key: &str| attr(&ev.attributes, shared, key);
        Row {
            time: ev.time_unix_nano,
            observed: ev.observed_time_unix_nano,
            severity: ev.severity_number,
            body: match &ev.body {
                Body::Text(s) => s.clone(),
                Body::Other(bytes) => logpress_otlp::render_opaque(bytes),
            },
            service: service.to_string(),
            span_id: ev.span_id,
            index: get(K_INDEX).and_then(as_index),
            parent: get(K_PARENT).and_then(as_index),
            original: get(K_SPAN_ID).and_then(as_id),
            within: get(K_WITHIN).and_then(as_span_ref),
            link_of: get(K_LINK_OF).and_then(as_span_ref),
            log_within: get(K_LOG_WITHIN).and_then(as_span_ref),
            kind: get(K_KIND).and_then(as_int),
            status: get(K_STATUS).and_then(as_int),
            status_message: get(K_STATUS_MESSAGE).and_then(as_text),
            link_trace: get(K_LINK_TRACE_ID)
                .and_then(as_bytes)
                .map(logpress_util::fmt::format_hex),
        }
    }

    pub(super) fn class(&self) -> Class {
        if self.within.is_some() {
            Class::SpanEvent
        } else if self.link_of.is_some() {
            Class::Link
        } else if self.index.is_some() || self.original.is_some() {
            Class::Span
        } else {
            Class::Line
        }
    }

    /// Where this row's own reference to a span points, for the two row kinds
    /// that carry one.
    pub(super) fn belongs_to(&self) -> Option<SpanRef> {
        self.within.or(self.link_of)
    }

    /// The span a log line names.
    ///
    /// The number the receiver gave it, and the record's own `span_id`
    /// field for a line stored without one -- the same pair of forms
    /// every other row of a trace names its span with.
    pub(super) fn line_belongs_to(&self) -> Option<SpanRef> {
        self.log_within.or(self.span_id.map(SpanRef::Id))
    }

    pub(super) fn end(&self) -> u64 {
        self.observed.max(self.time)
    }
}

/// The first value stored under `key`, context before the row's own.
///
/// That order is the codec's: a context holds attributes shared by a group of
/// events, and an event's full set is its context's followed by its own. The
/// reserved `logpress.` keys this reads are written before any the producer
/// sent, so the first match is always ours.
pub(super) fn attr<'a>(
    own: &'a [(String, AttrValue)],
    shared: &[(&'a str, &'a AttrValue)],
    key: &str,
) -> Option<&'a AttrValue> {
    shared
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, v)| *v)
        .or_else(|| own.iter().find(|(k, _)| k == key).map(|(_, v)| v))
}

pub(super) fn as_int(v: &AttrValue) -> Option<i64> {
    match v {
        AttrValue::Int(i) => Some(*i),
        _ => None,
    }
}

pub(super) fn as_text(v: &AttrValue) -> Option<String> {
    match v {
        AttrValue::Str(s) => Some(s.clone()),
        _ => None,
    }
}

pub(super) fn as_bytes(v: &AttrValue) -> Option<&[u8]> {
    match v {
        AttrValue::Bytes(b) => Some(b),
        _ => None,
    }
}

/// A span number. Negative and oversized values are refused, not
/// wrapped: `belongs_to` in the ingest path writes -1 for a span that had
/// no id at all, and reading that as a number would invent a parent.
pub(super) fn as_index(v: &AttrValue) -> Option<u32> {
    u32::try_from(as_int(v)?).ok()
}

pub(super) fn as_id(v: &AttrValue) -> Option<[u8; 8]> {
    as_bytes(v)?.try_into().ok()
}

pub(super) fn as_span_ref(v: &AttrValue) -> Option<SpanRef> {
    match v {
        AttrValue::Int(_) => as_index(v).map(SpanRef::Index),
        AttrValue::Bytes(_) => as_id(v).map(SpanRef::Id),
        _ => None,
    }
}
