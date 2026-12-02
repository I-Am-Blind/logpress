//! The id tables a stored block cannot be decoded without.
//!
//! Three readers open a store read-only and decode blocks: the row scan in
//! [`crate::scan`], the trace lookup in [`crate::waterfall`], and the block
//! detectors above this crate. All three need the same five things, loaded
//! the same way, so this is the one place that does it: a sixth table, or
//! a change to how a trained dictionary is assigned to its role, only has
//! to reach here.
//!
//! Separate from [`logpress_store::BlockTables`]: that is the borrowed
//! view the writer hands to a walk over blocks it already holds live
//! copies of, the opposite situation, sharing no code with this.

use anyhow::{Context, Result};
use logpress_codec::block::ZDicts;
use logpress_codec::drain::Miner;
use logpress_codec::keys::KeyDict;
use std::time::Instant;

use logpress_store::{GlobalStrings, StackFrames, Store};

/// Everything a block cannot be decoded without.
///
/// Loaded by the first block that has to be decoded, not at the top of the
/// read: a read that decodes no block needs none of it (a query the result
/// cache answers whole, a trace lookup the bloom rules every block out of,
/// a detect window that holds no block).
///
/// Templates and trained zstd dictionaries are loaded whole: a block
/// citing a dictionary it does not have is undecodable, and both tables
/// are small and bounded. Stack frames and global dictionary entries grow
/// with the store, not the read, so they are fetched per block instead;
/// see [`StackFrames`] and [`GlobalStrings`].
///
/// [`GlobalStrings`] and [`StackFrames`] are fields here, not locals at
/// the call site: as disjoint fields of one `&mut Tables`, Rust lets one
/// be fetched into while the miner beside it is borrowed to decode with.
pub struct Tables<'a> {
    pub miner: Miner,
    pub keys: KeyDict,
    pub dicts: ZDicts,
    pub global: GlobalStrings<'a>,
    pub stacks: StackFrames<'a>,
}

// Every field here is decoded out of a store: the miner holds every
// template's text, `keys` every attribute name, and the two resolvers
// the strings a block cited. A derived `Debug` would print that
// vocabulary into the log, so this prints only the template count.
impl std::fmt::Debug for Tables<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tables")
            .field("templates", &self.miner.templates().len())
            .finish_non_exhaustive()
    }
}

/// What loading them cost, for a caller that reports it.
///
/// Returned, not added to a stats struct here: the three readers each
/// keep a different one, and only the row scan reports these three
/// numbers apart. A caller with nowhere to put them drops the value
/// instead of leaving a field nobody fills in.
#[derive(Debug, Default, Clone, Copy)]
pub struct LoadMs {
    pub templates: f64,
    pub zdicts: f64,
    /// Reading the global dictionary's chunk index, which is all
    /// [`GlobalStrings::new`] does. The entries are fetched per block and cost
    /// their own time later.
    pub global: f64,
}

impl LoadMs {
    /// The whole toll, for a caller that reports one number.
    pub fn total(&self) -> f64 {
        self.templates + self.zdicts + self.global
    }
}

impl<'a> Tables<'a> {
    /// Read every table, against this store, now.
    ///
    /// Nothing here decides *when* that should happen: a reader holds an
    /// `Option<Tables>` and calls this from the first block it has to decode.
    pub fn load(store: &'a Store) -> Result<(Tables<'a>, LoadMs)> {
        let mut ms = LoadMs::default();
        // The miner's *defaults*, not `cfg.drain_config()`: the read path
        // only resolves persisted template ids to their text and never
        // mines a line, so `[mining]` cannot affect the answer. Restoring
        // with whatever the operator has since set it to would make a
        // read's result appear to depend on a setting it does not depend
        // on.
        let t = Instant::now();
        let miner = Miner::restore(Default::default(), store.load_templates()?)
            .context("restoring templates")?;
        ms.templates = logpress_util::time::ms_since(t);
        let keys = KeyDict::restore(store.load_keys()?);
        let t = Instant::now();
        let mut dicts = ZDicts::default();
        for (id, role, vtype, data) in store.load_zdicts()? {
            dicts.insert(id, data);
            dicts.assign(role, vtype, id);
        }
        ms.zdicts = logpress_util::time::ms_since(t);
        let t = Instant::now();
        let global = GlobalStrings::new(store)?;
        ms.global = logpress_util::time::ms_since(t);
        Ok((
            Tables {
                miner,
                keys,
                dicts,
                global,
                stacks: StackFrames::new(store),
            },
            ms,
        ))
    }
}
