//! Stack frames: a block stores only a hash, so rendering a stacked body
//! needs this table to resolve it.
//!
//! Two ways to read it live here: a store-wide walk across every day file,
//! and a per-block fetch that opens only the file the block names.

use super::Store;
use anyhow::Result;
use logpress_codec::block::SealedBlock;
use logpress_codec::hash::FxHashMap;
use rusqlite::{params, Connection};
use std::collections::{BTreeMap, HashMap};

/// Writes a block's stack frames into the same day file as the block, so a
/// reader resolving them knows which file to open.
pub(super) fn insert_stacks(tx: &Connection, b: &SealedBlock) -> Result<()> {
    let mut ins = tx.prepare("INSERT OR IGNORE INTO stacks(hash, frames) VALUES (?1, ?2)")?;
    for (h, frames) in &b.stacks {
        ins.execute(params![h.to_le_bytes().to_vec(), frames])?;
    }
    Ok(())
}

impl Store {
    /// Frame text for the stack hashes a block cites, read from that block's
    /// own day file.
    ///
    /// Scoped to one day: `insert_stacks` keeps a block's frames in the same
    /// file as the block, and a backfill runs on the writer thread, where
    /// [`Store::load_stacks`]'s whole-store walk would not be free.
    pub fn stacks_for(&self, day: u32, want: &[u64]) -> Result<Vec<(u64, String)>> {
        if want.is_empty() || !self.day_path(day).is_file() {
            return Ok(Vec::new());
        }
        let conn = self.open_day_readonly(day)?;
        let mut q = conn.prepare("SELECT frames FROM stacks WHERE hash = ?1")?;
        let mut out = Vec::with_capacity(want.len());
        for h in want {
            let mut rows = q.query(params![h.to_le_bytes().to_vec()])?;
            if let Some(r) = rows.next()? {
                out.push((*h, r.get::<_, String>(0)?));
            }
        }
        Ok(out)
    }

    /// Stack traces keyed by frame hash, across every day file. A block
    /// stores the hash only, so decoding one needs this map.
    pub fn load_stacks(&self) -> Result<BTreeMap<u64, String>> {
        let mut out = BTreeMap::new();
        for stamp in self.day_stamps()? {
            let conn = self.open_day_readonly(stamp)?;
            let mut q = conn.prepare("SELECT hash, frames FROM stacks")?;
            let mut rows = q.query([])?;
            while let Some(r) = rows.next()? {
                let h: Vec<u8> = r.get(0)?;
                if let Ok(bytes) = <[u8; 8]>::try_from(h.as_slice()) {
                    out.insert(u64::from_le_bytes(bytes), r.get::<_, String>(1)?);
                }
            }
        }
        Ok(out)
    }
}
/// A cache of stack frames, fetched one day file at a time as a block asks
/// for them.
///
/// Avoids [`Store::load_stacks`]'s whole-store scan: a query that only reads
/// a few blocks should not have to open every retained day file first.
/// [`Store::write_block`] keeps a block's frames in its own day file, so each
/// fetch is a single lookup in a known file.
///
/// Keyed by hash alone, not by day: a hash is the content of the frames it
/// names, so one fetch answers for every day.
#[derive(Debug)]
pub struct StackFrames<'a> {
    store: &'a Store,
    days: HashMap<u32, Connection>,
    frames: FxHashMap<u64, String>,
}

impl<'a> StackFrames<'a> {
    pub fn new(store: &'a Store) -> Self {
        StackFrames {
            store,
            days: HashMap::new(),
            frames: FxHashMap::default(),
        }
    }

    /// Fetches whichever of `hashes` are not held yet from day file `stamp`.
    ///
    /// Leaves a hash with no row absent instead of erroring: the decoder
    /// already fails loudly if a frame block it needs cannot be resolved.
    pub fn fetch(&mut self, stamp: u32, hashes: &[u64]) -> Result<()> {
        let wanted: Vec<u64> = hashes
            .iter()
            .copied()
            .filter(|h| !self.frames.contains_key(h))
            .collect();
        if wanted.is_empty() {
            return Ok(());
        }
        if !self.days.contains_key(&stamp) {
            self.days
                .insert(stamp, self.store.open_day_readonly(stamp)?);
        }
        let mut q =
            self.days[&stamp].prepare_cached("SELECT frames FROM stacks WHERE hash = ?1")?;
        for h in wanted {
            let mut rows = q.query(params![&h.to_le_bytes()[..]])?;
            if let Some(r) = rows.next()? {
                self.frames.insert(h, r.get(0)?);
            }
        }
        Ok(())
    }

    /// Everything fetched so far, as the decoder's stack resolver.
    pub fn resolver(&self) -> &FxHashMap<u64, String> {
        &self.frames
    }
}
