//! The scan itself: choosing blocks, decoding them in batches, and folding
//! rows out until the page is full.
//!
//! Order of phases: what the minute counters can settle before a block is
//! opened, which blocks survive pruning, and when the cache can stand in
//! for a decode. [`Engine`] holds the shared state; this file walks the
//! block index, and `batch.rs` decodes what the walk gathers.

mod batch;

use super::tally::{check_no_cursor_with_aggregate, finish_stats};
use super::*;
use logpress_store::BlockHead;

/// What the minute counters could answer before a single block was opened.
///
/// `rollup_1m` is keyed on `(bucket_min, service_id, severity)`, so a
/// histogram or a `--group-by severity`/`--service` is a sum of rows the
/// store already has, at no block-read cost. The scan still runs after,
/// since the counters can say how many rows there were but not show one.
pub(super) struct FromCounters {
    /// A histogram summed from the counters, or `None` when they cannot answer
    /// this window exactly.
    pub(super) counted: Option<RolledUp>,
    /// The same for `--group-by`. Only severity and service are keyed.
    pub(super) grouped: Option<GroupedCounts>,
    /// Whether the scan below owes nothing but a page.
    ///
    /// One value for either answer: both mean the same thing about what is
    /// left to do.
    pub(super) page_only: bool,
}

impl FromCounters {
    /// Ask the counters, and record on `st` what they were worth.
    pub(super) fn ask(
        store: &Store,
        opts: &QueryOpts,
        since: u64,
        until: u64,
        st: &mut QueryStats,
    ) -> Result<Self> {
        // A histogram sums the same rows the counters answer directly, into
        // the width `--histogram` asked for, at no block-read cost. What
        // changes is when the scan stops: counting the whole range is
        // unstoppable, while a page fills after a block or two.
        let counted = match rollups_enabled() {
            true => histogram_from_rollups(store, opts, since, until)?,
            false => None,
        };
        // The same trade for `--group-by`, over what `rollup_1m` is keyed on.
        // Only severity and service; see `groups_from_rollups`.
        let grouped = match rollups_enabled() {
            true => groups_from_rollups(store, opts, since, until)?,
            false => None,
        };
        st.histogram_from_counters = counted.is_some();
        st.groups_from_counters = grouped.is_some();

        // Blocks the edge walk read, reported alongside every other block a
        // query reads. Zero when the window's edges fall on minutes; non-zero
        // is the fact an operator needs when a counted answer is not free.
        let edge_blocks = counted.as_ref().map_or(0, |c| c.edge_blocks)
            + grouped.as_ref().map_or(0, |g| g.edge_blocks);
        st.blocks_total += edge_blocks;
        st.blocks_decoded += edge_blocks;

        let page_only = counted.is_some() || grouped.is_some();
        Ok(Self {
            counted,
            grouped,
            page_only,
        })
    }
}

/// Runs a query, handing each matching event to `emit`.
///
/// `emit` returns false to stop early; the scan then stops reading blocks
/// rather than decoding the rest, which is what makes `--limit` cheap on a
/// large store.
///
/// The second argument is where that row sits, for a caller meaning to
/// resume after it; see [`Position`] and [`QueryOpts::after`]. It is `None`
/// for the page an aggregate carries: those rows are merged from every
/// block that contributed one, so none has a position to resume from,
/// which is why a cursor and an aggregate are refused together.
///
/// Blocks reach the answer by two routes, and each block is on exactly one:
/// a block whose answer is already stored folds in from [`crate::cache`]
/// without its payload being read; every other block is fetched, decoded
/// and then stored. Both produce the same `Partial`, so the merge cannot
/// tell them apart.
pub fn run(
    dir: &Path,
    cfg: &Config,
    opts: &QueryOpts,
    mut emit: impl FnMut(&RenderedEvent, Option<Position>) -> Result<bool>,
) -> Result<QueryStats> {
    check_no_cursor_with_aggregate(opts)?;
    let started = Instant::now();
    // Read-only: a query must not create a data directory that was mistyped,
    // and must not take a write lock on a store a running agent owns.
    let store = Store::open_readonly(dir, &cfg.storage)?;
    let mut engine = Engine::start(dir, cfg, opts, &store, started, &mut emit)?;
    let pruned = engine.visit_blocks()?;
    engine.finish(pruned)
}

/// Where [`run`] hands each matching row, and where it sits.
type Emit<'a> = dyn FnMut(&RenderedEvent, Option<Position>) -> Result<bool> + 'a;

/// One query's scan, from the minute counters to the last batch.
///
/// The fields above `st` are settled before the first block is read and do
/// not change. The rest changes as the walk goes past blocks, shared by
/// both routes into the answer: a cached block folds in through
/// [`Engine::fold_cached`], every other block through the batch
/// [`Engine::consume`] decodes.
struct Engine<'a> {
    opts: &'a QueryOpts,
    store: &'a Store,
    /// `--since` and `--until`, with an open end taken as the whole range.
    ///
    /// One value, so the rows the decoder picks for the page and the rows
    /// this file keeps are chosen against the same range; two copies could
    /// drift and build a page from a range nothing here keeps.
    window: TimeWindow,
    /// How many blocks a full batch holds: one per decode thread.
    ///
    /// Decoding is most of a query and blocks are independent, so they decode
    /// on several threads and are then consumed in timestamp order.
    threads: usize,
    /// Whether the predicates are pushed into the decoder; see
    /// [`pushdown_enabled`].
    pushdown: bool,
    /// Whether `--histogram` or `--group-by` was asked for.
    aggregating: bool,
    /// `--service`, interned, or `None` when there is no service filter.
    ///
    /// Interned whether or not any block carries it, so the per-row test is an
    /// integer compare either way.
    service: Option<u32>,
    /// `--host`, interned the same way. A host nothing was ever sent from
    /// simply gets an id no row holds.
    host: Option<u32>,
    /// What both routes into the answer need to know and neither can work out
    /// for itself.
    fold: Fold<'a>,
    /// When the query started, which every time it reports is measured from.
    started: Instant,
    /// The histogram the minute counters answered, if they could.
    counted: Option<RolledUp>,
    /// The `--group-by` the minute counters answered, if they could.
    grouped: Option<GroupedCounts>,

    st: QueryStats,
    /// Everything a block needs to be decoded, loaded by the first block
    /// that has to be decoded. Never loaded by a query the result cache
    /// answers whole, since what it stores is rendered text and resolved
    /// labels, not events waiting to be built. See [`Tables`].
    tables: Option<Tables<'a>>,
    /// The result cache, or `None` when it is off or cannot be opened.
    cache: Option<Cache>,
    /// Ids for the service and host names the blocks carry, shared by every
    /// block of the query.
    names: Interner,
    /// What every block's aggregate is folded into. Empty and untouched for a
    /// plain row query, which streams its rows instead; see `Partial`.
    agg: Partial,
    /// Blocks whose payload has been read, waiting to be decoded together.
    batch: Vec<logpress_store::BlockRow>,
    /// The cache key each batched block's answer will be stored under, or
    /// `None` for one that is not to be stored. Parallel to `batch`, and taken
    /// as each block is folded in.
    batch_keys: Vec<Option<Vec<u8>>>,
    /// How many blocks the batch holds before it is decoded. One block
    /// first, then a full batch, unless there is no page to fill.
    ///
    /// Going alone first suits `--limit 10`: that block usually answers it,
    /// and decoding twelve to satisfy ten lines is slower than decoding
    /// one. For a query with no page, which must visit every block
    /// regardless, it is pure serialization instead.
    batch_cap: usize,
    /// The block a cursor names, while the scan is still walking towards
    /// it. Cleared once its index row comes past, so every block after it
    /// is ordinary. Still `Some` when the scan ends means the block was not
    /// in this range at all: see [`QueryStats::cursor_block_gone`].
    seeking: Option<Position>,
    /// The query finished before the walk ran out of blocks: the page filled,
    /// or `emit` asked to stop.
    stop: bool,
    emit: &'a mut Emit<'a>,
}

impl<'a> Engine<'a> {
    /// Ask the minute counters what they can answer, and set the scan up to
    /// read the rest.
    fn start(
        dir: &Path,
        cfg: &Config,
        opts: &'a QueryOpts,
        store: &'a Store,
        started: Instant,
        emit: &'a mut Emit<'a>,
    ) -> Result<Self> {
        let mut st = QueryStats::default();
        let since = opts.since.unwrap_or(0);
        let until = opts.until.unwrap_or(u64::MAX);

        // Everything the minute counters can answer without opening a block.
        let FromCounters {
            counted,
            grouped,
            page_only,
        } = FromCounters::ask(store, opts, since, until, &mut st)?;

        // Opening the store and, for a histogram, asking the counters. Small,
        // since the id tables load on demand rather than here.
        st.startup_ms = logpress_util::time::ms_since(started);

        let threads = cfg.query.effective_threads();
        let aggregating = opts.bucket_ns.is_some() || opts.group_by.is_some();

        // `LOGPRESS_QUERY_CACHE` is the same escape hatch as
        // `LOGPRESS_QUERY_PUSHDOWN` and `LOGPRESS_QUERY_ROLLUP`, but unlike
        // those it names a `logpress.toml` key, so `Config::apply_env`
        // resolves it there and this reads the one answer.
        let cache = match cfg.query.result_cache {
            true => Cache::open(dir, cfg.query.result_cache_max_bytes),
            false => None,
        };

        let mut names = Interner::new();
        let host = opts.host.as_deref().map(|h| names.intern(h));
        let service = opts.service.as_deref().map(|s| names.intern(s));

        Ok(Engine {
            opts,
            store,
            window: TimeWindow { since, until },
            threads,
            pushdown: pushdown_enabled(),
            aggregating,
            service,
            host,
            fold: Fold {
                opts,
                aggregating,
                page_only,
                started,
            },
            started,
            counted,
            grouped,
            st,
            tables: None,
            cache,
            names,
            agg: Partial::new(opts.bucket_ns),
            batch: Vec::new(),
            batch_keys: Vec::new(),
            batch_cap: match opts.limit {
                0 => threads,
                _ => 1,
            },
            seeking: opts.after,
            stop: false,
            emit,
        })
    }

    /// Walk the block index in the query's order, handing each block that
    /// survives the index's pruning to [`Engine::visit`].
    ///
    /// Returns what the index pruned.
    fn visit_blocks(&mut self) -> Result<Pruned> {
        // With the counters holding the answer and no page asked for, the
        // query is finished before a day file is opened.
        if self.fold.page_only && self.opts.limit == 0 {
            return Ok(Pruned::default());
        }
        let opts = self.opts;
        // Every field named, with no `..Default::default()`: a field left
        // `None` silently is a predicate the index never sees, so the query
        // still returns the right rows but reads every block to find them.
        let blocks = BlockScan {
            ts_min: self.window.since,
            ts_max: self.window.until,
            trace_id: opts.trace_id.as_ref().map(|t| t.as_slice()),
            service: opts.service.as_deref(),
            min_severity: opts.min_severity,
            contains: opts.contains.as_deref().filter(|_| bigram_enabled()),
            tokens: opts.contains.as_deref().filter(|_| tokens_enabled()),
            ngrams: None,
            newest_first: opts.newest_first,
        };
        let store = self.store;
        store.scan_blocks_lazy(&blocks, |head, payload| {
            let more = self.visit(head, payload)?;
            if !more {
                self.stop = true;
            }
            Ok(more)
        })
    }

    /// One block from the index: passed over while the scan is still walking
    /// towards a cursor's block, folded in from the result cache, or read into
    /// the batch.
    ///
    /// Returns false when the query is finished.
    fn visit(
        &mut self,
        head: &BlockHead,
        payload: &mut dyn FnMut() -> Result<Vec<u8>>,
    ) -> Result<bool> {
        // Walking toward the block a cursor named. Everything before it was
        // on the page the cursor came from, so it is skipped here at the
        // cost of its index row alone: `scan_blocks_lazy` leaves the payload
        // behind a closure nobody has to call.
        if let Some(c) = self.seeking {
            if !(head.day == c.day && head.id == c.block) {
                return Ok(true);
            }
            self.seeking = None;
        }
        let (hit, key) = self.look_up(head);
        match hit {
            Some(answer) => self.fold_cached(answer, head),
            None => self.read_into_batch(head, payload, key),
        }
    }

    /// The stored answer this block may be served from, and the key an answer
    /// decoded for it is to be stored under. Either can be `None`.
    fn look_up(&mut self, head: &BlockHead) -> (Option<Answer>, Option<Vec<u8>>) {
        let opts = self.opts;
        let TimeWindow { since, until } = self.window;
        // The key this block's answer lives under, from the index row
        // alone. A block the window contains whole answers the same for
        // every such window, so its key carries no window; a block the
        // window cuts answers differently per cut, so its key carries the
        // edges.
        let key = match self.cache.is_some() {
            true => {
                let cut = (!head.inside(since, until)).then_some((since, until));
                crate::cache::key(opts, head, cut, self.pushdown)
            }
            false => None,
        };
        // Cursor interaction with the result cache is confined to the one
        // block a cursor points into; every other block, including the
        // rest of the page the cursor came from, hits the cache as usual,
        // which is what keeps paging cheap.
        //
        // The resumed-into block is the exception: a stored answer holds at
        // most `--limit` rows, so a block with three pages' worth has only
        // the first page cached, and resuming from it would silently miss
        // the rows in between. An entry shorter than `--limit` is safe,
        // though: `stream_block`'s storing rule only keeps a page that short
        // when the block itself ran out.
        let resuming = opts
            .after
            .is_some_and(|c| c.day == head.day && c.block == head.id);
        let hit = match (self.cache.as_mut(), key.as_ref()) {
            (Some(c), Some(k)) => c.get(k),
            _ => None,
        };
        let hit = match hit {
            Some(a) if resuming && a.rows.len() >= opts.limit => None,
            other => other,
        };
        // No key for a resumed-into block that could not be served from the
        // cache: the entry it would write is one it has just shown it
        // cannot use, and building it costs three allocations per row
        // (body, severity text, host) for no benefit.
        let key = match resuming && hit.is_none() {
            true => None,
            false => key,
        };
        (hit, key)
    }

    /// Fold in a block whose answer came off the result cache.
    ///
    /// Returns false when the query is finished.
    fn fold_cached(&mut self, answer: Answer, head: &BlockHead) -> Result<bool> {
        // The page is in block order, so every block already batched
        // has to reach `emit` before this one's rows do.
        if !self.consume()? {
            return Ok(false);
        }
        self.st.blocks_from_cache += 1;
        self.fold.take(
            answer,
            head,
            &mut self.st,
            &mut self.names,
            &mut self.agg,
            self.emit,
        )
    }

    /// Read a block's payload into the batch, and decode the batch once it is
    /// full.
    ///
    /// Returns false when the query is finished.
    fn read_into_batch(
        &mut self,
        head: &BlockHead,
        payload: &mut dyn FnMut() -> Result<Vec<u8>>,
        key: Option<Vec<u8>>,
    ) -> Result<bool> {
        self.st.blocks_total += 1;
        let payload = payload()?;
        // `blocks_decoded` and `bytes_decoded` are counted in `consume`,
        // after the probe has had its say: a block the needle cannot be in
        // is fetched but not decoded, and counting it here would hide the
        // cost the probe exists to avoid.
        self.batch.push(logpress_store::BlockRow {
            id: head.id,
            day: head.day,
            payload,
        });
        self.batch_keys.push(key);
        if self.batch.len() >= self.batch_cap {
            if !self.consume()? {
                return Ok(false);
            }
            self.batch_cap = self.threads;
        }
        Ok(true)
    }

    /// Record what the index pruned, decode what is still batched, and total
    /// the stats.
    fn finish(mut self, pruned: Pruned) -> Result<QueryStats> {
        self.st.blocks_pruned_service = pruned.by_service;
        self.st.blocks_pruned_bloom = pruned.by_trace_bloom;
        self.st.blocks_pruned_severity = pruned.by_severity;
        self.st.blocks_pruned_bigram = pruned.by_bigram;
        self.st.blocks_pruned_token = pruned.by_token;
        // `seeking` still `Some` means the whole range went past without
        // the cursor's block ever appearing. Nothing was emitted, since
        // `seeking` gates every row, so the caller gets a clean fact rather
        // than a half-written stream.
        self.st.cursor_block_gone = self.seeking.is_some();
        if !self.stop {
            self.consume()?;
        }

        finish_stats(
            &mut self.st,
            self.agg,
            &mut self.tables,
            self.store,
            self.opts,
            &self.names,
            &mut self.cache,
            self.aggregating,
            self.counted,
            self.grouped,
            self.started,
        )?;
        Ok(self.st)
    }
}
