//! Rebuilding a trace into a tree from the stored parent numbers, with
//! collisions, orphans and cycles reported, not hidden.

use super::*;

/// Put a trace back together from its rows.
///
/// Pure: everything it needs is on the rows, which is what lets the awkward
/// cases be built by hand in a test instead of having to be provoked out of a
/// live store.
pub(super) fn rebuild(trace: [u8; 16], mut rows: Vec<Row>, scan: Scan) -> Report {
    // A trace is small, and the timeline is read in time order. Stable, so rows
    // sharing a timestamp keep the order they were stored in.
    rows.sort_by_key(|r| r.time);

    let window = window_of(&rows);
    let mut findings = Findings::default();
    let mut counts = Counts {
        rows: rows.len(),
        ..Default::default()
    };

    let mut spans: Vec<Building> = Vec::new();
    let mut markers: Vec<usize> = Vec::new();
    let mut lines: Vec<usize> = Vec::new();
    for (i, r) in rows.iter().enumerate() {
        match r.class() {
            Class::Span => spans.push(Building {
                row: i,
                parent: None,
                children: Vec::new(),
                root_because: None,
                lines: Vec::new(),
            }),
            Class::SpanEvent | Class::Link => markers.push(i),
            Class::Line => lines.push(i),
        }
    }
    counts.spans = spans.len();
    counts.span_events = markers
        .iter()
        .filter(|i| rows[**i].class() == Class::SpanEvent)
        .count();
    counts.links = markers.len() - counts.span_events;
    counts.log_lines = lines.len();
    findings.ends_before_start = spans
        .iter()
        .filter(|s| rows[s.row].observed < rows[s.row].time)
        .count();

    let (by_index, collisions) = index_spans(&rows, &spans);
    findings.index_space = index_space(&rows, &spans);
    findings.orphans = link_parents(&rows, &mut spans, &by_index, &collisions);
    findings.index_collisions = collisions;
    break_cycles(&mut spans);

    // Span events and links go under the span they name, by whichever of the
    // two identities that span was stored with.
    let by_original = originals(&rows, &spans);
    for i in markers {
        let target = rows[i].belongs_to().and_then(|r| match r {
            SpanRef::Index(n) => by_index.get(&n).copied(),
            SpanRef::Id(id) => by_original.get(&id).copied(),
        });
        match target {
            Some(s) => spans[s].lines.push(line_of(&rows[i], &window)),
            None => findings.orphan_markers += 1,
        }
    }

    // Log lines go under the span they name, by the same two identities the
    // markers above used. A line that names nothing is loose; a line that
    // names a span this trace does not hold is evidence of a span that
    // never finished, and is kept aside, not dropped.
    let mut unmatched: Vec<(SpanRef, Vec<usize>)> = Vec::new();
    let mut loose: Vec<Line> = Vec::new();
    for i in lines {
        let named = rows[i].line_belongs_to();
        let target = named.and_then(|r| match r {
            SpanRef::Index(n) => by_index.get(&n).copied(),
            SpanRef::Id(id) => by_original.get(&id).copied(),
        });
        match (named, target) {
            (_, Some(s)) => {
                findings.lines_attached_to_a_span += 1;
                spans[s].lines.push(line_of(&rows[i], &window));
            }
            (Some(r), None) => {
                findings.lines_not_attached += 1;
                match unmatched.iter_mut().find(|(k, _)| *k == r) {
                    Some((_, rows)) => rows.push(i),
                    None => unmatched.push((r, vec![i])),
                }
            }
            (None, None) => {
                findings.lines_not_attached += 1;
                loose.push(line_of(&rows[i], &window));
            }
        }
    }
    // What an unmatched line proves depends on which identity it named, so
    // the pigeonhole argument runs once per identity, not once over both.
    // A line naming an arriving id could be any renumbered span that
    // discarded its own, so it proves nothing there. A line naming a
    // number could be any span that never got one. What is left after
    // pairing each unmatched name with a span that could be it is a span
    // this store does not hold at all.
    findings.spans_with_no_stored_id = spans
        .iter()
        .filter(|s| rows[s.row].original.is_none())
        .count();
    findings.spans_with_no_number = spans.iter().filter(|s| rows[s.row].index.is_none()).count();
    let named_by_number = unmatched
        .iter()
        .filter(|(r, _)| matches!(r, SpanRef::Index(_)))
        .count();
    let named_by_id = unmatched.len() - named_by_number;
    findings.unfinished_proved = named_by_number.saturating_sub(findings.spans_with_no_number)
        + named_by_id.saturating_sub(findings.spans_with_no_stored_id);
    findings.lines_naming_an_arriving_id = unmatched
        .iter()
        .filter(|(r, _)| matches!(r, SpanRef::Id(_)))
        .map(|(_, lines)| lines.len())
        .sum();
    for (id, ids) in &unmatched {
        let (Some(&first), Some(&last)) = (ids.first(), ids.last()) else {
            continue;
        };
        findings.unfinished.push(Unfinished {
            span_id: named_span(*id),
            lines: ids.len(),
            first_line_unix_nano: rows[first].time,
            last_line_unix_nano: rows[last].time,
        });
    }
    for s in &mut spans {
        s.lines.sort_by_key(|l| l.time_unix_nano);
    }

    // Children in start order, and roots after them in the same order, so the
    // timeline reads top to bottom as the request ran.
    for i in 0..spans.len() {
        let mut kids = std::mem::take(&mut spans[i].children);
        kids.sort_by_key(|c| (rows[spans[*c].row].time, spans[*c].row));
        spans[i].children = kids;
    }
    let mut roots: Vec<Node> = spans
        .iter()
        .enumerate()
        .filter(|(_, s)| s.parent.is_none())
        .map(|(i, _)| node_of(i, &rows, &spans, &window))
        .collect();
    // Why there is no row for this span, in the terms this trace supports. With
    // spans in the trace, a missing one is a span that never finished. With
    // none at all, nothing here has been shown to export spans in the first
    // place, and claiming a crash would be claiming more than is known.
    let why = if counts.spans > 0 {
        "no stored span claims this id: it started and never finished, so nothing was \
         ever exported for it"
    } else {
        "no span was stored for this trace at all: either the request died before one \
         finished, or nothing here exports spans"
    };
    for (id, ids) in &unmatched {
        roots.push(unfinished_node(*id, ids, &rows, &window, why));
    }
    roots.sort_by_key(|n| n.start_unix_nano);

    counts.depth = roots.iter().map(depth_of).max().unwrap_or(0);
    let services = services_of(&rows);
    counts.services = services.len();

    Report {
        trace_id: logpress_util::fmt::format_hex(&trace),
        window,
        services,
        counts,
        roots,
        loose_lines: loose,
        findings,
        scan,
    }
}

/// When the request started and when it ended.
///
/// Only a span's observed time is an end. A log line's is when the collector
/// received it, which is later than the request by however long the exporter
/// batched, and taking it would stretch every trace by that batch interval.
pub(super) fn window_of(rows: &[Row]) -> Window {
    let start = rows.iter().map(|r| r.time).min().unwrap_or(0);
    let end = rows
        .iter()
        .map(|r| match r.class() {
            Class::Span => r.end(),
            _ => r.time,
        })
        .max()
        .unwrap_or(start);
    Window {
        start_unix_nano: start,
        end_unix_nano: end,
        duration_ns: end.saturating_sub(start),
    }
}

pub(super) fn services_of(rows: &[Row]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for r in rows {
        if !out.contains(&r.service) {
            out.push(r.service.clone());
        }
    }
    out
}

/// Which span holds each number, and every number two spans both claim.
pub(super) fn index_spans(
    rows: &[Row],
    spans: &[Building],
) -> (HashMap<u32, usize>, Vec<Collision>) {
    let mut claims: HashMap<u32, Vec<usize>> = HashMap::new();
    for (i, s) in spans.iter().enumerate() {
        if let Some(n) = rows[s.row].index {
            claims.entry(n).or_default().push(i);
        }
    }
    let mut by_index = HashMap::with_capacity(claims.len());
    let mut collisions = Vec::new();
    for (n, holders) in claims {
        if holders.len() > 1 {
            collisions.push(Collision {
                index: n,
                claimed_by: holders
                    .iter()
                    .map(|i| Claim {
                        name: rows[spans[*i].row].body.clone(),
                        service: rows[spans[*i].row].service.clone(),
                    })
                    .collect(),
            });
            continue;
        }
        by_index.insert(n, holders[0]);
    }
    collisions.sort_by_key(|c| c.index);
    (by_index, collisions)
}

/// A span reference as the report shows it: the number, or the arriving id.
pub(super) fn named_span(r: SpanRef) -> String {
    match r {
        SpanRef::Index(n) => format!("#{n}"),
        SpanRef::Id(id) => logpress_util::fmt::format_hex(&id),
    }
}

/// Spans findable by the id they arrived with.
pub(super) fn originals(rows: &[Row], spans: &[Building]) -> HashMap<[u8; 8], usize> {
    spans
        .iter()
        .enumerate()
        .filter_map(|(i, s)| rows[s.row].original.map(|id| (id, i)))
        .collect()
}

/// What each service did with the numbering, so a collision across two of
/// them can be read off instead of argued about.
pub(super) fn index_space(rows: &[Row], spans: &[Building]) -> Vec<ServiceIndices> {
    let mut out: Vec<ServiceIndices> = Vec::new();
    for s in spans {
        let r = &rows[s.row];
        let i = match out.iter().position(|e| e.service == r.service) {
            Some(i) => i,
            None => {
                out.push(ServiceIndices {
                    service: r.service.clone(),
                    spans: 0,
                    lowest_index: None,
                    highest_index: None,
                    unnumbered: 0,
                });
                out.len() - 1
            }
        };
        let slot = &mut out[i];
        slot.spans += 1;
        match r.index {
            Some(n) => {
                slot.lowest_index = Some(slot.lowest_index.map_or(n, |lo| lo.min(n)));
                slot.highest_index = Some(slot.highest_index.map_or(n, |hi| hi.max(n)));
            }
            None => slot.unnumbered += 1,
        }
    }
    out
}

/// Attach each span to the span its stored parent number names.
///
/// A parent that is not here, and a parent number two spans both claim, both
/// end as roots with the reason recorded. Guessing in either case is how a
/// waterfall shows a tree that never happened.
pub(super) fn link_parents(
    rows: &[Row],
    spans: &mut [Building],
    by_index: &HashMap<u32, usize>,
    collisions: &[Collision],
) -> Vec<Orphan> {
    let mut orphans = Vec::new();
    for i in 0..spans.len() {
        let Some(parent) = rows[spans[i].row].parent else {
            continue;
        };
        if let Some(&p) = by_index.get(&parent) {
            if p != i {
                spans[i].parent = Some(p);
                spans[p].children.push(i);
                continue;
            }
            spans[i].root_because = Some(format!("span {parent} names itself as its parent"));
            continue;
        }
        if let Some(c) = collisions.iter().find(|c| c.index == parent) {
            spans[i].root_because = Some(format!(
                "parent {parent} is claimed by {} spans, so which one is meant is not knowable",
                c.claimed_by.len()
            ));
            continue;
        }
        spans[i].root_because = Some(format!("parent {parent} is not in this trace"));
        orphans.push(Orphan {
            name: rows[spans[i].row].body.clone(),
            service: rows[spans[i].row].service.clone(),
            index: rows[spans[i].row].index,
            parent,
        });
    }
    orphans
}

/// Cut any parent link that closes a loop.
///
/// Numbering cannot produce one on its own, but two collectors numbering
/// the same trace can, and a loop here would be an endless walk, not a
/// wrong picture. Cheap to check, and the alternative failure is a hang.
pub(super) fn break_cycles(spans: &mut [Building]) {
    const UNSEEN: u8 = 0;
    const ON_PATH: u8 = 1;
    const SETTLED: u8 = 2;

    let mut state = vec![UNSEEN; spans.len()];
    let mut path = Vec::new();
    for start in 0..spans.len() {
        if state[start] != UNSEEN {
            continue;
        }
        path.clear();
        let mut at = start;
        loop {
            if state[at] == ON_PATH {
                // The walk has arrived back at a span it is already inside, so
                // the link out of `at` is what closes the loop. Cut it there.
                if let Some(p) = spans[at].parent.take() {
                    spans[p].children.retain(|c| *c != at);
                }
                spans[at].root_because = Some("its parent chain loops back to itself".to_string());
                break;
            }
            if state[at] == SETTLED {
                break;
            }
            state[at] = ON_PATH;
            path.push(at);
            match spans[at].parent {
                Some(p) => at = p,
                None => break,
            }
        }
        for i in &path {
            state[*i] = SETTLED;
        }
    }
}
