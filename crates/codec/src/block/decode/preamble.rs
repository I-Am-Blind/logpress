//! The plaintext walk over the header and column directory that every
//! reader starts with, and the trailer check that ends one.

use super::*;

#[derive(Debug)]
pub(in crate::block) struct GroupInfo {
    pub(in crate::block) gkind: u8,
    pub(in crate::block) rank: u32,
    pub(in crate::block) n_rows: usize,
    pub(in crate::block) n_vars: usize,
    pub(in crate::block) sig: Vec<u32>,
}

/// One column, as the block directory describes it.
pub(in crate::block) struct Column {
    pub(in crate::block) role: u8,
    pub(in crate::block) group: u32,
    pub(in crate::block) index: u32,
    /// First byte of the uncompressed column: for a typed column, the
    /// encoding it chose. Descriptive only: the body carries its own tag,
    /// which is what every decoder reads. A wrong value here misreports the
    /// block's composition but can't corrupt a decode.
    pub(in crate::block) vtype: u8,
    pub(in crate::block) codec: u8,
    pub(in crate::block) zid: u32,
    pub(in crate::block) raw_len: usize,
    pub(in crate::block) stored_len: usize,
}

/// Everything a block states about itself before its payload starts.
///
/// Three readers need this walk: [`decode_header`], [`decode_refs`] and
/// [`decode_block_filtered`]. This is the part of the format most easily
/// got subtly wrong, so they share one implementation instead of three
/// that could disagree about where the payload begins.
pub(in crate::block) struct Preamble {
    /// Header flags, already checked for bits this version does not define.
    pub(in crate::block) flags: u8,
    pub(in crate::block) n_events: usize,
    /// Power of ten the stored timestamps were divided by.
    pub(in crate::block) unit_exp: u8,
    /// As stored, still divided by `unit_exp`.
    pub(in crate::block) ts_base: u64,
    /// The block's own time range, as stored: still divided by `unit_exp`.
    pub(in crate::block) ts_min: u64,
    pub(in crate::block) ts_max: u64,
    /// Power of ten the observed-time column was divided by. Its own, because
    /// a store can have whole-millisecond durations under a nanosecond clock.
    pub(in crate::block) obs_unit_exp: u8,
    pub(in crate::block) severities: Vec<i32>,
    pub(in crate::block) rank_to_id: Vec<u32>,
    pub(in crate::block) groups: Vec<GroupInfo>,
    /// The directory names every column the payload holds. A role that is
    /// absent is absent because the encoder omits empty columns, which is what
    /// makes "this block has no trace ids" an exact negative.
    pub(in crate::block) columns: Vec<Column>,
}

/// Reserve for `n` elements, but never for more than the payload could hold.
///
/// Every one of these counts is a `usize_varint` read straight out of a
/// block, and every element it counts costs at least one byte on the wire.
/// So a count larger than the bytes remaining can't be honest, and
/// reserving for it anyway hands an allocation size to whoever wrote the
/// block: a length claiming 2^40 asks for a terabyte before the loop reads
/// its first element.
///
/// A capacity bound, not a validity check: an oversized count still fails,
/// in the loop, with the `Corrupt` error the reader already produces when
/// it runs out of bytes. The vector just grows into a real block instead of
/// pre-reserving for a fictional one. `SECURITY.md` puts this class in
/// scope. A ceiling derived from what's left to read is tighter than a
/// constant and needs no tuning.
pub(super) fn reserve<T>(n: usize, remaining: usize) -> Vec<T> {
    Vec::with_capacity(n.min(remaining))
}

/// Read the preamble, leaving `r` on the first byte of the payload.
pub(in crate::block) fn read_preamble(r: &mut Reader) -> Result<Preamble> {
    let magic: [u8; 4] = r.array()?;
    if magic != BLOCK_MAGIC {
        return Err(CodecError::BadMagic(magic));
    }
    let version = r.u8()?;
    if version != FORMAT_VERSION {
        return Err(CodecError::UnsupportedVersion {
            found: version,
            supported: FORMAT_VERSION,
        });
    }
    let flags = r.u8()?;
    if flags & FLAG_RESERVED != 0 {
        return Err(CodecError::Corrupt(format!(
            "block flags {flags:#04x} set a bit this version does not define"
        )));
    }
    let n_events = r.usize_varint()?;
    let unit_exp = r.u8()?;
    if unit_exp > 9 {
        return Err(CodecError::Corrupt(format!(
            "bad ts unit exponent {unit_exp}"
        )));
    }
    let ts_base = r.uvarint()?;
    // Written as distances from the base, which is inside the range, so both
    // are small however far from the epoch the block sits.
    let ts_min = ts_base
        .checked_sub(r.uvarint()?)
        .ok_or_else(|| CodecError::Corrupt("block minimum is above its base".into()))?;
    let ts_max = ts_base
        .checked_add(r.uvarint()?)
        .ok_or_else(|| CodecError::Corrupt("block maximum overflows".into()))?;
    let obs_unit_exp = r.u8()?;
    if obs_unit_exp > 9 {
        return Err(CodecError::Corrupt(format!(
            "bad observed-time unit exponent {obs_unit_exp}"
        )));
    }
    let n_sev = r.usize_varint()?;
    let mut severities = reserve(n_sev, r.remaining());
    for _ in 0..n_sev {
        severities.push(r.svarint()? as i32);
    }
    let n_tpl = r.usize_varint()?;
    let mut rank_to_id = reserve(n_tpl, r.remaining());
    for _ in 0..n_tpl {
        rank_to_id.push(r.uvarint()? as u32);
    }
    let n_groups = r.usize_varint()?;
    let mut groups = reserve(n_groups, r.remaining());
    // Every group's row count is a live-event count bounded against
    // `n_events` before use. `decode_block_filtered` later tightens this to
    // equality against `n_live` (§4.3); `decode_header` and
    // `block_may_contain`, which never get that far, rely on this bound instead.
    //
    // Folded with `checked_add` because `decode_header` sums these counts
    // without decompressing the block, so an unchecked overflow near
    // `usize::MAX` would panic under `overflow-checks` or wrap to a wrong
    // row count in release, with nothing else to catch it.
    let mut total_rows = 0usize;
    for _ in 0..n_groups {
        let gkind = r.u8()?;
        let rank = if gkind == GK_TEMPLATE {
            r.uvarint()? as u32
        } else {
            0
        };
        let n_rows = r.usize_varint()?;
        let n_vars = if gkind == GK_TEMPLATE {
            r.usize_varint()?
        } else {
            0
        };
        total_rows = total_rows
            .checked_add(n_rows)
            .filter(|t| *t <= n_events)
            .ok_or_else(|| {
                CodecError::Corrupt(format!(
                    "group row counts already sum past the {n_events} events the block declares"
                ))
            })?;
        let n_sig = r.usize_varint()?;
        let mut sig = reserve(n_sig, r.remaining());
        for _ in 0..n_sig {
            sig.push(r.uvarint()? as u32);
        }
        groups.push(GroupInfo {
            gkind,
            rank,
            n_rows,
            n_vars,
            sig,
        });
    }

    let n_cols = r.usize_varint()?;
    let mut columns = reserve(n_cols, r.remaining());
    for _ in 0..n_cols {
        columns.push(Column {
            role: r.u8()?,
            group: r.uvarint()? as u32,
            index: r.uvarint()? as u32,
            vtype: r.u8()?,
            codec: r.u8()?,
            zid: r.uvarint()? as u32,
            raw_len: r.usize_varint()?,
            stored_len: r.usize_varint()?,
        });
    }

    // `n_vars` is the number of `ROLE_VAR` columns the group carries (§4.3),
    // and `seal` writes one directory entry per column with none omitted,
    // so a group can't declare more variables than the block has columns.
    // Checked here, not at the use site in `GroupColumns::decode`, because
    // there's no reader left there to bound it: a forged `n_vars` would ask
    // for a vector of that many decoded string columns before looking at one.
    //
    // Loose by design: the tight bound is "columns of this role and group",
    // which would have to be counted per group. This is one comparison,
    // still six orders of magnitude away from a claim.
    for g in &groups {
        if g.n_vars > columns.len() {
            return Err(CodecError::Corrupt(format!(
                "a group declares {} variables, but the block has {} columns in all",
                g.n_vars,
                columns.len()
            )));
        }
    }

    Ok(Preamble {
        flags,
        n_events,
        unit_exp,
        ts_base,
        ts_min,
        ts_max,
        obs_unit_exp,
        severities,
        rank_to_id,
        groups,
        columns,
    })
}

/// Check a block against the integrity trailer its flags say it carries.
///
/// Eight bytes a block, about 0.002% of a full one.
pub(super) fn verify_trailer(buf: &[u8]) -> Result<()> {
    let (body, stated) = buf
        .split_last_chunk::<TRAILER_BYTES>()
        .ok_or_else(|| CodecError::Corrupt("block is too short to hold its trailer".into()))?;
    let stated = u64::from_le_bytes(*stated);
    let found = fnv1a64(body);
    if found != stated {
        return Err(CodecError::Corrupt(format!(
            "block checksum is {found:#018x}, the trailer states {stated:#018x}: \
             the block has been truncated or corrupted since it was written"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The guard on the five peer-supplied lengths, tested directly, not
    /// end-to-end: a corrupted block claiming 2^40 elements doesn't abort on
    /// macOS (the allocator hands back a virtual reservation and the process
    /// carries on), so an integration test asserting "decode didn't kill us"
    /// would pass even with the bound removed, visible only as a slowdown.
    ///
    /// It does bite on a Linux host with strict overcommit or a memory
    /// cgroup, which is where the collector runs. So assert the property
    /// itself: capacity never exceeds what's left to read the elements from.
    #[test]
    fn a_length_never_reserves_past_the_bytes_left_to_read_it_from() {
        // Every element costs at least one byte on the wire, so `remaining` is
        // a true upper bound on an honest count.
        let v: Vec<u32> = reserve(1 << 40, 64);
        assert!(v.capacity() <= 64, "reserved {} for 64 bytes", v.capacity());

        // An honest count is unaffected: this is a ceiling, not a clamp on legitimate blocks.
        let v: Vec<u32> = reserve(8, 4096);
        assert!(v.capacity() >= 8);

        // And the degenerate end: nothing left to read means nothing to size for.
        let v: Vec<u32> = reserve(usize::MAX, 0);
        assert_eq!(v.capacity(), 0);
    }
}
