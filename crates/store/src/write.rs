//! The arrival path: the one place an event first becomes durable.
//!
//! Everything here turns on an ordering that cannot be made atomic. A
//! block's rows go into a day file and the counts describing them go into
//! `meta.db`, and SQLite in WAL mode has no transaction across two
//! databases, so the ids a block cites are written first, the block
//! second, and the registry, rollup and watermark third, in one
//! transaction of their own. A crash between the second and the third
//! leaves a stored block that has not been counted, which the watermark
//! makes visible and [`Store::rollup_catch_up`] repairs. Any other order
//! leaves damage nothing can repair.

use super::rollup::{mark_folded, rollup_upsert, RollupDelta};
use super::stacks::insert_stacks;
use super::Store;
use anyhow::{Context, Result};
use logpress_codec::bigram::BigramMap;
use logpress_codec::block::{decode_header, BlockCounts, SealedBlock};
use logpress_codec::token::TokenFilter;
use logpress_util::time::day_stamp;
use rusqlite::{params, Connection};
use std::collections::{BTreeMap, HashMap};

/// The block's own account of itself, read back out of the payload before
/// anything is stored.
///
/// Reads the block's directory instead of decoding it in full: cost is
/// sized by the block's structure, not by its rows, so it stays cheap
/// however large the block is.
///
/// It proves two things: the payload's preamble parses, so a block whose
/// own directory is malformed is refused instead of stored, and the time
/// range the payload states is the range about to be written into
/// `blocks`, the index every time query prunes on. Two derivations of the
/// same quantity, checked against each other the way the minute counts
/// already are.
///
/// It does not prove that the columns decode. A block that fails only
/// there is still stored, and is still found afterwards by `logpress
/// verify`.
pub(super) fn probe_payload(b: &SealedBlock) -> Result<()> {
    let header = decode_header(&b.payload).context(
        "the block just sealed cannot be read back: refusing to store a payload whose own \
         directory does not parse",
    )?;
    if (header.ts_min, header.ts_max) != (b.ts_min, b.ts_max) {
        anyhow::bail!(
            "the block just sealed is indexed as covering {}..={} and states {}..={} in its \
             own payload; refusing to store it, because that range is what every time query \
             prunes on and the two cannot both be right",
            b.ts_min,
            b.ts_max,
            header.ts_min,
            header.ts_max
        );
    }
    Ok(())
}

impl Store {
    /// Store one sealed block, and count its rows into the minute rollups.
    ///
    /// This is the arrival path: the one place an event first becomes durable,
    /// and therefore the one place a rollup counter is allowed to move. A
    /// forwarded block arrives here too, through `Writer::repack`, so a
    /// collector counts what reaches it exactly once.
    ///
    /// Takes no [`crate::BlockTables`]: everything this needs the seal already
    /// counted, so storing a block reads no template, key or dictionary table.
    pub fn write_block(&mut self, b: &SealedBlock) -> Result<i64> {
        self.still_ours()?;
        // Before the block that cites them, for the same reason as templates
        // and the global dictionary. The ids live in `meta.db` and the rows
        // citing them in a day file, and SQLite has no atomic transaction
        // across two WAL databases; a crash between the two leaves an
        // unreferenced `services` row, which costs nothing, where the other
        // order would leave a row pointing at an id that does not exist.
        let interned = self.intern_block_resources(&b.counts)?;
        // From the seal's own count of the rows it buffered, not from decoding
        // the block back: the codec already counts the minutes in the pass it
        // makes over those rows while sealing, and re-deriving the same
        // answer by decoding the stored block would be a second walk of the
        // whole payload.
        let delta = RollupDelta::of_minutes(&b.minutes, &interned.service_of);
        // The counters cannot be recomputed once retention takes the block, so
        // the seal's two summaries of the same rows have to agree before either
        // is stored. O(minutes), not O(rows).
        if delta.rows != b.n_events {
            anyhow::bail!(
                "the block just sealed bucketed {} row(s) where it holds {}; \
                 refusing to store a block whose minute counters would be wrong",
                delta.rows,
                b.n_events
            );
        }
        probe_payload(b)?;
        let stamp = day_stamp(b.ts_min);
        let conn = self.day_conn_for_stamp(stamp)?;
        let tx = conn.unchecked_transaction()?;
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
        tx.commit()?;
        // The one hole this path can leave, and the only place it is open: the
        // block is durable and `meta.db` has been told nothing.
        // `STOP_AFTER_THE_BLOCK_COMMIT` is how a test stands in it; see
        // `a_crash_between_the_block_and_its_fold_loses_no_template`.
        #[cfg(test)]
        if STOP_AFTER_THE_BLOCK_COMMIT.with(|s| s.replace(false)) {
            anyhow::bail!("stopped after the block commit, standing in for a crash");
        }
        self.fold_into_meta(Some(BlockRef::of(stamp, id, b)), stamp, id, &delta, 0)?;
        Ok(id)
    }

    /// A block's resource table, resolved against the store-wide name tables.
    ///
    /// Summed, not one row per resource: two resources differing only in an
    /// attribute neither column names (a pod, a container id) are the same
    /// group key and belong on the same row.
    pub(super) fn intern_block_resources(
        &mut self,
        counts: &BlockCounts,
    ) -> Result<InternedResources> {
        let mut by_key: BTreeMap<(i64, i64), u64> = BTreeMap::new();
        let mut service_of = Vec::with_capacity(counts.resources.len());
        for r in &counts.resources {
            let (service, host) = resource_group(&r.resource);
            let service = intern_name(&self.meta, &mut self.services, "services", &service)?;
            service_of.push(service);
            if r.rows == 0 {
                continue;
            }
            let host = intern_name(&self.meta, &mut self.hosts, "hosts", &host)?;
            *by_key.entry((service, host)).or_default() += r.rows;
        }
        Ok(InternedResources {
            rows: by_key.into_iter().map(|((s, h), n)| (s, h, n)).collect(),
            service_of,
        })
    }

    /// Fold one block into the template registry and the minute rollups, and
    /// record that it has been folded.
    ///
    /// One `meta.db` transaction for all three, and that is the load-bearing
    /// part: the watermark advances with the counts it describes, so the two
    /// can never disagree about which blocks have been counted.
    ///
    /// After the block's own transaction, because it needs the id that
    /// transaction minted and it writes to a different database: SQLite in
    /// WAL mode has no atomic transaction across two files. A crash in between
    /// leaves a stored block that has not been counted, which the watermark
    /// makes visible and [`Store::rollup_catch_up`] repairs; the other order
    /// would count a block that is not there, which nothing could repair.
    ///
    /// `floor` is the earliest bucket the rollup may be written to; only a
    /// rebuild passes anything but zero. See [`reindex`].
    /// `registry` is `None` only for a rebuild that has been told to leave the
    /// permanent registry alone; see [`reindex`].
    pub(super) fn fold_into_meta(
        &mut self,
        registry: Option<BlockRef<'_>>,
        day: u32,
        id: i64,
        delta: &RollupDelta,
        floor: u32,
    ) -> Result<()> {
        let tx = self.meta.unchecked_transaction()?;
        if let Some(block) = registry {
            registry_upsert(&tx, block)?;
        }
        rollup_upsert(&tx, delta, floor)?;
        mark_folded(&tx, day, id)?;
        tx.commit()?;
        Ok(())
    }

    /// Whether the template registry remembers events older than the oldest
    /// block this store still holds.
    ///
    /// The direct question behind "may a rebuild rewrite the registry". If the
    /// registry's earliest first-sighting predates the oldest surviving block,
    /// then day files that contributed to it have been deleted and nothing left
    /// can prove what they held.
    pub(super) fn registry_predates_the_raw(&self) -> Result<bool> {
        let earliest: Option<i64> = self.meta.query_row(
            "SELECT min(first_seen_ts) FROM template_registry",
            [],
            |r| r.get(0),
        )?;
        let (Some(earliest), Some((raw_from, _))) = (earliest, self.time_span()?) else {
            return Ok(false);
        };
        Ok((earliest as u64) < raw_from)
    }
}
/// Fold one block's contribution to a template into the permanent registry.
///
/// Ties keep the earlier row: the first block to record a template stays its
/// first block, which is what makes a rebuilt index match one written at
/// ingest, since `reindex` walks blocks in the order they were written.
const REGISTRY_UPSERT: &str = "\
INSERT INTO template_registry
    (template_id, first_seen_ts, first_block_day, first_block_id,
     last_seen_ts, lifetime_count)
VALUES (?1, ?2, ?3, ?4, ?5, ?6)
ON CONFLICT(template_id) DO UPDATE SET
    first_block_day = CASE WHEN excluded.first_seen_ts < first_seen_ts
                           THEN excluded.first_block_day ELSE first_block_day END,
    first_block_id  = CASE WHEN excluded.first_seen_ts < first_seen_ts
                           THEN excluded.first_block_id  ELSE first_block_id  END,
    first_seen_ts   = min(first_seen_ts, excluded.first_seen_ts),
    last_seen_ts    = max(last_seen_ts, excluded.last_seen_ts),
    lifetime_count  = lifetime_count + excluded.lifetime_count";

/// One stored block, as the template registry needs to see it.
///
/// A named struct, not five positional arguments: two of them are
/// timestamps and two are ids, and a wrong order at a call site would be a
/// silent mistake, not a compile error.
#[derive(Clone, Copy)]
pub(super) struct BlockRef<'a> {
    pub(super) day: u32,
    pub(super) id: i64,
    pub(super) ts_min: u64,
    pub(super) ts_max: u64,
    pub(super) templates: &'a [(u32, u64)],
}

impl<'a> BlockRef<'a> {
    pub(super) fn of(day: u32, id: i64, b: &'a SealedBlock) -> Self {
        BlockRef {
            day,
            id,
            ts_min: b.ts_min,
            ts_max: b.ts_max,
            templates: &b.counts.templates,
        }
    }
}

/// Fold a block's per-template counts into the registry, inside `tx`.
pub(super) fn registry_upsert(tx: &Connection, block: BlockRef<'_>) -> Result<()> {
    let mut ins = tx.prepare(REGISTRY_UPSERT)?;
    for (template_id, n) in block.templates {
        ins.execute(params![
            *template_id as i64,
            block.ts_min as i64,
            block.day as i64,
            block.id,
            block.ts_max as i64,
            *n as i64
        ])?;
    }
    Ok(())
}

/// The id `name` has in `table`, minting one if it is new.
///
/// `table` is one of two literals in this file, never anything a caller or a
/// log line supplies.
fn intern_name(
    meta: &Connection,
    cache: &mut HashMap<String, i64>,
    table: &str,
    name: &str,
) -> Result<i64> {
    if let Some(&id) = cache.get(name) {
        return Ok(id);
    }
    meta.execute(
        &format!("INSERT OR IGNORE INTO {table}(name) VALUES (?1)"),
        params![name],
    )?;
    let id: i64 = meta.query_row(
        &format!("SELECT id FROM {table} WHERE name = ?1"),
        params![name],
        |r| r.get(0),
    )?;
    cache.insert(name.to_string(), id);
    Ok(id)
}

/// The `service.name` and `host.name` a resource blob records.
///
/// Read from the blob, not from the service string the caller passed to
/// `intern_resource`: the blob is what survives into the store, and it is
/// where `logpress query --host` already gets its answer. Deriving both
/// from it makes an index rebuilt from stored blocks identical to one
/// written at ingest by construction, instead of by two sources happening
/// to agree.
pub(super) fn resource_group(blob: &[u8]) -> (String, String) {
    use logpress_codec::resource;
    (
        resource::service(blob).to_string(),
        resource::host(blob).to_string(),
    )
}

/// Insert one block's row, returning the id the day file gave it.
pub(super) fn insert_block_row(tx: &Connection, b: &SealedBlock) -> Result<i64> {
    tx.execute(
        "INSERT INTO blocks
         (ts_min, ts_max, services, template_bloom, traceid_bloom,
          n_events, raw_bytes, stored_bytes, payload)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![
            b.ts_min as i64,
            b.ts_max as i64,
            b.services.join(","),
            b.template_bloom.encode(),
            b.traceid_bloom.encode(),
            b.n_events as i64,
            b.raw_bytes as i64,
            b.payload.len() as i64,
            b.payload
        ],
    )?;
    Ok(tx.last_insert_rowid())
}

/// Write a block's summary rows, in the transaction that inserts the block.
///
/// The accounting is checked here, not trusted. These counts are what a
/// query will answer from without reading a payload, so a block whose
/// parts do not add up to its whole must not be stored at all: a metadata
/// hole that reports success is the failure this whole table set exists
/// to avoid.
pub(super) fn insert_block_meta(
    tx: &Connection,
    block_id: i64,
    counts: &BlockCounts,
    n_events: u64,
    resources: &[(i64, i64, u64)],
    bigrams: &BigramMap,
    tokens: &TokenFilter,
) -> Result<()> {
    let counted = counts.rows();
    if counted != n_events {
        anyhow::bail!(
            "block metadata accounts for {counted} rows but the block holds {n_events}; \
             refusing to store a summary that does not add up"
        );
    }
    tx.execute(
        "INSERT INTO block_meta(block_id, untemplated_rows, max_severity) VALUES (?1,?2,?3)",
        params![block_id, counts.untemplated as i64, counts.max_severity()],
    )?;
    tx.execute(
        "INSERT INTO block_bigrams(block_id, map) VALUES (?1,?2)",
        params![block_id, bigrams.encode()],
    )?;
    tx.execute(
        "INSERT INTO block_tokens(block_id, filter) VALUES (?1,?2)",
        params![block_id, tokens.encode()],
    )?;
    {
        let mut ins =
            tx.prepare("INSERT INTO block_severities(block_id, severity, n) VALUES (?1,?2,?3)")?;
        for (severity, n) in &counts.severities {
            ins.execute(params![block_id, *severity, *n as i64])?;
        }
    }
    {
        let mut ins =
            tx.prepare("INSERT INTO block_templates(block_id, template_id, n) VALUES (?1,?2,?3)")?;
        for (template_id, n) in &counts.templates {
            ins.execute(params![block_id, *template_id as i64, *n as i64])?;
        }
    }
    {
        let mut ins = tx.prepare(
            "INSERT INTO block_resources(block_id, service_id, host_id, n) VALUES (?1,?2,?3,?4)",
        )?;
        for (service_id, host_id, n) in resources {
            ins.execute(params![block_id, *service_id, *host_id, *n as i64])?;
        }
    }
    Ok(())
}

/// A block's resource table, resolved against this store's name tables.
pub(super) struct InternedResources {
    /// `(service_id, host_id, rows)`, for `block_resources`.
    pub(super) rows: Vec<(i64, i64, u64)>,
    /// The service id of every entry of the block's resource table, in table
    /// order, so a row citing an index can be attributed without a second pass
    /// over the blobs.
    pub(super) service_of: Vec<i64>,
}

#[cfg(test)]
thread_local! {
    /// The same for [`Store::write_block`], stopping between the day file's
    /// transaction and the `meta.db` one that counts what it stored.
    static STOP_AFTER_THE_BLOCK_COMMIT: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::walk_rows;
    use crate::testkit::*;
    use crate::*;
    use logpress_codec::block::{BlockBuilder, BlockConfig, ZDicts};
    use logpress_codec::column::GlobalDict;
    use logpress_codec::drain::Miner;
    use logpress_codec::event::{Body, Event};
    use logpress_codec::keys::KeyDict;
    use logpress_config::Storage;
    use std::path::PathBuf;

    /// A block whose payload cannot be read back is refused, and nothing is
    /// stored: not the block, not the day file it would have gone in.
    #[test]
    fn a_block_whose_payload_does_not_parse_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let (mut sealed, _, _) = small_block_at(1_700_000_000_000_000_000);
        sealed.payload.truncate(8);

        let err = format!("{:#}", st.write_block(&sealed).unwrap_err());
        assert!(
            err.contains("cannot be read back"),
            "the payload was refused for the wrong reason: {err}"
        );
        assert_eq!(
            st.stats().unwrap().blocks,
            0,
            "a block that cannot be read back must not reach the store"
        );
    }

    /// A block indexed under a time range its own payload does not state is
    /// refused. That range is what every time query prunes on, so a block whose
    /// two accounts of it disagree cannot be stored under either.
    #[test]
    fn a_block_whose_time_range_disagrees_with_its_payload_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let (mut sealed, _, _) = small_block_at(1_700_000_000_000_000_000);
        sealed.ts_max += 3_600_000_000_000;

        let err = format!("{:#}", st.write_block(&sealed).unwrap_err());
        assert!(
            err.contains("cannot both be right"),
            "the mismatch was refused for the wrong reason: {err}"
        );
        assert_eq!(st.stats().unwrap().blocks, 0);
    }

    /// The accounting gate. Every block's templated rows plus its untemplated
    /// rows must be its event count: not approximately, and not for most
    /// blocks.
    #[test]
    fn every_blocks_metadata_adds_up_to_its_event_count() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let written = write_corpus(&mut st, 2, 2);

        let mut checked = 0;
        let mut rows = 0u64;
        for stamp in st.day_stamps().unwrap() {
            let conn = st.open_day_readonly(stamp).unwrap();
            let mut q = conn
                .prepare(
                    "SELECT b.id, b.n_events, m.untemplated_rows,
                            (SELECT coalesce(sum(n),0) FROM block_templates t
                              WHERE t.block_id = b.id)
                     FROM blocks b JOIN block_meta m ON m.block_id = b.id ORDER BY b.id",
                )
                .unwrap();
            let mut r = q.query([]).unwrap();
            while let Some(row) = r.next().unwrap() {
                let (id, n_events, untemplated, templated): (i64, i64, i64, i64) = (
                    row.get(0).unwrap(),
                    row.get(1).unwrap(),
                    row.get(2).unwrap(),
                    row.get(3).unwrap(),
                );
                assert_eq!(
                    templated + untemplated,
                    n_events,
                    "block {id} of logs-{stamp}.db: {templated} templated + {untemplated} \
                     untemplated is not {n_events} events"
                );
                assert!(
                    untemplated > 0,
                    "the corpus has opaque bodies; block {id} shows none"
                );
                rows += n_events as u64;
                checked += 1;
            }
        }
        assert_eq!(checked, 4, "four blocks written, four checked");
        assert_eq!(rows, written, "every event written is accounted for");
    }

    /// The metadata is only worth having if it agrees with reading the logs.
    #[test]
    fn severity_counts_from_metadata_match_a_full_scan() {
        use logpress_codec::block::decode_block;

        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        write_corpus(&mut st, 1, 2);

        let mut from_meta: BTreeMap<i32, u64> = BTreeMap::new();
        for stamp in st.day_stamps().unwrap() {
            let conn = st.open_day_readonly(stamp).unwrap();
            let mut q = conn
                .prepare("SELECT severity, n FROM block_severities")
                .unwrap();
            let mut r = q.query([]).unwrap();
            while let Some(row) = r.next().unwrap() {
                *from_meta
                    .entry(row.get::<_, i64>(0).unwrap() as i32)
                    .or_default() += row.get::<_, i64>(1).unwrap() as u64;
            }
        }

        let miner = Miner::restore(Default::default(), st.load_templates().unwrap()).unwrap();
        let keys = KeyDict::restore(st.load_keys().unwrap());
        let stacks = st.load_stacks().unwrap();
        let global = st.load_global_dict().unwrap();
        let mut from_scan: BTreeMap<i32, u64> = BTreeMap::new();
        st.scan_blocks_for_trace(0, u64::MAX, None, false, |row| {
            let d = decode_block(
                &row.payload,
                &miner,
                &stacks,
                &keys,
                &ZDicts::default(),
                &global,
            )?;
            for e in &d.events {
                *from_scan.entry(e.severity_number).or_default() += 1;
            }
            Ok(true)
        })
        .unwrap();

        assert!(!from_scan.is_empty());
        assert_eq!(
            from_meta, from_scan,
            "metadata and a full scan must agree exactly"
        );
    }

    /// GATE. The crash the write path can leave, and the whole of the repair.
    ///
    /// A block is durable in its day file one transaction before its counts
    /// reach `meta.db`. `fold_into_meta` writes three things there: the
    /// template registry, the minute rollups and the watermark. The repair
    /// must write all three, not two of them followed by marking the block
    /// folded, or it would lose the registry contribution of every block a
    /// crash caught, and nothing would ever look at that block again.
    /// `reindex` rebuilds the registry, but refuses once retention has
    /// deleted a day file, so on a store old enough for retention to have
    /// fired, the hole would be permanent.
    #[test]
    fn a_crash_between_the_block_and_its_fold_loses_no_template() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        let corpus = rollup_corpus(&mut st, &mut fx, 2, 120);
        assert_eq!(
            registry_total(&st),
            block_template_total(&st),
            "the store starts out with the registry and the blocks agreeing"
        );

        // One more block, written through the real path, stopped where a crash
        // would stop it. Later than the corpus and in the same UTC day, so it
        // lands in the same file with the highest id.
        let mut b = BlockBuilder::new(BlockConfig::default());
        b.intern_resource("service.name=api\u{1}host.name=node-a".as_bytes(), "api");
        b.intern_scope(b"scope");
        let mut extra = 0u64;
        for i in 0..64u64 {
            let ts = ROLLUP_BASE + 6_000_000_000_000 + i * 1_000_000_000;
            b.push(
                &Event {
                    time_unix_nano: ts,
                    observed_time_unix_nano: ts,
                    severity_number: 17,
                    body: Body::Text(format!("shipped order {i} to tenant beta")),
                    ..Default::default()
                },
                &mut fx.miner,
                &mut fx.keys,
            )
            .unwrap();
            extra += 1;
        }
        let templates = fx.miner.templates().to_vec();
        st.save_templates(&templates, 0).unwrap();
        let sealed = b.seal(&fx.dicts, &fx.global).unwrap();

        STOP_AFTER_THE_BLOCK_COMMIT.with(|s| s.set(true));
        let err = st
            .write_block(&sealed)
            .expect_err("the stop is the point of the test")
            .to_string();
        assert!(err.contains("standing in for a crash"), "{err}");

        // The state the crash left: stored, and counted nowhere.
        let day = st.day_stamps().unwrap()[0];
        let stored: i64 = {
            let conn = st.open_day_readonly(day).unwrap();
            conn.query_row("SELECT max(id) FROM blocks", [], |r| r.get(0))
                .unwrap()
        };
        assert!(stored > st.folded_through(day).unwrap());
        assert!(
            registry_total(&st) < block_template_total(&st),
            "the block's templates have not reached the registry yet"
        );

        // The next start.
        drop(st);
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        assert_eq!(st.rollup_catch_up(fx.tables()).unwrap(), 1);
        assert_eq!(
            registry_total(&st),
            block_template_total(&st),
            "the repair has to restore all three of what the fold writes, not two \
             of them and a watermark saying it is done"
        );
        let check = st.rollup_check(fx.tables(), 0, u64::MAX).unwrap();
        assert!(check.agrees());
        assert_eq!(check.scanned, corpus + extra);
        assert_eq!(
            st.rollup_catch_up(fx.tables()).unwrap(),
            0,
            "and it must not count the same block into the registry twice"
        );
        assert_eq!(registry_total(&st), block_template_total(&st));
    }

    /// What a decode probe at the write path would cost, over every block of a
    /// store built by a real load.
    ///
    /// Three candidates, cheapest first, and they do not prove the same thing.
    /// [`decode_header`] reads the block's directory and nothing else, and
    /// needs no side tables. [`verify_block`] reads every byte and checks the
    /// integrity trailer, which at seal time was computed from those same bytes.
    /// `walk_rows` needs the template, key and dictionary tables, and is
    /// the only one of the three that proves the rows come back.
    ///
    /// ```text
    /// LOGPRESS_PROBE_STORE=<dir> cargo test --release -p logpress-agent \
    ///     --bin logpress -- --ignored --nocapture what_a_decode_probe_would_cost
    /// ```
    #[test]
    #[ignore = "needs a store supplied through LOGPRESS_PROBE_STORE"]
    fn what_a_decode_probe_would_cost() {
        let Some(dir) = std::env::var_os("LOGPRESS_PROBE_STORE").map(PathBuf::from) else {
            return;
        };
        let st = Store::open_readonly(&dir, &Storage::default()).unwrap();
        let fx = Fixture {
            miner: Miner::restore(Default::default(), st.load_templates().unwrap()).unwrap(),
            keys: KeyDict::restore(st.load_keys().unwrap()),
            dicts: {
                let mut dicts = ZDicts::default();
                for (id, role, vtype, data) in st.load_zdicts().unwrap() {
                    dicts.insert(id, data);
                    dicts.assign(role, vtype, id);
                }
                dicts
            },
            global: GlobalDict::restore(st.load_global_dict().unwrap()),
        };

        let (mut header_ns, mut trailer_ns, mut walk_ns) = (0u128, 0u128, 0u128);
        let (mut blocks, mut rows, mut live) = (0u64, 0u64, 0u64);
        for stamp in st.day_stamps().unwrap() {
            let conn = st.open_day_readonly(stamp).unwrap();
            let mut q = conn
                .prepare("SELECT n_events, ts_min, ts_max, payload FROM blocks ORDER BY id")
                .unwrap();
            let mut r = q.query([]).unwrap();
            while let Some(row) = r.next().unwrap() {
                let stored_rows: u64 = row.get::<_, i64>(0).unwrap() as u64;
                let stored_ts: (u64, u64) = (
                    row.get::<_, i64>(1).unwrap() as u64,
                    row.get::<_, i64>(2).unwrap() as u64,
                );
                let payload: Vec<u8> = row.get(3).unwrap();

                let t0 = std::time::Instant::now();
                let header = decode_header(&payload).unwrap();
                header_ns += t0.elapsed().as_nanos();

                let t1 = std::time::Instant::now();
                logpress_codec::block::verify_block(&payload).unwrap();
                trailer_ns += t1.elapsed().as_nanos();

                let t2 = std::time::Instant::now();
                let walked = walk_rows(&payload, fx.tables()).unwrap();
                walk_ns += t2.elapsed().as_nanos();

                blocks += 1;
                assert_eq!(
                    (header.ts_min, header.ts_max),
                    stored_ts,
                    "the header's time range disagrees with the row indexing it"
                );
                let walked_rows = walked.matched_unmaterialised.len() as u64;
                assert_eq!(walked_rows, stored_rows, "the walk and the store disagree");
                rows += walked_rows;
                live += header.n_events as u64;
            }
        }
        assert!(blocks > 0, "{} holds no blocks", dir.display());

        let per_event = |ns: u128| ns as f64 / rows.max(1) as f64;
        let per_block = |ns: u128| ns as f64 / blocks as f64;
        println!(
            "DECODE_PROBE {{\"blocks\":{blocks},\"rows\":{rows},\"live_rows\":{live},\
             \"header_ns_per_block\":{:.0},\"header_ns_per_event\":{:.4},\
             \"trailer_ns_per_block\":{:.0},\"trailer_ns_per_event\":{:.4},\
             \"walk_ns_per_block\":{:.0},\"walk_ns_per_event\":{:.1}}}",
            per_block(header_ns),
            per_event(header_ns),
            per_block(trailer_ns),
            per_event(trailer_ns),
            per_block(walk_ns),
            per_event(walk_ns),
        );
    }
}
