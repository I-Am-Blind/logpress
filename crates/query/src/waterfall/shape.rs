//! Stored rows and half-built spans turned into the report's nodes and
//! lines, and the names for a kind and a status.

use super::*;

pub(super) fn line_of(r: &Row, w: &Window) -> Line {
    Line {
        kind: match r.class() {
            Class::SpanEvent => LineKind::SpanEvent,
            Class::Link => LineKind::Link,
            _ => LineKind::Log,
        },
        time_unix_nano: r.time,
        offset_ns: r.time.saturating_sub(w.start_unix_nano),
        severity: severity_name_for(r.severity),
        service: r.service.clone(),
        body: r.body.clone(),
        span_id: r.span_id.map(|id| logpress_util::fmt::format_hex(&id)),
        linked_trace_id: r.link_trace.clone(),
    }
}

pub(super) fn node_of(i: usize, rows: &[Row], spans: &[Building], w: &Window) -> Node {
    let s = &spans[i];
    let r = &rows[s.row];
    Node {
        kind: NodeKind::Span,
        name: r.body.clone(),
        service: r.service.clone(),
        index: r.index,
        parent: r.parent,
        span_id: r.original.map(|id| logpress_util::fmt::format_hex(&id)),
        start_unix_nano: r.time,
        end_unix_nano: Some(r.end()),
        duration_ns: Some(r.end().saturating_sub(r.time)),
        offset_ns: r.time.saturating_sub(w.start_unix_nano),
        span_kind: r.kind.map(kind_name),
        status: r.status.map(status_name),
        status_message: r.status_message.clone(),
        root_because: s.root_because.clone(),
        lines: s.lines.iter().map(clone_line).collect(),
        children: s
            .children
            .iter()
            .map(|c| node_of(*c, rows, spans, w))
            .collect(),
    }
}

/// A span the log lines name and the store never received.
pub(super) fn unfinished_node(
    id: SpanRef,
    ids: &[usize],
    rows: &[Row],
    w: &Window,
    why: &str,
) -> Node {
    let first = rows[ids[0]].time;
    Node {
        kind: NodeKind::Unfinished,
        name: format!("span {}", named_span(id)),
        service: rows[ids[0]].service.clone(),
        index: match id {
            SpanRef::Index(n) => Some(n),
            SpanRef::Id(_) => None,
        },
        parent: None,
        span_id: match id {
            SpanRef::Index(_) => None,
            SpanRef::Id(raw) => Some(logpress_util::fmt::format_hex(&raw)),
        },
        start_unix_nano: first,
        end_unix_nano: None,
        duration_ns: None,
        offset_ns: first.saturating_sub(w.start_unix_nano),
        span_kind: None,
        status: None,
        status_message: None,
        root_because: Some(why.to_string()),
        lines: ids.iter().map(|i| line_of(&rows[*i], w)).collect(),
        children: Vec::new(),
    }
}

pub(super) fn clone_line(l: &Line) -> Line {
    Line {
        kind: l.kind,
        time_unix_nano: l.time_unix_nano,
        offset_ns: l.offset_ns,
        severity: l.severity,
        service: l.service.clone(),
        body: l.body.clone(),
        span_id: l.span_id.clone(),
        linked_trace_id: l.linked_trace_id.clone(),
    }
}

pub(super) fn depth_of(n: &Node) -> usize {
    1 + n.children.iter().map(depth_of).max().unwrap_or(0)
}

pub(super) fn kind_name(k: i64) -> &'static str {
    match k {
        1 => "INTERNAL",
        2 => "SERVER",
        3 => "CLIENT",
        4 => "PRODUCER",
        5 => "CONSUMER",
        _ => "UNSPECIFIED",
    }
}

pub(super) fn status_name(s: i64) -> &'static str {
    match s {
        1 => "OK",
        2 => "ERROR",
        _ => "UNSET",
    }
}
