//! The shapes the answer is made of -- the report, its window and
//! counts, the tree's nodes and lines, and the findings.

use super::*;

#[derive(Debug, Serialize)]
pub(super) struct Report {
    pub(super) trace_id: String,
    pub(super) window: Window,
    /// Services that put a row in this trace, in the order they first appear.
    pub(super) services: Vec<String>,
    pub(super) counts: Counts,
    pub(super) roots: Vec<Node>,
    /// Log lines with no span id at all, which belong to the request but to no
    /// span in it.
    pub(super) loose_lines: Vec<Line>,
    pub(super) findings: Findings,
    pub(super) scan: Scan,
}

#[derive(Debug, Default, Serialize)]
pub(super) struct Window {
    pub(super) start_unix_nano: u64,
    pub(super) end_unix_nano: u64,
    pub(super) duration_ns: u64,
}

#[derive(Debug, Default, Serialize)]
pub(super) struct Counts {
    pub(super) rows: usize,
    pub(super) spans: usize,
    pub(super) log_lines: usize,
    pub(super) span_events: usize,
    pub(super) links: usize,
    pub(super) services: usize,
    pub(super) depth: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum NodeKind {
    /// A stored span row.
    Span,
    /// A span id the log lines name that no stored span claims: it started and
    /// never finished, so nothing was ever exported for it.
    Unfinished,
}

#[derive(Debug, Serialize)]
pub(super) struct Node {
    pub(super) kind: NodeKind,
    pub(super) name: String,
    pub(super) service: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) index: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) parent: Option<u32>,
    /// The id this span arrived with, when the store has it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) span_id: Option<String>,
    pub(super) start_unix_nano: u64,
    /// Absent on an unfinished span: nothing recorded when it ended, and the
    /// last line it wrote is a lower bound, not an end.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) end_unix_nano: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) duration_ns: Option<u64>,
    pub(super) offset_ns: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) span_kind: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) status: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) status_message: Option<String>,
    /// Why this span is shown at the top, not under its parent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) root_because: Option<String>,
    pub(super) lines: Vec<Line>,
    pub(super) children: Vec<Node>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum LineKind {
    Log,
    SpanEvent,
    Link,
}

#[derive(Debug, Serialize)]
pub(super) struct Line {
    pub(super) kind: LineKind,
    pub(super) time_unix_nano: u64,
    pub(super) offset_ns: u64,
    pub(super) severity: &'static str,
    pub(super) service: String,
    pub(super) body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) span_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) linked_trace_id: Option<String>,
}

/// The cases that make a rebuilt trace less than a clean tree, counted,
/// not glossed over. Every one of them is normal in a real store.
#[derive(Debug, Default, Serialize)]
pub(super) struct Findings {
    /// Spans naming a parent that is not in this trace: a fragment, or the
    /// parent's block has aged out. Each is shown as a root.
    pub(super) orphans: Vec<Orphan>,
    /// Span numbers claimed by more than one span. Nothing under one of these
    /// can be trusted, so children naming it are shown as roots too.
    pub(super) index_collisions: Vec<Collision>,
    /// Span ids the log lines name that no stored span claims.
    pub(super) unfinished: Vec<Unfinished>,
    /// Stored spans whose original id is not in the store, so an unmatched log
    /// span id might be one of them.
    pub(super) spans_with_no_stored_id: usize,
    /// Stored spans that never got a number, so an unmatched log span *number*
    /// might be one of them. The mirror of `spans_with_no_stored_id`, and the
    /// reason the two are counted apart: a line names its span one way or the
    /// other, and only the spans hiding in that same identity can be it.
    pub(super) spans_with_no_number: usize,
    /// Unfinished spans that can be proved: unmatched names beyond the number
    /// of spans that could be hiding behind one, counted once per identity.
    pub(super) unfinished_proved: usize,
    pub(super) lines_attached_to_a_span: usize,
    /// Lines naming a span this trace does not hold, or naming none at all.
    pub(super) lines_not_attached: usize,
    /// Of those, the ones that named their span by the id it arrived with,
    /// not by a number. Zero when ingest numbered every line, since
    /// `ingest.span_ids_original` has nothing to offer a numbered line;
    /// the advice below is conditioned on this.
    pub(super) lines_naming_an_arriving_id: usize,
    /// One row per service, with the span numbers it used. This is where a
    /// collision between two services shows up as data, not just a claim.
    pub(super) index_space: Vec<ServiceIndices>,
    /// Span events and links whose span is not in this trace.
    pub(super) orphan_markers: usize,
    /// Spans whose stored end is before their start.
    pub(super) ends_before_start: usize,
}

#[derive(Debug, Serialize)]
pub(super) struct Orphan {
    pub(super) name: String,
    pub(super) service: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) index: Option<u32>,
    pub(super) parent: u32,
}

#[derive(Debug, Serialize)]
pub(super) struct Collision {
    pub(super) index: u32,
    pub(super) claimed_by: Vec<Claim>,
}

#[derive(Debug, Serialize)]
pub(super) struct Claim {
    pub(super) name: String,
    pub(super) service: String,
}

#[derive(Debug, Serialize)]
pub(super) struct Unfinished {
    pub(super) span_id: String,
    pub(super) lines: usize,
    pub(super) first_line_unix_nano: u64,
    pub(super) last_line_unix_nano: u64,
}

#[derive(Debug, Serialize)]
pub(super) struct ServiceIndices {
    pub(super) service: String,
    pub(super) spans: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) lowest_index: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) highest_index: Option<u32>,
    /// Spans this service stored with no number, which take no part in the
    /// numbering and so cannot collide in it.
    pub(super) unnumbered: usize,
}

/// One span in the tree being built. The `Node` above is what comes out; this
/// is the working form, which holds indices instead of owning children.
pub(super) struct Building {
    pub(super) row: usize,
    pub(super) parent: Option<usize>,
    pub(super) children: Vec<usize>,
    pub(super) root_because: Option<String>,
    pub(super) lines: Vec<Line>,
}
