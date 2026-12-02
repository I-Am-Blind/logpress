//! The reserved attribute names a span row is written with, and the
//! constants that go beside them.

/// Prefix reserved for fields the event model has no place for. A producer's
/// own key under it is stored, but OTLP export cannot tell the two apart and
/// drops it.
pub const RESERVED_PREFIX: &str = "logpress.";

/// This span's number within its trace: what replaces the arriving span id.
pub const K_INDEX: &str = "logpress.span.index";
/// The parent's number, in the same numbering.
pub const K_PARENT: &str = "logpress.span.parent";
/// The span an event converted from `Span.Event` happened inside.
///
/// An `Int` when that span was numbered, else the raw eight-byte id. Its
/// presence marks the row as a span event, not a span.
pub const K_WITHIN: &str = "logpress.span.within";
/// The span that declared a link, in the same two forms as [`K_WITHIN`].
/// Marks the row as a link.
pub const K_LINK_OF: &str = "logpress.link.of";
/// The span a log line was written inside, in the same two forms as
/// [`K_WITHIN`].
///
/// A log line names its span by the record's `span_id` field; that id is
/// numbered through the same table and stored here. See
/// [`super::number_log_lines`].
pub const K_LOG_WITHIN: &str = "logpress.log.within";
/// The arriving span id, kept only when `ingest.span_ids_original` is on, or
/// when this span could not be numbered. Never indexed.
pub const K_SPAN_ID: &str = "logpress.span.id";
/// The arriving parent span id, on the same terms as [`K_SPAN_ID`].
pub(super) const K_PARENT_SPAN_ID: &str = "logpress.span.parent_id";
/// `SpanKind`, when it is not `UNSPECIFIED`.
pub const K_KIND: &str = "logpress.span.kind";
/// W3C `tracestate`, when it is not empty.
pub(super) const K_TRACE_STATE: &str = "logpress.span.trace_state";
/// `Status.code`, when it is not `UNSET`.
pub const K_STATUS: &str = "logpress.span.status";
/// `Status.message`, when it is not empty.
pub const K_STATUS_MESSAGE: &str = "logpress.span.status_message";
/// `Span.dropped_events_count`, when it is not zero.
pub(super) const K_DROPPED_EVENTS: &str = "logpress.span.dropped_events";
/// `Span.dropped_links_count`, when it is not zero.
pub(super) const K_DROPPED_LINKS: &str = "logpress.span.dropped_links";
/// The linked trace id, on a link row.
pub const K_LINK_TRACE_ID: &str = "logpress.link.trace_id";
/// The linked span id, as it arrived. Names a span in another trace, outside
/// this numbering.
pub(super) const K_LINK_SPAN_ID: &str = "logpress.link.span_id";
/// The link's `tracestate`, when it is not empty.
pub(super) const K_LINK_TRACE_STATE: &str = "logpress.link.trace_state";
/// The link's flags, when they are not zero.
pub(super) const K_LINK_FLAGS: &str = "logpress.link.flags";

/// Appended to the span name for the body of a link row; links have no name
/// of their own. [`K_LINK_OF`] is what identifies the row as a link.
pub(super) const LINK: &str = ":link";

/// OTel severity for INFO, which is what a span is unless it failed.
pub(super) const INFO: i32 = 9;
/// OTel severity for ERROR.
///
/// Set when a span's status is `ERROR`, so it is found by
/// `--min-severity 17` alongside failed log lines. The raw status is still
/// stored under [`K_STATUS`].
pub(super) const ERROR: i32 = 17;

pub(super) const STATUS_CODE_ERROR: i32 = 2;
