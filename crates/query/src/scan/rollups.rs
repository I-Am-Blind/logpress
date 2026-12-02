//! What the minute counters can answer without opening a block.

use super::*;

/// What the minute counters said a `--group-by` adds up to.
///
/// The sibling of [`RolledUp`]; kept separate because a query can take
/// either path without the other.
pub(super) struct GroupedCounts {
    /// `(label, count)`, largest first, ties broken by label.
    pub(super) groups: Vec<(String, u64)>,
    pub(super) total: u64,
    /// Blocks the edge walk decoded to answer the window's partial minutes.
    /// Zero when no edge minute was left to read: both edges fall on a
    /// minute, or the counters answer an edge minute whole.
    pub(super) edge_blocks: u64,
}

/// The group counts, from the minute counters, when they can answer exactly.
///
/// Refuses what [`histogram_from_rollups`] refuses, for the same reasons,
/// with two differences.
///
/// The window rule still holds: the counters only answer minutes the caller
/// asked the whole of. [`Store::counter_cut`] gives the whole minutes, an
/// edge minute too when its part outside the window provably holds no row,
/// and an edge walk for whatever partial minute is left; there are no
/// buckets here to complicate the edges.
///
/// `--service` is allowed here, unlike in the histogram: the counter carries
/// the service that wrote the row, so it answers exactly either way.
pub(super) fn groups_from_rollups(
    store: &Store,
    opts: &QueryOpts,
    since: u64,
    until: u64,
) -> Result<Option<GroupedCounts>> {
    let axis = match opts.group_by {
        Some(GroupBy::Severity) => logpress_store::GroupAxis::Severity,
        Some(GroupBy::Service) => logpress_store::GroupAxis::Service,
        // Template and host are not keys of `rollup_1m`. Answering them from
        // `block_templates` and `block_resources` would be coarser (block,
        // not minute) and is a separate decision, not a fallthrough.
        _ => return Ok(None),
    };
    // Predicates the counters do not carry. `--service` is absent from this
    // list; see the doc above.
    if opts.contains.is_some() || opts.host.is_some() || opts.trace_id.is_some() {
        return Ok(None);
    }
    // A bucketed query is the histogram's business, and combining the two
    // answers is a different shape than either.
    if opts.bucket_ns.is_some() {
        return Ok(None);
    }
    // A store whose counters were never complete has none to read: asking it
    // is an error rather than an answer.
    if store.rollup_index()? != RollupIndex::Current {
        return Ok(None);
    }
    let q = RollupQuery {
        since_nanos: since,
        until_nanos: until,
        service: opts.service.as_deref(),
        min_severity: opts.min_severity,
    };
    // Counters for every minute the window touches, then the cut deciding
    // which answer exactly, in one call so the order cannot be reversed here.
    let (answer, cut) = store.rollup_groups_cut(axis, &q)?;
    // No minute the counters answer exactly means they contribute nothing and
    // this path is a scan wearing a different name.
    if cut.split.interior.is_none() {
        return Ok(None);
    }
    let edges: Vec<(u64, u64)> = cut.split.edges().collect();
    // Runs before the integrity check below, which is a pass over every day
    // file: this refuses most windows first, on counts the cut already made.
    if !split_beats_the_scan(opts, &cut) {
        return Ok(None);
    }
    if !store.rollup_folded_every_block()? {
        return Ok(None);
    }
    let reach = answer.reach();
    if reach.counters_are_short(since) || reach.raw_is_gone(since) {
        return Ok(None);
    }

    // Summed into one map, not concatenated: a service or severity present
    // at both ends of the window must be one group, not two.
    let mut acc: std::collections::HashMap<String, u64> = answer.groups.into_iter().collect();
    let mut total = answer.total;
    let edge_blocks = store.walk_edge_rows(&edges, &q, |_, service, severity| {
        // Labelled exactly as the interior is, since both halves land in
        // the same map; a different spelling would split one group in two.
        let label = match axis {
            logpress_store::GroupAxis::Severity => {
                logpress_config::severity_name_for(severity).to_string()
            }
            logpress_store::GroupAxis::Service => service.to_string(),
        };
        *acc.entry(label).or_insert(0) += 1;
        total += 1;
    })?;

    let mut groups: Vec<(String, u64)> = acc.into_iter().collect();
    // Largest first, ties by label: re-established because the edges just
    // changed the counts this was sorted by.
    groups.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Ok(Some(GroupedCounts {
        groups,
        total,
        edge_blocks,
    }))
}

/// The histogram `opts` asks for, summed out of the minute counters, or
/// `None` when the counters cannot answer that exact question.
///
/// Each refusal below covers a case where the sum and a scan of the same
/// window would disagree; `None` puts the query back on the scan.
pub(super) fn histogram_from_rollups(
    store: &Store,
    opts: &QueryOpts,
    since: u64,
    until: u64,
) -> Result<Option<RolledUp>> {
    let Some(width) = opts.bucket_ns else {
        return Ok(None);
    };
    // A counted minute must fall inside exactly one bucket. Buckets and
    // minutes both sit on the clock, so only a width of whole minutes works;
    // anything finer the counters do not hold, and an uneven width cuts some.
    if width < BUCKET_NANOS || !width.is_multiple_of(BUCKET_NANOS) {
        return Ok(None);
    }
    // `--service` counters could answer exactly too, but refusing it here
    // changes only cost, not correctness, so it stays refused for simplicity.
    if opts.contains.is_some()
        || opts.host.is_some()
        || opts.service.is_some()
        || opts.trace_id.is_some()
        || opts.group_by.is_some()
    {
        return Ok(None);
    }
    // A store whose counters were never complete would answer zero for the
    // minutes it never counted, indistinguishable from a quiet hour.
    if store.rollup_index()? != RollupIndex::Current {
        return Ok(None);
    }
    let q = RollupQuery {
        since_nanos: since,
        until_nanos: until,
        service: None,
        min_severity: opts.min_severity,
    };
    // Counters for every minute the window touches, then the cut deciding
    // which answer exactly. A minute the window cuts is walked at the edge
    // instead of summed whole, unless the cut proves its outside part empty.
    let (answer, cut) = store.rollup_query_cut(&q)?;
    if cut.split.interior.is_none() {
        return Ok(None);
    }
    let edges: Vec<(u64, u64)> = cut.split.edges().collect();
    // Runs before the integrity check below, for the reason given in
    // `groups_from_rollups`: this check refuses more often and is cheaper.
    if !split_beats_the_scan(opts, &cut) {
        return Ok(None);
    }
    // A store with blocks the counters have not folded yet, true briefly
    // between a block's two commits, would answer short.
    if !store.rollup_folded_every_block()? {
        return Ok(None);
    }
    let reach = answer.reach();
    // Counters starting after the blocks do would under-report; a window
    // whose raw retention has expired reads higher here than a scan could,
    // since counters outlive the blocks.
    if reach.counters_are_short(since) || reach.raw_is_gone(since) {
        return Ok(None);
    }

    // Uses `Buckets` rather than a map of its own, so a range too wide to
    // hold hits the same ceiling and message the scan would give.
    let mut buckets = Buckets::new(width);
    for b in &answer.buckets {
        let at = logpress_store::bucket_start(b.bucket_min);
        buckets.add(buckets.index_of(at), b.n)?;
    }
    // Edge rows go through `index_of`, the scan's own bucketing, so each one
    // lands where the scan would have put it, not merely in the right minute.
    let mut total = answer.total;
    let mut overflowed = None;
    let edge_blocks = store.walk_edge_rows(&edges, &q, |at, _, _| {
        // The same refusal the scan would raise, carried out of a closure
        // that cannot return one.
        if overflowed.is_none() {
            if let Err(e) = buckets.add(buckets.index_of(at), 1) {
                overflowed = Some(e);
                return;
            }
            total += 1;
        }
    })?;
    if let Some(e) = overflowed {
        return Err(e);
    }
    Ok(Some(RolledUp {
        buckets: buckets.into_map(),
        total,
        edge_blocks,
    }))
}
