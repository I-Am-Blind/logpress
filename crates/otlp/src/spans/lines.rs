//! Numbering the span each log line names, in the numbering its spans took.

use super::*;

/// Number the span each log line names, in the numbering its spans took.
///
/// A log line names its span by the record's `span_id`. That id is replaced
/// by the same number stored under [`K_LOG_WITHIN`], and the field is
/// cleared. A line that arrives before any span of its trace is still
/// numbered, and the span that follows takes the same number for the same
/// id.
///
/// Called where the export is admitted, before the write-ahead log append, so
/// a replay does not number a line twice.
pub fn number_log_lines(export: &mut Export) {
    number_lines(export, &mut lock());
}

pub(super) fn number_lines(export: &mut Export, ids: &mut Renumber) {
    let newest = export
        .groups
        .iter()
        .flat_map(|g| g.events.iter())
        .map(|r| r.event.time_unix_nano.max(r.event.observed_time_unix_nano))
        .max()
        .unwrap_or(0);
    let now = ids.advance(newest);
    ids.sweep(now);
    let keep_originals = ids.settings.keep_original_ids;
    for group in &mut export.groups {
        for record in &mut group.events {
            number_line(&mut record.event, ids, now, keep_originals);
        }
    }
    report_fallbacks(ids.fallbacks + ids.line_fallbacks);
}

pub(super) fn number_line(ev: &mut Event, ids: &mut Renumber, now: u64, keep_originals: bool) {
    let Some(id) = ev.span_id else { return };
    let trace = ev.trace_id.unwrap_or_default();
    let named = match ids.index(now, trace, id) {
        Some(n) => {
            ids.lines_renumbered += 1;
            AttrValue::Int(i64::from(n))
        }
        // The trace has fallen out of the table: a new number could collide
        // with one an earlier span already holds, so keep the arriving id.
        None => {
            ids.line_fallbacks += 1;
            AttrValue::Bytes(id.to_vec())
        }
    };
    if !keep_originals {
        ev.span_id = None;
    }
    // Replaced, not inserted: a record can already carry this key, and the
    // existing and new values must agree.
    ev.attributes.retain(|(k, _)| k != K_LOG_WITHIN);
    ev.attributes.insert(0, (K_LOG_WITHIN.to_string(), named));
}

/// The fields every row of a span shares.
///
/// `span_id` stays `None`: that column has no runs and no deltas to encode.
pub(super) fn skeleton(s: &Span) -> Event {
    Event {
        time_unix_nano: 0,
        observed_time_unix_nano: 0,
        severity_number: INFO,
        severity_text: String::new(),
        body: Body::Text(String::new()),
        attributes: Vec::new(),
        dropped_attributes_count: 0,
        flags: s.flags,
        trace_id: s.trace_id,
        span_id: None,
        resource: UNSET,
        scope: UNSET,
        context: None,
    }
}
