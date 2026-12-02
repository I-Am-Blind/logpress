//! What a caller pushes into a decode, and the cheap questions asked of it
//! once per block before any row is built.

use super::*;

/// A closed range of epoch nanoseconds: `since <= t <= until`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeWindow {
    pub since: u64,
    pub until: u64,
}

impl TimeWindow {
    pub(super) fn holds(&self, time: u64) -> bool {
        self.since <= time && time <= self.until
    }

    /// Does this window hold every timestamp in `times`?
    ///
    /// Asked per block, because a window only changes which rows are worth
    /// building where it actually cuts. `--since` a date before the store
    /// began is the common case and it cuts nothing, so it costs one
    /// comparison per block and nothing per row.
    pub(super) fn holds_all(&self, times: &[u64], sorted: bool) -> bool {
        if sorted {
            match (times.first(), times.last()) {
                (Some(first), Some(last)) => self.holds(*first) && self.holds(*last),
                _ => true,
            }
        } else {
            times.iter().all(|t| self.holds(*t))
        }
    }
}

/// Predicates a caller can push into [`decode_block_filtered`], so rows that
/// cannot match are never materialised.
///
/// Building one `Event` costs a template substitution and roughly a dozen
/// heap allocations, which a selective query would otherwise spend on rows
/// it throws away.
///
/// Only content predicates belong here, not time: a REPEAT row differs from
/// its predecessor only in its timestamps, so a content verdict is inherited
/// down a run and a time verdict never can be. [`RowFilter::window`] decides
/// which matching rows are worth *building*, not whether a row matched; the
/// caller still applies it to what comes back.
///
/// [`RowFilter::resources`] belongs here, unlike time: a REPEAT is only ever
/// written for an event matching its predecessor's resource index (see
/// [`Event::same_except_time`]), so a run of repeats names one resource
/// throughout, the same as severity.
///
/// A filter that drops a row it should have kept would return fewer lines
/// than the store holds while reporting success, so no field here ever does.
/// Where one can't decide a row it says so instead of guessing; see
/// [`RowFilter::contains`].
#[derive(Debug, Clone, Copy)]
pub struct RowFilter<'a> {
    /// Substring of the *rendered* body. Tested without rendering it; see
    /// [`crate::drain::TemplateMatcher`], which reads the template's fixed
    /// text once and tests only each row's values against it.
    ///
    /// Two kinds of body can't be tested here: a stacked body appends frames
    /// from the side table, and `Body::Other` is opaque bytes only the caller
    /// can render. Those rows are neither dropped nor counted; they're built
    /// regardless of [`RowFilter::materialise_limit`], and the caller tests
    /// the rendered body itself. [`DecodeStats::rows_unjudged`] counts them.
    ///
    /// Counting them as matches anyway would be wrong: a row query would pay
    /// to build a row it then discards, and a histogram (which never builds
    /// a row, counting from [`DecodedBlock::counted`] instead) would chart
    /// rows that don't match.
    pub contains: Option<&'a str>,
    pub min_severity: Option<i32>,
    pub trace_id: Option<[u8; 16]>,
    /// Which of the block's resources a row may name: bit `i` for entry `i` of
    /// [`DecodedBlock::resources`], set for a resource the caller wants.
    ///
    /// A row's host, service and every other resource attribute live in that
    /// table, not on the row, so the decoder can't read them; the caller can,
    /// before the block is decoded, from [`BlockRefs::resources`]. That turns
    /// "which host?" into "which of these table entries?", answerable here,
    /// where a rejected row is never built or counted.
    ///
    /// A bit the mask doesn't hold rejects the row, so does an index past the
    /// end of the mask: a row naming a resource its own block doesn't have.
    ///
    /// `None` accepts every resource.
    ///
    /// [`BlockRefs::resources`]: crate::block::BlockRefs::resources
    pub resources: Option<&'a Bitmask>,
    /// Stop building `Event`s after this many have been built, while still
    /// evaluating the predicate on every row.
    ///
    /// What makes a histogram cheap: a time-bucketed count needs to know
    /// *that* a row matched and *when*, not what it said, and building the
    /// row is the expensive half. Rows past the limit are reported in
    /// [`DecodedBlock::matched_unmaterialised`] as `(timestamp, resource)`,
    /// 12 bytes against roughly 150 for an `Event`.
    ///
    /// `None` materialises everything, which is what a row query wants.
    pub materialise_limit: Option<usize>,
    /// Take the built rows from the end of the block: the last
    /// `materialise_limit` rows that pass, not the first.
    ///
    /// `--order desc` shows the newest rows, which inside a block are the
    /// last ones. Without this the cap keeps the first rows, so a descending
    /// page would show the oldest rows of the newest block.
    ///
    /// Which rows those are isn't known until every row has been judged, so
    /// this makes the decoder walk the block twice: once to judge, once to
    /// build. Ignored when nothing is capped, or the cap is zero, since
    /// there's no page to take either way.
    pub materialise_last: bool,
    /// Describe every counted row in
    /// [`DecodedBlock::matched_unmaterialised`].
    ///
    /// Turn it off when the count is all that is wanted:
    /// [`DecodedBlock::counted`] and [`DecodedBlock::times`] answer "how many
    /// matched, and when" in 32 KiB per block where the descriptions are 6 MiB.
    /// It has to stay on for a `--group-by` or a `--host` filter, which need
    /// each counted row's own template, severity and resource.
    pub row_details: bool,
    /// The time range the caller is going to keep rows from.
    ///
    /// Only [`RowFilter::materialise_limit`] reads it, and only to pick which
    /// of the matching rows the page is built from. The cap takes rows by
    /// position in the block, not by membership in the window, so a window
    /// near the end of a block can miss every one of the cap's rows: the page
    /// comes back empty while [`DecodedBlock::counted`] shows the query
    /// matched.
    ///
    /// It never decides whether a row matched, so
    /// [`DecodedBlock::counted`] still holds rows outside the window and the
    /// caller still has to apply the range to both the rows it built and the
    /// rows it counted.
    ///
    /// `None` means the caller wants no say in which rows are built, which is
    /// what an unbounded query asks for.
    pub window: Option<TimeWindow>,
    /// Fill [`DecodedBlock::origins`] with each row's template variables.
    ///
    /// `true` is what a repack needs and what the default is, because getting
    /// this wrong silently loses a block's variables rather than failing.
    ///
    /// Costs `V + 1` heap allocations on every built row, and no query path
    /// reads it: the only readers are compaction and forwarding, which
    /// repack a decoded block into a new one and genuinely need the values
    /// back. A query that builds eleven million rows pays for all of them
    /// and looks at none, twice over: once on a decode thread, and again
    /// when the block is dropped on the one thread that walks the results.
    pub need_origins: bool,
}

impl Default for RowFilter<'_> {
    /// No predicates, everything built, and the counted rows described.
    ///
    /// Written out, not derived, because `row_details` defaults to *on*:
    /// callers read the descriptions, and a derived `false` would leave them
    /// counting an empty list and reporting success.
    fn default() -> Self {
        RowFilter {
            contains: None,
            min_severity: None,
            trace_id: None,
            resources: None,
            materialise_limit: None,
            materialise_last: false,
            row_details: true,
            window: None,
            // On, for the same reason `row_details` is: a repack given empty
            // variables writes a block that has silently lost them. A query turns it off explicitly.
            need_origins: true,
        }
    }
}

impl RowFilter<'_> {
    /// Nothing here costs anything to test.
    ///
    /// [`RowFilter::resources`] is not part of this: it is one bitmask
    /// lookup, tested outside the timed section this guards, so a filter
    /// carrying only a resource set still takes the untimed path.
    pub(super) fn is_noop(&self) -> bool {
        self.contains.is_none() && self.min_severity.is_none() && self.trace_id.is_none()
    }

    /// A walk under this filter builds no row, describes none and rejects
    /// none, so every stored row is counted and its timestamp is all a caller
    /// can read of it.
    pub(super) fn counts_every_row(&self) -> bool {
        self.materialise_limit == Some(0)
            && !self.row_details
            && self.is_noop()
            && self.resources.is_none()
    }

    pub(super) fn keeps_resource(&self, resource: u32) -> bool {
        match self.resources {
            Some(want) => want.get(resource as usize),
            None => true,
        }
    }

    /// How many rows the page holds, when there is a page at all.
    ///
    /// A cap of zero has no page: nothing is built, from either end, in or out
    /// of any window, so nothing has to be chosen.
    pub(super) fn page_size(&self) -> Option<usize> {
        self.materialise_limit.filter(|cap| *cap > 0)
    }

    /// Does this set hold every resource in a table of `n`?
    ///
    /// Asked once per block, because a set only changes an answer where the
    /// block holds a resource it rejects. A store that names one host per
    /// block makes `--host` cost a handful of comparisons there and nothing
    /// per row.
    ///
    /// An empty table is not "every resource": its rows name entries it
    /// doesn't have, so the set has to stay on to reject them.
    pub(super) fn holds_every_resource(&self, n: usize) -> bool {
        match self.resources {
            Some(mask) => n > 0 && (0..n).all(|i| mask.get(i)),
            None => true,
        }
    }

    pub(super) fn keep_meta(&self, sev: i32, trace: Option<[u8; 16]>) -> bool {
        if let Some(min) = self.min_severity {
            if sev < min {
                return false;
            }
        }
        if let Some(want) = self.trace_id {
            if trace != Some(want) {
                return false;
            }
        }
        true
    }
}
