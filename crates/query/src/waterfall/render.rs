//! The report as a person reads it: the lane, the tree drawn into it,
//! and the findings written underneath.

use super::*;

/// Columns the timeline bar is drawn in.
const LANE: usize = 40;

/// The whole answer as a person reads it.
///
/// Built into lines and returned, not printed as it goes, so a test can
/// read exactly what would have been shown.
pub(super) fn timeline(r: &Report) -> String {
    let mut out: Vec<String> = Vec::new();
    out.push(format!("trace {}", r.trace_id));
    if r.counts.rows == 0 {
        out.push("  nothing stored under this trace id in the window asked for".to_string());
        out.push(format!("  {}", r.scan.explain()));
        return finish(out);
    }
    out.push(format!(
        "  {} from {}",
        duration(r.window.duration_ns),
        format_time(r.window.start_unix_nano)
    ));
    // Span events and links are only mentioned when there are some: a trace
    // carrying neither is the normal case, and two zeroes in the headline read
    // as something missing.
    let mut what = vec![
        logpress_util::fmt::plural(r.counts.spans, "span"),
        logpress_util::fmt::plural(r.counts.log_lines, "log line"),
    ];
    for (n, name) in [
        (r.counts.span_events, "span event"),
        (r.counts.links, "link"),
    ] {
        if n > 0 {
            what.push(logpress_util::fmt::plural(n, name));
        }
    }
    out.push(format!(
        "  {} across {}: {}",
        what.join(", "),
        logpress_util::fmt::plural(r.counts.services, "service"),
        r.services.join(", ")
    ));
    out.push(format!("  {}", r.scan.explain()));
    out.push(String::new());

    for node in &r.roots {
        draw_node(node, 0, &r.window, &mut out);
    }
    for line in &r.loose_lines {
        draw_line(line, 0, &r.window, &mut out);
    }
    findings_text(r, &mut out);
    finish(out)
}

pub(super) fn finish(lines: Vec<String>) -> String {
    let mut s = lines.join("\n");
    s.push('\n');
    s
}

/// Where a note under a row starts: the column the timeline bar is drawn in.
const NOTE_COLUMN: usize = 24;

pub(super) fn draw_node(n: &Node, depth: usize, w: &Window, out: &mut Vec<String>) {
    let bar = match n.end_unix_nano {
        Some(end) => lane(n.start_unix_nano, end, w, false),
        // Nothing recorded an end, so the bar runs to the last line the span
        // wrote -- the last moment it is known to have been alive -- and the
        // arrow says that is a lower bound and not an end.
        None => lane(
            n.start_unix_nano,
            n.lines
                .last()
                .map_or(n.start_unix_nano, |l| l.time_unix_nano),
            w,
            true,
        ),
    };
    let mut label = format!("{}{}", "  ".repeat(depth), n.name);
    if let Some(k) = n.span_kind {
        label.push_str(&format!(" [{k}]"));
    }
    if n.status == Some("ERROR") {
        label.push_str(" [ERROR]");
    }
    out.push(format!(
        "{:>10}  {:>10}  {bar}  {label}  ({})",
        format!("+{}", duration(n.offset_ns)),
        match n.duration_ns {
            Some(d) => duration(d),
            None => "unfinished".to_string(),
        },
        n.service,
    ));
    for note in [n.root_because.as_deref(), n.status_message.as_deref()]
        .into_iter()
        .flatten()
    {
        out.push(format!("{}\u{2514} {note}", " ".repeat(NOTE_COLUMN)));
    }
    // Lines and child spans in one time order, not one group after the
    // other: both happened inside this span, and a timeline that showed
    // every line before every child would put a line written at 18 ms
    // above a child that started at 11 ms.
    let mut under: Vec<(u64, Under)> = n
        .lines
        .iter()
        .map(|l| (l.time_unix_nano, Under::Line(l)))
        .chain(
            n.children
                .iter()
                .map(|c| (c.start_unix_nano, Under::Child(c))),
        )
        .collect();
    under.sort_by_key(|(at, _)| *at);
    for (_, item) in under {
        match item {
            Under::Line(l) => draw_line(l, depth + 1, w, out),
            Under::Child(c) => draw_node(c, depth + 1, w, out),
        }
    }
}

/// What sits under a span in the timeline: a line it wrote, or a span it
/// called.
pub(super) enum Under<'a> {
    Line(&'a Line),
    Child(&'a Node),
}

pub(super) fn draw_line(l: &Line, depth: usize, w: &Window, out: &mut Vec<String>) {
    let mark = match l.kind {
        LineKind::Log => "",
        LineKind::SpanEvent => "event: ",
        LineKind::Link => "link: ",
    };
    let linked = match &l.linked_trace_id {
        Some(t) => format!(" -> trace {t}"),
        None => String::new(),
    };
    out.push(format!(
        "{:>10}  {:>10}  {}  {}{mark}{:<5}  {}{linked}",
        format!("+{}", duration(l.offset_ns)),
        "",
        point(l.time_unix_nano, w),
        "  ".repeat(depth),
        l.severity,
        l.body,
    ));
}

/// Everything about this trace that is not a clean tree, said plainly.
pub(super) fn findings_text(r: &Report, out: &mut Vec<String>) {
    let f = &r.findings;
    let mut said: Vec<String> = Vec::new();
    for c in &f.index_collisions {
        let who: Vec<String> = c
            .claimed_by
            .iter()
            .map(|k| format!("{} in {}", k.name, k.service))
            .collect();
        said.push(format!(
            "span number {} is claimed by {} spans ({}). A number is handed out per trace \
             by the collector that ingests it, so this is two collectors, or one that \
             restarted while the trace was still arriving. Nothing naming it can be placed.",
            c.index,
            c.claimed_by.len(),
            who.join("; ")
        ));
    }
    for o in &f.orphans {
        said.push(format!(
            "{} in {} names parent {}, which is not in this trace: a fragment, or the \
             parent's block has aged out. Shown as a root.",
            o.name, o.service, o.parent
        ));
    }
    if !f.unfinished.is_empty() {
        let ids: Vec<&str> = f.unfinished.iter().map(|u| u.span_id.as_str()).collect();
        let certainty = if r.counts.spans == 0 {
            "This trace stored no span at all, so this is either a request that died \
             before any span finished, or a service that does not export spans."
                .to_string()
        } else if f.unfinished_proved == f.unfinished.len() {
            "A span is exported when it finishes, so lines with no span row are a request \
             that died. Every span stored here is named in the terms these lines name \
             theirs in, so nothing else could be the span they came from."
                .to_string()
        } else {
            format!(
                "A span is exported when it finishes, so lines with no span row are a \
                 request that died -- but a line names its span one way and a stored span \
                 can be kept the other way, so at least {} of these never finished and \
                 the rest may be a span that is here under the identity the line did not \
                 use.",
                f.unfinished_proved
            )
        };
        said.push(format!(
            "{} in the log lines that no stored span claims ({}). {certainty}",
            logpress_util::fmt::plural(f.unfinished.len(), "span id"),
            ids.join(", "),
        ));
    }
    if f.lines_naming_an_arriving_id > 0 && f.spans_with_no_stored_id > 0 {
        said.push(format!(
            "{} could not be put under a span. A line names its span by the eight-byte id \
             its application minted; a span row carries the number that replaced that id, \
             and the id itself only when ingest.span_ids_original is on.",
            logpress_util::fmt::plural(f.lines_not_attached, "log line")
        ));
    }
    if f.orphan_markers > 0 {
        said.push(format!(
            "{} name a span this trace does not hold",
            logpress_util::fmt::plural(f.orphan_markers, "span event or link")
        ));
    }
    if f.ends_before_start > 0 {
        said.push(format!(
            "{} stored an end before its start, and is drawn as lasting nothing",
            logpress_util::fmt::plural(f.ends_before_start, "span")
        ));
    }
    if r.scan.truncated {
        said.push(format!(
            "the scan stopped at --limit, so these {} are part of the trace and not all \
             of it",
            logpress_util::fmt::plural(r.counts.rows, "row")
        ));
    }
    if said.is_empty() {
        return;
    }
    out.push(String::new());
    out.push("findings".to_string());
    for s in said {
        for (i, line) in logpress_util::fmt::textwrap(&s, 74).into_iter().enumerate() {
            out.push(format!("  {}{line}", if i == 0 { "" } else { "  " }));
        }
    }
}

/// The bar for one span: where it starts and ends within the whole request.
pub(super) fn lane(start: u64, end: u64, w: &Window, open: bool) -> String {
    let column = |t: u64| -> usize {
        if w.duration_ns == 0 {
            return 0;
        }
        let offset = t.saturating_sub(w.start_unix_nano) as u128;
        ((offset * LANE as u128) / w.duration_ns as u128) as usize
    };
    let lo = column(start).min(LANE - 1);
    // At least one column: a span shorter than a fortieth of the request is
    // still a span, and an empty bar reads as missing data.
    let hi = column(end).clamp(lo + 1, LANE);
    let mut out = String::with_capacity(LANE * 3);
    for c in 0..LANE {
        out.push(if c >= lo && c < hi { '#' } else { '.' });
    }
    if open {
        // Nothing recorded an end, so the bar runs to the edge and says so.
        out.push('>');
    }
    out
}

/// A single point in the lane, for a line, not a span.
pub(super) fn point(t: u64, w: &Window) -> String {
    let at = if w.duration_ns == 0 {
        0
    } else {
        (((t.saturating_sub(w.start_unix_nano)) as u128 * LANE as u128) / w.duration_ns as u128)
            as usize
    }
    .min(LANE - 1);
    let mut out = String::with_capacity(LANE);
    for c in 0..LANE {
        out.push(if c == at { '|' } else { ' ' });
    }
    out
}

/// A duration a person reads, from nanoseconds.
pub(super) fn duration(ns: u64) -> String {
    match ns {
        0..=999 => format!("{ns}ns"),
        1_000..=999_999 => format!("{:.3}us", ns as f64 / 1e3),
        1_000_000..=999_999_999 => format!("{:.3}ms", ns as f64 / 1e6),
        _ => format!("{:.3}s", ns as f64 / 1e9),
    }
}
