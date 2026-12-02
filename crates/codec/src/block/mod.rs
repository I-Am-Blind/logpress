//! Block assembly: the columnar, self-describing storage unit.
//!
//! A block buffers events, transposes them into columns grouped by template,
//! and compresses each column independently. Every constant here is normative;
//! see SPEC.md.
//!
//! Streams are either *per event* or *per live event*, where "live" means not
//! elided by REPEAT. `TS`, `REPEAT` and `OBS` are per event because a repeat
//! still carries its own timestamps; everything else is per live event,
//! because a repeat reconstructs from its predecessor.
//!
//! Split by role, not file size: `format.rs` holds the wire constants,
//! `build.rs` the write path ([`BlockBuilder`], [`BlockConfig`]), `codecs.rs`
//! the encode/decode primitive pairs both paths share, `decode.rs` the read
//! path ([`decode_block`]), and `probe.rs` the checks that answer without a
//! decode ([`block_may_contain`]).
//!
//! The submodules are private and everything public is re-exported here, so
//! `logpress_codec::block::X` stays the one path callers use.

mod build;
mod codecs;
mod decode;
mod format;
mod probe;

// Glob re-exported: adding a role or a body kind is then one edit in
// `format.rs`, not one there and one here.
pub use format::*;

pub use build::{
    BlockBuilder, BlockConfig, BlockCounts, ColumnStat, Prepared, ResourceRows, SealedBlock,
    TextFacts, DEFAULT_BLOCK_EVENTS, DEFAULT_ZSTD_LEVEL,
};
pub use codecs::ZDicts;
/// Timestamp primitives, exposed for offline measurement harnesses only.
///
/// Not part of the stable surface; only built with the `internals` feature.
#[cfg(feature = "internals")]
pub use codecs::{choose_ts_unit, decode_dod, encode_dod};
pub use decode::{
    decode_block, decode_block_filtered, decode_block_measured, decode_header, decode_refs,
    verify_block, BlockHeader, BlockRefs, BodyOrigin, DecodeStats, DecodedBlock, MatchedRow,
    RowFilter, StackSource, TemplateSource, TimeWindow,
};
pub use probe::block_may_contain;
