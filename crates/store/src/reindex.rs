//! Rebuilding every derived table from the blocks themselves.
//!
//! Backfillable because the metadata lives in SQLite, not the block format:
//! a store missing these tables is repaired in place, blocks untouched.
//! Mostly about what a rebuild must not touch: the minute counters and the
//! template registry can outlive the blocks they were built from, and
//! rebuilding either from what survives would replace history with a quiet
//! undercount. [`reindex`] states the rule for each.

use super::compact::BLOCK_TABLES;
use super::decode::{counts_of, line_index_of, minutes_of, walk_rows};
use super::write::{insert_block_meta, BlockRef};
use super::{bucket_of, Store, META_INDEX_VERSION, ROLLUP_VERSION};
use anyhow::{Context, Result};
use rusqlite::params;

/// What a [`reindex`] rebuilt.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReindexReport {
    pub days: u64,
    pub blocks: u64,
    /// Rows accounted for, which is every event the store holds.
    pub rows: u64,
    /// Templates in the registry afterwards.
    pub templates: u64,
    /// Whether the permanent template registry was rebuilt.
    ///
    /// False once retention has deleted a day file: the registry then holds
    /// history no surviving block can prove. See [`reindex`].
    pub registry_rebuilt: bool,
    /// Minute-rollup rows written, across both tables.
    pub rollup_rows: u64,
    /// Blocks removed for being byte-identical copies of another block in the
    /// same day file, and the events they were being counted for. Both are
    /// zero for a healthy store. See [`Store::duplicate_blocks`].
    pub duplicate_blocks_removed: u64,
    pub duplicate_events_removed: u64,
}

/// Rebuild every derived metadata table from the blocks themselves.
///
/// Also repairs the one hole the write path can leave: the registry is
/// updated just after the transaction that mints a block's id, so a crash in
/// between loses that block's contribution.
///
/// Each day file's `block_*` tables are rebuilt from scratch, not topped up,
/// and the version stamp is cleared first so an interrupted rebuild reports
/// the store as unindexed, not complete.
///
/// Two tables outlive the blocks they were built from and are left alone
/// where that matters: the minute rollups, for minutes whose raw block is
/// gone, and the template registry, once retention has deleted a day file
/// (see [`ReindexReport::registry_rebuilt`]). Rebuilding either from what
/// survives would quietly replace history with an undercount. The interned
/// `services` and `hosts` tables are left alone too, since rollup rows that
/// outlived their raw reference those ids by number.
///
/// Blocks byte-identical to another block in the same day file are deleted
/// first, before anything is counted. See [`Store::duplicate_blocks`].
pub fn reindex(store: &mut Store) -> Result<ReindexReport> {
    let loaded = store.stored_tables()?;
    let tables = loaded.view();

    // Before anything is counted, or a doubled block would be folded twice.
    let duplicates = store.duplicate_blocks()?;
    let (dup_blocks, dup_events) = store.drop_duplicate_blocks(&duplicates)?;
    if dup_blocks > 0 {
        tracing::warn!(
            "{} held {dup_blocks} block(s) that were byte-identical copies of another block \
             in the same day file, {dup_events} event(s) stored twice. They have been \
             removed: every one of them was identical to a block that stays, so the store \
             holds the same events it did and now counts them once.",
            store.dir.display()
        );
    }

    // Rebuilt only for minutes the surviving blocks still account for in
    // full; older rows outlived their raw and are left as ingest wrote them.
    let floor = bucket_of(store.recomputable_from()?);
    // The registry can remember day files that no longer exist.
    let rebuild_registry = !store.registry_predates_the_raw()?;
    store.meta.execute_batch(
        "DELETE FROM meta WHERE key = 'meta_index_version';
         DELETE FROM meta WHERE key = 'rollup_version';
         DELETE FROM rollup_progress;",
    )?;
    if rebuild_registry {
        store.meta.execute("DELETE FROM template_registry", [])?;
    } else {
        tracing::warn!(
            "{} holds template history older than its oldest surviving day file, so this \
             rebuild is leaving the template registry alone. Rebuilding it from the blocks \
             that are left would move first sightings forward and drop lifetime counts for \
             every template whose early blocks retention has deleted. If the registry itself \
             is damaged, there is no way to repair it from this store.",
            store.dir.display()
        );
    }
    store.meta.execute(
        "DELETE FROM rollup_1m WHERE bucket_min >= ?1",
        params![floor as i64],
    )?;
    let mut report = ReindexReport {
        registry_rebuilt: rebuild_registry,
        duplicate_blocks_removed: dup_blocks,
        duplicate_events_removed: dup_events,
        ..Default::default()
    };
    // Loaded once for the whole rebuild: a stacked row's frames live only
    // here, and `line_index_of` renders every row.
    let stacks = store.load_stacks()?;
    for stamp in store.day_stamps()? {
        let day = store.open_day_readonly(stamp)?;
        let mut q = day.prepare("SELECT id, ts_min, ts_max, n_events FROM blocks ORDER BY id")?;
        let listed: Vec<(i64, u64, u64, u64)> = q
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get::<_, i64>(1)? as u64,
                    r.get::<_, i64>(2)? as u64,
                    r.get::<_, i64>(3)? as u64,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        {
            let conn = store.day_conn_for_stamp(stamp)?;
            let tx = conn.unchecked_transaction()?;
            for table in BLOCK_TABLES {
                tx.execute(&format!("DELETE FROM {table}"), [])?;
            }
            tx.commit()?;
        }

        let mut payloads = day.prepare("SELECT payload FROM blocks WHERE id = ?1")?;
        for (id, ts_min, ts_max, n_events) in listed {
            let payload: Vec<u8> = payloads.query_row(params![id], |r| r.get(0))?;
            let block = walk_rows(&payload, tables)
                .with_context(|| format!("reading block {id} of logs-{stamp}.db"))?;
            let counts = counts_of(&block);
            let (bigrams, tokens) = line_index_of(&payload, tables, &stacks)
                .with_context(|| format!("mapping block {id} of logs-{stamp}.db"))?;
            let interned = store.intern_block_resources(&counts)?;
            {
                let conn = store.day_conn_for_stamp(stamp)?;
                let tx = conn.unchecked_transaction()?;
                insert_block_meta(
                    &tx,
                    id,
                    &counts,
                    n_events,
                    &interned.rows,
                    &bigrams,
                    &tokens,
                )?;
                tx.commit()?;
            }
            let delta = minutes_of(&block).resolve(&interned.service_of);
            let registry = rebuild_registry.then_some(BlockRef {
                day: stamp,
                id,
                ts_min,
                ts_max,
                templates: &counts.templates,
            });
            store.fold_into_meta(registry, stamp, id, &delta, floor)?;
            report.blocks += 1;
            report.rows += n_events;
            report.rollup_rows += delta.by_service.len() as u64;
        }
        report.days += 1;
    }

    // Verified before the stamp is set, which is what everything else takes
    // as proof of completeness.
    let missing = store.blocks_missing_meta()?;
    if !missing.is_empty() {
        let (day, n) = missing[0];
        anyhow::bail!(
            "reindex left {n} block(s) of logs-{day}.db without metadata \
             ({} day file(s) affected); the store stays marked unindexed",
            missing.len()
        );
    }

    report.templates = store
        .meta
        .query_row("SELECT count(*) FROM template_registry", [], |r| {
            r.get::<_, i64>(0)
        })? as u64;
    store.meta_set("meta_index_version", &META_INDEX_VERSION.to_string())?;
    store.meta_set("rollup_version", &ROLLUP_VERSION.to_string())?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::*;
    use crate::*;
    use logpress_codec::bigram::BigramMap;
    use logpress_codec::block::{BlockBuilder, BlockConfig, ZDicts};
    use logpress_codec::drain::Miner;
    use logpress_codec::event::{Body, Event};
    use logpress_codec::keys::KeyDict;
    use logpress_config::{Retention, Storage};
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    /// Ingest builds a token filter from a line's pieces; `line_index_of`
    /// builds it from rendered lines. The rebuilt one must match.
    #[test]
    fn reindex_rebuilds_the_token_filter_ingest_wrote() {
        use logpress_codec::token::{NeedleTokens, TokenFilter};

        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        write_id_corpus(&mut st, 3);

        let fresh = dump_metadata(d.path());
        let filters: Vec<Vec<u8>> = {
            let day = st.day_conn_for_stamp(st.day_stamps().unwrap()[0]).unwrap();
            let mut q = day
                .prepare("SELECT filter FROM block_tokens ORDER BY block_id")
                .unwrap();
            let v = q
                .query_map([], |r| r.get::<_, Vec<u8>>(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            v
        };
        assert_eq!(filters.len(), 3);
        for (blk, raw) in filters.iter().enumerate() {
            let f = TokenFilter::decode(raw).unwrap();
            assert!(matches!(f, TokenFilter::Bloom(_)), "{f:?}");
            let held = NeedleTokens::of(&corpus_uuid(blk as u64, 5));
            assert!(f.may_contain(&held));
        }

        strip_metadata(&mut st);
        assert!(fresh.contains("block_tokens|"));
        assert!(!dump_metadata(d.path()).contains("block_tokens|"));
        reindex(&mut st).unwrap();
        assert_eq!(
            dump_metadata(d.path()),
            fresh,
            "a rebuilt token filter must match the one ingest wrote"
        );
    }

    /// The load-bearing byte-pair check: ingest builds the map from a line's
    /// pieces and never renders; `line_index_of` builds it from rendered
    /// lines. A disagreement between them prunes a block a fresh ingest
    /// keeps, or worse.
    ///
    /// `reindex_rebuilds_exactly_what_ingest_would_have_written` compares the
    /// same table, but over opaque bodies where every map is the two-byte
    /// "incomplete" form, so it cannot catch this.
    #[test]
    fn reindex_rebuilds_the_byte_pair_map_ingest_wrote() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        write_text_corpus(&mut st, 3);

        let fresh = dump_metadata(d.path());
        assert!(
            fresh.contains("block_bigrams"),
            "ingest wrote no byte-pair maps to compare against"
        );
        // The maps must actually hold something, or the comparison below is
        // over three identical runs of zeros.
        let maps: Vec<Vec<u8>> = {
            let day = st.day_conn_for_stamp(st.day_stamps().unwrap()[0]).unwrap();
            let mut q = day
                .prepare("SELECT map FROM block_bigrams ORDER BY block_id")
                .unwrap();
            let v = q
                .query_map([], |r| r.get::<_, Vec<u8>>(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            v
        };
        assert_eq!(maps.len(), 3);
        for m in &maps {
            let map = BigramMap::decode(m).unwrap();
            assert!(map.is_complete(), "a text-only block is renderable");
            assert!(
                map.len() > 20,
                "a real corpus writes more pairs than {}",
                map.len()
            );
            assert!(!map.may_contain("zzzz-not-here"));
        }

        strip_metadata(&mut st);
        assert_ne!(
            dump_metadata(d.path()),
            fresh,
            "the store must really have been stripped"
        );
        reindex(&mut st).unwrap();
        assert_eq!(
            dump_metadata(d.path()),
            fresh,
            "a rebuilt byte-pair map must match the one ingest wrote"
        );
    }

    /// The backfill gate: a store whose metadata was never written must come out
    /// of `reindex` indistinguishable from one that was written with it.
    #[test]
    fn reindex_rebuilds_exactly_what_ingest_would_have_written() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        write_corpus(&mut st, 2, 2);
        let fresh = dump_metadata(d.path());
        assert!(
            fresh.contains("block_templates"),
            "the fresh ingest must have written some"
        );

        strip_metadata(&mut st);
        assert_ne!(
            dump_metadata(d.path()),
            fresh,
            "the corpus must really have been stripped"
        );

        let report = reindex(&mut st).unwrap();
        assert_eq!(report.days, 2);
        assert_eq!(report.blocks, 4);
        assert!(report.templates > 0);
        assert_eq!(st.meta_index().unwrap(), MetaIndex::Current);
        assert!(st.blocks_missing_meta().unwrap().is_empty());
        assert_eq!(
            dump_metadata(d.path()),
            fresh,
            "a rebuilt index must match a written one"
        );
    }

    /// `logpress reindex` is the only command that reads every block, so it
    /// is where a doubled store is found and repaired.
    #[test]
    fn reindex_removes_blocks_the_store_holds_twice() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let written = write_corpus(&mut st, 1, 2);
        let day = st.day_stamps().unwrap()[0];
        let (id, n_events): (i64, u64) = {
            let conn = st.open_day_readonly(day).unwrap();
            conn.query_row(
                "SELECT id, n_events FROM blocks ORDER BY id LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u64)),
            )
            .unwrap()
        };
        store_a_second_copy_of(&mut st, day, id);
        assert_eq!(
            st.stats().unwrap().events,
            written + n_events,
            "the store now reports more events than were ever written to it"
        );

        let found = st.duplicate_blocks().unwrap();
        assert_eq!(found.len(), 1, "one block, stored twice");
        assert_eq!(found[0].keep, id, "the older id is the one that stays");
        assert_eq!(found[0].copies.len(), 1);

        let report = reindex(&mut st).unwrap();
        assert_eq!(report.duplicate_blocks_removed, 1);
        assert_eq!(report.duplicate_events_removed, n_events);
        assert_eq!(
            st.stats().unwrap().events,
            written,
            "and afterwards the store reports what was written to it"
        );
        assert!(st.duplicate_blocks().unwrap().is_empty());
        assert_eq!(st.meta_index().unwrap(), MetaIndex::Current);
        assert!(st.blocks_missing_meta().unwrap().is_empty());
    }

    /// A day file going away must not take the answer to "when did this
    /// first appear" with it.
    #[test]
    fn the_template_registry_outlives_the_blocks_it_describes() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        write_corpus(&mut st, 3, 1);

        let before: Vec<(i64, i64, i64)> = registry(&st);
        assert!(!before.is_empty());
        let oldest = st.day_stamps().unwrap()[0];

        let now = 1_700_000_000_000_000_000u64 + 3 * DAY;
        let r = Retention {
            max_age_days: 1,
            max_disk_bytes: None,
            rollup_max_age_days: 365,
            check_interval_secs: 1,
        };
        let gone = st.enforce_retention(&r, now).unwrap();
        assert!(
            gone.contains(&oldest),
            "the oldest day must have been dropped"
        );

        assert_eq!(
            registry(&st),
            before,
            "retention must not touch the registry"
        );
        let first_day = before[0].1 as u32;
        assert_eq!(
            first_day, oldest,
            "and it still names the day file that is gone"
        );
    }

    /// The data directory an operator supplied, for checks only real logs
    /// can exercise.
    fn supplied_store() -> Option<PathBuf> {
        std::env::var_os("LOGPRESS_METADATA_STORE").map(PathBuf::from)
    }

    /// The accounting gate and the repeat-undercount measurement, on a store
    /// built from real logs.
    ///
    /// ```text
    /// LOGPRESS_METADATA_STORE=<dir> cargo test -p logpress-agent --bin logpress \
    ///     -- --ignored --nocapture a_supplied_store
    /// ```
    ///
    /// The synthetic corpus above proves the same properties; this exists
    /// because how far the header undercounts is a property of the logs, not
    /// of the code.
    #[test]
    #[ignore = "needs a store supplied through LOGPRESS_METADATA_STORE"]
    fn a_supplied_store_accounts_for_every_row_and_shows_the_undercount() {
        use logpress_codec::block::decode_header;

        let Some(dir) = supplied_store() else { return };
        let st = Store::open_readonly(&dir, &Storage::default()).unwrap();
        assert_eq!(
            st.meta_index().unwrap(),
            MetaIndex::Current,
            "{} is not indexed",
            dir.display()
        );

        let (mut blocks, mut rows, mut live_rows) = (0u64, 0u64, 0u64);
        let mut from_meta: BTreeMap<i32, u64> = BTreeMap::new();
        let (mut undercounting_blocks, mut worst) = (0u64, 0f64);
        let mut worst_template = (0i64, 0i64, 0i64);
        for stamp in st.day_stamps().unwrap() {
            let conn = st.open_day_readonly(stamp).unwrap();
            let mut q = conn
                .prepare(
                    "SELECT b.id, b.n_events, b.payload, m.untemplated_rows,
                            (SELECT coalesce(sum(n),0) FROM block_templates t
                              WHERE t.block_id = b.id)
                     FROM blocks b JOIN block_meta m ON m.block_id = b.id ORDER BY b.id",
                )
                .unwrap();
            {
                let mut sev = conn
                    .prepare("SELECT severity, n FROM block_severities")
                    .unwrap();
                let mut rows = sev.query([]).unwrap();
                while let Some(row) = rows.next().unwrap() {
                    *from_meta
                        .entry(row.get::<_, i64>(0).unwrap() as i32)
                        .or_default() += row.get::<_, i64>(1).unwrap() as u64;
                }
            }
            let mut r = q.query([]).unwrap();
            while let Some(row) = r.next().unwrap() {
                let id: i64 = row.get(0).unwrap();
                let n_events: i64 = row.get(1).unwrap();
                let payload: Vec<u8> = row.get(2).unwrap();
                let untemplated: i64 = row.get(3).unwrap();
                let templated: i64 = row.get(4).unwrap();
                assert_eq!(
                    templated + untemplated,
                    n_events,
                    "block {id} of logs-{stamp}.db does not add up"
                );

                let header = decode_header(&payload).unwrap();
                let live: i64 = header.template_counts.iter().map(|(_, n)| *n as i64).sum();
                assert!(live <= templated, "the header can only ever undercount");
                if live < templated {
                    undercounting_blocks += 1;
                }
                // Per template, not per block: a block-wide ratio would
                // average the burst away, and a rate detector reads one
                // template's count.
                let mut per_template = conn
                    .prepare_cached(
                        "SELECT template_id, n FROM block_templates WHERE block_id = ?1",
                    )
                    .unwrap();
                let mut counted = per_template.query(params![id]).unwrap();
                let header_n: BTreeMap<u32, i64> = header
                    .template_counts
                    .iter()
                    .map(|(t, n)| (*t, *n as i64))
                    .collect();
                while let Some(t) = counted.next().unwrap() {
                    let (template, n): (i64, i64) = (t.get(0).unwrap(), t.get(1).unwrap());
                    let live_n = header_n.get(&(template as u32)).copied().unwrap_or(0);
                    let ratio = n as f64 / live_n.max(1) as f64;
                    if ratio > worst {
                        worst = ratio;
                        worst_template = (template, live_n, n);
                    }
                }
                blocks += 1;
                rows += n_events as u64;
                live_rows += (live + header.untemplated_rows as i64) as u64;
            }
        }

        // The same check as the unit test above, against a real decode: every
        // row built into an `Event`, counted by severity.
        let miner = Miner::restore(Default::default(), st.load_templates().unwrap()).unwrap();
        let keys = KeyDict::restore(st.load_keys().unwrap());
        let mut zdicts = ZDicts::default();
        for (id, role, vtype, data) in st.load_zdicts().unwrap() {
            zdicts.insert(id, data);
            zdicts.assign(role, vtype, id);
        }
        let stacks = st.load_stacks().unwrap();
        let global = st.load_global_dict().unwrap();
        let mut scanned: BTreeMap<i32, u64> = BTreeMap::new();
        st.scan_blocks_for_trace(0, u64::MAX, None, false, |row| {
            let d = logpress_codec::block::decode_block(
                &row.payload,
                &miner,
                &stacks,
                &keys,
                &zdicts,
                &global,
            )?;
            for e in &d.events {
                *scanned.entry(e.severity_number).or_default() += 1;
            }
            Ok(true)
        })
        .unwrap();
        assert_eq!(
            from_meta, scanned,
            "metadata and a full scan must agree exactly"
        );

        assert!(blocks > 0, "{} holds no blocks", dir.display());
        assert!(
            undercounting_blocks > 0,
            "no block in {} undercounts, so this corpus cannot prove the fix; \
             supply one with consecutive repeated lines",
            dir.display()
        );
        println!(
            "blocks={blocks} rows={rows} live_rows={live_rows} repeat_rows={} \
             undercounting_blocks={undercounting_blocks} undercount_pct={:.4} \
             worst_template={} header_said={} actually={} ratio={worst:.1}",
            rows - live_rows,
            100.0 * (rows - live_rows) as f64 / rows as f64,
            worst_template.0,
            worst_template.1,
            worst_template.2
        );
    }

    /// The backfill gate on a real store: strip every derived table and rebuild
    /// it, and require the result to match what ingest wrote row for row.
    ///
    /// Writes to the directory it is given, so give it a copy.
    #[test]
    #[ignore = "needs a store supplied through LOGPRESS_METADATA_STORE"]
    fn reindexing_a_supplied_store_reproduces_what_ingest_wrote() {
        let Some(dir) = supplied_store() else { return };
        let mut st = Store::open_with(&dir, &Storage::default()).unwrap();
        let fresh = dump_metadata(&dir);

        strip_metadata(&mut st);
        assert_ne!(dump_metadata(&dir), fresh, "nothing was stripped");
        assert!(matches!(st.meta_index().unwrap(), MetaIndex::Stale(_)));

        let started = std::time::Instant::now();
        let report = reindex(&mut st).unwrap();
        let ms = started.elapsed().as_secs_f64() * 1000.0;

        assert_eq!(st.meta_index().unwrap(), MetaIndex::Current);
        assert_eq!(
            dump_metadata(&dir),
            fresh,
            "a rebuilt index must match a written one"
        );
        println!(
            "reindex days={} blocks={} rows={} templates={} elapsed_ms={ms:.0}",
            report.days, report.blocks, report.rows, report.templates
        );
    }

    /// A rebuilt rollup has to match the one ingest wrote, row for row.
    #[test]
    fn reindex_rebuilds_the_rollup_exactly() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        rollup_corpus(&mut st, &mut fx, 3, 200);
        let fresh = dump_rollup(&st);

        st.meta
            .execute_batch(
                "DELETE FROM rollup_1m;
                 DELETE FROM rollup_progress;
                 DELETE FROM meta WHERE key = 'rollup_version';",
            )
            .unwrap();
        assert_ne!(dump_rollup(&st), fresh);

        let report = reindex(&mut st).unwrap();
        assert!(report.rollup_rows > 0);
        assert_eq!(st.rollup_index().unwrap(), RollupIndex::Current);
        assert_eq!(
            dump_rollup(&st),
            fresh,
            "a rebuilt rollup must match a written one"
        );
    }

    /// Must not touch the minutes it cannot recompute: rows that outlived
    /// their raw, where replacing them would turn a correct count into an
    /// undercount.
    #[test]
    fn a_rebuild_leaves_alone_the_minutes_whose_raw_is_gone() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        // Three days, one block each, so a whole day file can be deleted.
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
        let complete = dump_rollup(&st);
        let oldest = st.day_stamps().unwrap()[0];

        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(d.path().join(format!("logs-{oldest}.db{suffix}")));
        }
        st.day = None;

        reindex(&mut st).unwrap();
        assert_eq!(
            dump_rollup(&st),
            complete,
            "the minutes whose day file is gone keep the counts ingest wrote, \
             and the surviving days rebuild to the same rows"
        );

        // And a check says plainly which part it could not verify.
        let check = st.rollup_check(fx.tables(), 0, u64::MAX).unwrap();
        assert!(
            check.unverifiable_before.is_some(),
            "raw has been deleted, so part of the range cannot be verified at all"
        );
        assert!(check.agrees(), "what could be verified has to agree");
    }

    /// The registry records when a template was first seen and how many rows
    /// it has ever had, across day files retention has since deleted.
    /// Rebuilding it from surviving blocks would move both, quietly.
    #[test]
    fn a_rebuild_does_not_rewrite_template_history_it_cannot_prove() {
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

        // With every block present, a rebuild reproduces the registry.
        let complete = registry(&st);
        let report = reindex(&mut st).unwrap();
        assert!(report.registry_rebuilt);
        assert_eq!(
            registry(&st),
            complete,
            "nothing was deleted, so it rebuilds"
        );

        // Once a day file is gone the blocks that would prove the first
        // sighting and the lifetime count are gone with it.
        let oldest = st.day_stamps().unwrap()[0];
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(d.path().join(format!("logs-{oldest}.db{suffix}")));
        }
        st.day = None;

        let report = reindex(&mut st).unwrap();
        assert!(
            !report.registry_rebuilt,
            "a rebuild that cannot prove the history must not rewrite it"
        );
        assert_eq!(
            registry(&st),
            complete,
            "first sightings and lifetime counts must survive the day file that made them"
        );
        assert_eq!(
            registry_total(&st),
            360,
            "and the lifetime counts still cover every row ever stored"
        );
    }

    /// `services` is append-only; SQLite hands a fresh rowid after a delete,
    /// so wiping it would rename the service a surviving rollup row points
    /// at.
    #[test]
    fn a_rebuild_leaves_interned_service_ids_where_they_were() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        rollup_corpus(&mut st, &mut fx, 2, 200);

        let before = dump_rows(
            &st.meta,
            "services",
            "SELECT id, name FROM services ORDER BY id",
        );
        let rollup = dump_rollup(&st);
        reindex(&mut st).unwrap();
        assert_eq!(
            dump_rows(
                &st.meta,
                "services",
                "SELECT id, name FROM services ORDER BY id"
            ),
            before,
            "a service id is referenced by rollup rows that cannot be recomputed"
        );
        assert_eq!(dump_rollup(&st), rollup);
    }
}
