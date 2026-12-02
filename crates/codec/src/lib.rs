//! logpress codec: log template mining and lossless columnar compression.
//!
//! This crate is pure computation: no I/O, no async, no clock. It turns a
//! stream of log events into self-describing compressed blocks and back again,
//! byte for byte. The on-disk contract is specified in `SPEC.md` at the repo
//! root; anything here that reaches disk is normative and versioned.

// Denied for the library, allowed in tests where `assert!` expands to `panic!`.
#![cfg_attr(
    not(test),
    deny(
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::dbg_macro,
        clippy::mem_forget,
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::too_many_lines,
        clippy::cognitive_complexity,
        unreachable_pub
    )
)]

pub mod bigram;
pub mod bitmask;
pub mod bits;
pub mod block;
pub mod bloom;
pub mod column;
pub mod drain;
pub mod error;
pub mod event;
pub mod hash;
pub mod keys;
pub mod mask;
pub mod ngram;
pub mod resource;
pub mod semconv;
pub mod stack;
pub mod template;
pub mod token;
pub mod value;
pub mod varint;

pub use error::{CodecError, Result};

/// Format version byte written at the head of every block.
///
/// Changing it orphans every existing store: `Store::stamp_versions` refuses
/// a version mismatch in either direction, and there is no migration path.
/// A layout change that does not bump this constant is not caught by it;
/// `crates/codec/tests/golden_block.rs` guards against that by replaying
/// frozen bytes through the current reader. See SPEC.md §1.3 and §1.6.
pub const FORMAT_VERSION: u8 = 5;
/// Magic at the head of every block.
pub const BLOCK_MAGIC: [u8; 4] = *b"LPB1";
