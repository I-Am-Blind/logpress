//! Reading a bounded sample of the input, and measuring one ingest of
//! it at a given block size and zstd level.

use super::*;

/// Records read from the file, folded the way `ingest_file` folds them: the
/// same reader, so there is nothing to keep in step.
pub(super) struct Sample {
    pub(super) records: Vec<String>,
    /// Bytes those records occupied as text, counted as `ingest_file` counts
    /// them, so the ratio here matches the ratio reported elsewhere.
    pub(super) raw_bytes: u64,
    pub(super) file_bytes: u64,
    pub(super) truncated: bool,
}

/// Read up to `cap` bytes of `path` into records.
pub(super) fn read_sample(path: &std::path::Path, cap: u64) -> Result<Sample> {
    let file_bytes = std::fs::metadata(path)
        .with_context(|| format!("stat {}", path.display()))?
        .len();
    let f = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut reader = Records::capped(std::io::BufReader::with_capacity(1 << 20, f), cap);

    let mut records = Vec::new();
    let mut raw_bytes = 0u64;
    for record in &mut reader {
        let record = record?;
        raw_bytes += record.len() as u64 + 1;
        records.push(record);
    }
    Ok(Sample {
        records,
        raw_bytes,
        file_bytes,
        truncated: reader.truncated(),
    })
}

/// End-to-end measurement of one `(max_events, zstd_level)` configuration.
#[derive(Debug, Clone, Serialize)]
pub(super) struct RunMeasurement {
    pub(super) max_events: usize,
    pub(super) zstd_level: i32,
    /// Sum of sealed block payload lengths: the same number `Store::stats`
    /// reports as `stored_bytes`, since a block is stored verbatim.
    pub(super) stored_bytes: u64,
    /// Of which, per-block header and column directory.
    pub(super) header_bytes: u64,
    pub(super) blocks: u64,
    pub(super) events: u64,
    pub(super) templates: u64,
    pub(super) seconds: f64,
    pub(super) ratio_vs_raw: f64,
}

/// Ingest the sample through the mined path with `cfg`, in memory.
///
/// This is `ingest::ingest_file` minus the SQLite store: the same
/// [`MinedIngest`] object, so there is no second pipeline to drift.
/// `baseline_bytes_match_a_real_ingest_file_run` in the test suite still pins
/// the two commands together end to end.
pub(super) fn run_config(
    sample: &Sample,
    cfg: BlockConfig,
    drain: DrainConfig,
    promote: logpress_ingest::PromoteConfig,
    service: &str,
    mut on_block: impl FnMut(&SealedBlock, &GlobalDict) -> Result<()>,
) -> Result<RunMeasurement> {
    let started = Instant::now();
    // Same starting state as `ingest_file` against an empty data dir,
    // including miner tuning: both commands must mine with the same
    // `DrainConfig`.
    let mut mined = MinedIngest::new(cfg, drain, promote, service)?;

    let mut stored_bytes = 0u64;
    let mut header_bytes = 0u64;
    let mut blocks = 0u64;
    let mut events = 0u64;

    let mut seal = |mined: &mut MinedIngest,
                    on_block: &mut dyn FnMut(&SealedBlock, &GlobalDict) -> Result<()>|
     -> Result<()> {
        let sealed = mined.seal()?;
        stored_bytes += sealed.payload.len() as u64;
        header_bytes += sealed.header_bytes as u64;
        blocks += 1;
        on_block(&sealed, mined.global())
    };

    for record in &sample.records {
        let pushed = mined.push(record.clone())?;
        events += 1;
        if pushed == Pushed::BlockFull {
            seal(&mut mined, &mut on_block)?;
        }
    }
    if !mined.is_empty() {
        seal(&mut mined, &mut on_block)?;
    }

    Ok(RunMeasurement {
        max_events: cfg.max_events,
        zstd_level: cfg.zstd_level,
        stored_bytes,
        header_bytes,
        blocks,
        events,
        templates: mined.templates().len() as u64,
        seconds: started.elapsed().as_secs_f64(),
        ratio_vs_raw: sample.raw_bytes as f64 / stored_bytes.max(1) as f64,
    })
}
