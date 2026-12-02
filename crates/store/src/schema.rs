//! The two embedded SQL schemas, and the versions a store is stamped with.
//!
//! One file because the pair are read together: `meta.db` holds the tables
//! that must outlive any single day, and `logs-YYYYMMDD.db` holds the
//! blocks and everything derived from them.
//!
//! The version stamps live here too: they are claims about whether the
//! derived tables a build writes mean what this build thinks they mean, and
//! a store that answers the wrong one is worse than a store with no derived
//! tables at all. The constants sit beside the DDL they describe.

use super::Store;
use anyhow::Result;
use rusqlite::{params, Connection};

pub(super) const META_SCHEMA: &str = r#"
PRAGMA journal_mode=WAL;
CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS templates(
    id         INTEGER PRIMARY KEY,
    scope      TEXT NOT NULL,
    text       TEXT NOT NULL,
    var_types  BLOB NOT NULL,
    superseded INTEGER NOT NULL DEFAULT 0,
    overflow   INTEGER NOT NULL DEFAULT 0,
    authored   INTEGER NOT NULL DEFAULT 0,
    params     TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS attr_keys(id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE);
-- Database-wide string dictionary. Append-only: an id handed out is never
-- reused, because blocks already written reference it. Lives here rather than
-- in a day file so retention (deleting a day file) cannot remove an entry a
-- surviving block still points at.
--
-- Stored as compressed chunks of entries, not one row per entry.
CREATE TABLE IF NOT EXISTS global_dict(
    chunk    INTEGER PRIMARY KEY,
    first_id INTEGER NOT NULL,
    n        INTEGER NOT NULL,
    data     BLOB NOT NULL
);
-- Trained zstd dictionaries, referenced by id from a block's column directory.
CREATE TABLE IF NOT EXISTS zdicts(id INTEGER PRIMARY KEY, role INTEGER NOT NULL, vtype INTEGER NOT NULL DEFAULT 255, data BLOB NOT NULL);
CREATE TABLE IF NOT EXISTS counters(name TEXT PRIMARY KEY, value INTEGER NOT NULL);
-- Senders allowed to forward blocks into this store.
--
-- Here rather than in `logpress.toml` for one reason: a table can hold the
-- secret *hashed* and a config file cannot. `SECURITY.md` already requires the
-- query API's token to live in a file so it never lands in a commit or in
-- `ps`; a credential that a backup of `meta.db` would copy wants more than
-- that, so what is stored is a SHA-256 and never the secret. The secret exists
-- in the clear exactly once, in the output of `logpress auth add`.
--
-- `revoked_at` rather than a DELETE, so that revoking is auditable and a
-- refused connection can say *why* it was refused.
--
-- `tenant` is reserved and unused. The store has no migration mechanism, so a
-- column added later would be missing from every existing store.
CREATE TABLE IF NOT EXISTS forward_senders(
    sender_id   TEXT PRIMARY KEY,
    secret_hash BLOB NOT NULL,
    label       TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    revoked_at  INTEGER,
    last_seen   INTEGER,
    tenant      TEXT
);
-- Which stored block a forwarded sequence number named.
--
-- `block_seq` is an independent counter minted in `Writer::offer_upstream` and
-- persisted only as a high-water mark, so this table is what makes "resend
-- block N" answerable at all: without a row mapping a sequence to the block
-- it named, a block dropped from the send queue under byte pressure could
-- never be found again.
-- The forward queue drops the oldest block under byte pressure BY CONTRACT, so
-- that a collector which is down cannot stall local ingest, and the dropped
-- block's own warning says it "stays in local storage". It does. This is what
-- lets it be read back out again.
--
-- Block ids are per-day-file AUTOINCREMENT, so the day is part of the address
-- exactly as it is in `template_registry`. An id is never reused within a file,
-- so a row left behind by a crash can only fail to resolve -- which is
-- reported -- and can never resolve to a different block.
--
-- `n_events` is here so that a sequence whose block is gone can still be named
-- with what it cost. A hole that says "4,096 events" is a known hole; the same
-- hole with no number is the silent loss this table exists to end.
--
-- One row per forwarded block, and only when an upstream is configured. Rows
-- are removed when compaction merges the block away (see
-- `Store::replace_blocks`), because one sequence is one block on the wire and a
-- merged block must never be re-offered under an old sequence. They are NOT
-- removed by retention: a sequence whose day file has aged out is exactly the
-- case worth reporting. They are not pruned at the receiver's acknowledged
-- mark, because the sender does not persist that mark.
CREATE TABLE IF NOT EXISTS forward_blocks(
    seq      INTEGER PRIMARY KEY,
    day      INTEGER NOT NULL,
    block_id INTEGER NOT NULL,
    n_events INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS forward_blocks_by_block ON forward_blocks(day, block_id);
-- Group keys as integers. `blocks.services` is a comma-joined TEXT column: it
-- cannot be compared, indexed or grouped by without splitting strings, and the
-- same service is a separate string in every day file. These give a service and
-- a host one small id that means the same thing store-wide.
--
-- Here rather than in a day file for the same reason as the global dictionary:
-- retention deletes day files, and an id a surviving block still points at must
-- not go with them.
CREATE TABLE IF NOT EXISTS services(id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE);
CREATE TABLE IF NOT EXISTS hosts(id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE);
-- Every template ever stored, and when it was first and last seen.
--
-- Never pruned by retention, and -- for the same reason -- never rebuilt once
-- retention has run. Day files age out, so without this "when did this line
-- first appear" can only be answered for as long as the block holding the
-- answer survives, and a rate detector has nothing to compare today against but
-- a rolling window. That also means a rebuild from surviving blocks would move
-- every first sighting forward and drop every lifetime count that a deleted day
-- file contributed to, which is why `reindex` refuses to touch it once anything
-- has been deleted. Its size is in bench/results/block-metadata.json.
--
-- Block ids are per-day-file AUTOINCREMENT, so `first_block_day` is part of the
-- identity: the id alone names a different block in every other file.
CREATE TABLE IF NOT EXISTS template_registry(
    template_id     INTEGER PRIMARY KEY,
    first_seen_ts   INTEGER NOT NULL,
    first_block_day INTEGER NOT NULL,
    first_block_id  INTEGER NOT NULL,
    last_seen_ts    INTEGER NOT NULL,
    lifetime_count  INTEGER NOT NULL
);
-- Counts per minute, so an alert rule never reads a block.
--
-- Machine traffic is the bulk of the load: a few hundred count and rate queries
-- fired every 15 to 60 seconds by alert rules and dashboards, forever. One
-- minute is the grain because those rules evaluate over 5m, 15m and 1h windows,
-- and a minute is the coarsest grain that answers all three with no edge error.
-- One second would be sixty times the rows and no alert asks for it.
--
-- **In `meta.db`, not the day file.** Retention deletes a day file whole with `unlink`, so a rollup kept
-- inside one would die with the raw it summarises -- and outliving that raw is
-- the entire point. `meta.db` is never pruned by retention, so the rollup gets
-- a limit of its own, longer than the raw one and enforced by `DELETE` because
-- these rows are small enough for one.
--
-- **The consequence, stated plainly: a rollup that outlives its raw cannot be
-- recomputed, so it has to be right the first time.** That is why every count
-- is added exactly once, on the path that first makes an event durable, why
-- compaction does not touch these tables at all, and why `rollup_check` exists.
--
-- `severity` is the OTLP severity number, not one of the six
-- [`SEVERITY_BANDS`]. A band cannot answer `severity >= 18`, and the gate on
-- this table is that it agrees with a full scan exactly, for any threshold a
-- scan can be given. There are at most 24 numbers, so the finer key costs
-- nothing a band would have saved.
CREATE TABLE IF NOT EXISTS rollup_1m(
    bucket_min INTEGER NOT NULL,
    service_id INTEGER NOT NULL,
    severity   INTEGER NOT NULL,
    n          INTEGER NOT NULL,
    PRIMARY KEY (bucket_min, service_id, severity)
) WITHOUT ROWID;
-- There is no per-minute counter per *template*. `block_templates` answers
-- template questions at the granularity of a block, so minute-scale template
-- rates are the one thing this store cannot answer without reading blocks. The
-- measurements behind that are in bench/results/alert-rollups.json and ADR 0011.
--
-- How far into each day file the rollup has been folded: every block in `day`
-- with an id at or below `through_block` has been counted, exactly once.
--
-- Block ids inside a day file are AUTOINCREMENT, so a later block always has a
-- higher id than an earlier one and one number per day says it all. Written in
-- the same transaction as the counts it describes, which is what makes a crash
-- between storing a block and counting it repairable rather than a silent
-- undercount: see [`Store::rollup_catch_up`].
CREATE TABLE IF NOT EXISTS rollup_progress(
    day           INTEGER PRIMARY KEY,
    through_block INTEGER NOT NULL
);
"#;

pub(super) const DAY_SCHEMA: &str = r#"
-- Before `journal_mode`, and that order is load-bearing: auto_vacuum can only
-- be set on a database with no tables yet, and once a connection is in WAL mode
-- the pragma is silently a no-op.
--
-- `PRAGMA incremental_vacuum` can then return the pages compaction frees when
-- it deletes the blocks it merged. A day file without it keeps them and can be
-- larger on disk than the data it holds. A day file created with
-- auto_vacuum=NONE keeps that setting; its freed pages are reused by later
-- inserts rather than returned, so the cost is a high-water mark, not a leak.
PRAGMA auto_vacuum=INCREMENTAL;
PRAGMA journal_mode=WAL;
CREATE TABLE IF NOT EXISTS blocks(
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    ts_min         INTEGER NOT NULL,
    ts_max         INTEGER NOT NULL,
    services       TEXT NOT NULL,
    template_bloom BLOB NOT NULL,
    traceid_bloom  BLOB NOT NULL,
    n_events       INTEGER NOT NULL,
    raw_bytes      INTEGER NOT NULL,
    stored_bytes   INTEGER NOT NULL,
    payload        BLOB NOT NULL
);
CREATE INDEX IF NOT EXISTS blocks_ts ON blocks(ts_min, ts_max);
-- The ids in this file that compaction produced rather than ingest.
--
-- `Store::rollup_catch_up` folds every block above the watermark on the
-- assumption that a block it has not counted has never been counted. That is
-- true of an arrival and false of a merge, whose events were counted under the
-- ids it replaced, and the two are otherwise indistinguishable: the merged
-- block has the highest id in the file, exactly like a fresh arrival.
--
-- This is the evidence that tells them apart, and it is written in the same
-- transaction that inserts the merged block and deletes the ones it replaces,
-- so there is no crash that can leave one without the other. Storing it
-- anywhere else -- `meta.db`, or a second transaction on this file -- would
-- reopen the window it exists to close, because SQLite in WAL mode has no
-- atomic transaction across two files.
--
-- A table rather than a column on `blocks`: `CREATE TABLE IF NOT EXISTS` gives
-- a day file written by an older build the table on the next read-write open,
-- where a column added to `blocks` would exist only in files created
-- afterwards. See `Store::column_report` for the same constraint met from the
-- other side.
CREATE TABLE IF NOT EXISTS merged_blocks(id INTEGER PRIMARY KEY);
CREATE TABLE IF NOT EXISTS stacks(hash BLOB PRIMARY KEY, frames TEXT NOT NULL);
-- What a block holds, counted at seal and written in the block's own
-- transaction so the two cannot disagree. Every `n` is repeat-inclusive; see
-- `BlockCounts`.
--
-- In SQLite rather than in the block format, because `Store::stamp_versions`
-- refuses to open a store whose `block_format_version` differs in either
-- direction and there is no migration path in the tree: a format bump orphans
-- every existing store, while these tables can be rebuilt in place by
-- `reindex`.
CREATE TABLE IF NOT EXISTS block_meta(
    block_id         INTEGER PRIMARY KEY,
    -- The remainder that makes the accounting close:
    -- `sum(block_templates.n) + untemplated_rows` is `blocks.n_events` exactly.
    untemplated_rows INTEGER NOT NULL,
    -- Highest severity any row carries. A query for warnings and above rules a
    -- block out on this one integer, with no join and no payload read.
    max_severity     INTEGER NOT NULL
);
-- Which of the 65,536 byte pairs appear in any line this block renders to, as
-- one bit each. A `--contains` needle holding a pair the block never wrote
-- cannot be in the block, so the scan skips it without fetching its payload.
--
-- A table rather than a column on `blocks`, for the reason `merged_blocks`
-- gives above: `CREATE TABLE IF NOT EXISTS` reaches a day file written by an
-- older build and a new column would not. That also makes it rebuildable by
-- `reindex`, which is what `META_INDEX_VERSION` gates it on -- a half-filled
-- map would prune blocks that hold matching rows.
--
-- 8 KiB a block when the map is usable, two bytes when it is not; see
-- `logpress_codec::bigram`.
CREATE TABLE IF NOT EXISTS block_bigrams(
    block_id INTEGER PRIMARY KEY,
    map      BLOB NOT NULL
);
-- Every UUID and hex run in any line this block renders to, as a bloom filter
-- at 1% false positives. A `--contains` needle holding one the block lacks
-- cannot be in the block, so the scan skips it without fetching its payload.
-- A table of its own, rebuilt by `reindex` and gated on `META_INDEX_VERSION`,
-- for the reasons `block_bigrams` gives above. See `logpress_codec::token`.
CREATE TABLE IF NOT EXISTS block_tokens(
    block_id INTEGER PRIMARY KEY,
    filter   BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS block_severities(
    block_id INTEGER NOT NULL,
    severity INTEGER NOT NULL,
    n        INTEGER NOT NULL,
    PRIMARY KEY (block_id, severity)
) WITHOUT ROWID;
-- Which templates a block holds, exactly, with their row counts. This is what
-- queries consult; `blocks.template_bloom` is written on every seal and read by
-- nothing.
--
-- The primary key is the index on `block_id`, so only the other direction needs
-- one of its own -- "which blocks hold this template", which is the question a
-- rate detector asks.
CREATE TABLE IF NOT EXISTS block_templates(
    block_id    INTEGER NOT NULL,
    template_id INTEGER NOT NULL,
    n           INTEGER NOT NULL,
    PRIMARY KEY (block_id, template_id)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS block_templates_by_template
    ON block_templates(template_id, block_id);
-- Rows per (service, host), with both interned in `meta.db`. A resource with no
-- `host.name` interns the empty string, so `host_id` is always a real id and
-- the key needs no NULL handling.
CREATE TABLE IF NOT EXISTS block_resources(
    block_id   INTEGER NOT NULL,
    service_id INTEGER NOT NULL,
    host_id    INTEGER NOT NULL,
    n          INTEGER NOT NULL,
    PRIMARY KEY (block_id, service_id, host_id)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS block_resources_by_service
    ON block_resources(service_id, block_id);
"#;
/// Version of the derived per-block metadata this build writes.
///
/// Bump it whenever the meaning of a `block_*` table changes. A store
/// stamped with anything else is reported as unindexed, instead of
/// answering a query from tables it only half fills: derived metadata
/// whose staleness is invisible is worse than no metadata.
pub const META_INDEX_VERSION: u32 = 3;

/// Whether a store's derived per-block metadata can be trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetaIndex {
    /// Every block in this store has its summary rows.
    Current,
    /// Written before the metadata tables existed, or under an older
    /// version of them, so they have holes. Nothing may prune on them
    /// until [`crate::reindex`] has run. Carries the version found, if any.
    Stale(Option<u32>),
}

/// Version of the minute rollups this build writes.
///
/// Separate from [`META_INDEX_VERSION`] because the two answer different
/// questions and are repaired by different work. A store stamped with
/// anything else answers [`RollupIndex::Stale`], and every rollup query
/// refuses instead of returning counts from a table with holes in it.
pub const ROLLUP_VERSION: u32 = 1;

/// Whether a store's minute rollups can be trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RollupIndex {
    /// Every event this store holds has been counted into the rollup exactly
    /// once.
    Current,
    /// Written before the rollup existed, or under an older version of it, so
    /// it covers only part of the store. Carries the version found, if any.
    Stale(Option<u32>),
}
impl Store {
    /// A value from the `meta` key/value table.
    ///
    /// Cached: every counter answer reads a key here, and an alert rule asks
    /// for one every fifteen seconds.
    pub fn meta_get(&self, key: &str) -> Result<Option<String>> {
        let mut q = self
            .meta
            .prepare_cached("SELECT value FROM meta WHERE key = ?1")?;
        let mut rows = q.query(params![key])?;
        Ok(match rows.next()? {
            Some(r) => Some(r.get(0)?),
            None => None,
        })
    }

    pub fn meta_set(&mut self, key: &str, value: &str) -> Result<()> {
        self.meta.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Records the format and attribute-table versions this store is
    /// written under, and refuses to write into one written under
    /// different ones.
    ///
    /// The attribute-table check is the one that matters: static attribute
    /// key ids are positions in a table compiled into the binary, so a
    /// store with blocks written against two different tables decodes half
    /// its attribute *names* wrongly, with no error, since every id still
    /// stays in range.
    ///
    /// Refusing is the safe direction: mixing two tables in one store
    /// cannot be undone once done, while being told to use a different
    /// directory is merely inconvenient.
    pub(super) fn stamp_versions(&mut self) -> Result<()> {
        let want_fmt = logpress_codec::FORMAT_VERSION.to_string();
        let want_attr = format!("{:#010x}", logpress_codec::semconv::ATTR_TABLE_VERSION);

        match self.meta_get("attr_table_version")? {
            None => {
                // Either a new store, or one from before versions were stamped.
                // Both are treated as this build's, which for the second is an
                // assumption recorded in SPEC.md: no build has ever shipped a
                // different table.
                self.meta_set("attr_table_version", &want_attr)?;
                self.meta_set("block_format_version", &want_fmt)?;
            }
            Some(have) if have != want_attr => {
                anyhow::bail!(
                    "{} was written with attribute table {have}, but this build has {want_attr}. \
                     Static attribute key ids are positions in that table, so appending here would \
                     silently give old and new blocks different key names. Use a different data \
                     directory.",
                    self.dir.display()
                );
            }
            Some(_) => {
                if let Some(have) = self.meta_get("block_format_version")? {
                    if have != want_fmt {
                        anyhow::bail!(
                            "{} holds block format {have}, but this build writes {want_fmt}. \
                             There is no compatibility in either direction.",
                            self.dir.display()
                        );
                    }
                }
            }
        }

        // A store with no day files has no block whose metadata could be
        // missing, so it is indexed by definition and can be stamped now. One
        // that already holds blocks must not be: those blocks were written by a
        // build that did not fill these tables, and until `reindex` runs a
        // reader has to be told the tables have holes, instead of being
        // handed one.
        if self.day_stamps()?.is_empty() {
            self.meta_set("meta_index_version", &META_INDEX_VERSION.to_string())?;
            // Same reasoning, and it matters more here. A store that already
            // holds blocks holds events no rollup ever counted, and unlike the
            // block tables those cannot always be recovered: once retention has
            // taken the day file, the minutes it held are gone for good. Such a
            // store stays marked stale until `reindex` builds what it still
            // can.
            self.meta_set("rollup_version", &ROLLUP_VERSION.to_string())?;
        }
        Ok(())
    }

    /// Whether this store's derived per-block metadata can be trusted.
    ///
    /// Consulted before anything prunes on the `block_*` tables. A store whose
    /// blocks predate them answers "no rows" to every question, which is
    /// indistinguishable from "no matching rows" and would quietly turn a
    /// query into a lie.
    pub fn meta_index(&self) -> Result<MetaIndex> {
        Ok(match self.meta_get("meta_index_version")? {
            Some(v) if v == META_INDEX_VERSION.to_string() => MetaIndex::Current,
            other => MetaIndex::Stale(other.and_then(|v| v.parse().ok())),
        })
    }

    /// Blocks with no `block_meta` row, per day file, for days that have any.
    ///
    /// The exact check behind [`Store::meta_index`], which is a single key
    /// lookup because this one opens every day file. Kept off the open path for
    /// that reason and used where the answer has to be certain: after a
    /// [`crate::reindex`], and in the tests.
    pub fn blocks_missing_meta(&self) -> Result<Vec<(u32, u64)>> {
        let mut out = Vec::new();
        for stamp in self.day_stamps()? {
            let conn = self.open_day_readonly(stamp)?;
            // A day file written before these tables existed does not have
            // them, and a read-only connection cannot create them, so every
            // block in it is missing its metadata.
            let sql = if has_table(&conn, "block_meta")? {
                "SELECT count(*) FROM blocks WHERE id NOT IN (SELECT block_id FROM block_meta)"
            } else {
                "SELECT count(*) FROM blocks"
            };
            let missing: i64 = conn.query_row(sql, [], |r| r.get(0))?;
            if missing > 0 {
                out.push((stamp, missing as u64));
            }
        }
        Ok(out)
    }

    /// Whether this store's minute rollups can be trusted.
    ///
    /// Consulted before any rollup answer is believed. A store whose blocks
    /// predate the rollup answers zero for every minute it never counted, which
    /// is indistinguishable from "nothing happened" and would turn an alert
    /// rule into a lie.
    pub fn rollup_index(&self) -> Result<RollupIndex> {
        Ok(match self.meta_get("rollup_version")? {
            Some(v) if v == ROLLUP_VERSION.to_string() => RollupIndex::Current,
            other => RollupIndex::Stale(other.and_then(|v| v.parse().ok())),
        })
    }
}
/// Whether a database holds a table of this name.
pub(super) fn has_table(conn: &Connection, name: &str) -> Result<bool> {
    let n: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        params![name],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::*;
    use crate::*;
    use logpress_config::Storage;

    #[test]
    fn a_new_store_records_the_versions_it_was_written_under() {
        let d = tempfile::tempdir().unwrap();
        let st = Store::open_with(d.path(), &Storage::default()).unwrap();
        assert_eq!(
            st.meta_get("attr_table_version").unwrap().as_deref(),
            Some(format!("{:#010x}", logpress_codec::semconv::ATTR_TABLE_VERSION).as_str())
        );
        assert_eq!(
            st.meta_get("block_format_version").unwrap().as_deref(),
            Some(logpress_codec::FORMAT_VERSION.to_string().as_str())
        );
    }

    #[test]
    fn a_store_from_a_different_attribute_table_is_refused() {
        let d = tempfile::tempdir().unwrap();
        {
            let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
            st.meta_set("attr_table_version", "0xdeadbeef").unwrap();
        }
        let m = match Store::open_with(d.path(), &Storage::default()) {
            Ok(_) => panic!("a mismatched attribute table must be refused"),
            Err(e) => format!("{e:#}"),
        };
        assert!(
            m.contains("0xdeadbeef"),
            "must name what the store has: {m}"
        );
        assert!(
            m.contains("different data directory"),
            "must say what to do: {m}"
        );
    }

    #[test]
    fn a_store_from_a_different_block_format_is_refused() {
        let d = tempfile::tempdir().unwrap();
        {
            let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
            st.meta_set("block_format_version", "1").unwrap();
        }
        let m = match Store::open_with(d.path(), &Storage::default()) {
            Ok(_) => panic!("a mismatched block format must be refused"),
            Err(e) => format!("{e:#}"),
        };
        assert!(m.contains("block format 1"), "{m}");
    }

    /// Reopening the same store with the same build must be uneventful.
    #[test]
    fn reopening_an_unchanged_store_is_fine() {
        let d = tempfile::tempdir().unwrap();
        drop(Store::open_with(d.path(), &Storage::default()).unwrap());
        drop(Store::open_with(d.path(), &Storage::default()).unwrap());
    }

    /// A store built before the metadata existed must be reported as unindexed,
    /// and must not have anything pruned on the tables it does not have.
    #[test]
    fn a_store_written_without_the_metadata_is_detected_as_unindexed() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        write_corpus(&mut st, 1, 1);
        strip_metadata(&mut st);

        assert!(matches!(st.meta_index().unwrap(), MetaIndex::Stale(None)));
        assert_eq!(
            st.blocks_missing_meta().unwrap().len(),
            1,
            "one day file, all of it stale"
        );

        // An ERROR-and-above scan on a corpus that is mostly INFO would prune
        // almost every block if it trusted the tables. It must prune none.
        let scan = BlockScan {
            ts_min: 0,
            ts_max: u64::MAX,
            min_severity: Some(17),
            ..Default::default()
        };
        let mut seen = 0;
        let pruned = st
            .scan_blocks(&scan, |_| {
                seen += 1;
                Ok(true)
            })
            .unwrap();
        assert_eq!(
            pruned.by_severity, 0,
            "an unindexed store must not prune on severity"
        );
        assert_eq!(seen, 1, "and must hand over every block");
    }

    /// A version key that is merely *different* is as untrustworthy as one that
    /// is missing: it was written by a build whose tables meant something else.
    #[test]
    fn a_store_stamped_with_another_index_version_is_stale() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        write_corpus(&mut st, 1, 1);
        st.meta_set("meta_index_version", "0").unwrap();
        assert_eq!(st.meta_index().unwrap(), MetaIndex::Stale(Some(0)));
    }

    /// A store written before the rollup existed has counters for none of its
    /// blocks, and must say so instead of answering zero.
    #[test]
    fn a_store_written_before_the_rollup_is_reported_as_stale() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        rollup_corpus(&mut st, &mut fx, 1, 200);
        assert_eq!(st.rollup_index().unwrap(), RollupIndex::Current);

        st.meta
            .execute("DELETE FROM meta WHERE key = 'rollup_version'", [])
            .unwrap();
        assert_eq!(st.rollup_index().unwrap(), RollupIndex::Stale(None));
        assert_eq!(
            st.rollup_catch_up(fx.tables()).unwrap(),
            0,
            "a store that needs building is reindexed, not caught up"
        );
        let err = st
            .rollup_query(&RollupQuery {
                since_nanos: 0,
                until_nanos: u64::MAX,
                ..Default::default()
            })
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("no complete minute rollup") && err.contains("reindex"),
            "a stale rollup must refuse rather than answer a short count: {err}"
        );

        st.meta_set("rollup_version", "99").unwrap();
        assert_eq!(st.rollup_index().unwrap(), RollupIndex::Stale(Some(99)));
    }
}
