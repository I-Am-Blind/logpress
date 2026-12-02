//! Resource drift: a metric series' step size, and a reading outside it.

use super::*;

/// The minute bucket a timestamp falls in, saturating the way
/// `store::bucket_of` does.
pub(super) fn minute_of(ts_nanos: u64) -> u32 {
    (ts_nanos / MINUTE_NANOS).min(u32::MAX as u64) as u32
}

/// Readings kept before a metric series' step size is fixed.
///
/// The step has to be chosen from data, not guessed, and chosen once: a
/// series whose step moved would have a band measured in two different
/// units. A hundred readings is a hundred minutes of one series, short
/// enough that the detector is not blind for a day and long enough that one
/// outlier does not set the scale.
const READINGS_BEFORE_STEP: usize = 100;

/// One metric reading, as the block scan read it back.
#[derive(Debug)]
pub struct Reading {
    pub at_nanos: u64,
    pub service: u32,
    /// The metric's name, which is the first word of the row's body.
    pub series: String,
    pub value: f64,
}

/// How many of the series' own units one baseline unit is.
///
/// A baseline bins whole numbers and reaches 1,048,575 of them; a metric is a
/// real number that might be 0.85 or 4.3 billion. So each series is counted in
/// a step of its own, chosen from its own readings and reported alongside every
/// number derived from it.
///
/// The step keeps about three significant figures of the typical reading. Finer
/// than that is below what any band here can resolve; coarser loses a real
/// change. A series whose readings are all zero gets a step of one, which is
/// the identity and costs nothing.
pub(super) fn step_for(readings: &[f64]) -> f64 {
    let mut usable: Vec<f64> = readings
        .iter()
        .copied()
        .filter(|v| v.is_finite() && *v > 0.0)
        .collect();
    if usable.is_empty() {
        return 1.0;
    }
    usable.sort_by(f64::total_cmp);
    let median = usable[usable.len() / 2];
    let step = 10f64.powf(median.log10().floor() - 2.0);
    if step.is_finite() && step > 0.0 {
        step
    } else {
        1.0
    }
}

/// A reading in whole baseline units.
///
/// Negative readings clamp to zero: a baseline counts occurrences, so it
/// has no bin below zero, and a gauge that goes negative (a temperature
/// difference, a clock skew) is a signal this cannot watch. A real limit,
/// not papered over.
pub(super) fn units_of(value: f64, step: f64) -> u64 {
    if !value.is_finite() || value <= 0.0 {
        return 0;
    }
    (value / step).round().max(0.0) as u64
}

/// A metric's own value, minute by minute, against what that value normally is.
///
/// A minute's reading is the mean of the points that arrived in it. A gauge is
/// a level rather than a count, so adding two readings of a pool's depth gives
/// a number that never existed; averaging them gives the minute's level, which
/// is what a band is about.
pub fn metric_detector(
    readings: &[Reading],
    base: &mut Baseline,
    names: &mut BTreeMap<u64, String>,
    report_min: u32,
    out: &mut Vec<Finding>,
) {
    value_detector(readings, Class::Metrics, base, names, report_min, out);
}

/// One series' value per minute against what that value normally is, for
/// whichever class asked.
///
/// Shared by [`Class::Metrics`] and [`Class::Baselines`]: a scraped gauge
/// and a number the application declared are the same problem once the
/// value is in hand, a real number with no fixed threshold compared against
/// its own history. Only the word on the card differs.
pub(super) fn value_detector(
    readings: &[Reading],
    class: Class,
    base: &mut Baseline,
    names: &mut BTreeMap<u64, String>,
    report_min: u32,
    out: &mut Vec<Finding>,
) {
    /// A minute's running total and how many readings went into it.
    type Minute = (f64, u64);
    let mut by_series: BTreeMap<(u32, &str), BTreeMap<u32, Minute>> = BTreeMap::new();
    for r in readings {
        let e = by_series
            .entry((r.service, r.series.as_str()))
            .or_default()
            .entry(minute_of(r.at_nanos))
            .or_insert((0.0, 0));
        e.0 += r.value;
        e.1 += 1;
    }
    for ((service, series), minutes) in by_series {
        let means: Vec<(u32, f64)> = minutes
            .into_iter()
            .map(|(m, (sum, n))| (m, sum / n as f64))
            .collect();
        let step = step_for(
            &means
                .iter()
                .take(READINGS_BEFORE_STEP)
                .map(|(_, v)| *v)
                .collect::<Vec<_>>(),
        );
        // A gauge is a level: a minute with no reading is a minute nobody
        // measured, not a minute at zero, so only minutes with a reading
        // are fed in (the opposite of what a row counter wants).
        let dense: Vec<(u32, u64)> = means
            .iter()
            .map(|(m, v)| (*m, units_of(*v, step)))
            .collect();
        let mut w = Watched::counts(series.to_string(), service, class, "per reading");
        w.step = step;
        names.insert(w.subject, series.to_string());
        judge_forward(base, &w, &dense, report_min, out);
    }
}
