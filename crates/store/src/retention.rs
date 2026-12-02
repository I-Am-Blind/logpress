//! Expiry: deleting whole day files, the counters that outlive them, and the
//! record of how far the deleted rows reached.
//!
//! Day files age out a file at a time with `unlink`, since a SQLite `DELETE`
//! would leave the file's size untouched. The minute rollups expire a row at
//! a time instead, which lets them keep a longer limit and outlive the
//! blocks they summarise. A day file goes only after `meta` records the
//! newest timestamp its blocks reach; [`Deletions`] is what a reader makes
//! of that record.

use super::buckets::bucket_of;
use super::day_file::remove_db_files;
use super::Store;
use anyhow::{Context, Result};
use logpress_config::Retention;
use logpress_util::time::{day_stamp, day_start_nanos};
use rusqlite::params;

/// The `meta` key holding the newest timestamp a deleted row can carry: the
/// greatest `ts_max` among the blocks of every day file retention has deleted,
/// in nanoseconds. Absent while retention has deleted no block.
const DELETED_THROUGH: &str = "deleted_through";

/// The `meta` key present once this store has lost a day file whose rows
/// [`DELETED_THROUGH`] does not reach over. See [`Deletions::Unrecorded`].
const DELETIONS_UNRECORDED: &str = "deletions_unrecorded";

/// What a store knows about the rows retention has deleted, and so about where
/// its counters can hold rows that no surviving block holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Deletions {
    /// No day file has been deleted, as far as anything the store holds shows.
    Nothing,
    /// Every deleted row is stamped at or before this nanosecond.
    Through(u64),
    /// A day file has gone without a record of how far its rows reached:
    /// deleted while the store kept no record, deleted by hand, or not readable
    /// when retention deleted it. Its rows can be in any minute's counter.
    Unrecorded,
}

/// `[retention]` for the rollup: how long the counters outlive the raw.
///
/// Day files age out wholesale; a summary that ages out with what it
/// summarises buys nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RollupRetention {
    /// Delete rollup rows older than this many days. `0` disables the limit.
    pub max_age_days: u32,
}

impl Default for RollupRetention {
    /// A year. Long enough for the year-on-year comparison a rollup exists to
    /// make possible, and short enough that an unattended store still stops
    /// growing.
    fn default() -> Self {
        RollupRetention { max_age_days: 365 }
    }
}

impl Store {
    /// Delete whole day files until both retention limits are satisfied.
    ///
    /// Oldest first, and never the day currently being written: that file
    /// has an open write connection and is where the next block is going.
    /// Removes files, never rows: a SQLite `DELETE` would leave the file
    /// the same size and need a `VACUUM` to return the space.
    ///
    /// Records how far the rows of the removed files reach before removing
    /// them; see `Store::record_deletion`.
    pub fn enforce_retention(&mut self, r: &Retention, now_nanos: u64) -> Result<Vec<u32>> {
        let first_pass = !std::mem::replace(&mut self.retention_ran, true);
        let today = day_stamp(now_nanos);
        let all_days = self.day_stamps()?;
        let mut stamps: Vec<u32> = all_days.iter().copied().filter(|s| *s != today).collect();
        if stamps.is_empty() {
            return Ok(Vec::new());
        }
        stamps.sort_unstable();

        let mut doomed: Vec<u32> = Vec::new();
        if r.max_age_days > 0 {
            let cutoff =
                day_stamp(now_nanos.saturating_sub(r.max_age_days as u64 * 86_400 * 1_000_000_000));
            doomed.extend(stamps.iter().copied().filter(|s| *s < cutoff));
        }
        let by_age = doomed.len();

        if let Some(cap) = r.max_disk_bytes {
            let mut total = self.dir_bytes()?;
            for s in stamps.iter().copied() {
                if total <= cap {
                    break;
                }
                if doomed.contains(&s) {
                    continue;
                }
                total = total.saturating_sub(self.day_bytes(s));
                doomed.push(s);
            }
        }

        doomed.sort_unstable();
        doomed.dedup();
        if first_pass {
            self.warn_if_wholesale(&doomed, &all_days, limits_that_chose(by_age, doomed.len()));
        }
        self.record_deletion(&doomed)?;
        for s in &doomed {
            // The sidecars go with it; see `DB_SIDECARS`.
            remove_db_files(&self.day_path(*s))?;
            // Drop a cached handle to a file that no longer exists.
            if matches!(&self.day, Some((d, _)) if d == s) {
                self.day = None;
            }
        }
        if !doomed.is_empty() {
            self.clear_query_cache();
        }
        Ok(doomed)
    }

    /// Record how far the rows of the day files about to be deleted reach,
    /// before any of them is.
    ///
    /// Raises [`DELETED_THROUGH`] to the greatest `ts_max` among their blocks,
    /// and sets [`DELETIONS_UNRECORDED`] where that cannot cover every row the
    /// counters hold from a deleted file:
    ///
    /// - a file that will not open or read, while the counters hold anything
    ///   that could be its rows;
    /// - a store with no record yet that already holds a trace of a day file
    ///   deleted without one (see [`Store::holds_a_trace_of_a_deleted_day`]),
    ///   asked here because the files this pass removes leave traces of
    ///   their own.
    ///
    /// Committed with `synchronous=FULL` regardless of the store's own
    /// setting, so the record is on disk before a file it describes is
    /// removed.
    fn record_deletion(&mut self, doomed: &[u32]) -> Result<()> {
        if doomed.is_empty() {
            return Ok(());
        }
        let mut newest: Option<u64> = None;
        let mut unread = false;
        for stamp in doomed {
            match self.newest_row_in(*stamp) {
                Ok(reach) => newest = newest.max(reach),
                Err(e) => {
                    tracing::debug!("could not read how far logs-{stamp}.db reaches: {e:#}");
                    unread = true;
                }
            }
        }
        let recorded = self.deleted_through()?;
        let unrecorded = self.meta_get(DELETIONS_UNRECORDED)?.is_none()
            && ((unread && self.rollup_span()?.is_some())
                || (recorded.is_none() && self.holds_a_trace_of_a_deleted_day()?));
        let raised = newest.filter(|t| recorded.is_none_or(|r| *t > r));
        if !unrecorded && raised.is_none() {
            return Ok(());
        }
        self.meta.execute_batch("PRAGMA synchronous=FULL")?;
        let written = self.write_deletion_record(unrecorded, raised);
        self.meta.execute_batch(&format!(
            "PRAGMA synchronous={}",
            self.cfg.sqlite_synchronous.as_pragma()
        ))?;
        written
    }

    /// Write what [`Store::record_deletion`] decided: the flag, then the raised
    /// timestamp.
    fn write_deletion_record(&mut self, unrecorded: bool, through: Option<u64>) -> Result<()> {
        if unrecorded {
            self.meta_set(DELETIONS_UNRECORDED, "1")?;
        }
        if let Some(through) = through {
            self.meta_set(DELETED_THROUGH, &through.to_string())?;
        }
        Ok(())
    }

    /// The greatest `ts_max` among a day file's blocks, or `None` for a file
    /// holding none.
    ///
    /// Taken over the unsigned values: `ts_max` is stored as a signed integer,
    /// and one past `i64::MAX` reads back negative.
    fn newest_row_in(&self, stamp: u32) -> Result<Option<u64>> {
        let conn = self.open_day_bare(stamp)?;
        let mut q = conn.prepare("SELECT ts_max FROM blocks")?;
        let mut rows = q.query([])?;
        let mut newest = None;
        while let Some(r) = rows.next()? {
            newest = newest.max(Some(r.get::<_, i64>(0)? as u64));
        }
        Ok(newest)
    }

    /// The newest timestamp a row retention has deleted can carry, or `None`
    /// while retention has deleted no block.
    pub(super) fn deleted_through(&self) -> Result<Option<u64>> {
        self.meta_get(DELETED_THROUGH)?
            .map(|v| {
                v.parse::<u64>().with_context(|| {
                    format!("meta.db holds {DELETED_THROUGH} = {v:?}, which is not a timestamp")
                })
            })
            .transpose()
    }

    /// What this store knows about the rows retention has deleted.
    ///
    /// A store with neither key has deleted nothing, or deleted day files while
    /// it kept no record; [`Store::holds_a_trace_of_a_deleted_day`] tells the
    /// two apart wherever a deleted file left a trace.
    pub(super) fn deletions(&self) -> Result<Deletions> {
        if self.meta_get(DELETIONS_UNRECORDED)?.is_some() {
            return Ok(Deletions::Unrecorded);
        }
        if let Some(through) = self.deleted_through()? {
            return Ok(Deletions::Through(through));
        }
        Ok(match self.holds_a_trace_of_a_deleted_day()? {
            true => Deletions::Unrecorded,
            false => Deletions::Nothing,
        })
    }

    /// Whether this store holds a counter or a template sighting older than
    /// its oldest day file.
    ///
    /// Either is left behind by a deleted day file: a block is filed under
    /// the day its oldest row falls in, so while its file is present neither
    /// can be older than it. With no day file left, any counter or sighting
    /// is one.
    ///
    /// Not visible here: a deleted file whose rows carried no template, or
    /// whose counter has since expired on its own limit.
    fn holds_a_trace_of_a_deleted_day(&self) -> Result<bool> {
        let oldest = self.day_stamps()?.first().copied().map(day_start_nanos);
        let older = |t: u64| oldest.is_none_or(|from| t < from);
        if self.rollup_span()?.is_some_and(|(from, _)| older(from)) {
            return Ok(true);
        }
        let sighting: Option<i64> = self.meta.query_row(
            "SELECT min(first_seen_ts) FROM template_registry",
            [],
            |r| r.get(0),
        )?;
        Ok(sighting.is_some_and(|t| older(t as u64)))
    }

    /// Throw away every cached query answer.
    ///
    /// Called when a day file is unlinked, and only then: a cached answer
    /// names a block by day and id, and a living day file's AUTOINCREMENT id
    /// is never reused, so compaction needs nothing here.
    ///
    /// A deleted day file is the one case that breaks: if that stamp is ever
    /// written again, the new file starts its ids at 1, and a leftover entry
    /// would name the wrong block. [`Store::expire_rollup`] guards the same
    /// hazard.
    ///
    /// Best effort: a cache that cannot be deleted is logged and left.
    fn clear_query_cache(&self) {
        let dir = self.dir.join(super::QUERY_CACHE_DIR);
        if !dir.exists() {
            return;
        }
        if let Err(e) = std::fs::remove_dir_all(&dir) {
            tracing::warn!("could not clear {} after retention: {e}", dir.display());
        }
    }

    /// Delete rollup rows past their own, longer limit.
    ///
    /// Separate from [`Store::enforce_retention`]: a separate limit on a
    /// separate table, expired a row at a time with `DELETE` instead of by
    /// unlinking a file.
    pub fn expire_rollup(&mut self, rollup: &RollupRetention, now_nanos: u64) -> Result<()> {
        // Watermarks for day files that are gone: harmless until that day
        // comes back, when a leftover mark would claim its blocks were
        // already counted.
        let alive: Vec<i64> = self.day_stamps()?.iter().map(|s| *s as i64).collect();
        let list = alive
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
            .join(",");
        self.meta.execute(
            &format!("DELETE FROM rollup_progress WHERE day NOT IN ({list})"),
            [],
        )?;

        if rollup.max_age_days == 0 {
            return Ok(());
        }
        let cutoff = bucket_of(
            now_nanos.saturating_sub(rollup.max_age_days as u64 * 86_400 * 1_000_000_000),
        ) as i64;
        let tx = self.meta.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM rollup_1m WHERE bucket_min < ?1",
            params![cutoff],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Warn when the first retention pass after opening a store would take
    /// most of it away.
    ///
    /// Timestamps come from the data, not the clock: a directory imported
    /// from an archive can be entirely past `retention.max_age_days` the
    /// moment it is opened, and the first pass deletes the lot. The setting
    /// still applies; this only keeps that from happening in silence.
    ///
    /// Only the first pass after opening warns, since a warning that fires
    /// most days is one people stop reading.
    fn warn_if_wholesale(&self, doomed: &[u32], all_days: &[u32], cause: &str) {
        // More than half the store: a running deployment never comes near
        // this, and a store that predates the limit entirely is always over.
        if doomed.is_empty() || doomed.len() * 2 <= all_days.len() {
            return;
        }
        let kept: Vec<u32> = all_days
            .iter()
            .copied()
            .filter(|s| !doomed.contains(s))
            .collect();
        let keeping = match (kept.first(), kept.last()) {
            (Some(a), Some(b)) => {
                format!(
                    "{} day file(s) survive, dated {} to {}",
                    kept.len(),
                    iso_day(*a),
                    iso_day(*b)
                )
            }
            _ => "nothing survives".to_string(),
        };
        tracing::warn!(
            "retention is about to delete {} of the {} day file(s) in {}: {} event(s) dated {} to {}, and {}. \
             {} chose them, on the first retention pass since this store was opened. \
             If this directory was imported or restored, its events carry the dates they were \
             logged with rather than today's, so retention reads all of them as expired. \
             Set retention.max_age_days = 0 to keep data of any age.",
            doomed.len(),
            all_days.len(),
            self.dir.display(),
            self.events_in_days(doomed),
            iso_day(doomed[0]),
            iso_day(doomed[doomed.len() - 1]),
            keeping,
            cause,
        );
    }

    /// Events held in these day files, so the warning can say how much is at
    /// stake.
    ///
    /// Best effort: a day file that will not open or answer counts as
    /// nothing; that is no reason to fail retention.
    fn events_in_days(&self, stamps: &[u32]) -> u64 {
        stamps
            .iter()
            .filter_map(|s| {
                let conn = self.open_day_readonly(*s).ok()?;
                conn.query_row("SELECT coalesce(sum(n_events),0) FROM blocks", [], |r| {
                    r.get::<_, i64>(0)
                })
                .ok()
            })
            .map(|n| n.max(0) as u64)
            .sum()
    }
}
/// A `YYYYMMDD` day stamp written the way a person reads a date.
fn iso_day(stamp: u32) -> String {
    format!(
        "{:04}-{:02}-{:02}",
        stamp / 10_000,
        stamp / 100 % 100,
        stamp % 100
    )
}

/// Which retention limits chose the day files a pass is about to delete, named
/// so the warning points at the setting to change.
fn limits_that_chose(by_age: usize, total: usize) -> &'static str {
    match (by_age, total - by_age) {
        (0, _) => "retention.max_disk_bytes",
        (_, 0) => "retention.max_age_days",
        _ => "retention.max_age_days and retention.max_disk_bytes",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::*;
    use crate::*;
    use logpress_config::Storage;
    use logpress_util::time::day_stamp;

    // ------------------------------------------------------- retention

    #[test]
    fn the_age_limit_removes_only_what_is_older_than_it() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let now = 1_700_000_000_000_000_000u64;
        for back in [0u64, 1, 10, 40, 400] {
            fake_day(d.path(), day_stamp(now - back * DAY), 1024);
        }
        let r = Retention {
            max_age_days: 30,
            max_disk_bytes: None,
            rollup_max_age_days: 365,
            check_interval_secs: 1,
        };
        st.enforce_retention(&r, now).unwrap();
        assert_eq!(
            present(d.path()),
            vec![
                day_stamp(now - 10 * DAY),
                day_stamp(now - DAY),
                day_stamp(now)
            ],
            "only files older than 30 days should go"
        );
    }

    /// The day being written to has an open connection and is where the next
    /// block is going. Deleting it would be data loss, not expiry.
    #[test]
    fn today_is_never_removed_however_tight_the_limits() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let now = 1_700_000_000_000_000_000u64;
        fake_day(d.path(), day_stamp(now), 10_000_000);
        let r = Retention {
            max_age_days: 1,
            max_disk_bytes: Some(1),
            rollup_max_age_days: 365,
            check_interval_secs: 1,
        };
        st.enforce_retention(&r, now).unwrap();
        assert_eq!(present(d.path()), vec![day_stamp(now)]);
    }

    #[test]
    fn the_size_limit_drops_oldest_first_until_it_fits() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let now = 1_700_000_000_000_000_000u64;
        for back in [1u64, 2, 3, 4] {
            fake_day(d.path(), day_stamp(now - back * DAY), 10_000);
        }
        // meta.db is counted too, so the cap allows headroom for it.
        let before = st.dir_bytes().unwrap();
        let r = Retention {
            max_age_days: 0, // age disabled; size alone must do the work
            max_disk_bytes: Some(before - 20_000),
            rollup_max_age_days: 365,
            check_interval_secs: 1,
        };
        let gone = st.enforce_retention(&r, now).unwrap();
        assert_eq!(
            gone,
            vec![day_stamp(now - 4 * DAY), day_stamp(now - 3 * DAY)],
            "oldest two should go, in order"
        );
        assert!(st.dir_bytes().unwrap() <= before - 20_000);
    }

    #[test]
    fn both_limits_disabled_removes_nothing() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let now = 1_700_000_000_000_000_000u64;
        fake_day(d.path(), day_stamp(now - 9_999 * DAY), 1024);
        let r = Retention {
            max_age_days: 0,
            max_disk_bytes: None,
            rollup_max_age_days: 365,
            check_interval_secs: 1,
        };
        assert!(st.enforce_retention(&r, now).unwrap().is_empty());
        assert_eq!(present(d.path()).len(), 1);
    }

    /// SQLite leaves -wal and -shm beside the database. Leaving them behind
    /// would strand exactly the bytes the size limit was trying to reclaim.
    #[test]
    fn sqlite_sidecar_files_go_with_their_day() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let now = 1_700_000_000_000_000_000u64;
        let old = day_stamp(now - 90 * DAY);
        fake_day(d.path(), old, 1024);
        std::fs::write(d.path().join(format!("logs-{old}.db-wal")), b"w").unwrap();
        std::fs::write(d.path().join(format!("logs-{old}.db-shm")), b"s").unwrap();
        let r = Retention {
            max_age_days: 30,
            max_disk_bytes: None,
            rollup_max_age_days: 365,
            check_interval_secs: 1,
        };
        st.enforce_retention(&r, now).unwrap();
        for sfx in ["", "-wal", "-shm"] {
            assert!(
                !d.path().join(format!("logs-{old}.db{sfx}")).exists(),
                "logs-{old}.db{sfx} survived"
            );
        }
    }

    /// The surviving data must still be readable. Retention that leaves the
    /// store unqueryable is worse than a full disk.
    #[test]
    fn what_survives_retention_is_still_queryable() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let now = 1_700_000_000_000_000_000u64;
        fake_day(d.path(), day_stamp(now - 90 * DAY), 1024);
        let r = Retention {
            max_age_days: 30,
            max_disk_bytes: None,
            rollup_max_age_days: 365,
            check_interval_secs: 1,
        };
        st.enforce_retention(&r, now).unwrap();
        // scan_blocks opens every remaining day file; a stale cached handle or
        // a half-deleted file would surface here.
        let mut n = 0;
        st.scan_blocks_for_trace(0, u64::MAX, None, false, |_| {
            n += 1;
            Ok(true)
        })
        .expect("store must still be readable after retention");
        assert_eq!(n, 0);
        st.stats().expect("stats must still work");
    }

    /// Timestamps come from the data, not the clock, so an imported store can
    /// be entirely past the age limit the moment it is opened, and the first
    /// pass deletes all of it. The deletion is correct; doing it in silence
    /// is what this test refuses.
    #[test]
    fn a_store_that_is_entirely_expired_says_so_before_deleting_it() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let events = write_corpus(&mut st, 3, 1);
        // The corpus is dated 2023. Nearly three years on, every day of it is
        // past the 30-day default.
        let now = 1_700_000_000_000_000_000u64 + 1_000 * DAY;

        let warned = capture_warnings(|| {
            st.enforce_retention(&Retention::default(), now).unwrap();
        });

        assert!(
            warned.contains("retention.max_age_days"),
            "the warning must name the setting to change:\n{warned}"
        );
        assert!(
            warned.contains("3 of the 3 day file(s)"),
            "and how much of the store goes:\n{warned}"
        );
        assert!(
            warned.contains(&events.to_string()),
            "and how many events:\n{warned}"
        );
        assert!(
            warned.contains("2023-11-14"),
            "and the dates covered:\n{warned}"
        );
        assert!(
            warned.contains("nothing survives"),
            "and what is kept:\n{warned}"
        );
        assert!(
            present(d.path()).is_empty(),
            "the deletion itself must be unchanged"
        );
    }

    /// Steady state stays quiet, and stays quiet later too: the warning is
    /// about what a directory looked like when it was opened, not about every
    /// pass that runs afterwards.
    #[test]
    fn only_the_first_pass_after_opening_can_warn() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let now = 1_700_000_000_000_000_000u64;
        for back in [0u64, 1, 2, 31] {
            fake_day(d.path(), day_stamp(now - back * DAY), 1024);
        }
        let r = Retention {
            max_age_days: 30,
            max_disk_bytes: None,
            rollup_max_age_days: 365,
            check_interval_secs: 1,
        };

        let first = capture_warnings(|| {
            st.enforce_retention(&r, now).unwrap();
        });
        assert!(
            first.is_empty(),
            "one day file ageing out of a live store is not news:\n{first}"
        );
        assert_eq!(present(d.path()).len(), 3);

        // A year on, the rest of the store is past the limit too. Still no
        // warning: this process watched it get there.
        let later = capture_warnings(|| {
            st.enforce_retention(&r, now + 365 * DAY).unwrap();
        });
        assert!(later.is_empty(), "a later pass warned:\n{later}");
        assert!(present(d.path()).is_empty());
    }

    /// Retention records how far the rows of the day files it deletes reach,
    /// before it deletes them, and the record outlives the handle that wrote
    /// it. A store that has deleted nothing holds no record at all.
    #[test]
    fn retention_records_how_far_the_rows_it_deletes_reach() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        write_corpus(&mut st, 3, 2);
        assert_eq!(st.deletions().unwrap(), Deletions::Nothing);
        assert_eq!(st.meta_get(DELETED_THROUGH).unwrap(), None);
        assert_eq!(st.meta_get(DELETIONS_UNRECORDED).unwrap(), None);

        let reach = |st: &Store, stamp: u32| -> u64 {
            let conn = st.open_day_readonly(stamp).unwrap();
            conn.query_row("SELECT max(ts_max) FROM blocks", [], |r| r.get::<_, i64>(0))
                .unwrap() as u64
        };
        let stamps = st.day_stamps().unwrap();
        let (first, second) = (reach(&st, stamps[0]), reach(&st, stamps[1]));
        let r = Retention {
            max_age_days: 1,
            max_disk_bytes: None,
            rollup_max_age_days: 365,
            check_interval_secs: 1,
        };
        // `write_corpus` writes its days from this instant.
        let base = 1_700_000_000_000_000_000u64;

        assert_eq!(
            st.enforce_retention(&r, base + 2 * DAY).unwrap(),
            vec![stamps[0]]
        );
        assert_eq!(st.deleted_through().unwrap(), Some(first));
        assert_eq!(st.deletions().unwrap(), Deletions::Through(first));

        assert_eq!(
            st.enforce_retention(&r, base + 3 * DAY).unwrap(),
            vec![stamps[1]]
        );
        assert_eq!(st.deleted_through().unwrap(), Some(second));
        assert!(st.enforce_retention(&r, base + 3 * DAY).unwrap().is_empty());
        assert_eq!(st.deleted_through().unwrap(), Some(second));

        drop(st);
        let st = Store::open_readonly(d.path(), &Storage::default()).unwrap();
        assert_eq!(st.deletions().unwrap(), Deletions::Through(second));
    }

    /// A day file that will not open is deleted all the same. Its rows may
    /// be in any counter, unless the store holds none, when there is
    /// nothing to record.
    #[test]
    fn a_day_file_retention_cannot_read_leaves_its_rows_unrecorded() {
        let r = |days: u32| Retention {
            max_age_days: days,
            max_disk_bytes: None,
            rollup_max_age_days: 365,
            check_interval_secs: 1,
        };
        let now = 1_700_000_000_000_000_000u64;

        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        fake_day(d.path(), day_stamp(now - 40 * DAY), 1024);
        st.enforce_retention(&r(30), now).unwrap();
        assert!(present(d.path()).is_empty());
        assert_eq!(st.meta_get(DELETED_THROUGH).unwrap(), None);
        assert_eq!(st.meta_get(DELETIONS_UNRECORDED).unwrap(), None);
        assert_eq!(st.deletions().unwrap(), Deletions::Nothing);

        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        write_corpus(&mut st, 1, 1);
        let unreadable = day_stamp(now - 10 * DAY);
        fake_day(d.path(), unreadable, 1024);
        assert_eq!(st.enforce_retention(&r(5), now).unwrap(), vec![unreadable]);
        assert_eq!(st.deleted_through().unwrap(), None);
        assert_eq!(st.deletions().unwrap(), Deletions::Unrecorded);
    }

    /// The rollup expires on its own limit, and the raw on its own.
    #[test]
    fn the_rollup_expires_on_its_own_longer_limit() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        rollup_corpus(&mut st, &mut fx, 1, 200);
        let all = dump_rollup(&st);

        // Two days on, with a two-day limit: nothing is past it yet.
        let now = ROLLUP_BASE + 2 * DAY;
        st.expire_rollup(&RollupRetention { max_age_days: 2 }, now)
            .unwrap();
        assert_eq!(dump_rollup(&st), all, "nothing is past a two-day limit yet");

        st.expire_rollup(&RollupRetention { max_age_days: 0 }, now + 400 * DAY)
            .unwrap();
        assert_eq!(dump_rollup(&st), all, "a zero limit keeps everything");

        st.expire_rollup(&RollupRetention { max_age_days: 1 }, now)
            .unwrap();
        assert_eq!(dump_rollup(&st), "", "everything is past a one-day limit");
    }
}
