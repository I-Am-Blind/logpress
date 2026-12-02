//! SQLite storage: one metadata database plus one block file per day.
//!
//! Templates and attribute keys are global and must survive restarts, so ids
//! never renumber; blocks are the bulk and age out a whole file at a time,
//! so retention is `rm logs-20260818.db`, not a `DELETE` that leaves the file
//! the same size.
//!
//! # What is in this crate
//!
//! Start at [`Store`] in `handle.rs`: it is the handle everything else hangs
//! off, and it is what `open_with` gives you. From there:
//!
//! - `schema.rs`: the two SQL schemas, and the version stamps that say
//!   whether a store's derived tables can be trusted.
//! - `handle.rs`: the [`Store`] struct and the directory lock.
//! - `day_file.rs`: naming, creating, opening and measuring `logs-*.db`.
//! - `dictionaries.rs`, `stacks.rs`: the id tables a block cites by number.
//! - `write.rs`: the arrival path, storing one sealed block.
//! - `scan.rs`: the read path, which blocks a query has to open.
//! - `headers.rs`, `blob.rs`: reading a block's directory without reading the
//!   block. `blob.rs` holds the only `unsafe` here.
//! - `decode.rs`: reading a stored block back to recompute what the seal
//!   counted.
//! - `buckets.rs`: minute arithmetic, which every counter is defined by.
//! - `window.rs`: a time window as SQLite sees it, and the block-overlap
//!   predicate. One clamp and one WHERE clause, in one place.
//! - `rollup.rs`, `rollup_query.rs`, `rollup_red.rs`, `rollup_check.rs`: the
//!   minute counters, kept, queried, and proved against the blocks.
//! - `compact.rs`: merging small blocks, and removing ones stored twice.
//! - `retention.rs`: expiry, by two limits and two mechanisms.
//! - `reindex.rs`: rebuilding every derived table from the blocks.
//! - `stats.rs`, `forward.rs`: what the store says about itself, and about
//!   what it has forwarded.
//! - `cmd.rs`: the commands that drive all of the above.
//!
//! Every public name is offered from the crate root, through the re-exports
//! below.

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

pub mod cmd;

mod blob;
mod buckets;
mod compact;
mod day_file;
mod decode;
mod dictionaries;
mod forward;
mod handle;
mod headers;
mod query_cache;
mod reindex;
mod retention;
mod rollup;
mod rollup_check;
mod rollup_query;
mod rollup_red;
mod scan;
mod schema;
mod stacks;
mod stats;
mod summaries;
mod window;
mod write;

#[cfg(test)]
mod testkit;

// The crate's entire public surface: modules above are private, so every
// name a caller can reach appears only in this one list.
//
// A name belongs here only if something outside its module reads it;
// otherwise drop it from here instead of silencing the unused-import lint
// with `allow(unused_imports)`.
pub use self::{
    buckets::{answered_window, bucket_end, bucket_of, bucket_start, split_window, BUCKET_NANOS},
    compact::SmallBlock,
    decode::BlockTables,
    dictionaries::GlobalStrings,
    forward::{active_senders, sender_secret_hash, ForwardLoss},
    handle::{is_data_dir, Store},
    query_cache::{query_cache_bytes, QUERY_CACHE_DIR},
    reindex::reindex,
    retention::RollupRetention,
    rollup_query::{CounterCut, GroupAxis, RollupQuery, RollupReach},
    rollup_red::{RedQuery, SeriesQuery},
    scan::{BlockHead, BlockRow, BlockScan, Pruned},
    schema::{MetaIndex, RollupIndex, META_INDEX_VERSION, ROLLUP_VERSION},
    stacks::StackFrames,
    stats::{IngestCounters, Stats},
    summaries::DaySummaries,
};
