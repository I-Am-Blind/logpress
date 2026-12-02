//! Policy for writing a block: how many events, what zstd level, and the
//! selector knobs a seal is measured with.
//!
//! Policy and not format. A block written with a different `max_events` or
//! `zstd_level` is still a valid block that any reader accepts.

use super::*;

/// Events per block by default.
///
/// Longer columns amortise the block dictionary and give zstd more context,
/// and fewer seals means less fixed per-block overhead. The cost is coarser
/// query pruning and ~50 MB held per open block.
pub const DEFAULT_BLOCK_EVENTS: usize = 262_144;

/// zstd level blocks are written at by default.
///
/// Past level 7, compression time grows much faster than the ratio.
pub const DEFAULT_ZSTD_LEVEL: i32 = 7;

#[derive(Clone, Copy, Debug)]
pub struct BlockConfig {
    pub max_events: usize,
    pub zstd_level: i32,
    /// Return each column's uncompressed bytes alongside the sealed block, so a
    /// caller can train a zstd dictionary from real column data. Costs a full
    /// extra copy of the block, so it is off unless training is in progress.
    pub keep_uncompressed: bool,
    /// Threads [`BlockBuilder::seal`] compresses columns on. 1 is sequential,
    /// and is the default because the codec has no opinion about how much of
    /// the machine its caller may take.
    ///
    /// It cannot move a byte. Which encoding each column gets is decided before
    /// any thread starts, and compressing the chosen bytes is a pure function
    /// of them; see `compress_columns`.
    pub seal_threads: usize,
    /// Experimental column-selector knobs, all off by default; each field on
    /// [`EncodeOpts`] says why.
    ///
    /// `EncodeOpts::measure_level` is ignored here: [`BlockConfig::encode_opts`]
    /// always sets it from `zstd_level`, so candidates are always compared at
    /// the level the block is actually written at.
    pub encode: EncodeOpts,
    /// Build an n-gram filter for each block. See [`crate::ngram`].
    pub ngram_filter: bool,
    /// Put IP addresses in each block's token filter, beside its UUIDs and
    /// hex runs.
    pub ip_tokens: bool,
}

impl Default for BlockConfig {
    fn default() -> Self {
        BlockConfig {
            max_events: DEFAULT_BLOCK_EVENTS,
            zstd_level: DEFAULT_ZSTD_LEVEL,
            keep_uncompressed: false,
            seal_threads: 1,
            encode: EncodeOpts::default(),
            ngram_filter: false,
            ip_tokens: false,
        }
    }
}

impl BlockConfig {
    /// Encoder options for this block, with the candidate-measurement level
    /// pinned to the level the block will actually be written at.
    pub fn encode_opts(&self) -> EncodeOpts {
        EncodeOpts {
            measure_level: self.zstd_level,
            ..self.encode
        }
    }
}
