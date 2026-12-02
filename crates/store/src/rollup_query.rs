//! Answering a count from the minute counters, reading no block.
//!
//! An alert rule asking "errors in service X over the last five minutes"
//! touches a few hundred rows of one index. Two of the four `--group-by` axes
//! are answerable the same way, since they are the table's own keys.
//!
//! Every answer carries how far it reaches: a zero from a range the counters
//! cover means nothing matched, a zero outside that range means nothing is
//! known. [`RollupReach`] makes that distinction once for every command.

use super::buckets::{
    answered_buckets, bucket_end, bucket_of, bucket_start, split_window, split_window_folding,
    widening, EmptyWidening, WindowSplit,
};
use super::decode::walk_rows;
use super::retention::Deletions;
use super::{BlockScan, Store};
use anyhow::Result;
use logpress_util::time::day_start_nanos;
use rusqlite::params;
use std::collections::HashMap;

/// A count query of the shape an alert rule or a dashboard issues.
///
/// Every field beyond the range narrows the answer; leaving one unset counts
/// everything.
#[derive(Debug, Default, Clone, Copy)]
pub struct RollupQuery<'a> {
    pub since_nanos: u64,
    pub until_nanos: u64,
    pub service: Option<&'a str>,
    /// Rows at this OTLP severity number or above.
    pub min_severity: Option<i32>,
}

/// One minute of a rollup answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RollupBucket {
    pub bucket_min: u32,
    pub n: u64,
}

/// What the rollup can say about a range, and what it cannot.
///
/// A zero from a range the rollup covers means nothing matched; a zero from a
/// range it does not cover means nothing is known.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RollupAnswer {
    /// Minutes with a non-zero count, ascending. Empty minutes are left out.
    pub buckets: Vec<RollupBucket>,
    pub total: u64,
    /// The range this store's rollup holds anything at all for. `None` on a
    /// store that has never written a rollup row.
    pub coverage: Option<(u64, u64)>,
    /// The first moment of the earliest UTC day a surviving block file covers,
    /// so a caller can say how far back the raw goes. `None` when no day file
    /// survives.
    ///
    /// A day, not an event, because retention deletes a whole day file and
    /// sharpening it would mean opening one.
    pub raw_from: Option<u64>,
    /// The newest timestamp a row retention has deleted can carry. `None`
    /// while retention has deleted no block this store recorded.
    pub deleted_through: Option<u64>,
}

/// The axis a `--group-by` counts on, when the minute counters can answer it.
///
/// Two of the four: the other two are not keys of `rollup_1m`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupAxis {
    Severity,
    Service,
}

/// Per-group counts from the minute counters. See [`Store::rollup_groups`].
#[derive(Debug)]
pub struct GroupAnswer {
    /// `(label, count)`, largest first, ties broken by label.
    pub groups: Vec<(String, u64)>,
    pub total: u64,
    /// The range this store's rollup holds anything at all for.
    pub coverage: Option<(u64, u64)>,
    /// The first moment of the earliest surviving day file.
    pub raw_from: Option<u64>,
    /// The newest timestamp a row retention has deleted can carry.
    pub deleted_through: Option<u64>,
}

impl GroupAnswer {
    /// The same reach a [`RollupAnswer`] carries, so one set of trust rules
    /// covers both. See [`RollupReach`].
    pub fn reach(&self) -> RollupReach {
        RollupReach {
            counters: self.coverage,
            raw_from: self.raw_from,
            deleted_through: self.deleted_through,
        }
    }
}

impl RollupAnswer {
    /// How far this answer reaches, which is where every question about how
    /// far it can be trusted is answered. See [`RollupReach`].
    pub fn reach(&self) -> RollupReach {
        RollupReach {
            counters: self.coverage,
            raw_from: self.raw_from,
            deleted_through: self.deleted_through,
        }
    }
}

/// How far a rollup answer reaches: the range the counters hold, the range the
/// blocks behind them still exist for, and how far the rows retention deleted
/// reached.
///
/// Every command that reads a counter asks the same two questions of it, so
/// they agree about whether a window is trustworthy.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RollupReach {
    /// The range this store's counters hold anything at all for. `None` on a
    /// store that has never written a rollup row.
    pub counters: Option<(u64, u64)>,
    /// The first moment of the earliest UTC day a surviving block file covers,
    /// so a caller can say how far back the raw goes. `None` when no day file
    /// survives.
    ///
    /// A day, not an event, because retention deletes a whole day file and
    /// sharpening it would mean opening one.
    pub raw_from: Option<u64>,
    /// The newest timestamp a row retention has deleted can carry: the
    /// greatest `ts_max` among the blocks of every day file it has deleted.
    /// `None` while retention has deleted no block this store recorded.
    ///
    /// A block is filed under the day its oldest row falls in and can hold
    /// rows of any later day, so deleted rows can reach past `raw_from`, as
    /// far as this.
    pub deleted_through: Option<u64>,
}

/// Nanoseconds in a UTC day, for comparing a minute against a day file.
const DAY_NANOS: u64 = 86_400_000_000_000;

/// A window cut for the minute counters, and the block counts the cut was
/// decided on. See [`Store::counter_cut`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CounterCut {
    /// Which parts of the window's widening provably hold no row: the part of
    /// the minute `since` falls in before `since`, and the part of the minute
    /// `until` falls in after `until`.
    pub empty: EmptyWidening,
    /// The window cut into the minutes the counters answer and the edges they
    /// do not. An edge minute whose part outside the window provably holds no
    /// row is in the interior; only the other edges are left to be read from
    /// rows.
    pub split: WindowSplit,
    /// Blocks whose time range overlaps the window.
    ///
    /// Counted only when `split` has an edge, and zero otherwise, as is
    /// `edge_blocks`: a cut with nothing left to read has no cost to weigh.
    pub window_blocks: u64,
    /// Blocks whose time range overlaps an edge of `split`, summed over its
    /// edges, so a block reaching both edges is counted twice.
    pub edge_blocks: u64,
}

/// The minutes a window touches, grouped the way a counter read made before
/// its cut has to keep them apart.
///
/// `body` is every minute lying wholly inside the window. `head` is the minute
/// `since` cuts, when it cuts one; `tail` is the minute `until` cuts, when it
/// cuts one other than `head`. Whatever the cut decides, its interior is
/// `body` plus `head` when the interior starts there and `tail` when it ends
/// there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TouchedMinutes {
    body: Option<(u32, u32)>,
    head: Option<u32>,
    tail: Option<u32>,
}

impl TouchedMinutes {
    fn of(since_nanos: u64, until_nanos: u64) -> Self {
        let wide = widening(since_nanos, until_nanos);
        let head = wide.before.map(|_| bucket_of(since_nanos));
        let tail = wide
            .after
            .map(|_| bucket_of(until_nanos))
            .filter(|m| Some(*m) != head);
        TouchedMinutes {
            body: split_window(since_nanos, until_nanos).interior,
            head,
            tail,
        }
    }
}

impl RollupReach {
    /// Whether the requested range starts before the rollup covers anything:
    /// a zero here then means "not known", not "did not happen".
    fn incomplete_before(&self, since_nanos: u64) -> bool {
        match self.counters {
            Some((from, _)) => since_nanos < from,
            None => true,
        }
    }

    /// Whether the raw this range summarises has been deleted, so these counts
    /// can no longer be re-derived from blocks.
    fn raw_gone_before(&self, since_nanos: u64) -> bool {
        match self.raw_from {
            Some(from) => since_nanos < from,
            None => true,
        }
    }

    /// Whether this store holds blocks the counters never counted, so an
    /// answer from `since_nanos` is a lower bound, not an answer.
    ///
    /// Asking further back than the store goes is not a gap: there is nothing
    /// there to have missed.
    ///
    /// Compared by day, since `raw_from` is the start of a day file while the
    /// counters start at a minute; comparing them directly would report a gap
    /// on every store whose first event is not at midnight.
    pub fn counters_are_short(&self, since_nanos: u64) -> bool {
        let missed_blocks = match (self.counters, self.raw_from) {
            (Some((counters_from, _)), Some(raw_from)) => {
                counters_from / DAY_NANOS > raw_from / DAY_NANOS
            }
            (None, Some(_)) => true,
            _ => false,
        };
        self.incomplete_before(since_nanos) && missed_blocks
    }

    /// Whether retention has taken the blocks behind part of this range: the
    /// count is still exact, but nothing can show the lines behind it.
    ///
    /// True when counters predate the oldest surviving day file for a range
    /// starting before that file, or when the range starts at or before
    /// `deleted_through`, which reaches rows a deleted block held past the day
    /// it was filed under.
    pub fn raw_is_gone(&self, since_nanos: u64) -> bool {
        match (self.counters, self.raw_from) {
            // Every day file gone, counters still here: `raw_gone_before`
            // with no `raw_from` answers exactly this case.
            (Some(_), None) => self.raw_gone_before(since_nanos),
            (Some((counters_from, _)), Some(raw_from)) => {
                (counters_from / DAY_NANOS < raw_from / DAY_NANOS && since_nanos < raw_from)
                    || self
                        .deleted_through
                        .is_some_and(|through| since_nanos <= through)
            }
            _ => false,
        }
    }
}

impl Store {
    /// Answers a count query from the rollup, reading no block.
    ///
    /// An alert rule asking "errors in service X over the last five minutes"
    /// touches a few hundred rows of one index.
    pub fn rollup_query(&self, q: &RollupQuery<'_>) -> Result<RollupAnswer> {
        self.require_rollup()?;
        let (from, to) = answered_buckets(q.since_nanos, q.until_nanos);
        let mut sql = String::from(
            "SELECT bucket_min, sum(n) FROM rollup_1m \
             WHERE bucket_min >= ?1 AND bucket_min <= ?2",
        );
        let mut args: Vec<i64> = vec![from as i64, to as i64];
        if let Some(service) = q.service {
            // An unknown service name is not an error and not a zero: it is a
            // service this store has never seen, and no row can match it.
            let Some(id) = self.service_id(service)? else {
                return self.empty_answer();
            };
            args.push(id);
            sql.push_str(&format!(" AND service_id = ?{}", args.len()));
        }
        if let Some(min) = q.min_severity {
            args.push(min as i64);
            sql.push_str(&format!(" AND severity >= ?{}", args.len()));
        }
        sql.push_str(" GROUP BY bucket_min ORDER BY bucket_min");

        // Cached: an alert rule issues the same handful of shapes repeatedly,
        // and recompiling the statement each time costs more than running it.
        let mut stmt = self.meta.prepare_cached(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(args))?;
        let mut answer = self.empty_answer()?;
        while let Some(r) = rows.next()? {
            let n = r.get::<_, i64>(1)? as u64;
            answer.buckets.push(RollupBucket {
                bucket_min: r.get::<_, i64>(0)? as u32,
                n,
            });
            answer.total += n;
        }
        Ok(answer)
    }

    /// Per-group counts from the minute counters, reading no block.
    ///
    /// `rollup_1m` is keyed `(bucket_min, service_id, severity)`, so severity
    /// and service are a `GROUP BY` away; the severity column is the raw OTLP
    /// number, so this is exact, not an approximation.
    ///
    /// Template and host are not keys of this table, so they are not an axis
    /// here: `block_templates` and `block_resources` hold them at block
    /// granularity instead.
    ///
    /// Carries the same coverage and raw span [`RollupAnswer`] does, so a
    /// caller applies the same trust rules.
    pub fn rollup_groups(&self, axis: GroupAxis, q: &RollupQuery<'_>) -> Result<GroupAnswer> {
        self.require_rollup()?;
        let mut acc = HashMap::new();
        let total = self.add_groups(axis, q, &mut acc)?;
        self.groups_answer(acc, total)
    }

    /// Adds the per-group counts of the minutes `q` answers for into `acc`,
    /// and returns how many rows that was.
    ///
    /// Factored out of [`Store::rollup_groups`] so [`Store::rollup_groups_cut`]
    /// can sum several ranges of minutes into one answer.
    fn add_groups(
        &self,
        axis: GroupAxis,
        q: &RollupQuery<'_>,
        acc: &mut HashMap<String, u64>,
    ) -> Result<u64> {
        let (from, to) = answered_buckets(q.since_nanos, q.until_nanos);
        // LEFT JOIN, not INNER: silently losing a whole group to a missing
        // `services` row is worse than naming it `unknown`.
        let mut sql = String::from(match axis {
            GroupAxis::Severity => {
                "SELECT r.severity, r.n FROM rollup_1m r                  WHERE r.bucket_min >= ?1 AND r.bucket_min <= ?2"
            }
            GroupAxis::Service => {
                "SELECT coalesce(s.name, ?3), r.n FROM rollup_1m r                  LEFT JOIN services s ON s.id = r.service_id                  WHERE r.bucket_min >= ?1 AND r.bucket_min <= ?2"
            }
        });
        let mut args: Vec<rusqlite::types::Value> = vec![(from as i64).into(), (to as i64).into()];
        if matches!(axis, GroupAxis::Service) {
            args.push(logpress_codec::resource::UNKNOWN_SERVICE.to_string().into());
        }
        if let Some(service) = q.service {
            // A service this store has never seen: no row can match it.
            let Some(id) = self.service_id(service)? else {
                return Ok(0);
            };
            args.push(id.into());
            sql.push_str(&format!(" AND r.service_id = ?{}", args.len()));
        }
        if let Some(min) = q.min_severity {
            args.push((min as i64).into());
            sql.push_str(&format!(" AND r.severity >= ?{}", args.len()));
        }
        // No `GROUP BY`: grouping by severity or service groups on a column
        // that isn't the leading key, which SQLite answers with a temporary
        // B-tree over every row in range. Summing in a map here costs one
        // pass and no sort instead.

        let mut stmt = self.meta.prepare_cached(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(args))?;
        let mut total = 0u64;
        while let Some(r) = rows.next()? {
            let n = r.get::<_, i64>(1)? as u64;
            let label = match axis {
                // A pure function of the number: no miner, interner or day
                // file needed.
                GroupAxis::Severity => {
                    logpress_config::severity_name_for(r.get::<_, i64>(0)? as i32).to_string()
                }
                GroupAxis::Service => r.get::<_, String>(0)?,
            };
            *acc.entry(label).or_insert(0) += n;
            total += n;
        }
        Ok(total)
    }

    /// Summed group counts as a [`GroupAnswer`], with the reach every group
    /// answer carries.
    fn groups_answer(&self, acc: HashMap<String, u64>, total: u64) -> Result<GroupAnswer> {
        let mut answer = self.empty_groups()?;
        answer.groups = acc.into_iter().collect();
        answer.total = total;
        // Largest first, and by label where two tie, so the order does not
        // depend on how SQLite happened to walk the index.
        answer
            .groups
            .sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        Ok(answer)
    }

    fn empty_groups(&self) -> Result<GroupAnswer> {
        Ok(GroupAnswer {
            groups: Vec::new(),
            total: 0,
            coverage: self.rollup_span()?,
            raw_from: self.day_stamps()?.first().copied().map(day_start_nanos),
            deleted_through: self.deleted_through()?,
        })
    }

    /// An answer carrying only what this store can say about coverage.
    fn empty_answer(&self) -> Result<RollupAnswer> {
        Ok(RollupAnswer {
            buckets: Vec::new(),
            total: 0,
            coverage: self.rollup_span()?,
            // From the day files' names, not their contents: retention deletes
            // a whole UTC day, the finest grain this can answer.
            raw_from: self.day_stamps()?.first().copied().map(day_start_nanos),
            // From `meta`, which retention writes before it deletes a day
            // file; the day files' names cannot say how far past their own
            // day the rows they held reached.
            deleted_through: self.deleted_through()?,
        })
    }

    /// The range the rollup holds anything for, as nanoseconds.
    ///
    /// Read from the table, not cached, so retention deleting the oldest rows
    /// moves the answer without separate bookkeeping.
    pub fn rollup_span(&self) -> Result<Option<(u64, u64)>> {
        // Two statements, not `SELECT min(x), max(x)`: SQLite turns a lone
        // min/max over an indexed column into a single seek, but gives that
        // up once there are two in one statement, turning this into a scan.
        let lo: Option<i64> = self
            .meta
            .prepare_cached("SELECT min(bucket_min) FROM rollup_1m")?
            .query_row([], |r| r.get(0))?;
        let hi: Option<i64> = self
            .meta
            .prepare_cached("SELECT max(bucket_min) FROM rollup_1m")?
            .query_row([], |r| r.get(0))?;
        Ok(match (lo, hi) {
            (Some(lo), Some(hi)) => Some((
                bucket_start(lo as u32),
                bucket_start((hi as u32).saturating_add(1)) - 1,
            )),
            _ => None,
        })
    }

    /// The id of an interned service name, or `None` if this store has never
    /// stored one.
    pub fn service_id(&self, name: &str) -> Result<Option<i64>> {
        let mut q = self
            .meta
            .prepare_cached("SELECT id FROM services WHERE name = ?1")?;
        let mut rows = q.query(params![name])?;
        Ok(match rows.next()? {
            Some(r) => Some(r.get(0)?),
            None => None,
        })
    }

    /// Cuts `[since, until]` for the minute counters, answering an edge minute
    /// whole wherever the part of it outside the window provably holds no row.
    ///
    /// A counter holds a whole minute or none of it, so [`crate::split_window`]
    /// leaves the minutes `since` and `until` cut as edges to be read from
    /// blocks. This proves some of those edges empty, so they need no read.
    ///
    /// **Empty is proven, never assumed.** A part counts as empty only when:
    /// - no stored block's `[ts_min, ts_max]` overlaps it (these bound every
    ///   row at seal, including one that arrived out of order), and
    /// - it lies at or after [`Store::recomputable_from`], since retention may
    ///   have deleted blocks whose rows the counters still hold before that.
    ///
    /// **Must be called after reading the counters it cuts for, never before**:
    /// a block written in between could put rows the proof had cleared into
    /// the counter, which matters most for `--until now` on a live store.
    /// [`Store::rollup_query_cut`] and [`Store::rollup_groups_cut`] call it in
    /// that order.
    ///
    /// Also returns the block counts for the window and its edges, for a
    /// caller weighing the edges' cost against a scan.
    pub fn counter_cut(&self, since: u64, until: u64) -> Result<CounterCut> {
        let wide = widening(since, until);
        // Both ends on a minute, or an empty window: nothing to prove, and no
        // edge to count blocks for.
        if wide.before.is_none() && wide.after.is_none() {
            return Ok(CounterCut {
                empty: EmptyWidening {
                    before: true,
                    after: true,
                },
                split: split_window(since, until),
                window_blocks: 0,
                edge_blocks: 0,
            });
        }
        // The two edges a cut with an interior can be left with: the rest of
        // the minute `since` cuts, and the start of the minute `until` cuts.
        // Clipped to the window, which only matters when both are one minute.
        let head = wide
            .before
            .map(|_| (since, bucket_end(bucket_of(since)).min(until)));
        let tail = wide
            .after
            .map(|_| (bucket_start(bucket_of(until)).max(since), until));
        // One pass for all of them: the cost here is opening the day files.
        let mut ranges = vec![(since, until)];
        let mut slot = |r: Option<(u64, u64)>| {
            r.map(|r| {
                ranges.push(r);
                ranges.len() - 1
            })
        };
        let (before_at, after_at) = (slot(wide.before), slot(wide.after));
        let (head_at, tail_at) = (slot(head), slot(tail));
        let blocks = self.count_blocks_in_ranges(&ranges)?;
        // After the block index, never before: see the order argued above.
        let accounted_from = match self.deletions()? {
            Deletions::Unrecorded => None,
            Deletions::Nothing | Deletions::Through(_) => Some(self.recomputable_from()?),
        };
        let empty_at = |part: Option<(u64, u64)>, at: Option<usize>| match (part, at) {
            (Some((lo, _)), Some(i)) => {
                blocks[i] == 0 && accounted_from.is_some_and(|from| lo >= from)
            }
            _ => true,
        };
        let empty = EmptyWidening {
            before: empty_at(wide.before, before_at),
            after: empty_at(wide.after, after_at),
        };
        let split = split_window_folding(since, until, empty);
        let counted = |at: Option<usize>| at.map_or(0, |i| blocks[i]);
        let (window_blocks, edge_blocks) = match (split.interior, split.edges().next()) {
            (_, None) => (0, 0),
            // With an interior, an edge left in the cut is one of the two
            // counted above.
            (Some(_), Some(_)) => {
                debug_assert!(split.head.is_none() || split.head == head);
                debug_assert!(split.tail.is_none() || split.tail == tail);
                let walked = split.head.map_or(0, |_| counted(head_at))
                    + split.tail.map_or(0, |_| counted(tail_at));
                (blocks[0], walked)
            }
            // Without one, the one edge is the whole window, grown only over
            // parts no block reaches.
            (None, Some(_)) => (blocks[0], blocks[0]),
        };
        Ok(CounterCut {
            empty,
            split,
            window_blocks,
            edge_blocks,
        })
    }

    /// [`Store::rollup_query`] over the minutes the counters answer exactly,
    /// and the cut that says which those are.
    ///
    /// The minutes are the cut's interior; see [`Store::counter_cut`]. Its
    /// edges are left out, for the caller to read with [`Store::walk_edge_rows`]
    /// or to refuse.
    ///
    /// Reads every touched minute first and cuts second, the order the cut's
    /// proof requires.
    pub fn rollup_query_cut(&self, q: &RollupQuery<'_>) -> Result<(RollupAnswer, CounterCut)> {
        let mut answer = self.rollup_query(q)?;
        let cut = self.counter_cut(q.since_nanos, q.until_nanos)?;
        let answers = |minute: u32| {
            cut.split
                .interior
                .is_some_and(|(from, to)| from <= minute && minute <= to)
        };
        answer.buckets.retain(|b| answers(b.bucket_min));
        answer.total = answer.buckets.iter().map(|b| b.n).sum();
        Ok((answer, cut))
    }

    /// [`Store::rollup_groups`] over the minutes the counters answer exactly,
    /// and the cut that says which those are.
    ///
    /// The group-by counterpart of [`Store::rollup_query_cut`]. A group count
    /// carries no minute, so the edge minutes are read on their own and kept
    /// apart until the cut decides whether each is whole. All reads happen
    /// before the cut, the order its proof requires.
    pub fn rollup_groups_cut(
        &self,
        axis: GroupAxis,
        q: &RollupQuery<'_>,
    ) -> Result<(GroupAnswer, CounterCut)> {
        self.require_rollup()?;
        let minutes = TouchedMinutes::of(q.since_nanos, q.until_nanos);
        let read = |(from, to): (u32, u32)| -> Result<(HashMap<String, u64>, u64)> {
            let mut acc = HashMap::new();
            let range = RollupQuery {
                since_nanos: bucket_start(from),
                until_nanos: bucket_end(to),
                ..*q
            };
            let total = self.add_groups(axis, &range, &mut acc)?;
            Ok((acc, total))
        };
        let body = minutes.body.map(read).transpose()?;
        let head = minutes.head.map(|m| read((m, m))).transpose()?;
        let tail = minutes.tail.map(|m| read((m, m))).transpose()?;
        let cut = self.counter_cut(q.since_nanos, q.until_nanos)?;

        let mut acc = HashMap::new();
        let mut total = 0u64;
        if let Some((from, to)) = cut.split.interior {
            let head = head.filter(|_| minutes.head == Some(from));
            let tail = tail.filter(|_| minutes.tail == Some(to));
            for (part, n) in [body, head, tail].into_iter().flatten() {
                for (label, count) in part {
                    *acc.entry(label).or_insert(0) += count;
                }
                total += n;
            }
        }
        Ok((self.groups_answer(acc, total)?, cut))
    }

    /// Hands every row of a window's partial minutes to `on_row`, at the exact
    /// nanosecond.
    ///
    /// The other half of [`Store::counter_cut`]: the edges it leaves are read
    /// from blocks through `walk_rows`, which projects columns instead of
    /// decoding a row.
    ///
    /// `edges` are the disjoint closed ranges `WindowSplit::edges` produced. A
    /// row is kept if it falls in any of them, since one block can span both
    /// ends of a short window.
    ///
    /// Filters on the counters' own predicates (service, severity number), so
    /// the interior and the edges are answered by the same rule.
    ///
    /// Returns the number of blocks decoded: zero means the answer came from
    /// the counters alone.
    pub fn walk_edge_rows(
        &self,
        edges: &[(u64, u64)],
        q: &RollupQuery<'_>,
        mut on_row: impl FnMut(u64, &str, i32),
    ) -> Result<u64> {
        if edges.is_empty() {
            return Ok(0);
        }
        let tables = self.counting_tables()?;
        // Blocks already walked, so one covering both ends is decoded once.
        // At most a handful, so a linear scan beats a set here.
        let mut seen: Vec<(u32, i64)> = Vec::new();
        let mut blocks = 0u64;
        for (lo, hi) in edges.iter().copied() {
            let scan = BlockScan {
                ts_min: lo,
                ts_max: hi,
                service: q.service,
                min_severity: q.min_severity,
                ..Default::default()
            };
            self.scan_blocks(&scan, |row| {
                if seen.contains(&(row.day, row.id)) {
                    return Ok(true);
                }
                seen.push((row.day, row.id));
                blocks += 1;
                let block = walk_rows(&row.payload, tables.view())?;
                // Resolved once per block, not once per row: a block has a
                // few resources and a quarter of a million rows.
                let services: Vec<&str> = block
                    .resources
                    .iter()
                    .map(|blob| logpress_codec::resource::service(blob))
                    .collect();
                for m in &block.matched_unmaterialised {
                    if !edges
                        .iter()
                        .any(|(a, b)| m.time_unix_nano >= *a && m.time_unix_nano <= *b)
                    {
                        continue;
                    }
                    if q.min_severity.is_some_and(|min| m.severity_number < min) {
                        continue;
                    }
                    // A row naming a resource its own block lacks is
                    // attributed the name an absent `service.name` gets.
                    let service = services
                        .get(m.resource as usize)
                        .copied()
                        .unwrap_or(logpress_codec::resource::UNKNOWN_SERVICE);
                    if q.service.is_some_and(|want| service != want) {
                        continue;
                    }
                    on_row(m.time_unix_nano, service, m.severity_number);
                }
                Ok(true)
            })?;
        }
        Ok(blocks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::minutes_of;
    use crate::testkit::*;
    use crate::*;
    use logpress_codec::block::{BlockBuilder, BlockConfig, ZDicts};
    use logpress_codec::column::GlobalDict;
    use logpress_codec::drain::Miner;
    use logpress_codec::event::{Body, Event};
    use logpress_codec::keys::KeyDict;
    use logpress_config::{Retention, Storage};
    use logpress_util::time::day_stamp;

    #[test]
    fn a_rollup_answers_exactly_what_a_full_scan_counts() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        let rows = rollup_corpus(&mut st, &mut fx, 3, 400);
        let span = 3 * 400 * 20_000_000_000u64;

        let mut seed = 20_260_819u64;
        let mut checked = 0;
        for _ in 0..100 {
            let a = ROLLUP_BASE + lcg(&mut seed) % span;
            let b = ROLLUP_BASE + lcg(&mut seed) % span;
            let (since, until) = (a.min(b), a.max(b));
            let service = ROLLUP_SERVICES[(lcg(&mut seed) % 3) as usize];
            let min_severity = ROLLUP_SEVERITIES[(lcg(&mut seed) % 5) as usize];

            // The rollup counts whole minutes, so the window a rollup answer
            // covers is the whole of every minute it touches. Ask the scan for
            // exactly that window, or the two are being asked different
            // questions.
            let (from, to) = (bucket_of(since), bucket_of(until));
            let scanned = scan_count(
                &st,
                &fx,
                bucket_start(from),
                bucket_start(to + 1) - 1,
                Some(service),
                Some(min_severity),
            );
            let answer = st
                .rollup_query(&RollupQuery {
                    since_nanos: since,
                    until_nanos: until,
                    service: Some(service),
                    min_severity: Some(min_severity),
                })
                .unwrap();
            assert_eq!(
                answer.total, scanned,
                "rollup and scan disagree for {service} at severity >= {min_severity} \
                 over buckets {from}..={to}"
            );
            assert_eq!(
                answer.buckets.iter().map(|b| b.n).sum::<u64>(),
                scanned,
                "the per-minute buckets must add up to the total they are reported with"
            );
            checked += 1;
        }
        assert_eq!(checked, 100);
        assert!(
            rows > 1000,
            "the corpus has to be big enough to be worth it"
        );

        // And the whole store, which is the sharpest form of the same claim.
        let all = st
            .rollup_query(&RollupQuery {
                since_nanos: 0,
                until_nanos: u64::MAX,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(all.total, rows, "every row written is counted exactly once");
    }

    /// `block_templates` is exact only for a range of whole blocks: compaction
    /// merges blocks up to `storage.block_events`, so a narrow window against
    /// it is an estimate. See the note beside `rollup_1m` in `META_SCHEMA`.
    #[test]
    fn template_counts_come_from_the_block_table_not_from_a_minute_rollup() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        let rows = rollup_corpus(&mut st, &mut fx, 2, 300);

        let tables: i64 = st
            .meta
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table' \
                 AND name = 'rollup_1m_template'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 0, "there is no per-minute template counter");

        // Every templated row is still accounted for, per block and for the
        // lifetime of the template, which is what template questions read.
        assert_eq!(
            block_template_total(&st) + untemplated_total(&st),
            rows as i64,
            "block_templates plus the untemplated remainder is every row stored"
        );
        assert_eq!(
            registry_total(&st),
            block_template_total(&st),
            "and the permanent registry agrees with it"
        );
    }

    #[test]
    fn an_alert_query_is_answered_with_every_day_file_deleted() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        rollup_corpus(&mut st, &mut fx, 2, 300);

        let query = RollupQuery {
            since_nanos: ROLLUP_BASE,
            until_nanos: ROLLUP_BASE + 300 * 20_000_000_000,
            service: Some("api"),
            min_severity: Some(17),
        };
        let before = st.rollup_query(&query).unwrap();
        assert!(before.total > 0, "the window has to hold something");

        for stamp in st.day_stamps().unwrap() {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(d.path().join(format!("logs-{stamp}.db{suffix}")));
            }
        }
        st.day = None;
        let after = st.rollup_query(&query).unwrap();
        assert_eq!(
            after.total, before.total,
            "the answer came out of meta.db, so deleting the blocks cannot change it"
        );
        assert_eq!(after.buckets, before.buckets);
        assert_eq!(after.raw_from, None, "no day file survives");
        assert!(
            after.reach().raw_gone_before(query.since_nanos),
            "an answer whose raw is gone has to say so"
        );
    }

    #[test]
    fn no_matches_and_no_data_are_different_answers() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        rollup_corpus(&mut st, &mut fx, 1, 300);

        // Inside what the rollup covers, at a severity nothing reaches: zero,
        // and the zero is a fact.
        let covered = st
            .rollup_query(&RollupQuery {
                since_nanos: ROLLUP_BASE,
                until_nanos: ROLLUP_BASE + 60 * 1_000_000_000,
                min_severity: Some(24),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(covered.total, 0);
        assert!(
            !covered.reach().incomplete_before(ROLLUP_BASE),
            "this minute is covered, so its zero means nothing matched"
        );

        // A year earlier, where the rollup holds nothing at all: also zero, and
        // that zero means nothing is known.
        let long_before = ROLLUP_BASE - 365 * DAY;
        let outside = st
            .rollup_query(&RollupQuery {
                since_nanos: long_before,
                until_nanos: long_before + DAY,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(outside.total, 0);
        assert!(
            outside.reach().incomplete_before(long_before),
            "a range the rollup has never covered must not report a bare zero"
        );
        assert!(outside.reach().raw_gone_before(long_before));
        let (from, _) = outside.coverage.expect("the store has counted something");
        assert_eq!(
            from,
            bucket_start(bucket_of(ROLLUP_BASE)),
            "the earliest minute the rollup covers is reported, so a caller can say where it starts"
        );
        assert_eq!(
            outside.raw_from,
            Some(day_start_nanos(st.day_stamps().unwrap()[0])),
            "the earliest day raw still exists for is reported beside it"
        );
    }

    #[test]
    fn a_rollup_outlives_its_raw_and_says_so() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        for day in 0..3u64 {
            let mut b = BlockBuilder::new(BlockConfig::default());
            b.intern_resource("service.name=api\u{1}host.name=node-a".as_bytes(), "api");
            b.intern_scope(b"scope");
            for i in 0..120u64 {
                let ts = ROLLUP_BASE + day * DAY + i * 60_000_000_000;
                b.push(
                    &Event {
                        time_unix_nano: ts,
                        observed_time_unix_nano: ts,
                        severity_number: 17,
                        body: Body::Text(format!("request {i} failed after retrying")),
                        ..Default::default()
                    },
                    &mut fx.miner,
                    &mut fx.keys,
                )
                .unwrap();
            }
            let templates = fx.miner.templates().to_vec();
            st.save_templates(&templates, 0).unwrap();
            let sealed = b.seal(&fx.dicts, &fx.global).unwrap();
            st.write_block(&sealed).unwrap();
        }

        let whole = RollupQuery {
            since_nanos: ROLLUP_BASE,
            until_nanos: ROLLUP_BASE + 3 * DAY,
            service: Some("api"),
            min_severity: Some(17),
        };
        let before = st.rollup_query(&whole).unwrap();
        assert_eq!(before.total, 360);
        assert!(!before.reach().raw_gone_before(whole.since_nanos));

        // Retention takes the oldest day file whole.
        let oldest = st.day_stamps().unwrap()[0];
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(d.path().join(format!("logs-{oldest}.db{suffix}")));
        }
        st.day = None;

        let after = st.rollup_query(&whole).unwrap();
        assert_eq!(
            after.total, before.total,
            "the counters outlive the blocks they summarise; that is what they are for"
        );
        assert!(
            after.reach().raw_gone_before(whole.since_nanos),
            "and the answer has to say the blocks behind part of it are gone"
        );
        assert_eq!(
            after.raw_from,
            Some(day_start_nanos(st.day_stamps().unwrap()[0])),
            "reported as the earliest range raw still exists for"
        );
        assert!(
            !after.reach().incomplete_before(whole.since_nanos),
            "the rollup still covers the whole range, so no count here is a guess"
        );
    }

    /// The gates meaningful only on a store built from a real load.
    ///
    /// ```text
    /// LOGPRESS_ROLLUP_STORE=<dir> cargo test --release -p logpress-agent \
    ///     --bin logpress -- --ignored --nocapture a_supplied_store_answers
    /// ```
    #[test]
    #[ignore = "needs a store supplied through LOGPRESS_ROLLUP_STORE"]
    fn a_supplied_store_answers_alerts_without_reading_a_block() {
        let Some(dir) = supplied_rollup_store() else {
            return;
        };
        let st = Store::open_readonly(&dir, &Storage::default()).unwrap();
        assert_eq!(
            st.rollup_index().unwrap(),
            RollupIndex::Current,
            "{} has no rollup",
            dir.display()
        );
        let (span_from, span_to) = st.rollup_span().unwrap().expect("an empty rollup");
        let services: Vec<String> = {
            let mut q = st
                .meta
                .prepare("SELECT name FROM services ORDER BY id")
                .unwrap();
            q.query_map([], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        assert!(!services.is_empty());

        // GATE 1: the alert rule's own query, over the last five minutes of the
        // store, repeated so the number is not one sample.
        let mut latencies_us: Vec<u128> = Vec::new();
        let mut answered = 0u64;
        for i in 0..200u64 {
            let service = &services[(i as usize) % services.len()];
            let until = span_to - (i % 60) * 60_000_000_000;
            let q = RollupQuery {
                since_nanos: until.saturating_sub(5 * 60_000_000_000),
                until_nanos: until,
                service: Some(service),
                min_severity: Some(17),
            };
            let t0 = std::time::Instant::now();
            let a = st.rollup_query(&q).unwrap();
            latencies_us.push(t0.elapsed().as_micros());
            answered += a.total;
        }
        latencies_us.sort_unstable();
        let p50 = latencies_us[latencies_us.len() / 2];
        let p99 = latencies_us[latencies_us.len() * 99 / 100];
        let worst = *latencies_us.last().unwrap();

        // GATE 2: a hundred windows, rollup against a full decode of every
        // block. Exact equality, never closeness.
        let templates = Miner::restore(Default::default(), st.load_templates().unwrap()).unwrap();
        let keys = KeyDict::restore(st.load_keys().unwrap());
        let mut dicts = ZDicts::default();
        for (id, role, vtype, data) in st.load_zdicts().unwrap() {
            dicts.insert(id, data);
            dicts.assign(role, vtype, id);
        }
        let global = st.load_global_dict().unwrap();
        let fx = Fixture {
            miner: templates,
            keys,
            dicts,
            global: GlobalDict::restore(global),
        };

        let mut seed = 20_260_819u64;
        let span = span_to - span_from;
        let windows: Vec<(u64, u64, String, i32)> = (0..100)
            .map(|_| {
                let a = span_from + lcg(&mut seed) % span;
                let width = (1 + lcg(&mut seed) % 120) * 60_000_000_000;
                let service = services[(lcg(&mut seed) % services.len() as u64) as usize].clone();
                let severity = [1i32, 5, 9, 13, 17, 21][(lcg(&mut seed) % 6) as usize];
                (a, (a + width).min(span_to), service, severity)
            })
            .collect();

        // One decode per block, answering all hundred windows from it. Decoding
        // the store once per window is the same answer and takes a hundred
        // times as long, which puts the gate out of reach on a store worth
        // running it on.
        let scan_started = std::time::Instant::now();
        let scanned = scan_windows(&st, &fx, &windows);
        let scan_ms = scan_started.elapsed().as_secs_f64() * 1000.0;

        let mut checked = 0u64;
        let mut compared_rows = 0u64;
        for ((since, until, service, min_severity), scanned) in windows.iter().zip(&scanned) {
            let rolled = st
                .rollup_query(&RollupQuery {
                    since_nanos: *since,
                    until_nanos: *until,
                    service: Some(service),
                    min_severity: Some(*min_severity),
                })
                .unwrap()
                .total;
            assert_eq!(
                rolled,
                *scanned,
                "rollup and scan disagree for {service} at severity >= {min_severity} \
                 over buckets {}..={}",
                bucket_of(*since),
                bucket_of(*until)
            );
            compared_rows += scanned;
            checked += 1;
        }

        // Where the ingest cost goes: the two steps `write_block` adds, timed
        // over every block in the store.
        let mut walk_ns = 0u128;
        let mut bucket_ns = 0u128;
        let mut walked = 0u64;
        for stamp in st.day_stamps().unwrap() {
            let conn = st.open_day_readonly(stamp).unwrap();
            let mut q = conn
                .prepare("SELECT payload FROM blocks ORDER BY id")
                .unwrap();
            let mut r = q.query([]).unwrap();
            while let Some(row) = r.next().unwrap() {
                let payload: Vec<u8> = row.get(0).unwrap();
                let t0 = std::time::Instant::now();
                let block = walk_rows(&payload, fx.tables()).unwrap();
                walk_ns += t0.elapsed().as_nanos();
                let t1 = std::time::Instant::now();
                let walk = minutes_of(&block);
                bucket_ns += t1.elapsed().as_nanos();
                walked += walk.rows;
            }
        }

        // What a minute bucket actually buys. The answer is a function of event
        // rate, not of the code: at a low rate a bucket holds one row of each
        // template and the table is nearly a copy of the log.
        let rows: u64 = st
            .meta
            .query_row("SELECT coalesce(sum(n), 0) FROM rollup_1m", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap() as u64;
        let service_rows: u64 = st
            .meta
            .query_row("SELECT count(*) FROM rollup_1m", [], |r| r.get::<_, i64>(0))
            .unwrap() as u64;
        // The table re-grouped at 10x and 60x the width, the row population a
        // deployment that much busier would produce at one-minute grain.
        let mut coarser = String::new();
        for factor in [10i64, 60] {
            let s: i64 = st
                .meta
                .query_row(
                    "SELECT count(*) FROM (SELECT DISTINCT bucket_min / ?1, service_id, severity
                                           FROM rollup_1m)",
                    params![factor],
                    |r| r.get(0),
                )
                .unwrap();
            coarser.push_str(&format!(
                "\"at_{factor}x_the_rate\":{{\"rollup_1m_rows\":{s}}},"
            ));
        }

        println!(
            "ROLLUP_GATES {{\"events\":{rows},\"rollup_1m_rows\":{service_rows},\
             \"rows_per_event\":{:.4},{coarser}\
             \"alert_query_us\":{{\"p50\":{p50},\"p99\":{p99},\"worst\":{worst},\"n\":200}},\
             \"alert_matches\":{answered},\
             \"equality\":{{\"windows\":{checked},\"rows_compared\":{compared_rows},\
             \"scan_ms\":{scan_ms:.0}}},\
             \"ingest_cost_ns_per_event\":{{\"decode_walk\":{:.0},\"minute_buckets\":{:.0}}},\
             \"services\":{},\"buckets_covered\":{}}}",
            service_rows as f64 / rows.max(1) as f64,
            walk_ns as f64 / walked.max(1) as f64,
            bucket_ns as f64 / walked.max(1) as f64,
            services.len(),
            bucket_of(span_to) - bucket_of(span_from) + 1,
        );
    }

    const MIN: u64 = 60_000_000_000;
    const SEC: u64 = 1_000_000_000;

    /// The first nanosecond of minute `m` of the rollup corpus's day.
    fn minute(m: u64) -> u64 {
        ROLLUP_BASE + m * MIN
    }

    /// Store one block holding a row at each `(timestamp, service, severity)`,
    /// in the order given, which need not be time order. `service` indexes
    /// [`ROLLUP_SERVICES`].
    fn write_rows(st: &mut Store, fx: &mut Fixture, rows: &[(u64, usize, i32)]) {
        let mut b = BlockBuilder::new(BlockConfig::default());
        for service in ROLLUP_SERVICES {
            b.intern_resource(
                format!("service.name={service}\u{1}host.name=node-{service}").as_bytes(),
                service,
            );
        }
        b.intern_scope(b"scope");
        for (i, (ts, service, severity)) in rows.iter().enumerate() {
            let e = Event {
                time_unix_nano: *ts,
                observed_time_unix_nano: *ts,
                severity_number: *severity,
                body: Body::Text(format!("handled request {i} for tenant alpha")),
                resource: *service as u32,
                ..Default::default()
            };
            b.push(&e, &mut fx.miner, &mut fx.keys).unwrap();
        }
        let templates = fx.miner.templates().to_vec();
        st.save_templates(&templates, 0).unwrap();
        let sealed = b.seal(&fx.dicts, &fx.global).unwrap();
        st.write_block(&sealed).unwrap();
    }

    /// The rows of `[since, until]` as the cut answers them (counters for the
    /// interior, edge walk for the edges), and the cut.
    fn counted_through_the_cut(
        st: &Store,
        since: u64,
        until: u64,
        service: Option<&str>,
        min_severity: Option<i32>,
    ) -> (u64, CounterCut) {
        let q = RollupQuery {
            since_nanos: since,
            until_nanos: until,
            service,
            min_severity,
        };
        let (answer, cut) = st.rollup_query_cut(&q).unwrap();
        let edges: Vec<(u64, u64)> = cut.split.edges().collect();
        let mut total = answer.total;
        st.walk_edge_rows(&edges, &q, |_, _, _| total += 1).unwrap();
        (total, cut)
    }

    /// The group counts of `[since, until]` on `axis` as the cut answers them
    /// (counters for the interior, edge walk for the edges), and the cut.
    fn grouped_through_the_cut(
        st: &Store,
        since: u64,
        until: u64,
        axis: GroupAxis,
    ) -> (std::collections::BTreeMap<String, u64>, CounterCut) {
        let q = RollupQuery {
            since_nanos: since,
            until_nanos: until,
            ..Default::default()
        };
        let (answer, cut) = st.rollup_groups_cut(axis, &q).unwrap();
        let mut got: std::collections::BTreeMap<String, u64> = answer.groups.into_iter().collect();
        let edges: Vec<(u64, u64)> = cut.split.edges().collect();
        st.walk_edge_rows(&edges, &q, |_, service, severity| {
            let label = match axis {
                GroupAxis::Severity => logpress_config::severity_name_for(severity).to_string(),
                GroupAxis::Service => service.to_string(),
            };
            *got.entry(label).or_insert(0) += 1;
        })
        .unwrap();
        (got, cut)
    }

    /// `[since, until]` answered through the cut, as a total and as group
    /// counts on both axes, against a full decode of every block; and the cut
    /// the total was answered through.
    fn assert_the_cut_counts_what_a_scan_counts(
        st: &Store,
        fx: &Fixture,
        since: u64,
        until: u64,
    ) -> CounterCut {
        let (total, cut) = counted_through_the_cut(st, since, until, None, None);
        assert_eq!(
            total,
            scan_count(st, fx, since, until, None, None),
            "[{since}, {until}]: {cut:?}"
        );
        for axis in [GroupAxis::Severity, GroupAxis::Service] {
            let (groups, cut) = grouped_through_the_cut(st, since, until, axis);
            assert_eq!(
                groups,
                scan_groups(st, fx, since, until, axis),
                "{axis:?} over [{since}, {until}]: {cut:?}"
            );
        }
        cut
    }

    #[test]
    fn an_edge_minute_is_answered_whole_only_when_no_block_reaches_beside_the_window() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        // Two blocks with a gap between them: minutes 10 to 11, then 13 to 15.
        write_rows(
            &mut st,
            &mut fx,
            &[
                (minute(10) + 10 * SEC, 0, 9),
                (minute(10) + 20 * SEC, 1, 17),
                (minute(11) + 5 * SEC, 2, 13),
            ],
        );
        write_rows(
            &mut st,
            &mut fx,
            &[
                (minute(13) + 40 * SEC, 0, 9),
                (minute(14), 1, 9),
                (minute(15) + 20 * SEC, 2, 21),
            ],
        );
        // Mid-minute and past every row, so the part after it is empty.
        let far = minute(30) + 30 * SEC;
        let first_row = minute(10) + 10 * SEC;
        let last_row = minute(15) + 20 * SEC;

        // (what, since, until, before is empty, after is empty)
        let cases: [(&str, u64, u64, bool, bool); 8] = [
            (
                "a block reaches into the part before since",
                minute(10) + 30 * SEC,
                far,
                false,
                true,
            ),
            (
                "a block starts exactly at since",
                first_row,
                far,
                true,
                true,
            ),
            (
                "a block starts one nanosecond before since",
                first_row + 1,
                far,
                false,
                true,
            ),
            (
                "a block ends exactly at until",
                first_row,
                last_row,
                true,
                true,
            ),
            (
                "a block ends one nanosecond after until",
                first_row,
                last_row - 1,
                true,
                false,
            ),
            (
                "a block reaches into the part after until",
                first_row,
                minute(14) + 30 * SEC,
                true,
                false,
            ),
            (
                "since on a minute leaves no part before it",
                minute(13),
                far,
                true,
                true,
            ),
            (
                "both parts in the gap between two blocks",
                minute(12) + 30 * SEC,
                minute(12) + 40 * SEC,
                true,
                true,
            ),
        ];
        for (what, since, until, before, after) in cases {
            let (total, cut) = counted_through_the_cut(&st, since, until, None, None);
            assert_eq!(
                (cut.empty.before, cut.empty.after),
                (before, after),
                "{what}"
            );
            // The edge left to read is exactly the part of the window in a
            // minute that was not answered whole.
            assert_eq!(
                cut.split.head.is_some(),
                !before,
                "{what}: head {:?}",
                cut.split.head
            );
            assert_eq!(
                cut.split.tail.is_some(),
                !after,
                "{what}: tail {:?}",
                cut.split.tail
            );
            assert_eq!(
                total,
                scan_count(&st, &fx, since, until, None, None),
                "{what}: the cut's answer is not the scan's"
            );
        }

        // A window inside one minute with nothing beside it on either side is
        // that minute's counter, and reads no row.
        let cut = st
            .counter_cut(minute(12) + 30 * SEC, minute(12) + 40 * SEC)
            .unwrap();
        assert_eq!(
            cut.split.interior,
            Some((bucket_of(minute(12)), bucket_of(minute(12))))
        );
        assert_eq!(cut.split.edges().count(), 0);
        assert_eq!((cut.window_blocks, cut.edge_blocks), (0, 0));

        // An edge that is read is counted for the cost decision, and so is the
        // window it is weighed against.
        let cut = st.counter_cut(minute(10) + 30 * SEC, far).unwrap();
        assert_eq!(
            cut.split.head,
            Some((minute(10) + 30 * SEC, minute(11) - 1))
        );
        assert_eq!((cut.window_blocks, cut.edge_blocks), (2, 1));
    }

    /// Its timestamp is still inside the block's stored `[ts_min, ts_max]`,
    /// so the proof can't clear the minute it lands in.
    #[test]
    fn a_row_out_of_time_order_keeps_its_edge_minute_read_from_rows() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        // Pushed in this order: the third row is the oldest, and lands in the
        // part of minute 20 before the window asked below.
        let late = minute(20) + 5 * SEC;
        write_rows(
            &mut st,
            &mut fx,
            &[
                (minute(20) + 40 * SEC, 0, 9),
                (minute(20) + 45 * SEC, 1, 9),
                (late, 2, 17),
                (minute(20) + 50 * SEC, 0, 13),
            ],
        );
        let mut heads = Vec::new();
        st.scan_blocks_lazy(
            &BlockScan {
                ts_min: 0,
                ts_max: u64::MAX,
                ..Default::default()
            },
            |head, _| {
                heads.push(*head);
                Ok(true)
            },
        )
        .unwrap();
        assert_eq!(
            heads[0].ts_min, late,
            "the stored range does not reach the late row"
        );

        let (since, until) = (minute(20) + 30 * SEC, minute(22) + 10 * SEC);
        let (total, cut) = counted_through_the_cut(&st, since, until, None, None);
        assert!(!cut.empty.before, "the late row is beside the window");
        assert_eq!(cut.split.head, Some((since, minute(21) - 1)));
        assert_eq!(total, 3);
        assert_eq!(total, scan_count(&st, &fx, since, until, None, None));
        // What answering minute 20 whole would have counted: the late row too.
        let whole = st
            .rollup_query(&RollupQuery {
                since_nanos: minute(20),
                until_nanos: minute(21) - 1,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(whole.total, 4);

        // Out of order but inside the window: nothing beside it, so the minute
        // is answered whole, and still agrees.
        write_rows(
            &mut st,
            &mut fx,
            &[
                (minute(30) + 40 * SEC, 0, 9),
                (minute(30) + 45 * SEC, 1, 9),
                (minute(30) + 35 * SEC, 2, 17),
            ],
        );
        let (since, until) = (minute(30) + 30 * SEC, minute(32) + 10 * SEC);
        let (total, cut) = counted_through_the_cut(&st, since, until, None, None);
        assert!(cut.empty.before && cut.empty.after);
        assert_eq!(cut.split.edges().count(), 0);
        assert_eq!(total, 3);
        assert_eq!(total, scan_count(&st, &fx, since, until, None, None));
    }

    /// The block index's silence proves nothing past `recomputable_from`; a
    /// store with no day file left proves nothing at all.
    #[test]
    fn no_block_is_no_proof_where_retention_has_taken_blocks() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        // Three days, each with rows over its first two hours only.
        for day in 0..3u64 {
            let rows: Vec<(u64, usize, i32)> = (0..120u64)
                .map(|i| (ROLLUP_BASE + day * DAY + i * MIN, 0, 17))
                .collect();
            write_rows(&mut st, &mut fx, &rows);
        }
        // Mid-minute, three hours into `day`, where no block of any day reaches.
        let quiet = |day: u64| ROLLUP_BASE + day * DAY + 180 * MIN + 30 * SEC;
        let before_is_empty = |st: &Store, day: u64| {
            st.counter_cut(quiet(day), quiet(day) + MIN)
                .unwrap()
                .empty
                .before
        };
        assert!(before_is_empty(&st, 1), "every day file is here");

        let oldest = st.day_stamps().unwrap()[0];
        let retention = Retention {
            max_age_days: 1,
            max_disk_bytes: None,
            rollup_max_age_days: 365,
            check_interval_secs: 1,
        };
        let gone = st
            .enforce_retention(&retention, ROLLUP_BASE + 2 * DAY + 720 * MIN)
            .unwrap();
        assert_eq!(gone, vec![oldest]);
        // The first surviving day may have lost rows to a block filed under the
        // deleted one, and its counters still hold them.
        assert!(!before_is_empty(&st, 1), "proven over raw that is gone");
        assert!(before_is_empty(&st, 2), "the day after is accounted for");

        for stamp in st.day_stamps().unwrap() {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(d.path().join(format!("logs-{stamp}.db{suffix}")));
            }
        }
        st.day = None;
        assert!(!before_is_empty(&st, 2), "proven with no block left at all");
    }

    /// A block is filed under the day its oldest row falls in, so deleting
    /// that day can take a row filed days ahead of it, leaving its counter
    /// without matching raw. A rebuild keeps that counter since it cannot
    /// recompute it.
    #[test]
    fn a_row_filed_days_ahead_of_its_block_is_unproven_once_retention_takes_the_block() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        let day = |n: u64| ROLLUP_BASE + n * DAY;
        // 03:00:10 on day 2, in a block that otherwise holds day 0's first two
        // hours.
        let late = day(2) + 180 * MIN + 10 * SEC;
        let mut rows: Vec<(u64, usize, i32)> =
            (0..120u64).map(|i| (day(0) + i * MIN, 0, 9)).collect();
        rows.push((late, 1, 17));
        write_rows(&mut st, &mut fx, &rows);
        for n in 1..3u64 {
            let rows: Vec<(u64, usize, i32)> =
                (0..120u64).map(|i| (day(n) + i * MIN, 0, 9)).collect();
            write_rows(&mut st, &mut fx, &rows);
        }
        let retention = Retention {
            max_age_days: 1,
            max_disk_bytes: None,
            rollup_max_age_days: 365,
            check_interval_secs: 1,
        };
        let gone = st
            .enforce_retention(&retention, day(2) + 720 * MIN)
            .unwrap();
        assert_eq!(gone, vec![day_stamp(day(0))]);
        let counted = dump_rollup(&st);

        // 03:00:30 to 03:05:30. The deleted row is in the part of the first
        // minute before the window, and no surviving block reaches there.
        let (since, until) = (late + 20 * SEC, late + 5 * MIN + 20 * SEC);
        assert_eq!(scan_count(&st, &fx, since, until, None, None), 0);
        let cut = assert_the_cut_counts_what_a_scan_counts(&st, &fx, since, until);
        assert!(
            !cut.empty.before,
            "a deleted row lies beside the window: {cut:?}"
        );
        assert_eq!(cut.split.head, Some((since, bucket_end(bucket_of(since)))));

        // Whole minutes from noon on day 1 to past the deleted row. Its counter
        // is among them, and no scan can find the row it counts.
        let (since, until) = (day(1) + 720 * MIN, day(2) + 240 * MIN - 1);
        let answer = st
            .rollup_query(&RollupQuery {
                since_nanos: since,
                until_nanos: until,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            answer.total,
            scan_count(&st, &fx, since, until, None, None) + 1
        );
        assert!(
            answer.reach().raw_is_gone(since),
            "the counters hold a row whose block retention has deleted"
        );

        // A rebuild cannot recompute that counter, so it leaves it as ingest
        // wrote it, and a check reports only what it could verify.
        reindex(&mut st).unwrap();
        assert_eq!(dump_rollup(&st), counted);
        let check = st.rollup_check(fx.tables(), 0, u64::MAX).unwrap();
        assert!(check.agrees(), "{check:?}");
    }

    /// Raw and counter retention set to the same number of days: one
    /// maintenance pass deletes a day file and every counter before the next
    /// midnight, but a block that ran past midnight still has rows in the
    /// next day's first counter, with no older counter left to show it.
    #[test]
    fn a_counter_holding_rows_of_a_deleted_block_past_midnight_is_unproven() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        let midnight = ROLLUP_BASE + DAY;
        // Filed under the day before `midnight`, with two rows after it.
        write_rows(
            &mut st,
            &mut fx,
            &[
                (midnight - 10 * SEC, 0, 9),
                (midnight + 10 * SEC, 1, 9),
                (midnight + 20 * SEC, 2, 17),
            ],
        );
        // One row a minute from 00:00:50.
        let rows: Vec<(u64, usize, i32)> = (0..20u64)
            .map(|i| (midnight + 50 * SEC + i * MIN, 0, 9))
            .collect();
        write_rows(&mut st, &mut fx, &rows);

        // Both limits two days, and one maintenance pass at 00:00:30 two days
        // on, in the order the writer makes it: counters, then day files.
        let now = midnight + 2 * DAY + 30 * SEC;
        st.expire_rollup(&RollupRetention { max_age_days: 2 }, now)
            .unwrap();
        let retention = Retention {
            max_age_days: 2,
            max_disk_bytes: None,
            rollup_max_age_days: 2,
            check_interval_secs: 1,
        };
        let gone = st.enforce_retention(&retention, now).unwrap();
        assert_eq!(gone, vec![day_stamp(midnight - DAY)]);

        let (since, until) = (midnight + 40 * SEC, midnight + 10 * MIN + 30 * SEC);
        assert_eq!(scan_count(&st, &fx, since, until, None, None), 10);
        let cut = assert_the_cut_counts_what_a_scan_counts(&st, &fx, since, until);
        assert!(
            !cut.empty.before,
            "deleted rows lie beside the window: {cut:?}"
        );
    }

    /// A day file gone without a record of how far its rows reached leaves
    /// counters that can hold its rows in any minute, so from then on no part
    /// beside a window is proven empty, wherever it lies.
    #[test]
    fn a_day_file_gone_without_a_record_proves_no_part_empty() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        for day in 0..4u64 {
            let rows: Vec<(u64, usize, i32)> = (0..120u64)
                .map(|i| (ROLLUP_BASE + day * DAY + i * MIN, 0, 17))
                .collect();
            write_rows(&mut st, &mut fx, &rows);
        }
        let quiet = |day: u64| ROLLUP_BASE + day * DAY + 180 * MIN + 30 * SEC;
        let before_is_empty = |st: &Store, day: u64| {
            st.counter_cut(quiet(day), quiet(day) + MIN)
                .unwrap()
                .empty
                .before
        };
        assert_eq!(st.deletions().unwrap(), Deletions::Nothing);
        assert!(before_is_empty(&st, 2));

        let oldest = st.day_stamps().unwrap()[0];
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(d.path().join(format!("logs-{oldest}.db{suffix}")));
        }
        st.day = None;
        assert_eq!(
            st.deletions().unwrap(),
            Deletions::Unrecorded,
            "a counter older than every day file is a trace of a deleted one"
        );
        assert!(!before_is_empty(&st, 2), "proven beside unrecorded rows");
        assert_the_cut_counts_what_a_scan_counts(&st, &fx, quiet(2), quiet(2) + MIN);

        let retention = Retention {
            max_age_days: 1,
            max_disk_bytes: None,
            rollup_max_age_days: 365,
            check_interval_secs: 1,
        };
        let gone = st
            .enforce_retention(&retention, ROLLUP_BASE + 3 * DAY + 720 * MIN)
            .unwrap();
        assert_eq!(gone, vec![day_stamp(ROLLUP_BASE + DAY)]);
        assert!(st.deleted_through().unwrap().is_some());
        assert_eq!(st.deletions().unwrap(), Deletions::Unrecorded);
        assert!(!before_is_empty(&st, 3), "proven beside unrecorded rows");
    }

    #[test]
    fn a_template_first_seen_in_a_deleted_day_file_is_a_trace_of_it() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        for day in 0..3u64 {
            let rows: Vec<(u64, usize, i32)> = (0..120u64)
                .map(|i| (ROLLUP_BASE + day * DAY + i * MIN, 0, 17))
                .collect();
            write_rows(&mut st, &mut fx, &rows);
        }
        let oldest = st.day_stamps().unwrap()[0];
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(d.path().join(format!("logs-{oldest}.db{suffix}")));
        }
        st.day = None;
        st.expire_rollup(&RollupRetention { max_age_days: 1 }, ROLLUP_BASE + 2 * DAY)
            .unwrap();
        let (counters_from, _) = st.rollup_span().unwrap().unwrap();
        assert_eq!(
            counters_from,
            ROLLUP_BASE + DAY,
            "no counter is older than the oldest day file"
        );
        assert_eq!(st.deletions().unwrap(), Deletions::Unrecorded);
    }

    /// Per-group counts over `[since, until]` by decoding every block, the
    /// group-by counterpart of [`scan_count`].
    fn scan_groups(
        st: &Store,
        fx: &Fixture,
        since: u64,
        until: u64,
        axis: GroupAxis,
    ) -> std::collections::BTreeMap<String, u64> {
        let stacks = st.load_stacks().unwrap();
        let mut out = std::collections::BTreeMap::new();
        let scan = BlockScan {
            ts_min: 0,
            ts_max: u64::MAX,
            ..Default::default()
        };
        st.scan_blocks(&scan, |row| {
            let block = logpress_codec::block::decode_block(
                &row.payload,
                &fx.miner,
                &stacks,
                &fx.keys,
                &fx.dicts,
                &fx.global,
            )?;
            for e in &block.events {
                if e.time_unix_nano < since || e.time_unix_nano > until {
                    continue;
                }
                let label = match axis {
                    GroupAxis::Severity => {
                        logpress_config::severity_name_for(e.severity_number).to_string()
                    }
                    GroupAxis::Service => {
                        crate::write::resource_group(&block.resources[e.resource as usize]).0
                    }
                };
                *out.entry(label).or_insert(0) += 1;
            }
            Ok(true)
        })
        .unwrap();
        out
    }

    /// Windows land everywhere: in gaps between blocks, inside them, on their
    /// first and last rows and a nanosecond either side, and across blocks
    /// whose rows arrived out of order.
    #[test]
    fn answers_through_the_cut_are_exactly_what_a_full_scan_counts() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        let mut seed = 20_261_022u64;
        // Twelve blocks of five minutes, two minutes apart, with rows at
        // uneven seconds; every third block's rows are pushed newest first.
        let mut ends: Vec<u64> = Vec::new();
        for blk in 0..12u64 {
            let start = minute(blk * 7) + (lcg(&mut seed) % 50) * SEC;
            let mut rows: Vec<(u64, usize, i32)> = (0..40u64)
                .map(|i| {
                    let ts = start + i * 7 * SEC + lcg(&mut seed) % SEC;
                    let service = (lcg(&mut seed) % 3) as usize;
                    let severity = ROLLUP_SEVERITIES[(lcg(&mut seed) % 5) as usize];
                    (ts, service, severity)
                })
                .collect();
            if blk % 3 == 2 {
                rows.reverse();
            }
            ends.extend(rows.iter().map(|r| r.0).min());
            ends.extend(rows.iter().map(|r| r.0).max());
            write_rows(&mut st, &mut fx, &rows);
        }

        // Every block's first and last row, a nanosecond either side, and
        // random points in and around the corpus.
        let mut points: Vec<u64> = ends.iter().flat_map(|t| [t - 1, *t, t + 1]).collect();
        let span = 86 * MIN;
        points.extend((0..60).map(|_| minute(0) - 2 * MIN + lcg(&mut seed) % (span + 4 * MIN)));

        let (mut folded, mut walked, mut checked) = (0, 0, 0);
        for _ in 0..300 {
            let a = points[(lcg(&mut seed) % points.len() as u64) as usize];
            let b = points[(lcg(&mut seed) % points.len() as u64) as usize];
            let (since, until) = (a.min(b), a.max(b));
            let service =
                [None, Some("api"), Some("worker"), Some("cron")][(lcg(&mut seed) % 4) as usize];
            let min_severity = [None, Some(9), Some(17)][(lcg(&mut seed) % 3) as usize];

            let (total, cut) = counted_through_the_cut(&st, since, until, service, min_severity);
            assert_eq!(
                total,
                scan_count(&st, &fx, since, until, service, min_severity),
                "[{since}, {until}] {service:?} >= {min_severity:?}: {cut:?}"
            );
            let w = widening(since, until);
            if (w.before.is_some() && cut.empty.before) || (w.after.is_some() && cut.empty.after) {
                folded += 1;
            }
            if cut.split.edges().next().is_some() {
                walked += 1;
            }

            for axis in [GroupAxis::Severity, GroupAxis::Service] {
                let (got, cut) = grouped_through_the_cut(&st, since, until, axis);
                assert_eq!(
                    got,
                    scan_groups(&st, &fx, since, until, axis),
                    "{axis:?} over [{since}, {until}]: {cut:?}"
                );
            }
            checked += 1;
        }
        assert_eq!(checked, 300);
        // Both halves of the rule have to have been exercised for the
        // agreement to mean anything.
        assert!(
            folded > 30,
            "only {folded} windows answered an edge minute whole"
        );
        assert!(walked > 30, "only {walked} windows read an edge from rows");
    }
}
