//! The read path: turning a block payload back into events.
//!
//! [`decode_block`] is the authoritative reader: where it disagrees with
//! SPEC.md, the document is stale. It takes the resolvers a payload can't
//! carry itself ([`TemplateSource`], [`StackSource`], the key dictionary, the
//! trained zstd dictionaries, the global string dictionary) and returns a
//! [`DecodedBlock`].
//!
//! Decode-only types belong here. [`BodyOrigin`] records how each body was
//! stored, so a consumer can re-store it without mining the rendered line
//! again; that's decoder output, not something a builder caller could ever
//! supply, which is why it isn't a field on `Event`.
//!
//! Per-stream unpacking primitives are in `codecs.rs`, beside the encoders
//! they invert. This file owns the traversal: the header, the column
//! directory, and reassembling rows in the order `BlockBuilder::seal` wrote
//! them.

//! # Where code lives
//!
//! - `preamble.rs` — the plaintext header and directory walk
//! - `header.rs` — what can be answered without decompressing
//! - `columns.rs` — the decompressed column store and varint primitives
//! - `streams.rs` — one decode per stream
//! - `plan.rs` — what the pushdown decides first
//! - `walk.rs`, `cursors.rs`, `memo.rs`, `group_columns.rs` — the row loop
//! - `output.rs`, `filter.rs` — what goes in and what comes back

mod columns;
mod cursors;
mod filter;
mod group_columns;
mod header;
mod memo;
mod output;
mod plan;
mod preamble;
mod streams;
mod walk;

use columns::*;
use cursors::*;
use group_columns::*;
use memo::*;
use plan::*;
use preamble::*;
use streams::*;
use walk::*;

use crate::bitmask::Bitmask;
use crate::bits::BitReader;
use crate::column::{
    decode_attr_column, decode_dict, decode_int_column, decode_str_column, read_tagged_attr,
    GlobalSource, RowColumn,
};
use crate::drain::{render, Miner};
use crate::error::{CodecError, Result};
use crate::event::{AttrValue, Body, Event};
use crate::hash::{fnv1a64, FxHashMap};
use crate::keys::KeyDict;
use crate::mask::WILDCARD_TOKEN;
use crate::stack::join_stack;
use crate::varint::Reader;
use crate::{BLOCK_MAGIC, FORMAT_VERSION};
use std::collections::{BTreeMap, HashMap};

use super::build::ColumnStat;
use super::codecs::{decode_blobs, decode_dod_sorted, decode_id_column, decompress_column, ZDicts};
use super::format::*;

pub use filter::{RowFilter, TimeWindow};
pub use header::{decode_header, decode_refs, verify_block, BlockHeader, BlockRefs};
pub use output::{BodyOrigin, DecodeStats, DecodedBlock, MatchedRow};
pub(super) use preamble::{read_preamble, Column, GroupInfo, Preamble};

/// Resolves template ids to their text.
pub trait TemplateSource {
    fn text(&self, id: u32) -> Option<&str>;
}

impl TemplateSource for Miner {
    fn text(&self, id: u32) -> Option<&str> {
        self.template(id).map(|t| t.text.as_str())
    }
}

/// Resolves stack frame hashes to their text.
pub trait StackSource {
    fn frames(&self, hash: u64) -> Option<&str>;
}

impl StackSource for FxHashMap<u64, String> {
    fn frames(&self, hash: u64) -> Option<&str> {
        self.get(&hash).map(|s| s.as_str())
    }
}

impl StackSource for BTreeMap<u64, String> {
    fn frames(&self, hash: u64) -> Option<&str> {
        self.get(&hash).map(|s| s.as_str())
    }
}

/// Decode a block back into events.
///
/// `global` resolves the block dictionary's global references. `&GlobalDict`
/// implements [`GlobalSource`], but any resolver does, so a reader holding
/// only the sparse subset of entries this block cites can pass a map instead
/// of padding a vector out to the largest id.
pub fn decode_block(
    buf: &[u8],
    templates: &dyn TemplateSource,
    stacks: &dyn StackSource,
    keys: &KeyDict,
    dicts: &ZDicts,
    global: &dyn GlobalSource,
) -> Result<DecodedBlock> {
    decode_block_measured(buf, templates, stacks, keys, dicts, global).map(|(d, _)| d)
}

/// [`decode_block`], reporting where the time went. See [`DecodeStats`].
///
/// The three `Instant::now()` calls are per block, not per row: this is the
/// same code path, not an instrumented copy that could drift from the real
/// one and end up measuring the wrong thing.
pub fn decode_block_measured(
    buf: &[u8],
    templates: &dyn TemplateSource,
    stacks: &dyn StackSource,
    keys: &KeyDict,
    dicts: &ZDicts,
    global: &dyn GlobalSource,
) -> Result<(DecodedBlock, DecodeStats)> {
    decode_block_filtered(
        buf,
        templates,
        stacks,
        keys,
        dicts,
        global,
        &RowFilter::default(),
    )
}

/// The block a walk under [`RowFilter::counts_every_row`] returns: every
/// stored row counted, none built, and no per-row stream read but the
/// timestamps and the REPEAT bits.
///
/// The REPEAT bits are read only to hold the group table to the live-row
/// count, the same check [`Streams::read`] makes, so a block the full walk
/// refuses is refused here too.
fn count_every_row(
    cols: Columns<'_>,
    n: usize,
    ts_base: u64,
    unit_exp: u8,
    groups: &[GroupInfo],
) -> Result<DecodedBlock> {
    let (times, times_sorted) = read_times(cols, n, ts_base, unit_exp)?;
    let repeats = read_repeats(cols, n)?;
    check_declared_rows(groups, repeats.iter().filter(|r| !**r).count())?;
    Ok(DecodedBlock {
        events: Vec::new(),
        origins: Vec::new(),
        resources: decode_blobs(cols.get(ROLE_RESTBL, 0, 0))?,
        scopes: decode_blobs(cols.get(ROLE_SCOPETBL, 0, 0))?,
        contexts: read_contexts(cols)?,
        matched_unmaterialised: Vec::new(),
        counted: Bitmask::full(n),
        times,
        times_sorted,
    })
}

/// [`decode_block_measured`], materialising only rows that pass `filter`.
///
/// The returned `events` and `origins` stay parallel to each other, but not
/// to the block's stored rows: filtered rows are absent, not blanked. A
/// caller that needs every row must pass a default filter, which is what
/// [`decode_block`] does.
pub fn decode_block_filtered(
    buf: &[u8],
    templates: &dyn TemplateSource,
    stacks: &dyn StackSource,
    keys: &KeyDict,
    dicts: &ZDicts,
    global: &dyn GlobalSource,
    filter: &RowFilter<'_>,
) -> Result<(DecodedBlock, DecodeStats)> {
    let mut stats = DecodeStats::default();
    // Checked before the preamble, not after: the preamble is where every
    // peer-supplied length is read, so checking afterwards means a flipped
    // bit has already been acted on by the time the checksum says the block
    // is damaged. The trailer flag sits at a fixed offset (magic 4, version
    // 1), so reading it costs no parsing and reserves nothing.
    if buf.len() > 5 && buf[5] & FLAG_TRAILER != 0 {
        verify_trailer(buf)?;
    }
    let mut r = Reader::new(buf);
    let Preamble {
        // Read at a fixed offset above, before the preamble was parsed.
        flags: _,
        n_events: n,
        unit_exp,
        ts_base,
        // The block's own time bounds are for readers that stop at the header;
        // a full decode reads every timestamp anyway.
        ts_min: _,
        ts_max: _,
        obs_unit_exp,
        severities: sev_table,
        rank_to_id,
        groups,
        columns,
    } = read_preamble(&mut r)?;

    let projection = Projection::for_filter(filter);
    let raw = decompress_columns(&mut r, &columns, projection, dicts, &mut stats)?;
    stats.columns = columns.len() as u32;
    stats.events = n as u64;
    let t_columns = std::time::Instant::now();

    let cols = Columns {
        raw: &raw,
        projection,
    };
    if filter.counts_every_row() {
        let block = count_every_row(cols, n, ts_base, unit_exp, &groups)?;
        stats.columns_ns = t_columns.elapsed().as_nanos() as u64;
        return Ok((block, stats));
    }
    let sdict = read_dictionary(cols, global)?;
    // Packed once per block so a dictionary-backed column points into
    // contiguous bytes instead of chasing a `String` pointer per row: O(distinct), not O(rows).
    let packed_sdict = crate::column::PackedStrs::new(&sdict);

    let streams = Streams::read(
        cols,
        n,
        ts_base,
        unit_exp,
        obs_unit_exp,
        &sev_table,
        &groups,
        &sdict,
        filter,
    )?;

    // A resource filter covering every resource in this block can't reject
    // any row, so it's dropped here instead of paying a per-row lookup for a
    // verdict that's always the same.
    let filter = &RowFilter {
        resources: filter
            .resources
            .filter(|_| !filter.holds_every_resource(streams.resources.len())),
        ..*filter
    };

    let (g_irreg, g_split) = read_group_irregularity(cols, &groups)?;
    let gcols = GroupColumns::new(&raw, &sdict, &packed_sdict, g_split, projection);

    // Map (gkind, rank) -> group index, mirroring the encoder's assignment.
    let mut gmap: HashMap<(u8, u32), usize> = HashMap::new();
    for (i, g) in groups.iter().enumerate() {
        gmap.insert((g.gkind, g.rank), i);
    }

    let cur = Cursors::new(groups.len());

    stats.columns_ns = t_columns.elapsed().as_nanos() as u64;
    let t_materialise = std::time::Instant::now();

    let mut walk = Walk::new(n, filter, gcols, cur, rank_to_id.len());
    let Walks {
        window,
        page_size,
        mut judging,
        mut plan,
    } = plan_walks(filter, &streams.times, streams.times_sorted);
    // What the judging walk learned: a bit per stored row that passed.
    let mut passed = Bitmask::default();
    let decoded = Decoded {
        s: &streams,
        groups: &groups,
        rank_to_id: &rank_to_id,
        gmap: &gmap,
        g_irreg: &g_irreg,
        templates,
        stacks,
        keys,
        filter,
    };

    loop {
        walk.pass(&decoded, n, &plan, judging, &passed)?;
        let Some(page) = page_size.filter(|_| judging) else {
            break;
        };
        judging = false;
        passed = std::mem::replace(&mut walk.counted, Bitmask::new(n));
        plan = Plan::chosen(
            &passed,
            &streams.repeats,
            &streams.times,
            window,
            page,
            filter.materialise_last,
        );
        walk.cur.reset();
    }

    charge_phases(&mut stats, t_materialise, &walk);
    walk.drop_anchors();
    Ok((
        DecodedBlock {
            events: walk.events,
            origins: walk.origins,
            resources: streams.resources,
            scopes: streams.scopes,
            contexts: streams.ctx_table,
            matched_unmaterialised: walk.matched_unmaterialised,
            counted: walk.counted,
            times: streams.times,
            times_sorted: streams.times_sorted,
        },
        stats,
    ))
}
