//! `logpress ingest-file`: reading a file from disk through the same
//! mining and block-building path the live agent uses.
//!
//! Shares `writer.rs`'s block-building internals via `use super::writer::*`.

use super::writer::*;
use crate::mined::{MinedIngest, Pushed, Records};
use anyhow::Result;
use logpress_codec::block::BlockConfig;
use logpress_config::Config;
use logpress_store::Store;
use std::time::Instant;

/// Result of ingesting a log file.
#[derive(Debug, Default)]
pub struct FileSummary {
    /// Records read from the file, including any `[capture]` then dropped.
    pub records: u64,
    pub raw_bytes: u64,
    pub blocks: u64,
    pub templates: u64,
    pub overflow: u64,
    /// Records `[capture]` dropped, so `records - dropped` is what was stored.
    pub dropped: u64,
    /// Wall time spent inside [`MinedIngest::seal`], summed over the blocks.
    ///
    /// Reported because it is the share of ingest that `ingest.threads`
    /// applies to, and a thread count is not worth turning up on a run where
    /// that share is small. Wall, not CPU, so it falls as the seal is
    /// spread across cores.
    pub seal_secs: f64,
    /// Wall time reading and folding lines out of the file.
    ///
    /// Zero unless `LOGPRESS_INGEST_PHASES=1`, like the three in `phases`.
    pub read_ns: u64,
    /// Wall time in `prepare_batch`, which is where the worker threads are.
    ///
    /// Wall, not CPU, so it falls as the batch is spread across cores, the
    /// same reason `seal_secs` is wall. `phases.prepare_ns` is the
    /// single-threaded figure and stays zero on this path.
    pub prepare_ns: u64,
    /// Where the per-record path spent its time. See [`crate::mined::Phases`].
    pub phases: crate::mined::Phases,
    /// What the miner's leaf scan cost. Free, and always filled in.
    pub scan: logpress_codec::drain::ScanStats,
    /// Clusters the miner holds, at or above the template count.
    pub clusters: u64,
}

/// Ingest a plain log file through the mined path.
///
/// This exists so the storage comparison can be apples to apples: SigNoz is
/// given raw log lines, so logpress must be given the same bytes instead of
/// the pre-structured records its own SDK would send. The pipeline itself
/// lives in [`crate::mined`], shared with the offline harness that sweeps
/// configurations, so those measurements are of the path that really runs.
pub fn ingest_file(
    dir: &std::path::Path,
    path: &std::path::Path,
    service: &str,
    max_events: Option<usize>,
    cfg: &Config,
) -> Result<FileSummary> {
    let mut store = Store::open_with(dir, &cfg.storage)?;
    let block_cfg = cfg.block_config();
    let mut mined = MinedIngest::restore(
        BlockConfig {
            // `--max-events` is a per-invocation override of the configured
            // value, for tests that need several blocks out of a short file.
            max_events: max_events.unwrap_or(block_cfg.max_events),
            ..block_cfg
        },
        cfg.drain_config(),
        PromoteConfig::from_config(cfg),
        service,
        store.load_templates()?,
        store.load_keys()?,
        store.load_global_dict()?,
    )?;
    let mut persisted = mined.templates().len();
    let mut persisted_global = mined.global().len();
    let mut summary = FileSummary::default();

    let mut capture = Capture::from_config(cfg);
    let mut counters = store.load_ingest_counters()?;
    let mut published = counters;

    let f = std::fs::File::open(path)?;
    let timed = logpress_codec::drain::phases_on();
    let threads = cfg.ingest.effective_threads();
    let mut records = Records::new(std::io::BufReader::with_capacity(1 << 20, f));
    // Read a batch, analyse it across threads, then push it in order.
    //
    // `prepare` is pure (it reads no builder, no miner and no clock), so it
    // runs across threads. Everything after it has to happen in arrival
    // order, because the miner mints template ids as `templates.len()`, so
    // the batch is pushed strictly in file order and no stored byte moves.
    let mut batch: Vec<String> = Vec::with_capacity(crate::mined::PREPARE_BATCH);
    loop {
        batch.clear();
        let t = timed.then(std::time::Instant::now);
        for record in records.by_ref().take(crate::mined::PREPARE_BATCH) {
            let record = record?;
            summary.raw_bytes += record.len() as u64 + 1;
            summary.records += 1;
            batch.push(record);
        }
        if let Some(t) = t {
            summary.read_ns += t.elapsed().as_nanos() as u64;
        }
        if batch.is_empty() {
            break;
        }

        let t = timed.then(std::time::Instant::now);
        let prepared = crate::mined::prepare_batch(&mut batch, threads);
        if let Some(t) = t {
            summary.prepare_ns += t.elapsed().as_nanos() as u64;
        }

        for p in prepared {
            // A line read from a file carries no trace id: the mined path
            // has nowhere to read one from. Counted anyway, since "none of
            // these lines has one" is a true and useful answer about a
            // store's trace coverage, not a gap that would understate it.
            counters.observe(false);
            // The severity `prepare` already decided, not a second pass
            // over the same text.
            if capture.is_on() {
                let severity = p.severity();
                if !capture.admits(severity) {
                    let shape = capture
                        .keep_new_templates
                        .then(|| mined_shape_key(service, severity, p.record()));
                    if !capture.keep_below(shape) {
                        counters.note_drop(severity);
                        summary.dropped += 1;
                        continue;
                    }
                }
            }
            let pushed = mined.push_prepared(p)?;
            if pushed == Pushed::BlockFull {
                flush(
                    &mut mined,
                    &mut store,
                    &mut summary,
                    &mut persisted,
                    &mut persisted_global,
                )?;
            }
        }
    }
    flush(
        &mut mined,
        &mut store,
        &mut summary,
        &mut persisted,
        &mut persisted_global,
    )?;

    store.save_ingest_counters(&mut published, &counters)?;
    summary.templates = mined.templates().len() as u64;
    summary.overflow = mined.templates().iter().filter(|t| t.overflow).count() as u64;
    summary.phases = mined.phases();
    summary.scan = mined.scan_stats();
    summary.clusters = mined.cluster_count() as u64;
    Ok(summary)
}

/// Seal the open block and store it, along with the id tables it cites.
///
/// Templates, keys and global entries all go before the block that names them,
/// so a crash can never leave an undecodable block.
fn flush(
    mined: &mut MinedIngest,
    store: &mut Store,
    summary: &mut FileSummary,
    persisted: &mut usize,
    persisted_global: &mut usize,
) -> Result<()> {
    if mined.is_empty() {
        return Ok(());
    }
    if mined.templates().len() > *persisted {
        store.save_templates(mined.templates(), *persisted)?;
        *persisted = mined.templates().len();
    }
    let pending_keys = mined.take_pending_keys();
    if !pending_keys.is_empty() {
        store.save_keys(&pending_keys)?;
    }
    store.save_global_dict(mined.global().entries(), *persisted_global)?;
    *persisted_global = mined.global().len();

    let started = Instant::now();
    let sealed = mined.seal()?;
    summary.seal_secs += started.elapsed().as_secs_f64();
    store.write_block(&sealed)?;
    summary.blocks += 1;
    Ok(())
}
