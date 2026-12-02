//! Turning a query into the row filter the codec pushes down.

use super::*;

/// The predicates and the page size a batch of blocks is decoded with.
///
/// Pushed into the decoder so rows that cannot match are never built into an
/// `Event`. `contains` is tested against the rendered body without
/// rendering it; see `logpress_codec::drain::TemplateMatcher`.
///
/// Time is not a predicate here: a REPEAT row shares its predecessor's
/// verdict regardless of timestamp, so the decoder can only inherit a
/// time-blind verdict. The time check stays in [`keep_built_row`] and
/// [`aggregate_block`], run on every counted row.
///
/// The window is still passed, because a cap that cannot see it would fill
/// the page from the wrong side of a block the window cuts through.
///
/// `--service` and `--host` are predicates too, but the one field this
/// cannot fill: the resources they keep differ per block. The caller
/// resolves both into one mask and sets [`RowFilter::resources`] on the way
/// in; see [`DecodeInputs::decode`].
///
/// `room` caps what each block builds; the rest of its matching rows are
/// counted instead.
pub(super) fn row_filter<'a>(
    opts: &'a QueryOpts,
    pushdown: bool,
    aggregating: bool,
    room: usize,
    window: TimeWindow,
) -> RowFilter<'a> {
    if !pushdown {
        // Building every row here, with pushdown off, is what keeps the A/B
        // a comparison of the same question rather than two different ones.
        return RowFilter::default();
    }
    RowFilter {
        contains: opts.contains.as_deref(),
        min_severity: opts.min_severity,
        trace_id: opts.trace_id,
        // Per block, so it is filled in by `DecodeInputs::decode`.
        resources: None,
        // Caps what gets built: an aggregate and a paged row query both only
        // need `room` rows from each block and count the rest.
        // `DecodeInputs::decode` widens this for the block a cursor resumes
        // into. `--limit 0` means no page, so it stays uncapped; `Some(0)`
        // would tell the decoder to build nothing instead.
        materialise_limit: match aggregating {
            true => Some(room),
            false => (opts.limit > 0 && page_cap_enabled()).then_some(room),
        },
        // Newest-first shows the last rows of a block, not the first.
        materialise_last: opts.newest_first,
        // `--group-by` and `--host` need each counted row's own template,
        // severity and resource, so they pay for per-row descriptions. A
        // plain histogram needs only a match bit and the timestamp column.
        // `--service` needs no description either: its mask already keeps
        // non-matching rows out of the count.
        row_details: opts.group_by.is_some() || opts.host.is_some(),
        // Nothing on this path reads a row's template variables; those are
        // for the repack paths (compaction, forwarding). A query builds the
        // most rows of any caller, so it is the one that should not pay
        // `V + 1` allocations per row for a field it never opens.
        need_origins: origins_forced(),
        // Decides which matching rows a cap keeps; without a cap every
        // matching row is built and the window has nothing to choose
        // between.
        window: Some(window),
    }
}
