//! Compaction: merging small blocks, and removing ones stored twice.
//!
//! A merge re-represents events that already arrived, so it runs as one
//! transaction, moves no rollup counter, and records itself in
//! `merged_blocks` because the watermark lives in a separate database.
//! [`Store::duplicate_blocks`] catches a merge whose delete matched nothing.

use super::day_file::reclaim_free_pages;
use super::rollup::mark_folded;
use super::stacks::insert_stacks;
use super::write::{insert_block_meta, insert_block_row, probe_payload, registry_upsert, BlockRef};
use super::{RollupIndex, Store};
use anyhow::Result;
use logpress_codec::block::SealedBlock;
use logpress_util::time::day_stamp;
use rusqlite::{params, Connection};
use std::collections::BTreeMap;

/// One block, and the copies of it stored alongside it in the same day file.
///
/// Found by [`Store::duplicate_blocks`] and removed by
/// [`Store::drop_duplicate_blocks`].
#[derive(Debug)]
pub struct DuplicatedBlock {
    pub day: u32,
    /// The id that stays: the oldest of the identical set.
    pub keep: i64,
    /// The ids that are byte-identical to `keep` and hold nothing it does not.
    pub copies: Vec<i64>,
    /// Events in one of them, so a report can say what the store was over by.
    pub n_events: u64,
}

/// A block small enough to be worth merging with its neighbours.
#[derive(Debug)]
pub struct SmallBlock {
    pub id: i64,
    pub n_events: u64,
    pub stored_bytes: u64,
    pub payload: Vec<u8>,
}

impl Store {
    /// Blocks stored more than once: same time range, same event count, same
    /// bytes.
    ///
    /// Catches a merge whose delete matched nothing, which nothing else
    /// notices. Groups on the three indexed columns first, then compares the
    /// matches byte for byte.
    pub fn duplicate_blocks(&self) -> Result<Vec<DuplicatedBlock>> {
        let mut out = Vec::new();
        for day in self.day_stamps()? {
            let conn = self.open_day_readonly(day)?;
            let mut q = conn.prepare(
                "SELECT ts_min, ts_max, n_events FROM blocks
                 GROUP BY ts_min, ts_max, n_events HAVING count(*) > 1",
            )?;
            let groups: Vec<(i64, i64, i64)> = q
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut same = conn.prepare(
                "SELECT id, payload FROM blocks
                 WHERE ts_min = ?1 AND ts_max = ?2 AND n_events = ?3 ORDER BY id",
            )?;
            for (ts_min, ts_max, n_events) in groups {
                // Oldest id wins, so a repair leaves the block a reader may
                // already have been given.
                let mut kept: Vec<(i64, Vec<u8>)> = Vec::new();
                let mut by_first: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
                let mut rows = same.query(params![ts_min, ts_max, n_events])?;
                while let Some(r) = rows.next()? {
                    let (id, payload): (i64, Vec<u8>) = (r.get(0)?, r.get(1)?);
                    match kept.iter().find(|(_, seen)| *seen == payload) {
                        Some((first, _)) => by_first.entry(*first).or_default().push(id),
                        None => kept.push((id, payload)),
                    }
                }
                for (keep, copies) in by_first {
                    out.push(DuplicatedBlock {
                        day,
                        keep,
                        copies,
                        n_events: n_events as u64,
                    });
                }
            }
        }
        Ok(out)
    }

    /// Delete the copies [`Store::duplicate_blocks`] found, and everything
    /// derived from them.
    ///
    /// Returns the blocks removed and the events they were counted for.
    pub fn drop_duplicate_blocks(&mut self, found: &[DuplicatedBlock]) -> Result<(u64, u64)> {
        let (mut blocks, mut events) = (0u64, 0u64);
        for group in found {
            tracing::debug!(
                "logs-{}.db: block {} is stored {} more time(s), as {:?}",
                group.day,
                group.keep,
                group.copies.len(),
                group.copies
            );
            let conn = self.day_conn_for_stamp(group.day)?;
            let tx = conn.unchecked_transaction()?;
            let removed = delete_blocks(&tx, &group.copies)?;
            tx.commit()?;
            // Return the pages a copy occupied.
            if let Err(e) = reclaim_free_pages(conn) {
                tracing::debug!("could not return free pages after a duplicate: {e}");
            }
            blocks += removed as u64;
            events += removed as u64 * group.n_events;
        }
        Ok((blocks, events))
    }

    /// Blocks in one day file holding fewer than `max_events` events, oldest
    /// first, at most `limit` of them.
    ///
    /// A block sealed on its age trigger carries the same fixed overhead as a
    /// full one; merging recovers it.
    pub fn small_blocks(
        &mut self,
        stamp: u32,
        max_events: u64,
        limit: usize,
    ) -> Result<Vec<SmallBlock>> {
        let conn = self.day_conn_for_stamp(stamp)?;
        let mut q = conn.prepare(
            "SELECT id, n_events, stored_bytes, payload
             FROM blocks WHERE n_events < ?1 ORDER BY ts_min LIMIT ?2",
        )?;
        let mut rows = q.query(params![max_events as i64, limit as i64])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(SmallBlock {
                id: r.get(0)?,
                n_events: r.get::<_, i64>(1)? as u64,
                stored_bytes: r.get::<_, i64>(2)? as u64,
                payload: r.get(3)?,
            });
        }
        Ok(out)
    }

    /// Write `b` into `day` and delete `replaced` from it, atomically.
    ///
    /// A crash between the insert and the delete would duplicate every event;
    /// a crash the other way would lose them.
    ///
    /// `day` is the file the replaced blocks were read from, passed in
    /// instead of derived from `b.ts_min`: the two can disagree, and a
    /// mismatch is refused, not assumed away.
    ///
    /// # Errors
    /// Fails if `b.ts_min` falls outside `day`, if the delete does not match
    /// every id in `replaced`, or if the rollup has not yet counted every
    /// block in `replaced`.
    pub fn replace_blocks(&mut self, day: u32, b: &SealedBlock, replaced: &[i64]) -> Result<i64> {
        self.still_ours()?;
        let stamp = day_stamp(b.ts_min);
        if stamp != day {
            anyhow::bail!(
                "a merge of blocks in logs-{day}.db produced a block that belongs in \
                 logs-{stamp}.db; refusing it, because the delete would have run in the \
                 wrong file"
            );
        }
        // `None` when the rollup was never built: reindex rebuilds it by
        // walking blocks in id order, so there is nothing here to be behind.
        let counted_through = (self.rollup_index()? == RollupIndex::Current)
            .then(|| self.folded_through(day))
            .transpose()?;
        // Probed before the delete: an unreadable merged block would take its
        // replaced events with it.
        probe_payload(b)?;
        let interned = self.intern_block_resources(&b.counts)?;
        let conn = self.day_conn_for_stamp(day)?;
        let tx = conn.unchecked_transaction()?;
        // Read before the delete: after it, there is nothing left to read.
        let undo = template_counts_of(&tx, replaced)?;
        let id = insert_block_row(&tx, b)?;
        insert_stacks(&tx, b)?;
        insert_block_meta(
            &tx,
            id,
            &b.counts,
            b.n_events,
            &interned.rows,
            &b.bigrams,
            &b.tokens,
        )?;
        // Must be in this transaction: everything after the commit below can
        // be lost to a crash and repaired on the next open, but only if this
        // says the block is a merge. See [`Store::rollup_catch_up`].
        mark_merged(&tx, id)?;
        let removed = delete_blocks(&tx, replaced)?;
        if removed != replaced.len() {
            // Dropping the transaction rolls the insert back too.
            anyhow::bail!(
                "compaction merged {} block(s) of logs-{day}.db but the delete matched \
                 {removed} of them; rolling back, because committing would store \
                 {} event(s) twice",
                replaced.len(),
                b.n_events
            );
        }
        // Still inside the transaction, so this refusal takes the merge with
        // it. Merging a block the rollup has not reached would retire its
        // events into a block already recorded as counted, uncountable after.
        if let Some(folded) = counted_through {
            let highest_replaced = replaced.iter().copied().max().unwrap_or(0);
            if folded < highest_replaced {
                anyhow::bail!(
                    "refusing to compact logs-{day}.db: the minute rollups have counted \
                     blocks through {folded}, and this merge would retire block \
                     {highest_replaced}, whose events would then be inside a block \
                     recorded as already counted and could never be counted at all. \
                     Rolling back; catch the rollups up first."
                );
            }
        }
        tx.commit()?;
        // Everything below is a second database; a crash here is the window
        // `STOP_AFTER_THE_MERGE_COMMIT` stands in for in tests.
        #[cfg(test)]
        if STOP_AFTER_THE_MERGE_COMMIT.with(|s| s.replace(false)) {
            anyhow::bail!("stopped after the merge commit, standing in for a crash");
        }
        if let Err(e) = reclaim_free_pages(conn) {
            tracing::debug!("could not return free pages after compaction: {e}");
        }
        self.registry_replace(BlockRef::of(day, id, b), replaced, &undo)?;
        self.rollup_after_compaction(day, id)?;
        // After the commit, like the registry: no shared transaction with the
        // day file. Block ids are AUTOINCREMENT and never reused, so a mapping
        // left by a crash here just resolves to nothing, a reportable hole.
        let forgotten = self.forget_forward_blocks(day, replaced)?;
        if forgotten > 0 {
            tracing::debug!(
                "compaction dropped {forgotten} forward mapping(s) in logs-{day}.db; those \
                 sequences can no longer be re-offered and will be reported if asked for"
            );
        }
        Ok(id)
    }

    /// Move the rollup watermark onto the block compaction produced, without
    /// touching a counter.
    ///
    /// A merge re-represents already-counted events, so only the watermark
    /// needs to move, onto the merged block's higher id. Runs after the merge
    /// is durable in its own database, so a crash here is possible;
    /// `merged_blocks`, written in the merge's own transaction, is what
    /// [`Store::rollup_catch_up`] uses to recover. This call just saves it
    /// the trip.
    fn rollup_after_compaction(&mut self, day: u32, id: i64) -> Result<()> {
        let tx = self.meta.unchecked_transaction()?;
        mark_folded(&tx, day, id)?;
        tx.commit()?;
        Ok(())
    }

    /// Move the registry from the replaced blocks onto the block that replaced
    /// them.
    ///
    /// A template whose first block was one of the replaced ids is repointed
    /// at the merged block, which holds those rows under the same `ts_min`.
    fn registry_replace(
        &mut self,
        block: BlockRef<'_>,
        replaced: &[i64],
        undo: &BTreeMap<u32, u64>,
    ) -> Result<()> {
        let tx = self.meta.unchecked_transaction()?;
        {
            let mut sub = tx.prepare(
                "UPDATE template_registry SET lifetime_count = lifetime_count - ?2
                 WHERE template_id = ?1",
            )?;
            for (template_id, n) in undo {
                sub.execute(params![*template_id as i64, *n as i64])?;
            }
            let mut repoint = tx.prepare(
                "UPDATE template_registry SET first_block_id = ?1, first_seen_ts = ?2
                 WHERE first_block_day = ?3 AND first_block_id = ?4",
            )?;
            for old in replaced {
                repoint.execute(params![
                    block.id,
                    block.ts_min as i64,
                    block.day as i64,
                    *old
                ])?;
            }
        }
        registry_upsert(&tx, block)?;
        tx.commit()?;
        Ok(())
    }
}
/// Rows per template across a set of blocks, for taking their contribution back
/// out of the registry.
fn template_counts_of(tx: &Connection, blocks: &[i64]) -> Result<BTreeMap<u32, u64>> {
    let mut out: BTreeMap<u32, u64> = BTreeMap::new();
    let mut q = tx.prepare("SELECT template_id, n FROM block_templates WHERE block_id = ?1")?;
    for id in blocks {
        let mut rows = q.query(params![id])?;
        while let Some(r) = rows.next()? {
            *out.entry(r.get::<_, i64>(0)? as u32).or_default() += r.get::<_, i64>(1)? as u64;
        }
    }
    Ok(out)
}

/// Delete blocks and everything derived from them, in one transaction.
///
/// Returns how many rows the `blocks` delete removed, the caller's only
/// evidence the ids were in this file.
fn delete_blocks(tx: &Connection, blocks: &[i64]) -> Result<usize> {
    for table in BLOCK_TABLES {
        let mut del = tx.prepare(&format!("DELETE FROM {table} WHERE block_id = ?1"))?;
        for id in blocks {
            del.execute(params![id])?;
        }
    }
    // Keyed by `id`, not `block_id`, so it is not one of BLOCK_TABLES.
    {
        let mut del = tx.prepare("DELETE FROM merged_blocks WHERE id = ?1")?;
        for id in blocks {
            del.execute(params![id])?;
        }
    }
    let mut del = tx.prepare("DELETE FROM blocks WHERE id = ?1")?;
    let mut removed = 0;
    for id in blocks {
        removed += del.execute(params![id])?;
    }
    Ok(removed)
}

/// The day-file tables keyed by `block_id`. Named once so adding one is a
/// single edit and cannot be half-applied across delete and rebuild.
pub(super) const BLOCK_TABLES: [&str; 6] = [
    "block_meta",
    "block_bigrams",
    "block_tokens",
    "block_severities",
    "block_templates",
    "block_resources",
];

/// Record, in the day file's own transaction, that `id` is a merge.
///
/// The durable statement that a block above the rollup watermark has already
/// been counted. See `merged_blocks` in [`DAY_SCHEMA`].
fn mark_merged(tx: &Connection, id: i64) -> Result<()> {
    tx.execute(
        "INSERT OR IGNORE INTO merged_blocks(id) VALUES (?1)",
        params![id],
    )?;
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// Set by a test to stop [`Store::replace_blocks`] right after the merge
    /// is durable in the day file, before `meta.db` is touched.
    ///
    /// Thread-local so tests cannot reach each other; cleared on read so it
    /// stands in for one crash, not for the rest of the test.
    static STOP_AFTER_THE_MERGE_COMMIT: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::*;
    use crate::*;
    use logpress_codec::block::ZDicts;
    use logpress_codec::drain::Miner;
    use logpress_codec::keys::KeyDict;
    use logpress_config::Storage;
    use logpress_util::time::day_start_nanos;

    #[test]
    fn a_merge_whose_delete_matches_nothing_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let written = write_corpus(&mut st, 1, 2);
        let day = st.day_stamps().unwrap()[0];
        let (sealed, ..) = small_block_at(day_start_nanos(day) + 3_600_000_000_000);

        let e = st
            .replace_blocks(day, &sealed, &[404, 405])
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("the delete matched 0"),
            "the refusal must say what did not happen: {e}"
        );
        assert_eq!(
            st.stats().unwrap().events,
            written,
            "a merge that could not delete its inputs must not add its output"
        );
    }

    #[test]
    fn a_merge_filed_in_another_day_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let written = write_corpus(&mut st, 1, 2);
        let day = st.day_stamps().unwrap()[0];
        let (sealed, ..) = small_block_at(day_start_nanos(day) + 3_600_000_000_000);

        let elsewhere = day + 1;
        let e = st
            .replace_blocks(elsewhere, &sealed, &[1, 2])
            .unwrap_err()
            .to_string();
        assert!(e.contains("wrong file"), "{e}");
        assert_eq!(st.stats().unwrap().events, written);
        assert!(
            !d.path().join(format!("logs-{elsewhere}.db")).exists(),
            "a refused merge must not even open the file it would have written to"
        );
    }

    /// Saying so is half the check: a false positive here would delete data.
    #[test]
    fn an_honest_store_reports_no_duplicate_blocks() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        write_corpus(&mut st, 3, 4);
        assert!(st.duplicate_blocks().unwrap().is_empty());
    }

    /// Must also leave no registry row pointing at a block that no longer
    /// exists.
    #[test]
    fn compaction_moves_the_registry_rather_than_doubling_it() {
        use logpress_codec::block::{decode_block, BlockBuilder, BlockConfig};
        use logpress_codec::column::GlobalDict;

        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        write_corpus(&mut st, 1, 2);
        assert_eq!(
            registry_total(&st),
            block_template_total(&st),
            "before compaction"
        );

        let stamp = st.day_stamps().unwrap()[0];
        let small = st.small_blocks(stamp, 1_000_000, 10).unwrap();
        assert_eq!(small.len(), 2);
        let ids: Vec<i64> = small.iter().map(|b| b.id).collect();

        let miner = Miner::restore(Default::default(), st.load_templates().unwrap()).unwrap();
        let keys = KeyDict::restore(st.load_keys().unwrap());
        let stacks = st.load_stacks().unwrap();
        let global = st.load_global_dict().unwrap();
        let decoded: Vec<_> = small
            .iter()
            .map(|b| {
                decode_block(
                    &b.payload,
                    &miner,
                    &stacks,
                    &keys,
                    &ZDicts::default(),
                    &global,
                )
                .unwrap()
            })
            .collect();

        let mut merged = BlockBuilder::new(BlockConfig::default());
        merged.intern_resource("service.name=api\u{1}host.name=node-a".as_bytes(), "api");
        merged.intern_resource(
            "service.name=worker\u{1}host.name=node-b".as_bytes(),
            "worker",
        );
        merged.intern_scope(b"scope");
        let mut repack_miner =
            Miner::restore(Default::default(), st.load_templates().unwrap()).unwrap();
        let mut repack_keys = KeyDict::restore(st.load_keys().unwrap());
        for dec in &decoded {
            for (e, origin) in dec.events.iter().zip(&dec.origins) {
                match origin.repackable() {
                    Some((id, vars)) => merged
                        .push_templated(
                            e,
                            id,
                            vars.to_vec(),
                            e.body.byte_len(),
                            &repack_miner,
                            &mut repack_keys,
                        )
                        .unwrap(),
                    None => merged.push(e, &mut repack_miner, &mut repack_keys).unwrap(),
                }
            }
        }
        let sealed = merged
            .seal(&ZDicts::default(), &GlobalDict::default())
            .unwrap();
        let day = st.day_stamps().unwrap()[0];
        let new_id = st.replace_blocks(day, &sealed, &ids).unwrap();

        // Compaction can legitimately move the total: a repack can re-mine a
        // body into a template learned since. It must not double-count it.
        assert_eq!(
            registry_total(&st),
            block_template_total(&st),
            "the registry must equal what the blocks say, not double it"
        );
        let mut q = st
            .meta
            .prepare("SELECT count(*) FROM template_registry WHERE first_block_id = ?1")
            .unwrap();
        for old in &ids {
            let n: i64 = q.query_row(params![old], |r| r.get(0)).unwrap();
            assert_eq!(n, 0, "no template may still point at replaced block {old}");
        }
        let n: i64 = q.query_row(params![new_id], |r| r.get(0)).unwrap();
        assert!(n > 0, "they must point at the block that replaced them");
    }

    /// One sequence names one block on the wire. Re-offering a merged block
    /// under any of their sequences would resend events the receiver already
    /// acknowledged, so the mapping is dropped instead, as a reportable hole.
    #[test]
    fn a_compacted_block_stops_answering_for_the_sequence_that_named_it() {
        use logpress_codec::block::{decode_block, BlockBuilder, BlockConfig};
        use logpress_codec::column::GlobalDict;

        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        write_corpus(&mut st, 1, 2);
        let stamp = st.day_stamps().unwrap()[0];
        let small = st.small_blocks(stamp, 1_000_000, 10).unwrap();
        assert_eq!(small.len(), 2);
        let ids: Vec<i64> = small.iter().map(|b| b.id).collect();

        // One sequence per block, plus one naming a block in another day, so
        // the delete can be shown to be scoped.
        for (i, b) in small.iter().enumerate() {
            st.record_forward_block(i as u64 + 1, stamp, b.id, b.n_events)
                .unwrap();
        }
        st.record_forward_block(99, stamp + 1, ids[0], 7).unwrap();
        assert_eq!(
            st.forward_block(1).unwrap(),
            Some((stamp, ids[0], small[0].n_events))
        );
        // The mapping has to lead to the actual bytes.
        let stored = st.stored_block(stamp, ids[0]).unwrap().expect("the block");
        assert_eq!(stored.payload, small[0].payload);
        assert_eq!(stored.n_events, small[0].n_events);
        assert!(!stored.services.is_empty(), "a block names its services");

        let miner = Miner::restore(Default::default(), st.load_templates().unwrap()).unwrap();
        let keys = KeyDict::restore(st.load_keys().unwrap());
        let stacks = st.load_stacks().unwrap();
        let global = st.load_global_dict().unwrap();
        let mut merged = BlockBuilder::new(BlockConfig::default());
        merged.intern_resource("service.name=api\u{1}host.name=node-a".as_bytes(), "api");
        merged.intern_resource(
            "service.name=worker\u{1}host.name=node-b".as_bytes(),
            "worker",
        );
        merged.intern_scope(b"scope");
        let mut repack_miner =
            Miner::restore(Default::default(), st.load_templates().unwrap()).unwrap();
        let mut repack_keys = KeyDict::restore(st.load_keys().unwrap());
        for b in &small {
            let dec = decode_block(
                &b.payload,
                &miner,
                &stacks,
                &keys,
                &ZDicts::default(),
                &global,
            )
            .unwrap();
            for (e, origin) in dec.events.iter().zip(&dec.origins) {
                match origin.repackable() {
                    Some((id, vars)) => merged
                        .push_templated(
                            e,
                            id,
                            vars.to_vec(),
                            e.body.byte_len(),
                            &repack_miner,
                            &mut repack_keys,
                        )
                        .unwrap(),
                    None => merged.push(e, &mut repack_miner, &mut repack_keys).unwrap(),
                }
            }
        }
        let sealed = merged
            .seal(&ZDicts::default(), &GlobalDict::default())
            .unwrap();
        st.replace_blocks(stamp, &sealed, &ids).unwrap();

        assert_eq!(
            st.forward_block(1).unwrap(),
            None,
            "sequence 1 still resolves"
        );
        assert_eq!(
            st.forward_block(2).unwrap(),
            None,
            "sequence 2 still resolves"
        );
        assert_eq!(
            st.forward_block(99).unwrap(),
            Some((stamp + 1, ids[0], 7)),
            "the delete is scoped to the day it merged, not to the block id alone"
        );
    }

    /// GATE 3. Compaction re-represents events that have already been counted.
    /// It is not an arrival, so not one counter may move.
    #[test]
    fn compaction_leaves_every_rollup_row_untouched() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        rollup_corpus(&mut st, &mut fx, 5, 120);

        let before = dump_rollup(&st);
        let day = st.day_stamps().unwrap()[0];
        let (sealed, ids) = merge_of_every_block(&mut st, &mut fx, day);
        assert!(ids.len() >= 4, "the gate asks for at least four blocks");
        st.replace_blocks(day, &sealed, &ids).unwrap();

        assert_eq!(
            dump_rollup(&st),
            before,
            "compaction is a re-representation, not an arrival: not one counter may move"
        );
        // And the watermark moved onto the merged block, so nothing will fold
        // it a second time.
        let day = st.day_stamps().unwrap()[0];
        let through = st.folded_through(day).unwrap();
        assert!(
            through > *ids.iter().max().unwrap(),
            "the watermark has to cover the block compaction produced"
        );
        assert_eq!(st.rollup_catch_up(fx.tables()).unwrap(), 0);
        assert_eq!(
            dump_rollup(&st),
            before,
            "catching up must find nothing to do"
        );
    }

    /// GATE. The crash compaction can actually have: the merge is durable in
    /// the day file and `meta.db` has not been written yet.
    ///
    /// The merged block sits above the watermark, indistinguishable from an
    /// arrival to [`Store::rollup_catch_up`], which must not fold it again.
    /// Runs the real sequence through `replace_blocks` instead of
    /// reconstructing the state by hand.
    #[test]
    fn a_crash_between_the_merge_and_the_watermark_counts_nothing_twice() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        rollup_corpus(&mut st, &mut fx, 5, 120);

        let before = dump_rollup(&st);
        let registry_before = registry_total(&st);
        let day = st.day_stamps().unwrap()[0];
        let through_before = st.folded_through(day).unwrap();
        let (sealed, ids) = merge_of_every_block(&mut st, &mut fx, day);

        STOP_AFTER_THE_MERGE_COMMIT.with(|s| s.set(true));
        let err = st
            .replace_blocks(day, &sealed, &ids)
            .expect_err("the stop is the point of the test")
            .to_string();
        assert!(err.contains("standing in for a crash"), "{err}");

        // Assert the crash state instead of assuming it.
        let merged_id: i64 = {
            let conn = st.open_day_readonly(day).unwrap();
            assert_eq!(
                conn.query_row("SELECT count(*) FROM blocks", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                1,
                "the merge committed: one block where there were {}",
                ids.len()
            );
            conn.query_row("SELECT max(id) FROM blocks", [], |r| r.get(0))
                .unwrap()
        };
        assert!(
            merged_id > through_before,
            "the merged block is above the watermark, which is what makes it \
             indistinguishable from an arrival"
        );
        assert_eq!(
            st.folded_through(day).unwrap(),
            through_before,
            "and the watermark move is exactly what the crash interrupted"
        );

        // The next start.
        drop(st);
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        assert_eq!(
            st.rollup_catch_up(fx.tables()).unwrap(),
            0,
            "a merged block has been counted already, under the ids it replaced; \
             folding it adds a second copy of every event in it to a table that \
             outlives the blocks and so can never be corrected"
        );
        assert_eq!(
            dump_rollup(&st),
            before,
            "not one counter may move for a merge, crash or no crash"
        );
        assert_eq!(
            registry_total(&st),
            registry_before,
            "and the registry keeps the contribution the replaced blocks made"
        );
        assert_eq!(
            st.folded_through(day).unwrap(),
            merged_id,
            "the interrupted watermark move is finished, so the next start reads nothing"
        );
        assert_eq!(st.rollup_catch_up(fx.tables()).unwrap(), 0);
        assert_eq!(dump_rollup(&st), before);
    }

    /// Merging an uncounted block would retire its events into a block
    /// already recorded as counted. The refusal comes before the merge.
    #[test]
    fn compaction_refuses_to_merge_a_block_the_rollup_has_not_reached() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        rollup_corpus(&mut st, &mut fx, 4, 120);
        let before = dump_rollup(&st);
        let day = st.day_stamps().unwrap()[0];
        let (sealed, ids) = merge_of_every_block(&mut st, &mut fx, day);

        // The watermark a crash between `write_block`'s two transactions leaves.
        st.meta
            .execute(
                "UPDATE rollup_progress SET through_block = ?1 WHERE day = ?2",
                params![ids[ids.len() - 2], day as i64],
            )
            .unwrap();

        let err = st
            .replace_blocks(day, &sealed, &ids)
            .expect_err("the last block is uncounted, so the merge must be refused")
            .to_string();
        assert!(
            err.contains("refusing to compact") && err.contains("could never be counted"),
            "the refusal has to say what it is protecting: {err}"
        );
        let conn = st.open_day_readonly(day).unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM blocks", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            ids.len() as i64,
            "and it has to refuse before the blocks it was going to merge are gone"
        );
        drop(conn);
        assert_eq!(dump_rollup(&st), before);

        // Put back by hand, not by `rollup_catch_up`, which would fold that
        // block a second time.
        st.meta
            .execute(
                "UPDATE rollup_progress SET through_block = ?1 WHERE day = ?2",
                params![ids[ids.len() - 1], day as i64],
            )
            .unwrap();
        st.replace_blocks(day, &sealed, &ids).unwrap();
        assert_eq!(dump_rollup(&st), before);
    }
}
