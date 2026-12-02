//! What a scan checks before it starts and totals after it ends.

use super::*;

/// Refuse a cursor combined with a histogram or a group-by.
pub(super) fn check_no_cursor_with_aggregate(opts: &QueryOpts) -> Result<()> {
    // Checked here too, since a cursor past `room` would resume into rows
    // the decoder never built and return a page short with no signal why.
    if opts.after.is_some() && (opts.bucket_ns.is_some() || opts.group_by.is_some()) {
        anyhow::bail!(
            "a cursor cannot be combined with a histogram or a group-by: an aggregate \
             counts the whole range and shows a sample of it, and the rows in that \
             sample have no position to resume from"
        );
    }
    Ok(())
}

/// Folds the per-block aggregate `agg`, and the counters' totals when they
/// answered instead, into `st`; labels `--group-by` groups; flushes the
/// result cache; and sets the fields the scan cannot know until every block
/// has been seen (`elapsed_ms`, `aggregating`, `bucket_ns`).
///
/// A counted answer overrides what the page scan counted on its way: the
/// page scan stops at the page, while the counters cover the whole range.
#[allow(clippy::too_many_arguments)]
pub(super) fn finish_stats<'a>(
    st: &mut QueryStats,
    agg: Partial,
    tables: &mut Option<Tables<'a>>,
    store: &'a Store,
    opts: &QueryOpts,
    names: &Interner,
    cache: &mut Option<Cache>,
    aggregating: bool,
    counted: Option<RolledUp>,
    grouped: Option<GroupedCounts>,
    started: Instant,
) -> Result<()> {
    // Everything the threads counted. Zero for a plain row query, which counted
    // its rows as it emitted them.
    st.events_matched += agg.matched;
    st.events_counted_unbuilt += agg.counted_unbuilt;
    st.events_pruned_resource += agg.pruned_resource;
    st.blocks_bucketed_by_popcount += agg.bucketed_by_popcount;
    st.blocks_bucketed_by_scan += agg.bucketed_by_scan;
    st.filter_ms += agg.aggregate_ns as f64 / 1e6;
    st.buckets = agg.buckets.into_map();
    if let Some(axis) = opts.group_by {
        // A `--group-by template` needs the template table for its label even
        // when every block came from cache; no other axis does.
        if !agg.groups.is_empty() && axis == GroupBy::Template && tables.is_none() {
            let (loaded, ms) = Tables::load(store)?;
            st.charge_tables(ms);
            *tables = Some(loaded);
        }
        let miner = tables.as_ref().map(|t| &t.miner);
        st.groups = label_groups(agg.groups, axis, miner, names);
    }
    st.aggregating = aggregating;
    st.bucket_ns = opts.bucket_ns.unwrap_or(0);
    // Counters' answer overrides what the page scan counted: that scan
    // stopped at the page, but a histogram asks about the whole range.
    if let Some(counted) = counted {
        st.buckets = counted.buckets;
        st.events_matched = counted.total;
        st.events_counted_unbuilt = 0;
    }
    // Same substitution and reason, for `--group-by`.
    if let Some(g) = grouped {
        st.groups = g.groups.into_iter().collect();
        st.events_matched = g.total;
        st.events_counted_unbuilt = 0;
    }
    if let Some(c) = cache.as_mut() {
        c.flush();
    }
    st.elapsed_ms = logpress_util::time::ms_since(started);
    Ok(())
}
