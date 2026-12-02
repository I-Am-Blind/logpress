//! Where a walk has reached in every stream a row consumes.

use super::*;

/// Where a walk has reached in every stream a row consumes.
///
/// One struct, not eight locals, because a descending page walks the block
/// twice and the second walk has to start where the first one did.
/// Advancing them for a row that isn't built is the easiest thing here to
/// get silently wrong: it doesn't fail, it shifts every row after it onto
/// the wrong data.
pub(super) struct Cursors {
    /// Rows taken from each group, and of those, how many read the group's own
    /// attribute set and how many carry their own.
    pub(super) group: Vec<usize>,
    pub(super) regular: Vec<usize>,
    pub(super) irregular: Vec<usize>,
    pub(super) overflow: usize,
    pub(super) stack: usize,
    pub(super) other: usize,
    /// The live row: a REPEAT stores nothing of its own, so it does not
    /// advance this.
    pub(super) live: usize,
}

impl Cursors {
    pub(super) fn new(groups: usize) -> Self {
        Cursors {
            group: vec![0; groups],
            regular: vec![0; groups],
            irregular: vec![0; groups],
            overflow: 0,
            stack: 0,
            other: 0,
            live: 0,
        }
    }

    pub(super) fn reset(&mut self) {
        self.group.fill(0);
        self.regular.fill(0);
        self.irregular.fill(0);
        self.overflow = 0;
        self.stack = 0;
        self.other = 0;
        self.live = 0;
    }

    /// Advance past a live row that is not built, consuming everything it
    /// would have read.
    pub(super) fn skip(&mut self, kind: u8, group: usize, irregular: bool) {
        if kind == KIND_STACK_TEMPLATE || kind == KIND_STACK_OVERFLOW {
            self.stack += 1;
        }
        if kind == KIND_OVERFLOW || kind == KIND_STACK_OVERFLOW {
            self.overflow += 1;
        }
        if kind == KIND_OTHER {
            self.other += 1;
        }
        if irregular {
            self.irregular[group] += 1;
        } else {
            self.regular[group] += 1;
        }
        self.live += 1;
    }
}

/// Does row `row` of group `gi` carry its own attribute set, not the
/// group's?
///
/// `gi` comes from the `(gkind, rank) -> group index` map, built over
/// `groups` itself, so it's always in range. `row` isn't: it's a
/// free-running counter the walk advances per live event routed to that
/// group, and a block whose kind stream sends a group more events than its
/// header declares walks it off the end of that group's bitmap, where a bare
/// `g_irreg[gi][row]` index would panic.
///
/// The `declared_rows == n_live` check doesn't cover this: it constrains the
/// *sum* of group row counts, not how the kind stream distributes rows
/// between them, so one group can be over-fed while another is starved.
pub(super) fn irregular_row(g_irreg: &[Vec<bool>], gi: usize, row: usize) -> Result<bool> {
    g_irreg
        .get(gi)
        .and_then(|rows| rows.get(row).copied())
        .ok_or_else(|| {
            CodecError::Corrupt(format!(
                "group {gi} declares {} rows and a live event routed to row {row}",
                g_irreg.get(gi).map_or(0, Vec::len)
            ))
        })
}
