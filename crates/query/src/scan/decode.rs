//! Decoding a batch of blocks in parallel.

use super::*;

/// Everything a block needs to be decoded, gathered so the thread that decodes
/// it takes one reference instead of six.
pub(super) struct DecodeInputs<'a> {
    pub(super) miner: &'a Miner,
    pub(super) frames: &'a FxHashMap<u64, String>,
    pub(super) keys: &'a KeyDict,
    pub(super) dicts: &'a ZDicts,
    pub(super) strings: &'a FxHashMap<u32, String>,
    pub(super) filter: &'a RowFilter<'a>,
    /// The resources `--service` and `--host` keep, one mask per block of the
    /// batch, or empty when there is no resource filter to push down.
    pub(super) resource_rows: &'a [Bitmask],
    /// The cursor this query resumes from, so the block it names can be given a
    /// wider materialise cap than the rest. `None` for a first page.
    pub(super) after: Option<Position>,
}

impl DecodeInputs<'_> {
    /// Decode block `i` of the batch.
    ///
    /// The index is needed because resource filters differ per block: every
    /// other field of the filter means the same thing in every block.
    pub(super) fn decode(
        &self,
        i: usize,
        row: &logpress_store::BlockRow,
    ) -> Result<(DecodedBlock, DecodeStats)> {
        // Cap includes rows the cursor is about to skip, since `consume`
        // filters by ordinal only after they are built.
        let resumed = resumed_rows(self.after, row.day, row.id) as usize;
        let filter = RowFilter {
            resources: self.resource_rows.get(i),
            materialise_limit: self.filter.materialise_limit.map(|cap| cap + resumed),
            ..*self.filter
        };
        decode_block_filtered(
            &row.payload,
            self.miner,
            self.frames,
            self.keys,
            self.dicts,
            self.strings,
            &filter,
        )
        .with_context(|| format!("decoding block {}", row.id))
    }
}

/// Decodes a batch of blocks, one thread each, folding each with `fold`
/// before it is dropped.
///
/// `fold` runs on the thread that decoded the block: for an aggregate query
/// the fold is the query, so leaving it to the consuming thread would put
/// every row on one core.
///
/// The fan-out is [`logpress_util::parallel::map_indexed`], which inlines
/// the first block rather than spawning, so a `--limit 10` usually spawns
/// nothing at all.
pub(super) fn decode_batch<T: Send>(
    batch: &[logpress_store::BlockRow],
    inputs: &DecodeInputs<'_>,
    fold: impl Fn(usize, DecodedBlock, DecodeStats) -> Result<T> + Sync,
) -> Vec<Result<T>> {
    logpress_util::parallel::map_indexed(batch.len(), |i| {
        let (d, stats) = inputs.decode(i, &batch[i])?;
        fold(i, d, stats)
    })
}
