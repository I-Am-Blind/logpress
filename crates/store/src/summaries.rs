//! The per-block summary tables, read.
//!
//! Sibling to `reindex.rs`, which rebuilds these tables, and `write.rs`,
//! which fills them at seal. This is the third thing anyone does with them:
//! read one back without opening a block.
//!
//! A caller depends on this module's API, not on the schema: a column
//! renamed here compiles fine and fails only at runtime, in a different
//! crate, since no compiler checks a schema across crates.
//!
//! No `rusqlite` type appears in any signature below, not `Connection`,
//! `Statement`, `Row` or `rusqlite::Error`: a caller can read a summary
//! without being able to write SQL against it.

use super::scan::block_names_service;
use super::window::{SqlWindow, BLOCK_OVERLAPS};
use super::{BlockHead, Store};
use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use std::collections::BTreeMap;

/// One row of `template_registry`: when a shape was first and last seen, and
/// how many times.
#[derive(Debug, Clone)]
pub struct TemplateRegistryRow {
    pub first_seen_ns: u64,
    pub first_block_day: u32,
    pub first_block_id: i64,
    pub last_seen_ns: u64,
    pub lifetime_count: u64,
}

impl Store {
    /// One template's stored text, or `None` when this store has never had one
    /// by that id.
    ///
    /// The text is as the codec wrote it, mask markers and all. Rendering it
    /// for a person is the caller's job, because what a person typed has to be
    /// matched against the rendered form and SQL cannot do that.
    pub fn template_text(&self, id: u32) -> Result<Option<String>> {
        let mut q = self
            .meta
            .prepare_cached("SELECT text FROM templates WHERE id = ?1")?;
        let mut rows = q.query(params![id])?;
        Ok(match rows.next()? {
            Some(r) => Some(r.get(0)?),
            None => None,
        })
    }

    /// Every template's stored text, by id, ascending.
    ///
    /// The whole table, because a search by text has to render each one before
    /// it can be compared. `load_templates` beside this returns the parsed
    /// [`logpress_codec::drain::Template`] and costs more; this is the two
    /// columns a summary wants.
    pub fn template_texts(&self) -> Result<Vec<(u32, String)>> {
        let mut q = self
            .meta
            .prepare_cached("SELECT id, text FROM templates ORDER BY id")?;
        let mut rows = q.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push((r.get::<_, i64>(0)? as u32, r.get(1)?));
        }
        Ok(out)
    }

    /// What the registry knows about one template, or `None` when no block has
    /// ever carried it.
    ///
    /// A template can exist in `templates` and appear in no block; that is
    /// what `first-seen --without-registry` reports.
    pub fn template_registry(&self, template_id: u32) -> Result<Option<TemplateRegistryRow>> {
        let mut q = self.meta.prepare_cached(
            "SELECT first_seen_ts, first_block_day, first_block_id, last_seen_ts, lifetime_count
             FROM template_registry WHERE template_id = ?1",
        )?;
        let mut rows = q.query(params![template_id])?;
        Ok(match rows.next()? {
            Some(r) => Some(TemplateRegistryRow {
                first_seen_ns: r.get::<_, i64>(0)? as u64,
                first_block_day: r.get::<_, i64>(1)? as u32,
                first_block_id: r.get::<_, i64>(2)?,
                last_seen_ns: r.get::<_, i64>(3)? as u64,
                lifetime_count: r.get::<_, i64>(4)? as u64,
            }),
            None => None,
        })
    }

    /// Every interned service name, by id.
    pub fn service_names(&self) -> Result<BTreeMap<i64, String>> {
        self.interned("SELECT id, name FROM services")
    }

    /// Every interned host name, by id.
    ///
    /// A separate method instead of one taking the table name: a
    /// `table: &str` parameter would be the schema hole this file exists to
    /// avoid, in its purest form.
    pub fn host_names(&self) -> Result<BTreeMap<i64, String>> {
        self.interned("SELECT id, name FROM hosts")
    }

    /// Both name tables have the same two columns; the SQL is still a literal
    /// per caller, and this is only the row loop.
    fn interned(&self, sql: &'static str) -> Result<BTreeMap<i64, String>> {
        let mut q = self.meta.prepare_cached(sql)?;
        let mut rows = q.query([])?;
        let mut out = BTreeMap::new();
        while let Some(r) = rows.next()? {
            out.insert(r.get(0)?, r.get(1)?);
        }
        Ok(out)
    }
}

/// Rows one block holds for one `(service, host)` pair.
#[derive(Debug, Clone, Copy)]
pub struct BlockResource {
    pub service_id: i64,
    pub host_id: i64,
    pub rows: u64,
}

/// One day file's summary tables, ready to be asked about a block.
///
/// Prepared once per file, not once per block: a low-latency profile seals
/// on its age trigger instead of its count, so a store can hold tens of
/// thousands of small blocks, and recompiling a statement per block is a
/// cost that grows with the store for no benefit.
///
/// `prepare_cached` upholds that instead of holding a `Statement` directly:
/// a borrowed statement carries the connection's lifetime, so this type
/// could not also own the connection.
#[derive(Debug)]
pub struct DaySummaries {
    stamp: u32,
    conn: Connection,
}

impl Store {
    /// One day file's summary tables, opened read-only.
    ///
    /// Call once per file: calling this inside a per-block loop would open a
    /// connection per block, which a test on `day_files_opened` catches.
    pub fn day_summaries(&self, stamp: u32) -> Result<DaySummaries> {
        Ok(DaySummaries {
            stamp,
            conn: self.open_day_readonly(stamp)?,
        })
    }
}

impl DaySummaries {
    /// Blocks overlapping `[since, until]`, oldest id first.
    ///
    /// The `payload` column is absent from the select list: it is the one
    /// column that costs megabytes, and leaving it out is why these commands
    /// read no bytes.
    ///
    /// `service` is the same block-level predicate `logpress query --service`
    /// prunes with, so the two see the same blocks. The answer differs:
    /// `query` re-tests the service on every row it builds and returns one
    /// service's rows, while a summary counts the block whole. The predicate
    /// lives here so the block-level half cannot drift from `query`'s.
    pub fn blocks(&self, since: u64, until: u64, service: Option<&str>) -> Result<Vec<BlockHead>> {
        // Clamped as the scan path clamps: SQLite integers are signed, so an
        // unbounded `until` has to come down to what a column can hold.
        let win = SqlWindow::new(since, until);
        let mut q = self.conn.prepare_cached(&format!(
            "SELECT id, ts_min, ts_max, n_events, stored_bytes, services FROM blocks
             WHERE {BLOCK_OVERLAPS} ORDER BY id"
        ))?;
        let mut rows = q.query(params![win.lo(), win.hi()])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let services: String = r.get(5)?;
            if let Some(want) = service {
                if !block_names_service(&services, want) {
                    continue;
                }
            }
            out.push(BlockHead {
                id: r.get(0)?,
                day: self.stamp,
                ts_min: r.get::<_, i64>(1)? as u64,
                ts_max: r.get::<_, i64>(2)? as u64,
                n_events: r.get::<_, i64>(3)? as u64,
                stored_bytes: r.get::<_, i64>(4)? as u64,
            });
        }
        Ok(out)
    }

    /// Rows per template in one block, repeats included.
    ///
    /// `block_templates.n` counts every row a template covers, including the
    /// REPEAT rows a burst collapses into. The block header's own template
    /// counts see only live rows and undercount a burst, so they are not what
    /// this reads.
    pub fn block_templates(&self, block_id: i64) -> Result<Vec<(u32, u64)>> {
        let mut q = self
            .conn
            .prepare_cached("SELECT template_id, n FROM block_templates WHERE block_id = ?1")?;
        let mut rows = q.query(params![block_id])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push((r.get::<_, i64>(0)? as u32, r.get::<_, i64>(1)? as u64));
        }
        Ok(out)
    }

    /// Rows in one block that no template covered.
    ///
    /// An indexed store has a `block_meta` row for every block, so a missing
    /// one is a store that says it is indexed and is not. Failing is the only
    /// sound answer: the alternative is a count that is quietly short by
    /// however many rows no template covered.
    pub fn untemplated_rows(&self, block_id: i64) -> Result<u64> {
        let mut q = self
            .conn
            .prepare_cached("SELECT untemplated_rows FROM block_meta WHERE block_id = ?1")?;
        let n: i64 = q
            .query_row(params![block_id], |r| r.get(0))
            .with_context(|| format!("block {block_id} has no block_meta row"))?;
        Ok(n.max(0) as u64)
    }

    /// Rows a block holds per `(service, host)` pair.
    pub fn block_resources(&self, block_id: i64) -> Result<Vec<BlockResource>> {
        let mut q = self.conn.prepare_cached(
            "SELECT service_id, host_id, n FROM block_resources WHERE block_id = ?1",
        )?;
        let mut rows = q.query(params![block_id])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(BlockResource {
                service_id: r.get(0)?,
                host_id: r.get(1)?,
                rows: r.get::<_, i64>(2)? as u64,
            });
        }
        Ok(out)
    }
}
