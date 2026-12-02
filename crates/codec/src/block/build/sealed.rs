//! What a seal hands back, and the single pass that counts what is in it.

use super::*;

/// Where the bytes went, per column.
///
/// Produced at seal time by [`BlockBuilder::seal`]. Because the directory
/// carries the value type, it can also be read back out of a written block
/// by [`crate::block::decode_header`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColumnStat {
    pub role: u8,
    pub group: u32,
    pub index: u32,
    /// First byte of the uncompressed column. Only a value type when
    /// [`crate::column::role_is_typed`] says so; otherwise just data, with no
    /// in-band way to tell the two apart. `u8::MAX` for an empty column,
    /// which has no first byte. Read through [`ColumnStat::encoding`], not
    /// directly.
    pub vtype: u8,
    pub raw_len: usize,
    pub stored_len: usize,
}

impl ColumnStat {
    /// The encoding this column chose, or `None` where its role chooses none.
    ///
    /// The only correct way to name a column's representation: it consults
    /// [`crate::column::role_is_typed`] first, so an untyped role's first data
    /// byte cannot be reported as an encoding it never chose.
    pub fn encoding(&self) -> Option<&'static str> {
        crate::column::role_is_typed(self.role).then(|| crate::column::vtype_name(self.vtype))
    }
}

/// One entry of a block's resource table, with the rows that cite it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceRows {
    /// The interned resource submessage, exactly as the block stores it.
    /// Handed over, not interpreted: what a resource means is the storage
    /// layer's business, and the codec does not know.
    pub resource: Vec<u8>,
    /// Rows citing it, repeats included.
    pub rows: u64,
}

/// What a block holds, counted per template, severity and resource, with
/// every REPEAT row attributed to the row it repeats.
///
/// A repeat stores only a bit and a timestamp, so its template, severity and
/// resource are by construction those of the last non-repeat row.
///
/// A different quantity from the header's, not a correction to it:
/// [`crate::block::BlockHeader::template_counts`] is the group row count the
/// decoder sizes columns from, and must stay live-only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlockCounts {
    /// Global template id to rows citing it, ascending by id.
    pub templates: Vec<(u32, u64)>,
    /// Rows whose body was not templated: overflow lines and opaque bodies.
    /// `templates` summed plus this is the block's event count exactly.
    pub untemplated: u64,
    /// Severity number to rows carrying it, ascending by number.
    pub severities: Vec<(i32, u64)>,
    /// The block's resource table, in table order.
    pub resources: Vec<ResourceRows>,
}

impl BlockCounts {
    /// Rows accounted for, which is the block's event count.
    pub fn rows(&self) -> u64 {
        self.templates.iter().map(|(_, n)| n).sum::<u64>() + self.untemplated
    }

    /// The highest severity any row carries, or zero for a block with none.
    pub fn max_severity(&self) -> i32 {
        self.severities.last().map(|(s, _)| *s).unwrap_or(0)
    }
}

/// The sealed result, ready for the storage layer.
#[derive(Debug)]
pub struct SealedBlock {
    pub payload: Vec<u8>,
    pub n_events: u64,
    pub ts_min: u64,
    pub ts_max: u64,
    /// Uncompressed size of the events, summed from [`Event::raw_byte_len`],
    /// which defines it.
    pub raw_bytes: u64,
    pub template_bloom: Bloom,
    pub traceid_bloom: Bloom,
    /// Every byte pair any line in this block renders to. Stored in the block
    /// index, so a `--contains` needle is ruled out before the payload is
    /// read. See [`BigramMap`].
    pub bigrams: BigramMap,
    /// Every UUID and hex run any line in this block renders to, as a bloom
    /// filter. Stored in the block index beside [`SealedBlock::bigrams`]. See
    /// [`crate::token`].
    pub tokens: TokenFilter,
    /// The n-gram filter of this block's lines, when
    /// [`BlockConfig::ngram_filter`] asks for one. See [`crate::ngram`].
    pub ngrams: Option<NgramFilter>,
    pub services: Vec<String>,
    /// Frame blocks referenced by this block, for the side table.
    pub stacks: Vec<(u64, String)>,
    /// Global template ids this block cites, in rank order. Written into the
    /// header as the rank table; surfaced here so a caller can name them
    /// without re-parsing the payload.
    pub template_ids: Vec<u32>,
    /// Global-dictionary ids the block dictionary resolved against. Needed by
    /// anything shipping this block to another store, since the ids are
    /// meaningless there until the strings travel with them.
    pub global_refs: Vec<u32>,
    /// Exact per-template, per-severity and per-resource row counts, repeats
    /// included. See [`BlockCounts`].
    pub counts: BlockCounts,
    /// Rows per minute bucket, resource-table index and severity, ascending.
    /// Whole minutes since the unix epoch.
    ///
    /// Counted in the same pass as [`SealedBlock::counts`] and on the same
    /// terms, so a REPEAT is counted under its own timestamp and under the
    /// resource and severity of the row it repeats. Summed, it is the block's
    /// event count exactly.
    pub minutes: Vec<((u32, u32, i32), u64)>,
    /// Per-column byte accounting.
    pub columns: Vec<ColumnStat>,
    /// Bytes of header, column directory and integrity trailer: everything a
    /// block costs that is not a column, i.e. per-block fixed overhead.
    pub header_bytes: usize,
    /// `(role, uncompressed bytes)` per column, only when
    /// [`BlockConfig::keep_uncompressed`] is set.
    pub uncompressed: Vec<(u8, Vec<u8>)>,
}

const NANOS_PER_MINUTE: u64 = 60_000_000_000;

/// The shape of [`SealedBlock::minutes`].
pub(super) type MinuteCounts = Vec<((u32, u32, i32), u64)>;

/// Count every buffered row against the identity it carries, expanding REPEAT.
///
/// One pass over a vector `seal` is already walking, producing both the
/// [`BlockCounts`] and the minute buckets [`SealedBlock::minutes`] carries. A
/// repeat carries its predecessor's identity by construction, so carrying the
/// last live row along is all the attribution takes; see [`BlockCounts`] for
/// why counting only the live rows is wrong.
pub(super) fn count_rows(
    events: &[Pending],
    resources: Vec<Vec<u8>>,
) -> (BlockCounts, MinuteCounts) {
    let mut templates: FxHashMap<u32, u64> = FxHashMap::default();
    let mut severities: FxHashMap<i32, u64> = FxHashMap::default();
    let mut minutes: FxHashMap<(u32, u32, i32), u64> = FxHashMap::default();
    let mut res_rows = vec![0u64; resources.len()];
    let mut untemplated = 0u64;
    let mut live: Option<&Pending> = None;

    for e in events {
        // `push` and `push_templated` both need a predecessor before they can
        // emit a repeat, so the first row is never one and this never skips.
        let Some(row) = (if e.repeat { live } else { Some(e) }) else {
            continue;
        };
        if row.is_templated() {
            *templates.entry(row.tpl).or_default() += 1;
        } else {
            untemplated += 1;
        }
        *severities.entry(row.sev).or_default() += 1;
        // The bucket comes from `e`, the identity from `row`: a repeat
        // carries its own timestamp but its predecessor's resource and severity.
        let bucket = (e.ts / NANOS_PER_MINUTE).min(u32::MAX as u64) as u32;
        *minutes.entry((bucket, row.res, row.sev)).or_default() += 1;
        // A row citing an index the resource table doesn't hold is left
        // uncounted, not given an invented entry: such a block doesn't decode either.
        if let Some(n) = res_rows.get_mut(row.res as usize) {
            *n += 1;
        }
        if !e.repeat {
            live = Some(e);
        }
    }

    let mut templates: Vec<(u32, u64)> = templates.into_iter().collect();
    templates.sort_unstable();
    let mut severities: Vec<(i32, u64)> = severities.into_iter().collect();
    severities.sort_unstable();
    // Ascending, so a caller upserting them walks its index forward once
    // instead of seeking back into it for every row.
    let mut minutes: MinuteCounts = minutes.into_iter().collect();
    minutes.sort_unstable();
    let counts = BlockCounts {
        templates,
        untemplated,
        severities,
        resources: resources
            .into_iter()
            .zip(res_rows)
            .map(|(resource, rows)| ResourceRows { resource, rows })
            .collect(),
    };
    (counts, minutes)
}
