//! Error type shared by every codec module.

use std::fmt;

/// Everything that can go wrong while encoding or decoding a block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodecError {
    /// Ran off the end of the input buffer.
    Eof { need: usize, have: usize },
    /// A varint was longer than 10 bytes or overflowed u64.
    BadVarint,
    /// Block magic did not match `LPB1`.
    BadMagic([u8; 4]),
    /// Block format version is not supported by this build.
    UnsupportedVersion { found: u8, supported: u8 },
    /// A tag/discriminant byte held a value this version does not define.
    BadTag { what: &'static str, tag: u8 },
    /// Structural inconsistency (counts disagree, missing column, ...).
    Corrupt(String),
    /// zstd refused to compress or decompress a column.
    Zstd(String),
    /// A decoded string was not valid UTF-8.
    Utf8,
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CodecError::Eof { need, have } => {
                write!(f, "unexpected end of input: need {need} bytes, have {have}")
            }
            CodecError::BadVarint => write!(f, "malformed varint"),
            CodecError::BadMagic(m) => write!(f, "bad block magic {m:?}"),
            CodecError::UnsupportedVersion { found, supported } => {
                write!(
                    f,
                    "block format version {found} unsupported (this build reads {supported})"
                )
            }
            CodecError::BadTag { what, tag } => write!(f, "invalid {what} tag {tag}"),
            CodecError::Corrupt(m) => write!(f, "corrupt block: {m}"),
            CodecError::Zstd(m) => write!(f, "zstd error: {m}"),
            CodecError::Utf8 => write!(f, "invalid utf-8 in decoded string"),
        }
    }
}

impl std::error::Error for CodecError {}

pub type Result<T> = std::result::Result<T, CodecError>;
