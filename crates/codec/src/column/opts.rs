//! The knobs that change which representation a column gets.
//!
//! Every one defaults off.

/// Column-encoder tuning: which representation a column gets, never how one
/// is written.
///
/// Plain data, resolved once by the caller and passed down instead of read
/// from the environment inside the encoder: `choose_candidate` runs once per
/// column, so an uncached `getenv` there is a syscall on the ingest hot path,
/// and a caller sweeping several zstd levels within one process needs
/// `measure_level` to follow whichever level is currently being measured
/// instead of a value fixed by the first call.
///
/// Not part of the block format: two writers with different settings produce
/// different bytes, and either one's blocks decode anywhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncodeOpts {
    /// Below this candidate size, candidates are compared by uncompressed
    /// size only; at or above it, the finalists are actually compressed
    /// before one is chosen. `usize::MAX` (the default) disables real
    /// compression entirely.
    ///
    /// The block dictionary is shared across columns, so a choice that is
    /// locally optimal here can still make a later column's choice worse.
    pub measure_above_bytes: usize,

    /// How many candidates get compressed before choosing. `usize::MAX`, the
    /// default, means all of them.
    ///
    /// Limiting this to the smallest few defeats the purpose: uncompressed size
    /// is a biased predictor, so the real winner can rank low on it.
    pub measure_top_k: usize,

    /// Price the dictionary candidate's new entries at compressed size
    /// instead of raw size.
    ///
    /// Off by default: more accurate in isolation, but it feeds the same
    /// shared-dictionary cascade as `measure_above_bytes`, so it helps some
    /// corpora and hurts others.
    pub dict_cost_compressed: bool,

    /// Freeze dictionary membership after the block-wide pre-intern pass, so
    /// no column can add entries while being encoded.
    ///
    /// Off by default: freezing stops a column's choice from changing what a
    /// later column sees, but a column that needed a string the pre-intern
    /// pass rejected falls back to front coding and frame-of-reference
    /// instead, at far higher cost. `worth_interning`'s `len/2 - 3` estimate
    /// is pessimistic, so that rejection does happen; freeze only once that
    /// estimate stops costing columns strings they need.
    pub freeze_dict: bool,

    /// Level used only for comparing candidates, and for pricing dictionary
    /// entries when `dict_cost_compressed` is on.
    ///
    /// Must match the level the block is actually written at, or the
    /// resulting order won't hold on disk. Only
    /// [`crate::block::BlockConfig::encode_opts`] should set it, from the
    /// block's own `zstd_level`.
    pub measure_level: i32,
}

impl Default for EncodeOpts {
    fn default() -> Self {
        EncodeOpts {
            measure_above_bytes: usize::MAX,
            measure_top_k: usize::MAX,
            dict_cost_compressed: false,
            freeze_dict: false,
            measure_level: crate::block::DEFAULT_ZSTD_LEVEL,
        }
    }
}
