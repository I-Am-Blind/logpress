//! Counting a range from the blocks themselves, to check what the counters
//! say.
//!
//! Verification that reuses the summary it is verifying proves nothing, so
//! this is a scan and always will be. Exact equality, never closeness: a
//! rollup that says 412 where a scan says 409 is broken in a way nobody can
//! debug afterwards, since by then the raw may be gone.
//!
//! A separate file from the queries, for the same reason it is a separate
//! command: nothing on the answering path may call into it, or the check
//! would be measuring itself.

use super::buckets::{answered_buckets, answered_window};
use super::decode::{minutes_of, walk_rows};
use super::{BlockScan, BlockTables, Store};
use anyhow::Result;
use rusqlite::params;

/// What [`Store::rollup_check`] found: the rollup's answer for a range beside
/// the same range counted from the blocks themselves.
///
/// They must be equal. A rollup that says 412 where a scan says 409 is broken
/// in a way nobody can debug afterwards, because by then the raw may be gone.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RollupCheck {
    pub blocks: u64,
    /// Rows the blocks hold inside the range.
    pub scanned: u64,
    /// Rows the rollup accounts for inside the range.
    pub rolled_up: u64,
    /// Buckets left unchecked because their raw no longer exists.
    pub unverifiable_before: Option<u64>,
    /// The nanosecond span both sides were actually asked about: whole minutes,
    /// which is the only grain a minute counter can be checked in. `None` when
    /// the range holds no whole minute at all.
    ///
    /// Reported, not assumed: it is not always the span the caller asked
    /// for, since a window given to the second is answered out to both
    /// ends of the minutes it touches, and a check that quietly answers a
    /// different question from the one asked is what this command exists
    /// to catch.
    pub covered: Option<(u64, u64)>,
}

impl RollupCheck {
    pub fn agrees(&self) -> bool {
        self.scanned == self.rolled_up
    }
}

impl Store {
    /// Count a range from the blocks themselves and compare it with what the
    /// rollup says.
    ///
    /// Exact equality, never closeness: if the rollup says 412 for a window
    /// and a scan says 409, the product is broken in a way nobody can
    /// debug later, since by then the blocks may be gone.
    ///
    /// This is a scan: verification that reuses the summary it is
    /// verifying proves nothing. Buckets whose raw no longer exists cannot
    /// be checked at all, and are reported instead of counted as a
    /// disagreement.
    ///
    /// One grain: the counters'. A counter answers for a whole minute, so
    /// the span the two sides are compared over is whole minutes, reported
    /// in `RollupCheck::covered` since a caller who asked about `12:00:30`
    /// is owed the fact that the answer covers `12:00:00` onward. The
    /// block prune must use that same whole-minute span, not the caller's
    /// raw nanoseconds: a block living entirely in the rounded-away
    /// seconds would otherwise go unread while the rollup side still
    /// counts it, reporting a disagreement of exactly that block's row
    /// count on a store that is perfectly healthy.
    pub fn rollup_check(
        &self,
        tables: BlockTables<'_>,
        since_nanos: u64,
        until_nanos: u64,
    ) -> Result<RollupCheck> {
        self.require_rollup()?;
        let floor = self.recomputable_from()?.max(since_nanos);
        let (from, to) = answered_buckets(floor, until_nanos);
        // The whole minutes the counters answer for, which is what both sides
        // are asked about below. Resolved from `floor`, not `since_nanos`, so
        // widening down cannot reach back before the oldest minute the raw
        // still accounts for: `recomputable_from` is the first nanosecond of
        // a minute.
        let (lo, hi) = answered_window(floor, until_nanos);
        let mut check = RollupCheck {
            unverifiable_before: (floor > since_nanos).then_some(floor),
            covered: (from <= to).then_some((lo, hi)),
            ..Default::default()
        };
        let scan = BlockScan {
            ts_min: lo,
            ts_max: hi,
            ..Default::default()
        };
        self.scan_blocks(&scan, |row| {
            let walk = minutes_of(&walk_rows(&row.payload, tables)?);
            check.blocks += 1;
            // The same span as the prune, said in the grain the walk already
            // has: `lo` and `hi` are the first and last nanosecond of `from`
            // and `to`, so a row is inside one exactly when it is inside the
            // other.
            check.scanned += walk
                .by_resource
                .iter()
                .filter(|((bucket, _, _), _)| *bucket >= from && *bucket <= to)
                .map(|(_, n)| n)
                .sum::<u64>();
            Ok(true)
        })?;
        check.rolled_up = self.meta.query_row(
            "SELECT coalesce(sum(n), 0) FROM rollup_1m WHERE bucket_min >= ?1 AND bucket_min <= ?2",
            params![from as i64, to as i64],
            |r| r.get::<_, i64>(0),
        )? as u64;
        Ok(check)
    }

    /// Verify a range against the blocks themselves, loading this store's own
    /// id tables to read them.
    ///
    /// What a caller with only a data directory can run. [`Store::rollup_check`]
    /// is the same work for a caller that already holds the tables, which the
    /// writer does.
    pub fn rollup_verify(&self, since_nanos: u64, until_nanos: u64) -> Result<RollupCheck> {
        let tables = self.stored_tables()?;
        self.rollup_check(tables.view(), since_nanos, until_nanos)
    }
}

#[cfg(test)]
mod tests {
    use crate::testkit::*;
    use crate::*;
    use logpress_config::Storage;

    /// The verification path, on a store where every block still exists.
    #[test]
    fn a_check_over_surviving_raw_agrees_exactly() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        let rows = rollup_corpus(&mut st, &mut fx, 2, 250);

        let check = st.rollup_check(fx.tables(), 0, u64::MAX).unwrap();
        assert_eq!(check.scanned, rows);
        assert_eq!(check.rolled_up, rows);
        assert!(check.agrees());
        assert_eq!(check.unverifiable_before, None);
        assert!(check.blocks >= 2);
    }

    /// The same verification over a window that does not start on a minute,
    /// which is every window an operator actually types.
    ///
    /// `verify` compares a scan against the counters, and both halves must
    /// be given the same grain. A block prune given the caller's raw
    /// nanoseconds would miss a block living entirely in the seconds the
    /// counters round away, reporting a disagreement of exactly that
    /// block's row count on a store with nothing wrong with it.
    #[test]
    fn a_check_over_a_window_that_does_not_start_on_a_minute_still_agrees() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        rollup_corpus(&mut st, &mut fx, 2, 250);

        // One nanosecond past the end of the first block, which is inside a
        // minute the first block has rows in and the second block also reaches.
        // That is the shape: the prune drops a block whose minutes are in
        // range.
        let first_ends: u64 = {
            let conn = st.open_day_readonly(st.day_stamps().unwrap()[0]).unwrap();
            conn.query_row("SELECT ts_max FROM blocks ORDER BY id LIMIT 1", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap() as u64
        };
        let since = first_ends + 1;
        assert!(
            !since.is_multiple_of(BUCKET_NANOS),
            "the window has to start mid-minute or this proves nothing"
        );

        let check = st.rollup_check(fx.tables(), since, u64::MAX).unwrap();
        assert!(
            check.agrees(),
            "a healthy store must not be reported as broken because the window \
             was typed to the second: {} scanned against {} counted",
            check.scanned,
            check.rolled_up
        );
        assert_eq!(
            check.covered.map(|(lo, _)| lo),
            Some(bucket_start(bucket_of(since))),
            "and it has to say which span it actually checked, because it is not \
             the one it was asked about"
        );
        assert!(check.scanned > 0);
    }
}
