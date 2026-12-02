//! Everything one run decided, before it is printed.

use super::*;

/// Everything one run decided, before it is printed.
#[derive(Debug)]
pub struct Report {
    pub classes: Vec<Class>,
    pub window: (u64, u64),
    pub trained_from: u64,
    pub reduced: findings::Reduced,
    pub reads: Reads,
    /// Signal name per subject id, so a card can say what it is about.
    pub names: BTreeMap<u64, String>,
    pub service_names: BTreeMap<u32, String>,
    /// One line per signal: the band that applies at the end of the window.
    pub bands: Vec<BandRow>,
    /// What the path registry saw, when `--paths` was on.
    pub paths: Option<Paths>,
    /// What the application declared, when `--declared` was on.
    pub declared: Option<DeclaredSeen>,
    /// The baseline settings this run used, read back from the baseline
    /// itself, not from the flags, so what is printed is what ran.
    pub settings: baseline::Options,
    /// Suppression rules in force, as `(service, subject, reason)`.
    pub suppressions: Vec<(u32, u64, String)>,
    pub elapsed_ms: f64,
}

/// What the baseline holds for one signal, for `--bands`.
#[derive(Debug)]
pub struct BandRow {
    pub signal: String,
    pub level: Level,
    pub confidence: Confidence,
    pub explanation: String,
    /// Buckets at the finest level that hold anything at all.
    pub covered: usize,
    /// Visits to the bucket this band came from. For an hour-of-week bucket
    /// that is weeks, so warm-up is measured in months.
    pub visits: u32,
    /// The distribution behind the band, for `--bands --json`.
    pub bins: Vec<f32>,
}

/// The band each signal is sitting on at the end of the window.
pub(super) fn band_rows(base: &Baseline, until: u64) -> Vec<BandRow> {
    let minute = bucket_of(until);
    let mut signals: Vec<String> = base.signals().map(str::to_string).collect();
    signals.sort();
    signals
        .into_iter()
        .map(|signal| {
            let verdict = base.judge(&signal, minute, 0);
            let bins = base
                .rows()
                .find(|(s, level, bucket, _)| {
                    *s == signal
                        && *level == verdict.level
                        && *bucket == verdict.level.bucket_of(minute)
                })
                .map(|(_, _, _, bins)| bins.to_vec())
                .unwrap_or_default();
            BandRow {
                covered: base.covered(&signal, Level::HourOfWeek),
                visits: base.visits(&signal, verdict.level, minute),
                // `Verdict::explain` ends by saying where the observed
                // count sat, but this view has no observation: the probe
                // is a zero, so that tail would read "this is 0" on every
                // line and mean nothing.
                explanation: verdict
                    .explain()
                    .split("; this is")
                    .next()
                    .unwrap_or_default()
                    .to_string(),
                level: verdict.level,
                confidence: verdict.confidence,
                signal,
                bins,
            }
        })
        .collect()
}
