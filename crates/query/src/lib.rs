//! Reading a logpress store back: the scan engine, the result cache, the
//! HTTP query API, and the command bodies behind them.
//!
//! - [`scan`] — the engine. `run(QueryOpts)`: block selection, the
//!   predicate, the result cache, streaming rows out.
//! - [`cache`] — per-block answers on disk, keyed so a moving window reuses
//!   what the last window already computed.
//! - [`tables`] — templates, keys, trained dictionaries, stack frames, and
//!   global strings needed to decode a block, loaded on first use.
//! - [`api`] — the HTTP surface: `/v1/query` and `/v1/aggregate`.
//! - [`health`] — `/healthz`, `/readyz`, `/metrics`.
//! - [`throttle`] — per-address failure counts for a wrong bearer token.
//! - [`summary`] — `diff`, `first-seen`, `facets`. Reads block metadata and
//!   the template registry, never a payload.
//! - [`waterfall`] — one request's span tree.
//!
//! Only the types needed to build and run a [`QueryOpts`] are re-exported
//! here; everything else is reached through its submodule. A blanket
//! `pub use scan::*` would conflict: `scan::run` and `waterfall::run` are
//! both `pub fn run`.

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

pub mod api;
pub mod cache;
pub mod cmd;
pub mod health;
pub mod scan;
pub mod summary;
pub mod tables;
pub mod throttle;
pub mod waterfall;

pub use scan::{parse_trace_id, run, GroupBy, QueryOpts, QueryStats, RenderedEvent};
