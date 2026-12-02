//! Whether splitting a window into ranges beats scanning it whole.

use super::*;

/// What one block the split has to read costs, counted in blocks the scan
/// would have read instead.
///
/// The walk decodes on one thread while the scan decodes on
/// [`logpress_config::Query::effective_threads`], so a block read here costs
/// what several would on the scan's path.
pub(super) const SCANNED_BLOCKS_PER_WALKED_BLOCK: u64 = 5;

/// What the scan pays before its second block, in units of its own later
/// blocks: opening the store, restoring the templates and global dictionary
/// index, and decoding the first block alone while the batch size climbs to
/// the thread count.
///
/// The split pays none of this, so even a two-block window can be worth
/// splitting.
pub(super) const SCAN_FIXED_COST_IN_BLOCKS: u64 = 8;

/// Whether answering the whole minutes from the counters and the partial
/// ones from rows is cheaper than simply scanning the window.
///
/// Not always: a block can hold many hours of events, so reading the two
/// edge minutes can mean decoding the largest blocks there are, while a
/// window that fits inside one block costs the same either way.
///
/// Decided from the block index alone, in block counts (no payload read): a
/// block covering both edges is counted twice, which errs toward the scan.
/// The formula is `N + 8 > 5 * walk`, where `N` is blocks in the window and
/// `walk` is blocks this path still reads, matching
/// `SCAN_FIXED_COST_IN_BLOCKS` and `SCANNED_BLOCKS_PER_WALKED_BLOCK`.
///
/// The page itself counts as a walked block: when the counters answer,
/// `page_only` stops the scan after decoding one block alone, paying for
/// every id table on its own rather than sharing them with the rest of a
/// scan.
pub(super) fn split_beats_the_scan(opts: &QueryOpts, cut: &CounterCut) -> bool {
    // No edge left in the cut: both ends land on a minute, or the whole
    // window is answered already, so there is no walk to pay for.
    if cut.split.edges().next().is_none() {
        return true;
    }
    // The page this path still owes: one block decoded alone. `--limit 0`
    // owes none.
    let walked = u64::from(opts.limit > 0) + cut.edge_blocks;
    cut.window_blocks + SCAN_FIXED_COST_IN_BLOCKS > SCANNED_BLOCKS_PER_WALKED_BLOCK * walked
}

/// How many of this block's matching rows the page a cursor came from
/// already showed. Zero for every block but the one the cursor names.
///
/// Called from two places that must agree: the scan skips these rows by
/// ordinal (`at.ordinal < resumed`), and `DecodeInputs::decode` widens the
/// block's materialise cap by the same number so they exist to be skipped.
/// A disagreement would return a page short with no signal why.
pub(super) fn resumed_rows(after: Option<Position>, day: u32, block: i64) -> u64 {
    after
        .filter(|c| c.day == day && c.block == block)
        .map_or(0, |c| c.ordinal + 1)
}
