//! The write path: records in, sealed blocks on disk.
//!
//! - [`writer`]: the writer thread. Owns the open block, the WAL, group
//!   commit, sealing, compaction and retention. Everything that mutates a
//!   store happens on this one thread.
//! - [`mined`]: the shared mining pipeline. One copy, driven by the live
//!   path and by an offline harness alike, so the two cannot disagree about
//!   how a line becomes a template.
//! - [`wal`]: durability ahead of the block. Its torn-tail policy is what
//!   makes a kill -9 recoverable.
//!
//! `writer` is re-exported flat because it is this crate's API and nothing in
//! it collides: [`Msg`] and [`Writer`] are reachable from the root, and the
//! submodule is still there for anything that wants to name it.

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

pub mod file_ingest;
pub mod mined;
pub mod outbox;
pub mod wal;
pub mod writer;

pub use file_ingest::*;
pub use outbox::{ForwardState, SendQueue};
pub use writer::*;
