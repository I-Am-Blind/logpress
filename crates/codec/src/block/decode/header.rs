//! The three questions answerable without decompressing a byte of payload.

use super::*;

/// What a block says about itself before a single byte is decompressed.
///
/// A block is `header ++ directory ++ payload`, and only the payload is
/// compressed, so all of this is a plaintext varint walk over 0.05-1.9% of
/// the block. It is **exact**, not probabilistic: these are the block's own
/// counts, written at seal time, not a filter that might be wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockHeader {
    /// Rows the block holds, live and repeated.
    pub n_events: usize,
    /// The block's first timestamp, which is not its earliest: events need not
    /// arrive in time order.
    pub ts_base: u64,
    /// The oldest and newest timestamp the block holds.
    ///
    /// Read from the payload, so a block answers for its own time range even
    /// when it has been moved away from the database row that also records it,
    /// and a receiver need not take a sender's word for what it was sent.
    pub ts_min: u64,
    pub ts_max: u64,
    /// Every distinct severity in the block.
    ///
    /// **Exhaustive only if `severity_table_is_complete`.** When a severity
    /// escaped the seven-entry table the encoder writes an escape column, and
    /// this becomes an under-approximation that must not be used to rule a
    /// block out.
    pub severities: Vec<i32>,
    pub severity_table_is_complete: bool,
    /// Global template id to the number of **live** rows citing it: the group
    /// row count the decoder sizes that group's columns from.
    ///
    /// Not the number of rows the block holds for that template: a REPEAT
    /// row stores no template of its own, so a burst of ten thousand
    /// identical lines counts once here, exactly the error-storm case a
    /// rate detector looks for. The repeat-inclusive figure is a different
    /// quantity, [`SealedBlock::counts`].
    ///
    /// [`SealedBlock::counts`]: crate::block::SealedBlock::counts
    pub template_counts: Vec<(u32, usize)>,
    /// Live rows whose body was not templated: overflow lines and opaque
    /// bodies. Live-only for the same reason as `template_counts`.
    pub untemplated_rows: usize,
    /// Attribute key ids the block's groups declare.
    pub attribute_keys: Vec<u32>,
    pub has_trace_ids: bool,
    /// Trained zstd dictionary ids the payload cites. A reader without them
    /// cannot decompress this block.
    pub needs_zdicts: Vec<u32>,
    /// Every column the block holds: its role, its value type and what it cost,
    /// straight out of the directory.
    ///
    /// This is the same accounting [`SealedBlock::columns`] reports at seal
    /// time, recovered from a block already written.
    ///
    /// [`SealedBlock::columns`]: crate::block::SealedBlock::columns
    pub columns: Vec<ColumnStat>,
    /// Bytes of plaintext read to learn all of the above.
    pub header_bytes: usize,
}

/// Check a block against its integrity trailer without decoding it.
///
/// Every reader that goes on to decode a block checks this first, so a
/// caller only needs it to check a block it is *not* decoding: forwarding
/// one on, or sweeping a store for damage. It reads every byte of the
/// block, which is why [`decode_header`] and [`decode_refs`] don't: those
/// exist to answer questions without touching the payload at all.
pub fn verify_block(buf: &[u8]) -> Result<()> {
    let mut r = Reader::new(buf);
    let p = read_preamble(&mut r)?;
    if p.flags & FLAG_TRAILER == 0 {
        return Err(CodecError::Corrupt(
            "block declares no integrity trailer, so there is nothing to check".into(),
        ));
    }
    verify_trailer(buf)
}

/// Read a block's [`BlockHeader`] without decompressing anything.
pub fn decode_header(buf: &[u8]) -> Result<BlockHeader> {
    let mut r = Reader::new(buf);
    let p = read_preamble(&mut r)?;

    let mut template_counts: Vec<(u32, usize)> = Vec::new();
    let mut untemplated_rows = 0usize;
    let mut attribute_keys: Vec<u32> = Vec::new();
    for g in &p.groups {
        attribute_keys.extend_from_slice(&g.sig);
        if g.gkind == GK_TEMPLATE {
            let id = *p.rank_to_id.get(g.rank as usize).ok_or_else(|| {
                CodecError::Corrupt(format!("template rank {} outside table", g.rank))
            })?;
            template_counts.push((id, g.n_rows));
        } else {
            // Can't overflow: `read_preamble` already folds every group's
            // `n_rows` with `checked_add` and refuses a total past `n_events`.
            untemplated_rows += g.n_rows;
        }
    }
    attribute_keys.sort_unstable();
    attribute_keys.dedup();

    let mut has_trace_ids = false;
    let mut severity_escaped = false;
    let mut needs_zdicts = Vec::new();
    let mut columns = Vec::with_capacity(p.columns.len());
    for c in &p.columns {
        if c.role == ROLE_TRACEID {
            has_trace_ids = true;
        }
        if c.role == ROLE_SEV_ESC {
            severity_escaped = true;
        }
        if c.codec == CODEC_ZSTD_DICT {
            needs_zdicts.push(c.zid);
        }
        columns.push(ColumnStat {
            role: c.role,
            group: c.group,
            index: c.index,
            vtype: c.vtype,
            raw_len: c.raw_len,
            stored_len: c.stored_len,
        });
    }
    needs_zdicts.sort_unstable();
    needs_zdicts.dedup();

    // Wrapping, so a corrupt exponent gives a wrong time, not an abort. A
    // block this build wrote can't reach it: the divisor divides every timestamp exactly.
    let mul = 10u64.pow(p.unit_exp as u32);
    Ok(BlockHeader {
        n_events: p.n_events,
        ts_base: p.ts_base.wrapping_mul(mul),
        ts_min: p.ts_min.wrapping_mul(mul),
        ts_max: p.ts_max.wrapping_mul(mul),
        severities: p.severities,
        severity_table_is_complete: !severity_escaped,
        template_counts,
        untemplated_rows,
        attribute_keys,
        has_trace_ids,
        needs_zdicts,
        columns,
        header_bytes: buf.len() - r.remaining(),
    })
}

/// The side-table entries a block cites, read without decoding a single row.
///
/// A block payload is not self-contained: frame blocks live in a stacks
/// table and long recurring strings in a global dictionary, and the block
/// carries only ids. A reader that loads both tables whole pays for the
/// whole store on every query, however little it goes on to read. This says
/// exactly which entries one block needs, so a reader can fetch those and
/// nothing else.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BlockRefs {
    /// Frame-block hashes, for [`StackSource`].
    pub stack_hashes: Vec<u64>,
    /// Global dictionary ids, for [`crate::column::GlobalSource`].
    pub global_ids: Vec<u32>,
    /// The block's resource table, in the order [`DecodedBlock::resources`]
    /// uses, so a row's `resource` index means the same thing in both.
    ///
    /// Not a side-table reference like the other two, but included anyway: a
    /// reader grouping counts by service or host has to turn each block's
    /// local resource indices into ids that mean the same thing across
    /// blocks, before the block is decoded, so the decoding thread can use
    /// them. This walk already reads the directory, so carrying the table
    /// out costs one small column, not a second pass over the payload.
    pub resources: Vec<Vec<u8>>,
}

/// Read a block's [`BlockRefs`].
pub fn decode_refs(buf: &[u8], dicts: &ZDicts) -> Result<BlockRefs> {
    let mut r = Reader::new(buf);
    let p = read_preamble(&mut r)?;

    let mut refs = BlockRefs::default();
    for c in &p.columns {
        let data = r.take(c.stored_len)?;
        // Every other column stays compressed and unread: this walk exists
        // to touch as little of the payload as possible.
        //
        // The resource table is addressed the same way `decode_block_filtered`
        // addresses it (group and index included), so the two can't disagree about what resource 0 is.
        let restbl = c.role == ROLE_RESTBL && c.group == 0 && c.index == 0;
        if c.role != ROLE_STACKHASH && c.role != ROLE_DICT && !restbl {
            continue;
        }
        let bytes = decompress_column(data, c.role, c.codec, c.zid, c.raw_len, dicts)?;
        if restbl {
            refs.resources = decode_blobs(&bytes)?;
        } else if c.role == ROLE_STACKHASH {
            // Checked, not assumed to be whole hashes: a short tail would
            // silently hide a hash the block needs, and decode would then
            // fail with a missing frame block, not the corruption that caused it.
            if bytes.len() % 8 != 0 {
                return Err(CodecError::Corrupt(format!(
                    "stack hash column is {} bytes, not a whole number of hashes",
                    bytes.len()
                )));
            }
            // `as_chunks`, not `chunks_exact`: it yields `&[u8; 8]` directly,
            // with no fallible conversion. The length check above already refused a partial hash.
            let (hashes, _) = bytes.as_chunks::<8>();
            for h in hashes {
                refs.stack_hashes.push(u64::from_le_bytes(*h));
            }
        } else {
            let mut rr = Reader::new(&bytes);
            let n = rr.usize_varint()?;
            for _ in 0..n {
                // Zero means the entry is stored inline and cites nothing.
                // Every other value is the global id plus one.
                let v = rr.usize_varint()?;
                if let Some(id) = v.checked_sub(1) {
                    refs.global_ids.push(u32::try_from(id).map_err(|_| {
                        CodecError::Corrupt(format!("global dict id {id} out of range"))
                    })?);
                }
            }
        }
    }
    refs.stack_hashes.sort_unstable();
    refs.stack_hashes.dedup();
    refs.global_ids.sort_unstable();
    refs.global_ids.dedup();
    Ok(refs)
}
