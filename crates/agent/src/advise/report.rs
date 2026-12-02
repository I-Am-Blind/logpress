//! What one run decided, in the shape it is serialised.

use super::*;

#[derive(Debug, Clone, Serialize)]
pub(super) struct EncodingReport {
    pub(super) blocks_analysed: usize,
    pub(super) columns_analysed: usize,
    pub(super) missed_columns: usize,
    pub(super) missed_columns_conservative: usize,
    pub(super) conservative_saving_bytes: u64,
    /// Stored bytes below which zstd frame overhead decides the comparison,
    /// independent of encoding; see `COLUMN_SIZE_FLOOR`.
    pub(super) column_size_floor: usize,
    pub(super) columns_above_floor: usize,
    pub(super) missed_columns_conservative_above_floor: usize,
    pub(super) conservative_saving_bytes_above_floor: u64,
    /// Stored bytes of the analysed columns: the base the conservative saving
    /// is a fraction of.
    pub(super) analysed_stored_bytes: u64,
    pub(super) kinds: Vec<KindReport>,
    pub(super) fixed_roles: Vec<FixedRoleReport>,
    /// The worst mis-encoded columns, worst first, capped by `--top` (0 = all).
    /// The aggregates above are over every analysed column regardless.
    pub(super) columns: Vec<ColumnFinding>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct Recommendation {
    pub(super) max_events: usize,
    pub(super) zstd_level: i32,
    /// Measured by ingesting the sample at this configuration.
    pub(super) stored_bytes: u64,
    pub(super) seconds: f64,
    pub(super) baseline_max_events: usize,
    pub(super) baseline_zstd_level: i32,
    pub(super) baseline_stored_bytes: u64,
    pub(super) baseline_seconds: f64,
    pub(super) saving_bytes: i64,
    pub(super) saving_pct: f64,
    pub(super) ingest_time_change_pct: f64,
    /// Additional bytes a perfect per-column encoder would have saved, measured
    /// on the analysed columns. Needs a codec change, not a config change.
    pub(super) encoding_headroom_bytes: u64,
    pub(super) encoding_headroom_pct_of_analysed: f64,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct Report {
    pub(super) file: String,
    pub(super) file_bytes: u64,
    pub(super) sample_bytes: u64,
    pub(super) sample_truncated: bool,
    pub(super) records: u64,
    pub(super) default_max_events: usize,
    pub(super) default_zstd_level: i32,
    pub(super) encoding: EncodingReport,
    /// The shipped defaults, measured. Also appears in `block_size_sweep`.
    pub(super) baseline: RunMeasurement,
    pub(super) block_size_sweep: Vec<RunMeasurement>,
    pub(super) zstd_level_sweep: Vec<RunMeasurement>,
    pub(super) recommendation: Recommendation,
}
