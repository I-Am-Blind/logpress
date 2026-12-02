//! Reading a stored block back to recompute what the seal already counted.
//!
//! The per-block metadata, the minute counters, and the byte-pair map are
//! all written once by the codec at seal time. This module derives the same
//! quantities again, straight from the block, so a store can be repaired or
//! verified without the process that wrote it. The two are compared cell for
//! cell in `reindex_rebuilds_exactly_what_ingest_would_have_written`.
//!
//! A materialisation limit of zero reports every row, repeats included,
//! without the `Event` building that makes an ordinary decode expensive, so
//! counting a block costs a column projection, not a full decode.

use super::buckets::bucket_of;
use super::rollup::RollupDelta;
use super::Store;
use anyhow::{Context, Result};
use logpress_codec::bigram::BigramMap;
use logpress_codec::block::{
    decode_block_filtered, BlockCounts, DecodedBlock, ResourceRows, RowFilter, ZDicts,
};
use logpress_codec::column::GlobalSource;
use logpress_codec::drain::Miner;
use logpress_codec::event::Body;
use logpress_codec::hash::FxHashMap;
use logpress_codec::keys::KeyDict;
use logpress_codec::token::{TokenFilter, TokenSet};
use std::collections::BTreeMap;

/// The id tables a stored block's payload has to be read against.
///
/// A block names templates, attribute keys, zstd dictionaries and
/// global-dictionary strings by id; all four live outside the block. Passed
/// in instead of loaded here, since the writer already holds the live
/// copies and reloading them per block would cost more than the walk itself.
#[derive(Clone, Copy)]
pub struct BlockTables<'a> {
    pub templates: &'a Miner,
    pub keys: &'a KeyDict,
    pub dicts: &'a ZDicts,
    pub global: &'a dyn GlobalSource,
}

// `global` is a `&dyn GlobalSource`; a trait object carries no `Debug`. The
// other three fields print themselves.
impl std::fmt::Debug for BlockTables<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlockTables")
            .field("templates", self.templates)
            .field("keys", self.keys)
            .field("dicts", self.dicts)
            .finish_non_exhaustive()
    }
}

impl Store {
    /// The id tables a counting walk needs: one of the four.
    ///
    /// [`walk_rows`] sets a materialisation limit of zero, so it builds no
    /// row and renders no body: template text, attribute keys and the
    /// global dictionary are never read. Only the zstd dictionary is
    /// loaded, since a column cannot be decoded without it.
    /// [`Store::stored_tables`] would load the whole global dictionary too,
    /// which for a short edge walk costs more than the walk itself.
    ///
    /// The other three tables are empty, not absent: a decoder that does
    /// reach for a template or a global string gets `None`, which the codec
    /// treats as corrupt input. If this assumption is ever wrong, the query
    /// fails loudly instead of silently counting the wrong rows.
    pub(super) fn counting_tables(&self) -> Result<StoredTables> {
        let mut dicts = ZDicts::default();
        for (id, role, vtype, data) in self.load_zdicts()? {
            dicts.insert(id, data);
            dicts.assign(role, vtype, id);
        }
        Ok(StoredTables {
            templates: Miner::restore(Default::default(), Vec::new())
                .context("an empty template table")?,
            keys: KeyDict::restore(Vec::<(String, u32)>::new()),
            dicts,
            global: Vec::new(),
        })
    }

    /// This store's template, attribute key, zstd dictionary and global string
    /// tables, owned.
    ///
    /// Owned instead of borrowed: a rebuild needs `&mut Store` for every day
    /// file it writes, and a resolver borrowing the store would hold it for
    /// the whole walk. The cost is the global dictionary in memory, which is
    /// fine for a one-off pass.
    pub(super) fn stored_tables(&self) -> Result<StoredTables> {
        // The decode never asks for a template's text, since it renders no
        // bodies, but it takes a resolver, and the miner is the only thing
        // that is one.
        let templates = Miner::restore(Default::default(), self.load_templates()?)
            .context("restoring templates")?;
        let mut dicts = ZDicts::default();
        for (id, role, vtype, data) in self.load_zdicts()? {
            dicts.insert(id, data);
            dicts.assign(role, vtype, id);
        }
        Ok(StoredTables {
            templates,
            keys: KeyDict::restore(self.load_keys()?),
            dicts,
            global: self.load_global_dict()?,
        })
    }
}
/// Reads a stored block back with every row reported and none built.
///
/// The cheap walk every summary in this file derives from. The block's
/// header counts only *live* rows, and a REPEAT row is exactly where that
/// differs from a full row count. A materialisation limit of zero reports
/// every row, repeats included, each inheriting its predecessor's identity,
/// as a `MatchedRow`: the four fields these tables need, without the
/// `Event` building that makes an ordinary decode expensive.
pub(super) fn walk_rows(payload: &[u8], tables: BlockTables<'_>) -> Result<DecodedBlock> {
    let filter = RowFilter {
        materialise_limit: Some(0),
        ..Default::default()
    };
    // Frame blocks are only needed to render a body, and nothing built from
    // this walk renders one.
    let no_stacks: BTreeMap<u64, String> = BTreeMap::new();
    let (block, _) = decode_block_filtered(
        payload,
        tables.templates,
        &no_stacks,
        tables.keys,
        tables.dicts,
        tables.global,
        &filter,
    )?;
    // The limit is zero, so every row is reported and none is built. A row that
    // was built would be missing from every count derived here; the callers'
    // row accounting would catch it, but this names the cause.
    debug_assert!(
        block.events.is_empty(),
        "a materialisation limit of zero built rows"
    );
    Ok(block)
}

/// The byte-pair map and the token filter a block would have been sealed
/// with, from one walk over its rendered rows.
///
/// A second implementation of a rule the builder already has, like
/// `counts_of` and `minutes_of` beside `count_rows` in the codec. Covered by
/// the same guard: `reindex_rebuilds_exactly_what_ingest_would_have_written`
/// compares a rebuilt index against a written one cell for cell, including
/// `block_bigrams` and `block_tokens`.
///
/// Ingest feeds the map and the token set a line's *pieces* and never
/// renders; this feeds them whole rendered lines. The two accumulators
/// agree either way, pinned by `pieces_set_the_same_bits_as_the_whole_line`
/// and `pieces_yield_the_tokens_of_the_whole_line`: a property of the
/// accumulators, not of two people writing the same walk twice.
///
/// Unlike `walk_rows`, this has to build every row, since only a rendered
/// body answers the question; it needs the day's frame blocks for the same
/// reason. That makes this the costlier pass, but it is an offline repair
/// paid once.
pub(super) fn line_index_of(
    payload: &[u8],
    tables: BlockTables<'_>,
    stacks: &BTreeMap<u64, String>,
) -> Result<(BigramMap, TokenFilter)> {
    let filter = RowFilter {
        // Nothing here reads a row's template variables, and building them is
        // `V + 1` allocations a row.
        need_origins: false,
        ..Default::default()
    };
    let (block, _) = decode_block_filtered(
        payload,
        tables.templates,
        stacks,
        tables.keys,
        tables.dicts,
        tables.global,
        &filter,
    )?;
    let mut map = BigramMap::new();
    let mut tokens = TokenSet::new();
    for e in &block.events {
        match &e.body {
            Body::Text(t) => {
                map.add_line(t);
                tokens.add_line(t);
            }
            // The same answer the builder gives: only the caller can render an
            // opaque body, so neither can cover this block. Both sides have to
            // agree on this or the rebuild would not match what ingest wrote.
            Body::Other(_) => {
                map.mark_incomplete();
                tokens.mark_incomplete();
            }
        }
    }
    Ok((map, tokens.filter()))
}

/// The counts a block would have been sealed with, from one walk over its rows.
pub(super) fn counts_of(block: &DecodedBlock) -> BlockCounts {
    let mut by_template: BTreeMap<u32, u64> = BTreeMap::new();
    let mut by_severity: BTreeMap<i32, u64> = BTreeMap::new();
    let mut by_resource = vec![0u64; block.resources.len()];
    let mut untemplated = 0u64;
    for row in &block.matched_unmaterialised {
        match row.template_id {
            Some(id) => *by_template.entry(id).or_default() += 1,
            None => untemplated += 1,
        }
        *by_severity.entry(row.severity_number).or_default() += 1;
        if let Some(n) = by_resource.get_mut(row.resource as usize) {
            *n += 1;
        }
    }
    BlockCounts {
        templates: by_template.into_iter().collect(),
        untemplated,
        severities: by_severity.into_iter().collect(),
        resources: block
            .resources
            .iter()
            .cloned()
            .zip(by_resource)
            .map(|(resource, rows)| ResourceRows { resource, rows })
            .collect(),
    }
}

/// Rows per minute in one block, still keyed by the block's own resource index.
///
/// Kept apart from the interned ids: the walk knows nothing about this
/// store's `services` table, and resolving one index to one id is a single
/// lookup in a vector, not a lookup per row.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct MinuteWalk {
    pub(super) by_resource: Vec<((u32, u32, i32), u64)>,
    pub(super) rows: u64,
}

/// Count a block's rows into minute buckets.
pub(super) fn minutes_of(block: &DecodedBlock) -> MinuteWalk {
    let mut by_resource: FxHashMap<(u32, u32, i32), u64> = FxHashMap::default();
    let mut rows = 0u64;
    for row in &block.matched_unmaterialised {
        let bucket = bucket_of(row.time_unix_nano);
        *by_resource
            .entry((bucket, row.resource, row.severity_number))
            .or_default() += 1;
        rows += 1;
    }
    // Sorted so the upserts arrive in key order. A block covers a contiguous
    // stretch of minutes, so in key order they append to the end of the index
    // instead of seeking back into it for every row.
    let mut by_resource: Vec<_> = by_resource.into_iter().collect();
    by_resource.sort_unstable();
    MinuteWalk { by_resource, rows }
}

impl MinuteWalk {
    /// Resolve each resource index to the service it names.
    pub(super) fn resolve(self, service_of: &[i64]) -> RollupDelta {
        RollupDelta::of_minutes(&self.by_resource, service_of)
    }
}

/// A store's id tables, loaded once for a pass that reads many blocks.
pub(super) struct StoredTables {
    templates: Miner,
    keys: KeyDict,
    dicts: ZDicts,
    global: Vec<String>,
}

impl StoredTables {
    pub(super) fn view(&self) -> BlockTables<'_> {
        BlockTables {
            templates: &self.templates,
            keys: &self.keys,
            dicts: &self.dicts,
            global: &self.global,
        }
    }
}
