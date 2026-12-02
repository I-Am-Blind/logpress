//! `logpress waterfall`: one request, rebuilt from the events it left behind.
//!
//! There is no span table. A span is one ordinary event: its timestamp is
//! the start, its observed time is the end, duration is the difference.
//! Rebuilding a request means fetching every event with its trace id and
//! putting them back in order: spans, span events and links, and the log
//! lines the request wrote, all sharing the same trace id.
//!
//! # The tree comes from the stored parent, not the clock
//!
//! `crates/otlp/src/spans.rs` gives each span a number within its trace
//! and stores its parent's number beside it; this module reads those two
//! numbers to build the tree.
//!
//! Nesting by start and end time instead is wrong: two operations under
//! `Promise.all` run at once, so their intervals overlap and can cross or
//! contain each other, and "the innermost interval containing this span"
//! can name the wrong parent.
//! `tests::a_grandchild_follows_the_stored_parent_not_the_clock` shows
//! both answers side by side.
//!
//! # What comes back exactly, and what does not
//!
//! Exact: the tree, from the stored parent numbers; every duration, since
//! both ends of a span are on its row; which service each span came from,
//! from the block's resource table; span events and links, which are
//! ordinary rows marked with the span they belong to.
//!
//! Exact too: which span a log line was written inside, through
//! `logpress.log.within`. A line names its span with the eight-byte id its
//! application minted; a span row carries the number that replaced that id
//! at ingest. Ingest numbers the line the same way it numbers the span, so
//! the two share one identity and the match is a lookup, independent of
//! whether `ingest.span_ids_original` also keeps the arriving ids around.
//!
//! Not exact, and never will be: a line whose span this trace does not
//! hold (it may be in another block, or never sent). This module reports
//! that instead of guessing; attaching the line to whichever span was open
//! at the time would be the same mistake as nesting by the clock, only
//! silent.
//!
//! # A request that died
//!
//! OpenTelemetry exports a span when it finishes, so a request that
//! crashed mid-flight produces no span. The log lines it wrote still name
//! the span id they were written inside, so a span id in the lines that no
//! stored span claims is a request that started and never finished; it is
//! rendered as an interval with an open end.
//!
//! That inference is only as exact as the identity the line named. A line
//! naming a number can be checked against every span that has one; a line
//! naming an arriving id can be checked only against spans that kept
//! theirs. So the count is done once per identity, and both pools are in
//! the report: lines naming arriving ids prove nothing against spans that
//! discarded theirs, so the two pools cannot be subtracted together.
//!
//! # Two services in one trace
//!
//! Span numbers are handed out per trace by the ingesting collector, not
//! per service, so two services in one trace normally get distinct
//! numbers. A restart mid-trace, or two collectors numbering the same
//! trace, can still make one span number claim two rows; this module
//! reports every such collision instead of picking a parent, since a tree
//! built over one would be wrong, not merely uncertain.
//!
//! # Where code lives
//!
//! - `cmd.rs`: the subcommand, and the run
//! - `fetch.rs`: a trace's rows, out of the store
//! - `row.rs`: one stored row, and what it says
//! - `tree.rs`: rows rebuilt into a tree
//! - `shape.rs`: rows and spans turned into nodes and lines
//! - `report.rs`: the shapes the answer is made of
//! - `render.rs`: the answer as a person reads it

mod cmd;
mod fetch;
mod render;
mod report;
mod row;
mod shape;
mod tree;

pub use cmd::{run, Args};
use fetch::*;
use render::*;
use report::*;
use row::*;
use shape::*;
use tree::*;

use anyhow::{Context, Result};
use clap::Parser;
use logpress_codec::block::{decode_block_filtered, decode_refs, RowFilter};
use logpress_codec::event::{AttrValue, Body, Event};
use serde::Serialize;
use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

use super::scan::{parse_trace_id, severity_name_for};
use super::tables::Tables;
use logpress_config::Config;
use logpress_otlp::spans::{
    K_INDEX, K_KIND, K_LINK_OF, K_LINK_TRACE_ID, K_LOG_WITHIN, K_PARENT, K_SPAN_ID, K_STATUS,
    K_STATUS_MESSAGE, K_WITHIN,
};
use logpress_store::Store;
use logpress_util::time::format_time;

#[cfg(test)]
mod tests;
