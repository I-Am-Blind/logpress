//! Reading events back out of the store.
//!
//! Every read opens day files read-only, so a query cannot disturb a running
//! writer.
//!
//! Pruning runs cheapest first: the time range narrows the block index
//! before any block is seen, so that level is never counted; the recorded
//! service list, trace-id bloom and severity rule a block out from its index
//! row before the payload is fetched; predicates then run per row during the
//! block scan. [`QueryStats`] reports what the index-level and row-level
//! passes did.

//! # Where code lives
//!
//! - `engine.rs`: block choice, batched decode, folding rows out
//! - `rollups.rs`, `cost.rs`: what can be answered or skipped first
//! - `filter.rs`, `decode.rs`: pushing a predicate down, decoding in parallel
//! - `aggregate.rs`, `buckets.rs`: what a block contributes
//! - `names.rs`, `render.rs`: ids to names, and a row as printed
//! - `fold.rs`, `flags.rs`, `counting_alloc.rs`

mod aggregate;
mod buckets;
mod cost;
mod counting_alloc;
mod decode;
mod engine;
mod filter;
mod flags;
mod fold;
mod names;
mod render;
mod rollups;
mod tally;

#[cfg(test)]
mod tests;

pub use render::{severity_name_for, RenderedEvent};
// A pub re-export needs its own `use` line; a glob brings in the rest privately.
use aggregate::*;
use buckets::*;
use cost::*;
use decode::*;
pub use engine::run;
use filter::*;
use flags::*;
pub use fold::pushdown_enabled;
use fold::*;
use names::*;
pub(crate) use render::{clean_template, template_label};
use rollups::*;

use anyhow::{Context, Result};
use logpress_codec::bitmask::Bitmask;
use logpress_codec::block::{
    decode_block_filtered, decode_refs, BodyOrigin, DecodeStats, DecodedBlock, RowFilter,
    TimeWindow, ZDicts,
};
use logpress_codec::drain::Miner;
use logpress_codec::event::{Body, Event};
use logpress_codec::hash::FxHashMap;
use logpress_codec::keys::KeyDict;
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::time::Instant;

use super::cache::{Answer, Cache, GroupKey, Row};
use super::tables::{LoadMs, Tables};
use logpress_config::Config;
use logpress_store::{
    BlockScan, CounterCut, Pruned, RollupIndex, RollupQuery, Store, BUCKET_NANOS,
};

#[derive(Debug, Default, Clone)]
pub struct QueryOpts {
    /// Inclusive lower bound, epoch nanoseconds.
    pub since: Option<u64>,
    /// Inclusive upper bound, epoch nanoseconds.
    pub until: Option<u64>,
    /// Case-sensitive substring of the rendered body.
    pub contains: Option<String>,
    /// Only events whose resource claims this `service.name`.
    ///
    /// Checked per event, not per block: a block can carry events from
    /// several services. Its recorded service list still prunes blocks that
    /// never saw the service before rows inside the rest are checked one at
    /// a time.
    pub service: Option<String>,
    /// Only events whose resource claims this `host.name`.
    ///
    /// Checked per event; blocks mix hosts, so there is nothing to prune at
    /// the block level. `Some("")` matches rows with no `host.name`, the same
    /// value the `hosts` table and `summary facets --host` use; those rows
    /// render as [`logpress_codec::resource::NO_HOST`].
    pub host: Option<String>,
    /// Minimum severity number, OTel scale.
    pub min_severity: Option<i32>,
    /// Every line belonging to one trace.
    ///
    /// Each block carries a trace-id bloom, so this predicate can skip a
    /// block without reading its payload.
    pub trace_id: Option<[u8; 16]>,
    /// Newest first. Off by default, so `--limit N` returns the oldest N;
    /// reaching the newest rows that way means scanning everything in
    /// between.
    pub newest_first: bool,
    /// Bucket width in nanoseconds for a time histogram, or `None` for a
    /// plain row query.
    ///
    /// A histogram counts matching rows without building them, so the
    /// predicate still runs on every row but only `limit` rows are ever
    /// materialized.
    pub bucket_ns: Option<u64>,
    /// Count matches per group instead of, or alongside, listing them.
    pub group_by: Option<GroupBy>,
    pub limit: usize,
    /// Resume the answer after this row, for the next page of one query.
    ///
    /// Skips blocks before the named one at index-row cost only; see
    /// [`logpress_store::Store::scan_blocks_lazy`]. `None` for the first
    /// page. Refused together with `bucket_ns` or `group_by`; see [`run`].
    pub after: Option<Position>,
    /// Skip a block whose own payload fails to read, instead of failing the
    /// whole query. Off by default.
    ///
    /// Only catches a [`logpress_codec::CodecError`] from decoding a block's
    /// payload; a day file that will not open or a side table that fails to
    /// load is still fatal. Every skip is logged with its day and block id
    /// and counted in [`QueryStats::blocks_skipped_corrupt`].
    pub skip_corrupt: bool,
}

/// Where one row sits in the order a query returns rows in.
///
/// Not a timestamp: the order is block order, then arrival order inside a
/// block, and blocks from different writers can overlap in time. `Copy` and
/// three integers, so one can be built per emitted row with no allocation.
///
/// * `day` is the `YYYYMMDD` file the block lives in; block ids are
///   `AUTOINCREMENT` per day file, so an id alone does not identify a block.
/// * `block` is that file's block id, as in [`logpress_store::BlockHead`].
/// * `ordinal` counts, from zero, the rows this block contributed to this
///   query. Not the block's stored row number: a predicate skips some rows,
///   and the decoder keeps no index for the rest. A `Position` is only
///   meaningful against the query that produced it; [`super::api`] binds the
///   two together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Position {
    pub day: u32,
    pub block: i64,
    pub ordinal: u64,
}

/// What to group counts by.
///
/// All four are low-cardinality integers by the time the decoder is done
/// with them, so grouping is a histogram over values already decoded, not a
/// second pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupBy {
    /// The mined template, identified by its template id.
    Template,
    Service,
    Host,
    Severity,
}

impl GroupBy {
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "template" => GroupBy::Template,
            "service" => GroupBy::Service,
            "host" => GroupBy::Host,
            "severity" => GroupBy::Severity,
            other => {
                anyhow::bail!("cannot group by {other:?}; try template, service, host or severity")
            }
        })
    }
}

/// Parses a trace id: 32 hex characters, dashes tolerated since trace views
/// and W3C traceparent headers both include them.
pub fn parse_trace_id(s: &str) -> Result<[u8; 16]> {
    let clean: String = s.chars().filter(|c| *c != '-').collect();
    if clean.len() != 32 || !clean.chars().all(|c| c.is_ascii_hexdigit()) {
        anyhow::bail!(
            "a trace id is 32 hex characters (got {} usable of {:?})",
            clean.len(),
            s
        );
    }
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&clean[i * 2..i * 2 + 2], 16)
            .map_err(|e| anyhow::anyhow!("bad trace id: {e}"))?;
    }
    Ok(out)
}

#[derive(Debug, Default, Clone)]
pub struct QueryStats {
    /// Blocks the scan reached, meaning their payload was read.
    pub blocks_total: u64,
    /// Blocks whose recorded service list lacks `--service`, ruled out
    /// without being read. Outside `blocks_total`.
    pub blocks_pruned_service: u64,
    /// Blocks the trace-id bloom filter ruled out without reading their
    /// payload.
    pub blocks_pruned_bloom: u64,
    /// Blocks whose recorded highest severity is below `--min-severity`,
    /// ruled out without being read. Outside `blocks_total`.
    pub blocks_pruned_severity: u64,
    /// Blocks a `--contains` needle cannot be in, decided from the block's own
    /// string columns without decoding a row.
    ///
    /// Inside `blocks_total`: deciding this needs the payload, so it saves
    /// the decode and row loop but not the read.
    pub blocks_pruned_contains: u64,
    /// Blocks whose byte-pair map cannot hold the `--contains` needle, ruled
    /// out from the index row before the payload is read. Outside
    /// `blocks_total`, unlike `blocks_pruned_contains`, which needs the
    /// payload.
    pub blocks_pruned_bigram: u64,
    /// Blocks whose token filter lacks a UUID or hex id from the `--contains`
    /// needle, ruled out from the index row like `blocks_pruned_bigram` and
    /// tested after it; a block both would rule out counts under
    /// `blocks_pruned_bigram` only.
    pub blocks_pruned_token: u64,
    /// Rows that matched but were never built into an `Event`, because a
    /// histogram only needs to count them.
    pub events_counted_unbuilt: u64,
    /// Rows actually handed to the renderer. Below `events_matched` for a
    /// histogram, which counts the whole range but shows only a page.
    pub events_emitted: u64,
    /// Whether `--histogram` or `--group-by` was asked for at all.
    ///
    /// Kept separate from `buckets` and `groups` being empty: an aggregate
    /// that matched nothing leaves both empty too, and a caller needs to
    /// tell "zero matches" from "no aggregate was requested".
    pub aggregating: bool,
    /// Bucket number to match count. Empty unless a histogram was asked for.
    ///
    /// Bucket `k` covers `[k * bucket_ns, (k + 1) * bucket_ns)` epoch
    /// nanoseconds, regardless of `since`; the first and last buckets are
    /// clipped by the query window and can be partial.
    pub buckets: std::collections::BTreeMap<u64, u64>,
    /// The bucket width the counts above use, echoed so a renderer can label
    /// them without re-parsing the request.
    pub bucket_ns: u64,
    /// Whether the buckets came from the minute counters rather than from
    /// counting rows in blocks. Both paths give the same numbers; this flags
    /// which one ran, since a regression there would only show up in timing.
    pub histogram_from_counters: bool,
    /// Group label to match count, when `--group-by` was given.
    pub groups: std::collections::HashMap<String, u64>,
    /// The `--group-by` was answered from the minute counters, reading no
    /// block. Separate from `histogram_from_counters`: a query can take
    /// either path without the other.
    pub groups_from_counters: bool,
    /// Matching rows dropped here for belonging to another service or host.
    ///
    /// Zero when pushdown is on, since the decoder then filters resources
    /// itself. Nonzero only on the reference path
    /// (`LOGPRESS_QUERY_PUSHDOWN=0`), where every row is built and filtered
    /// one at a time.
    pub events_pruned_resource: u64,
    /// Blocks whose counted rows were bucketed by popcount: their timestamps
    /// were sorted, so the rows inside the time window are one contiguous run
    /// and each bucket is a `count_ones` over the match mask between two
    /// boundaries.
    pub blocks_bucketed_by_popcount: u64,
    /// Blocks bucketed one row at a time, because their timestamps are not
    /// sorted and the matching rows are not a contiguous run. Reported beside
    /// `blocks_bucketed_by_popcount` so a regression in the fast path shows
    /// up as a count, not just slower timing.
    pub blocks_bucketed_by_scan: u64,
    pub blocks_decoded: u64,
    /// Blocks answered from the result cache, whose payload was never read.
    /// Outside both `blocks_total` and `blocks_decoded`. Reported separately
    /// because it says what the cold-cache time would be, which a total
    /// alone would hide.
    pub blocks_from_cache: u64,
    /// Blocks this query decoded and then stored an answer for.
    pub blocks_cached: u64,
    pub bytes_decoded: u64,
    pub events_scanned: u64,
    pub events_matched: u64,
    pub elapsed_ms: f64,
    /// Time spent before the first block is looked at: opening the store and
    /// asking the minute counters whether a histogram can be answered from
    /// them.
    ///
    /// Does not depend on how much the query asks for; even `--limit 1` pays
    /// it in full. Table loading for decoding a block is counted separately,
    /// in `templates_ms`, `zdicts_ms` and `gdict_ms`; see [`Tables`].
    pub startup_ms: f64,
    /// Time loading templates, paid by the first block that has to be decoded.
    pub templates_ms: f64,
    /// Time fetching stack frames. Not part of `startup_ms`: frames are
    /// fetched per block, so this time is also inside `decode_ms`.
    pub stacks_ms: f64,
    /// Time loading the database-wide string dictionary. Its chunk index
    /// loads with the templates; entries are fetched per block, like
    /// `stacks_ms`.
    pub gdict_ms: f64,
    /// Time deciding which blocks a `--contains` needle can be in. Paid on
    /// every block the scan reaches, including ones it goes on to decode.
    pub probe_ms: f64,
    /// Time loading the trained zstd dictionaries, paid with the templates.
    pub zdicts_ms: f64,
    /// Time inside `decode_block`: decompression plus materializing every
    /// event.
    pub decode_ms: f64,
    /// Time applying the predicates to already-decoded events.
    ///
    /// For an aggregate this is summed across decode threads and can exceed
    /// `elapsed_ms`. For a plain row query it is elapsed time on the one
    /// thread streaming rows.
    pub filter_ms: f64,
    /// Time merging each block's partial bucket and group counts together,
    /// on the thread that consumes them. Per-block counting and bucketing
    /// happens on the decode threads; this is what is left after that.
    pub merge_ms: f64,
    /// Time until the first matching event was handed to `emit`. `None` when
    /// nothing matched.
    pub first_result_ms: Option<f64>,
    /// True when the block [`QueryOpts::after`] named was not in the range
    /// this scan walked, so the answer could not resume from it. Compaction
    /// (a block merged under a new id) and retention (an expired day file
    /// removed) both cause this. The front ends turn it into a refusal; see
    /// [`super::api`]. Always false when `after` is `None`.
    pub cursor_block_gone: bool,
    /// Blocks the scan fetched and could not read, skipped because
    /// [`QueryOpts::skip_corrupt`] was set. Always zero without that flag,
    /// since the first such block is then the query's error.
    ///
    /// Counted inside `blocks_total` and outside `blocks_decoded`: the
    /// payload was fetched, and nothing came of it.
    ///
    /// Means the answer is incomplete. Both front ends render this whether
    /// or not statistics were asked for; see [`super::api::write_partial`].
    pub blocks_skipped_corrupt: u64,
    /// The first skipped block, named the way it would have been in the
    /// query's error. A bare count would send an HTTP caller nowhere; the
    /// full list is in the log.
    pub first_corrupt: Option<String>,
    /// Where `decode_ms` went. See [`logpress_codec::block::DecodeStats`].
    pub decode: logpress_codec::block::DecodeStats,
}

impl QueryStats {
    /// Adds what loading the id tables cost into `templates_ms`, `zdicts_ms`
    /// and `gdict_ms`.
    ///
    /// Adds rather than assigns: `gdict_ms` also gets per-block fetches added
    /// elsewhere, and assigning here would discard whichever happened first.
    fn charge_tables(&mut self, ms: LoadMs) {
        self.templates_ms += ms.templates;
        self.zdicts_ms += ms.zdicts;
        self.gdict_ms += ms.global;
    }
}
