//! What a column would actually cost on disk.
//!
//! Mirrors `logpress_codec::block::compress_column`'s rules without importing it:
//!   - under 64 bytes, stored as is
//!   - otherwise compressed, kept only if strictly smaller than stored
//!   - no trained dictionaries
//!
//! Every number the harness reports goes through here, never through an
//! uncompressed length.

/// Bytes a column of this shape would occupy in a sealed block.
pub fn zcost(bytes: &[u8], level: i32) -> usize {
    if bytes.len() < 64 {
        return bytes.len();
    }
    match zstd::bulk::compress(bytes, level) {
        Ok(z) if z.len() < bytes.len() => z.len(),
        _ => bytes.len(),
    }
}

/// Below this, zstd frame overhead decides the comparison, not the encoding.
/// Headline numbers are reported both over all streams and over streams at
/// least this large.
pub const COLUMN_SIZE_FLOOR: usize = 1024;

/// The level the block would be written at. Kept equal to the workspace default
/// so a byte count here is comparable to a real block's.
pub const LEVEL: i32 = 7;
