//! Fetching a trace's rows out of the store: which blocks, decoded in
//! parallel, and what the fetch cost.

use super::*;

/// What answering this cost.
#[derive(Debug, Default, Clone, Copy, Serialize)]
pub(super) struct Scan {
    /// Blocks in the time range whose trace-id filter admitted this id. Every
    /// one of them was decoded.
    pub(super) blocks_decoded: u64,
    /// Blocks that turned out to hold a row of this trace.
    ///
    /// The rest were let through by a bloom filter that cannot say no twice:
    /// each one costs a whole block decode and returns nothing, and the gap
    /// between the two numbers is what a false positive is worth here.
    pub(super) blocks_with_a_row: u64,
    /// Blocks the trace-id bloom ruled out without reading their payload.
    pub(super) blocks_pruned_bloom: u64,
    pub(super) bytes_decoded: u64,
    /// Rows those blocks hold, which is what the predicate ran over.
    pub(super) events_scanned: u64,
    pub(super) rows_matched: u64,
    /// True when `--limit` stopped the scan, so the trace is partial and the
    /// tree below is not the whole request.
    pub(super) truncated: bool,
    /// Whether this lookup read the id tables at all.
    ///
    /// False when the trace-id bloom ruled every block out: nothing had to be
    /// decoded, so nothing loaded the templates or the trained dictionaries,
    /// and `startup_ms` below is the store open and nothing else. Reported
    /// because a lookup for a trace this range does not hold is nearly
    /// free, and a millisecond figure on its own cannot say whether that toll
    /// was skipped or merely small on this store. See [`Tables`].
    pub(super) id_tables_read: bool,
    pub(super) startup_ms: f64,
    pub(super) decode_ms: f64,
    pub(super) elapsed_ms: f64,
}

impl Scan {
    pub(super) fn explain(&self) -> String {
        format!(
            "read {} block(s), {} of them holding a row of this trace, {} skipped by \
             the trace-id bloom; {} rows scanned, {} matched, {:.1} MiB decoded in \
             {:.1} ms ({:.1} ms starting up, {:.1} ms decoding)",
            self.blocks_decoded,
            self.blocks_with_a_row,
            self.blocks_pruned_bloom,
            logpress_util::fmt::commas(self.events_scanned),
            logpress_util::fmt::commas(self.rows_matched),
            logpress_util::fmt::as_mib(self.bytes_decoded),
            self.elapsed_ms,
            self.startup_ms,
            self.decode_ms,
        )
    }
}

/// Every stored row carrying this trace id.
///
/// The block-level work is the same as `query --trace-id`: the trace-id
/// bloom on each block rules out the blocks that cannot hold the trace,
/// and the same predicate is pushed into the decoder so rows of other
/// traces are never built. What differs is what comes back: a whole
/// `Event` with its attributes, since the span number, the parent and the
/// status live there.
pub(super) fn collect(
    dir: &Path,
    cfg: &Config,
    trace: [u8; 16],
    since: u64,
    until: u64,
    limit: usize,
) -> Result<(Vec<Row>, Scan)> {
    let started = Instant::now();
    let mut scan = Scan::default();
    let store = Store::open_readonly(dir, &cfg.storage)?;

    // Loaded by the first block that survives the trace-id bloom, not
    // here: a lookup for a trace this range does not hold decodes
    // nothing, and on a large store this load is nearly all of what such
    // a negative lookup costs. See [`Tables`] and `Scan::id_tables_read`.
    let mut tables: Option<Tables> = None;
    scan.startup_ms = logpress_util::time::ms_since(started);

    let filter = RowFilter {
        trace_id: Some(trace),
        ..Default::default()
    };
    let mut rows: Vec<Row> = Vec::new();

    // Decoded a batch at a time, not all at once: a bloom false positive
    // costs a whole block's payload in memory, and holding every
    // surviving block's would be megabytes for a trace of a dozen lines.
    let threads = cfg.query.effective_threads().max(1);
    let mut batch: Vec<logpress_store::BlockRow> = Vec::new();
    let mut consume = |batch: &mut Vec<logpress_store::BlockRow>,
                       rows: &mut Vec<Row>,
                       scan: &mut Scan|
     -> Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        // The tables, now that a block really does have to be decoded.
        // Charged to `startup_ms` wherever it is paid, because it is the fixed
        // toll this lookup owes before it can read a row. Outside the timer
        // below so it is not also counted as decoding.
        let tables = if let Some(loaded) = tables.as_mut() {
            loaded
        } else {
            let (loaded, ms) = Tables::load(&store)?;
            scan.startup_ms += ms.total();
            scan.id_tables_read = true;
            tables.insert(loaded)
        };
        let t = Instant::now();
        for row in batch.iter() {
            let refs = decode_refs(&row.payload, &tables.dicts)
                .with_context(|| format!("reading block {} header", row.id))?;
            tables.stacks.fetch(row.day, &refs.stack_hashes)?;
            tables.global.fetch(&refs.global_ids)?;
        }
        // Resolved to plain tables before the threads start. `StackFrames` and
        // `GlobalStrings` each hold a SQLite connection, which cannot cross a
        // thread boundary; what the decoder needs from them is a map.
        let frames = tables.stacks.resolver();
        let strings = tables.global.resolver();
        let decoded = decode_blocks(batch, |payload| {
            Ok(decode_block_filtered(
                payload,
                &tables.miner,
                frames,
                &tables.keys,
                &tables.dicts,
                strings,
                &filter,
            )?)
        });
        for (i, block) in decoded.into_iter().enumerate() {
            let (d, stats) = block.with_context(|| format!("decoding block {}", batch[i].id))?;
            scan.events_scanned += stats.events;
            let services: Vec<&str> = d
                .resources
                .iter()
                .map(|r| logpress_codec::resource::service(r))
                .collect();
            let contexts: Vec<Vec<(&str, &AttrValue)>> = d
                .contexts
                .iter()
                .map(|c| {
                    c.iter()
                        .filter_map(|(id, v)| tables.keys.name(*id).map(|name| (name, v)))
                        .collect()
                })
                .collect();
            let before = rows.len();
            for ev in &d.events {
                // Re-tested, not trusted: the pushdown can be turned off
                // with `LOGPRESS_QUERY_PUSHDOWN=0`, and a foreign row in a
                // trace would show up as a span nobody can explain.
                if ev.trace_id != Some(trace)
                    || ev.time_unix_nano < since
                    || ev.time_unix_nano > until
                {
                    continue;
                }
                let shared = ev
                    .context
                    .and_then(|c| contexts.get(c as usize))
                    .map(|v| v.as_slice())
                    .unwrap_or(&[]);
                let service = services
                    .get(ev.resource as usize)
                    .copied()
                    .unwrap_or("unknown");
                rows.push(Row::read(ev, service, shared));
            }
            if rows.len() > before {
                scan.blocks_with_a_row += 1;
            }
        }
        scan.decode_ms += logpress_util::time::ms_since(t);
        batch.clear();
        Ok(())
    };

    scan.blocks_pruned_bloom =
        store.scan_blocks_for_trace(since, until, Some(trace.as_slice()), false, |row| {
            scan.blocks_decoded += 1;
            scan.bytes_decoded += row.payload.len() as u64;
            batch.push(row);
            if batch.len() >= threads {
                consume(&mut batch, &mut rows, &mut scan)?;
            }
            // Checked between blocks, so a block is always taken whole and
            // the rows that come back are a prefix of the trace, not a
            // fragment of one block.
            scan.truncated = rows.len() >= limit;
            Ok(!scan.truncated)
        })?;
    consume(&mut batch, &mut rows, &mut scan)?;

    scan.rows_matched = rows.len() as u64;
    scan.elapsed_ms = logpress_util::time::ms_since(started);
    Ok((rows, scan))
}

/// Decode a batch, one thread per block.
///
/// Decoding is nearly all of what a trace lookup costs and blocks are
/// independent, so the batch is as wide as the query threads. The fan-out is
/// [`logpress_util::parallel::map_indexed`], shared with the row scan, which is
/// where the one-block-inline case and the ordering contract are argued.
pub(super) fn decode_blocks<T: Send>(
    batch: &[logpress_store::BlockRow],
    decode: impl Fn(&[u8]) -> Result<T> + Sync,
) -> Vec<Result<T>> {
    logpress_util::parallel::map_indexed(batch.len(), |i| decode(&batch[i].payload))
}
