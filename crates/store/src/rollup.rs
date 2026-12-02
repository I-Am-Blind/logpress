//! The minute rollup table (`rollup_1m`) and the watermark that keeps it exact.
//!
//! A counter moves exactly once per event, in the same transaction as the
//! watermark that records it. This file holds the delta a block contributes,
//! the upsert that applies it, and the catch-up that folds blocks a crash left
//! uncounted. Querying the table is [`super::rollup_query`]; checking it
//! against the blocks is [`super::rollup_check`].

use super::buckets::{bucket_end, bucket_of};
use super::decode::{counts_of, minutes_of, walk_rows};
use super::schema::has_table;
use super::write::BlockRef;
use super::{BlockTables, RollupIndex, Store};
use anyhow::Result;
use logpress_util::time::day_start_nanos;
use rusqlite::{params, Connection};
use std::collections::BTreeMap;

/// What one block adds to the minute rollups.
///
/// Built by one walk over the block's rows, applied in one transaction with
/// the watermark.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct RollupDelta {
    /// `(bucket, service_id, severity) -> rows`, ascending.
    pub(super) by_service: Vec<((u32, i64, i32), u64)>,
    /// Rows counted, repeats included. Equal to the block's event count.
    pub(super) rows: u64,
}

impl RollupDelta {
    /// Groups per-minute counts by service id, under the ids this store
    /// interned for the block.
    ///
    /// An index missing from `service_of` is counted under service 0, an id
    /// SQLite never mints; callers that only need totals pass an empty table.
    pub(super) fn of_minutes(minutes: &[((u32, u32, i32), u64)], service_of: &[i64]) -> Self {
        let mut by_service: BTreeMap<(u32, i64, i32), u64> = BTreeMap::new();
        let mut rows = 0u64;
        for &((bucket, resource, severity), n) in minutes {
            let service = service_of.get(resource as usize).copied().unwrap_or(0);
            *by_service.entry((bucket, service, severity)).or_default() += n;
            rows += n;
        }
        RollupDelta {
            by_service: by_service.into_iter().collect(),
            rows,
        }
    }
}

impl Store {
    /// Errors if the rollup is not complete.
    ///
    /// An incomplete rollup answers zero for minutes it never counted, which
    /// an alert rule can't tell apart from "nothing happened".
    ///
    /// # Errors
    /// Returns an error unless the rollup index is [`RollupIndex::Current`].
    pub(super) fn require_rollup(&self) -> Result<()> {
        if self.rollup_index()? != RollupIndex::Current {
            anyhow::bail!(
                "{} has no complete minute rollup: it holds blocks that were stored before \
                 the rollup existed, so a count from it would be silently short. \
                 Run `logpress reindex` to build it from the blocks that survive.",
                self.dir.display()
            );
        }
        Ok(())
    }

    /// Whether every stored block's rows are already in the minute rollups.
    ///
    /// A block becomes durable one transaction before its counts reach
    /// `meta.db`, so a crash in between leaves it uncounted without changing
    /// the range the counters report. [`Store::rollup_catch_up`] closes that
    /// hole; a reader should call this first and fall back to the blocks when
    /// it answers false.
    ///
    /// Opens one connection per day stamp: cheap once per query, not once per
    /// bucket.
    pub fn rollup_folded_every_block(&self) -> Result<bool> {
        for stamp in self.day_stamps()? {
            let through = self.folded_through(stamp)?;
            // Not `open_day_readonly`: its pragmas (cache, mmap) cost more
            // than this single-page read needs.
            let conn = self.open_day_bare(stamp)?;
            let newest: Option<i64> =
                conn.query_row("SELECT max(id) FROM blocks", [], |r| r.get(0))?;
            if newest.is_some_and(|id| id > through) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The highest block id in `day` whose rows are already in the rollup.
    pub(super) fn folded_through(&self, day: u32) -> Result<i64> {
        let mut q = self
            .meta
            .prepare("SELECT through_block FROM rollup_progress WHERE day = ?1")?;
        let mut rows = q.query(params![day as i64])?;
        Ok(match rows.next()? {
            Some(r) => r.get(0)?,
            None => 0,
        })
    }

    /// Counts every stored block the rollup has not counted yet, repairing the
    /// one hole the write path can leave: a block becomes durable one
    /// transaction before its counts reach `meta.db`, so a crash in between
    /// leaves it uncounted.
    ///
    /// A block above the watermark that compaction already merged is skipped:
    /// `merged_blocks` marks it, and its events are already counted under the
    /// ids it replaced. Folds through [`Store::fold_into_meta`], the same path
    /// arrival uses, so registry, rollup and watermark move together.
    ///
    /// Must run before compaction, which replaces block ids an uncounted
    /// block would otherwise be found under. Returns the number of blocks
    /// folded.
    pub fn rollup_catch_up(&mut self, tables: BlockTables<'_>) -> Result<u64> {
        // A rollup that was never complete needs building via `reindex`, not
        // folding from zero at every startup.
        if self.rollup_index()? != RollupIndex::Current {
            return Ok(0);
        }
        let mut folded = 0u64;
        let mut merges = 0u64;
        for stamp in self.day_stamps()? {
            let through = self.folded_through(stamp)?;
            let pending: Vec<PendingBlock> = {
                let conn = self.open_day_readonly(stamp)?;
                // No `merged_blocks` table means no merge was recorded; treat
                // every block here as an arrival.
                let sql = if has_table(&conn, "merged_blocks")? {
                    "SELECT b.id, b.ts_min, b.ts_max,
                            EXISTS(SELECT 1 FROM merged_blocks m WHERE m.id = b.id),
                            b.payload
                       FROM blocks b WHERE b.id > ?1 ORDER BY b.id"
                } else {
                    "SELECT b.id, b.ts_min, b.ts_max, 0, b.payload
                       FROM blocks b WHERE b.id > ?1 ORDER BY b.id"
                };
                let mut q = conn.prepare(sql)?;
                let rows = q.query_map(params![through], |r| {
                    Ok(PendingBlock {
                        id: r.get(0)?,
                        ts_min: r.get::<_, i64>(1)? as u64,
                        ts_max: r.get::<_, i64>(2)? as u64,
                        merged: r.get::<_, i64>(3)? != 0,
                        payload: r.get(4)?,
                    })
                })?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            for PendingBlock {
                id,
                ts_min,
                ts_max,
                merged,
                payload,
            } in pending
            {
                if merged {
                    // Already counted under the ids it replaced; only the
                    // watermark move was interrupted.
                    //
                    // `registry_replace` can't be rerun here: it needs the
                    // replaced blocks' template counts, gone with the delete.
                    // Totals stay right; a stale `first_block_id` just names a
                    // block that's gone.
                    let tx = self.meta.unchecked_transaction()?;
                    mark_folded(&tx, stamp, id)?;
                    tx.commit()?;
                    merges += 1;
                    continue;
                }
                let block = walk_rows(&payload, tables)?;
                let counts = counts_of(&block);
                let interned = self.intern_block_resources(&counts)?;
                let delta = minutes_of(&block).resolve(&interned.service_of);
                // Uses the arrival path's own fold so registry, rollup and
                // watermark move together; a partial fold here could leave a
                // permanent gap once `reindex` refuses to rebuild an old day.
                self.fold_into_meta(
                    Some(BlockRef {
                        day: stamp,
                        id,
                        ts_min,
                        ts_max,
                        templates: &counts.templates,
                    }),
                    stamp,
                    id,
                    &delta,
                    0,
                )?;
                folded += 1;
            }
        }
        if folded > 0 {
            tracing::info!(
                "counted {folded} stored block(s) into the minute rollups that a previous run \
                 left uncounted"
            );
        }
        if merges > 0 {
            tracing::info!(
                "moved the rollup watermark past {merges} merged block(s) a previous run left \
                 it behind; their events were already counted under the blocks they replaced"
            );
        }
        Ok(folded)
    }

    /// The first nanosecond of the earliest minute the surviving day files
    /// still account for completely.
    ///
    /// The later of two bounds: the minute after [`Store::deleted_through`],
    /// and the midnight after the oldest surviving day file begins (when a
    /// counter predates that file, proving an earlier one was deleted). Zero
    /// when neither bound applies; `u64::MAX` once no day file is left.
    ///
    /// Rounded to whole minutes: a rebuild never recomputes a minute before
    /// this bound, since that would replace a correct count with an
    /// undercount.
    pub(super) fn recomputable_from(&self) -> Result<u64> {
        let Some(&oldest) = self.day_stamps()?.first() else {
            return Ok(u64::MAX);
        };
        let day_start = day_start_nanos(oldest);
        let pruned = self
            .rollup_span()?
            .is_some_and(|(from, _)| from < day_start);
        let by_day = if pruned {
            day_start + 86_400_000_000_000
        } else {
            0
        };
        let by_record = self.deleted_through()?.map_or(0, |through| {
            bucket_end(bucket_of(through)).saturating_add(1)
        });
        Ok(by_day.max(by_record))
    }
}
/// One stored block above the rollup watermark, as read back by
/// [`Store::rollup_catch_up`].
///
/// Named fields avoid a silent field-order mistake in the `query_map` closure.
struct PendingBlock {
    id: i64,
    ts_min: u64,
    ts_max: u64,
    /// Whether compaction produced this block, from `merged_blocks`.
    merged: bool,
    payload: Vec<u8>,
}

/// Adds one block's minute counts to the rollup, inside `tx`.
///
/// Upserts by addition since the counter is a running total across blocks.
/// Buckets before `floor` are skipped, so a rebuild can leave minutes it
/// can't recompute exactly untouched.
pub(super) fn rollup_upsert(tx: &Connection, delta: &RollupDelta, floor: u32) -> Result<()> {
    let mut ins = tx.prepare(
        "INSERT INTO rollup_1m(bucket_min, service_id, severity, n) VALUES (?1,?2,?3,?4)
         ON CONFLICT(bucket_min, service_id, severity) DO UPDATE SET n = n + excluded.n",
    )?;
    for ((bucket, service, severity), n) in &delta.by_service {
        if *bucket < floor {
            continue;
        }
        ins.execute(params![*bucket as i64, *service, *severity, *n as i64])?;
    }
    Ok(())
}

/// Record that every block in `day` up to `id` has been counted.
pub(super) fn mark_folded(tx: &Connection, day: u32, id: i64) -> Result<()> {
    tx.execute(
        "INSERT INTO rollup_progress(day, through_block) VALUES (?1, ?2)
         ON CONFLICT(day) DO UPDATE SET through_block = max(through_block, excluded.through_block)",
        params![day as i64, id],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::*;
    use crate::*;
    use logpress_config::Storage;

    #[test]
    fn a_block_the_counters_have_not_folded_is_visible_as_unfolded() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        write_corpus(&mut st, 2, 2);
        assert!(
            st.rollup_folded_every_block().unwrap(),
            "a store the writer just filled has counted every block"
        );

        // Put the watermark back to before the newest block was folded, as a
        // crash between the two commits would leave it.
        let day = *st.day_stamps().unwrap().last().unwrap();
        let newest: i64 = {
            let conn = st.open_day_readonly(day).unwrap();
            conn.query_row("SELECT max(id) FROM blocks", [], |r| r.get(0))
                .unwrap()
        };
        st.meta
            .execute(
                "UPDATE rollup_progress SET through_block = ?2 WHERE day = ?1",
                params![day as i64, newest - 1],
            )
            .unwrap();
        assert!(
            !st.rollup_folded_every_block().unwrap(),
            "a stored block the counters never saw was reported as counted"
        );

        // The repair restores it; it's not a permanent mark on the store.
        let tables = st.stored_tables().unwrap();
        assert_eq!(st.rollup_catch_up(tables.view()).unwrap(), 1);
        assert!(st.rollup_folded_every_block().unwrap());
    }

    #[test]
    fn a_block_stored_without_being_counted_is_counted_on_the_next_open() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        rollup_corpus(&mut st, &mut fx, 2, 200);
        let complete = dump_rollup(&st);

        // Undo the last block's contribution and its watermark: the state a
        // crash between the two transactions leaves behind.
        let day = st.day_stamps().unwrap()[0];
        let last: i64 = {
            let conn = st.open_day_readonly(day).unwrap();
            conn.query_row("SELECT max(id) FROM blocks", [], |r| r.get(0))
                .unwrap()
        };
        let payload: Vec<u8> = {
            let conn = st.open_day_readonly(day).unwrap();
            conn.query_row(
                "SELECT payload FROM blocks WHERE id = ?1",
                params![last],
                |r| r.get(0),
            )
            .unwrap()
        };
        let block = walk_rows(&payload, fx.tables()).unwrap();
        let interned = st.intern_block_resources(&counts_of(&block)).unwrap();
        let delta = minutes_of(&block).resolve(&interned.service_of);
        {
            let tx = st.meta.unchecked_transaction().unwrap();
            {
                let mut sub = tx
                    .prepare(
                        "UPDATE rollup_1m SET n = n - ?4
                         WHERE bucket_min = ?1 AND service_id = ?2 AND severity = ?3",
                    )
                    .unwrap();
                for ((bucket, service, severity), n) in &delta.by_service {
                    sub.execute(params![*bucket as i64, *service, *severity, *n as i64])
                        .unwrap();
                }
            }
            tx.execute("DELETE FROM rollup_1m WHERE n = 0", []).unwrap();
            tx.execute(
                "UPDATE rollup_progress SET through_block = ?1 WHERE day = ?2",
                params![last - 1, day as i64],
            )
            .unwrap();
            tx.commit().unwrap();
        }
        assert_ne!(dump_rollup(&st), complete, "the block is now uncounted");

        assert_eq!(st.rollup_catch_up(fx.tables()).unwrap(), 1);
        assert_eq!(
            dump_rollup(&st),
            complete,
            "catching up has to restore exactly what the seal would have written"
        );
        assert_eq!(
            st.rollup_catch_up(fx.tables()).unwrap(),
            0,
            "and running it again must count nothing twice"
        );
        assert_eq!(dump_rollup(&st), complete);
    }

    #[test]
    fn a_day_file_without_the_merge_table_still_catches_up() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        rollup_corpus(&mut st, &mut fx, 2, 120);
        let fresh = dump_rollup(&st);
        let day = st.day_stamps().unwrap()[0];

        st.day_conn_for_stamp(day)
            .unwrap()
            .execute_batch("DROP TABLE merged_blocks")
            .unwrap();
        // Everything meta.db knew about these blocks, gone: the state of a
        // store whose counters were never built.
        st.meta
            .execute_batch(
                "DELETE FROM rollup_1m;
                 DELETE FROM rollup_progress;
                 DELETE FROM template_registry;",
            )
            .unwrap();

        assert_eq!(st.rollup_catch_up(fx.tables()).unwrap(), 2);
        assert_eq!(dump_rollup(&st), fresh);
        assert_eq!(registry_total(&st), block_template_total(&st));
    }
}
