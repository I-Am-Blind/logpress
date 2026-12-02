//! The per-group variable and attribute columns, decoded on first use.

use super::*;

/// The per-group columns that only a *built* row reads, decoded on first use.
///
/// A histogram query builds a page and counts the rest, so most groups in
/// the blocks it reads are never built from at all. The variable columns are
/// where that matters: `decode_str_column` allocates a `String` per row per
/// wildcard, thrown away for a group nothing is built from.
///
/// The irregularity bitmap is not in here: every row of a group advances one
/// of the two attribute cursors, built or not, so it's read either way.
///
/// Consequence: a corrupt column in a group nothing is built from goes
/// unreported, since a group not decoded is a group not validated.
/// [`decode_block`] passes no filter and builds every row, so a full decode
/// still reads every column.
pub(super) struct GroupColumns<'a> {
    pub(super) raw: &'a HashMap<(u8, u32, u32), Vec<u8>>,
    pub(super) dict: &'a [String],
    /// The same dictionary, packed. See `StrColumn`.
    pub(super) packed: &'a crate::column::PackedStrs,
    /// Rows carrying the group's own attribute set, and rows carrying their
    /// own, per group. The two attribute columns are sized from them.
    pub(super) split: Vec<(usize, usize)>,
    pub(super) vars: Vec<Vec<crate::column::StrColumn<'a>>>,
    pub(super) attrs: Vec<Vec<Vec<AttrValue>>>,
    pub(super) exceptions: Vec<Vec<Vec<(u32, AttrValue)>>>,
    pub(super) decoded: Vec<bool>,
    /// Carried so `column` can make the same assertion the block-level
    /// accessor does; see [`Projection`].
    pub(super) projection: Projection,
    /// Time spent actually decoding groups, accumulated inside [`Self::decode`]
    /// past its memo check.
    pub(super) vars_ns: u64,
}

impl<'a> GroupColumns<'a> {
    pub(super) fn new(
        raw: &'a HashMap<(u8, u32, u32), Vec<u8>>,
        dict: &'a [String],
        packed: &'a crate::column::PackedStrs,
        split: Vec<(usize, usize)>,
        projection: Projection,
    ) -> Self {
        let n = split.len();
        GroupColumns {
            raw,
            dict,
            packed,
            split,
            projection,
            vars: vec![Vec::new(); n],
            attrs: vec![Vec::new(); n],
            exceptions: vec![Vec::new(); n],
            decoded: vec![false; n],
            vars_ns: 0,
        }
    }

    pub(super) fn column(&self, role: u8, group: usize, index: usize) -> &'a [u8] {
        // The same guard the block-level accessor carries: these are exactly
        // the roles the projection drops, so reaching here means the
        // projection is wrong and every value would decode empty.
        debug_assert!(
            self.projection.holds(role),
            "role {role} was skipped by the projection and then read from a \
             group: a walk that declared it renders no row is rendering one"
        );
        self.raw
            .get(&(role, group as u32, index as u32))
            .map(|v| v.as_slice())
            .unwrap_or_default()
    }

    /// Decode group `gi`, unless it has been decoded already. Times itself,
    /// past the memo check.
    ///
    /// Timed here, not at each of the four call sites: two of those run on
    /// every built row, where after the group's first row this is just a
    /// bool check, so timing there would measure the check itself, not the
    /// decode work `vars_ns` is meant to report.
    pub(super) fn decode(&mut self, gi: usize, g: &GroupInfo) -> Result<()> {
        if self.decoded[gi] {
            return Ok(());
        }
        let t_vars = std::time::Instant::now();
        let (n_regular, n_irregular) = self.split[gi];
        let mut vars = Vec::with_capacity(g.n_vars);
        for v in 0..g.n_vars {
            vars.push(crate::column::decode_str_column_packed(
                self.column(ROLE_VAR, gi, v),
                g.n_rows,
                self.dict,
                self.packed,
            )?);
        }
        let mut attrs = Vec::with_capacity(g.sig.len());
        for j in 0..g.sig.len() {
            attrs.push(decode_attr_column(
                self.column(ROLE_ATTR, gi, j),
                n_regular,
                self.dict,
            )?);
        }
        let mut exceptions = Vec::new();
        let bytes = self.column(ROLE_ATTREXC, gi, 0);
        if !bytes.is_empty() {
            let mut r = Reader::new(bytes);
            for _ in 0..n_irregular {
                let cnt = r.usize_varint()?;
                // A key varint and a tag byte at the very least, so a count
                // past the bytes left can't be honest: the same derived ceiling `reserve` uses in the preamble.
                let mut pairs = reserve(cnt, r.remaining());
                for _ in 0..cnt {
                    let k = r.uvarint()? as u32;
                    pairs.push((k, read_tagged_attr(&mut r)?));
                }
                exceptions.push(pairs);
            }
        }
        self.vars[gi] = vars;
        self.attrs[gi] = attrs;
        self.exceptions[gi] = exceptions;
        self.decoded[gi] = true;
        self.vars_ns += t_vars.elapsed().as_nanos() as u64;
        Ok(())
    }
}
