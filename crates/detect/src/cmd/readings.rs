//! What one run read, and the request paths it saw.

use super::*;

/// One request's lines, as the scan finds them, before they are put in order.
pub(super) struct Trace {
    pub(super) service: u32,
    /// `(timestamp, step)`, in whatever order the blocks gave them up.
    pub(super) steps: Vec<(u64, Step)>,
}

/// What was read to answer this.
///
/// Here so that "the default detectors decode no block" is a number, not
/// just a claim about the code.
#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct Reads {
    pub meta_db_opened: u32,
    pub rollup_rows_read: u64,
    pub day_files_opened: u32,
    pub block_payloads_read: u64,
    pub block_bytes_read: u64,
    pub events_decoded: u64,
    pub requests_seen: u64,
    pub metric_points_seen: u64,
    /// Metric rows a block handed over that fall outside the scanned range.
    pub metric_points_outside_the_range: u64,
    pub declared_records_seen: u64,
    /// Rows the miner never gave a template to, and which are therefore not
    /// part of any request path. Reported, not assumed away: a store whose
    /// lines mostly overflow the miner has paths built from what is left.
    pub untemplated_rows_skipped: u64,
}

/// What the path registry holds, for the report's own summary.
///
/// How concentrated the traffic is on a handful of paths, and how many
/// paths are new. Both are read from the registry and cost no second pass.
#[derive(Debug)]
pub struct Paths {
    pub distinct: usize,
    /// Counter rows the registry would store. The half that can run away:
    /// distinct paths times buckets, against distinct paths for the lifetime
    /// rows.
    pub counter_rows: usize,
    /// Share of requests taken on the ten busiest paths.
    pub top_ten_share: f64,
    /// Paths whose first sighting ever fell inside the reported window.
    pub first_seen_in_window: usize,
    /// The busiest paths, with how often each was taken inside the window.
    pub busiest: Vec<(String, u64, u64)>,
}

/// The path half of a `detect` report, over the closed window `[from, to]`.
///
/// `to` is closed, because every `--until` in the product is: the minute
/// holding `until` is in the range the counters answer for, and so are the
/// rows after `until` in that minute. The registry counts half-open (see
/// [`Registry::count_in`]), so the conversion has to happen somewhere, and
/// this is the only place both of its half-open queries are called from.
///
/// Passing `until` straight through would stop the path counters at the
/// last whole bucket before it: with an hour grain and a `--until` on the
/// hour, a path rule would read an hour less than the volume rule beside
/// it, over what the report presents as one window.
pub(super) fn paths_seen(registry: &Registry, from: u64, to: u64) -> Paths {
    let end = to.saturating_add(1);
    let top = registry.top(ANY_ROUTE, 10);
    let total: u64 = registry
        .iter_paths()
        .map(|(_, _, s)| s.lifetime_count)
        .sum();
    Paths {
        distinct: registry.path_rows(),
        counter_rows: registry.bucket_rows(),
        top_ten_share: if total == 0 {
            0.0
        } else {
            top.iter().map(|(_, s)| s.lifetime_count).sum::<u64>() as f64 / total as f64
        },
        first_seen_in_window: registry.first_seen_between(from, end).len(),
        busiest: top
            .iter()
            .map(|(fp, s)| {
                (
                    fp.to_string(),
                    s.lifetime_count,
                    registry.count_in(ANY_ROUTE, *fp, from, end),
                )
            })
            .collect(),
    }
}
