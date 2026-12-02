//! Baselines: what a signal normally does, so something else can say what it
//! is not.
//!
//! Folds `(minute, count)` pairs from `rollup_1m` into a decaying histogram
//! per hour-of-week bucket, and answers from the finest bucket that has
//! enough evidence. No block is ever decoded here. There is no decision: a
//! [`Verdict`] carries the band and the evidence it rests on, and whether
//! that is worth an alert is somebody else's call.

use std::collections::HashMap;

/// Weight kept per visit to a bucket. `1.0` remembers everything.
///
/// At one visit a week, evidence is scarce enough that forgetting it costs
/// more than a slow adjustment to a permanent change in volume.
pub(crate) const DEFAULT_DECAY: f32 = 1.0;

/// Share of minutes a band is asked to contain: the out-of-band rate is
/// roughly one minus this, by construction. That control is why a quantile
/// band is used instead of `mean ± kσ`.
pub const DEFAULT_COVERAGE: f32 = 0.998;

/// Visits before a bucket is trusted to speak for itself.
///
/// For [`Level::HourOfWeek`] a visit is a week, so eight visits is eight
/// weeks: long enough that the ladder exists to answer sooner from a
/// coarser level in the meantime.
pub const DEFAULT_WARM_VISITS: u32 = 8;

/// How the histogram is cut up: bins per power of two, and how many powers.
///
/// Four bins an octave keeps any band edge within 25% of the true quantile,
/// finer than anything a detector acts on. Twenty octaves covers over a
/// million events in a minute.
///
/// Small counts get exact bins instead of shared ones: an octave can't be
/// cut into four until it is at least four wide, so counts below
/// `2 * BINS_PER_OCTAVE` each get a bin of their own. Without that the first
/// two octaves would be empty, and low counts are exactly where resolution
/// matters most for a typical log signal.
const BINS_PER_OCTAVE: usize = 4;
const OCTAVE_SHIFT: u32 = BINS_PER_OCTAVE.trailing_zeros();
const OCTAVES: usize = 20;
/// Counts below this get one bin each.
const LINEAR_LIMIT: u64 = 2 * BINS_PER_OCTAVE as u64;
const BINS: usize = BINS_PER_OCTAVE * (OCTAVES - OCTAVE_SHIFT as usize + 1);

/// Settings for a [`Baseline`]. The defaults are the measured ones.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Options {
    /// Weight kept per visit. `1.0` remembers everything.
    pub decay: f32,
    /// Share of minutes the band should contain.
    pub coverage: f32,
    /// Visits before a bucket counts as established.
    pub warm_visits: u32,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            decay: DEFAULT_DECAY,
            coverage: DEFAULT_COVERAGE,
            warm_visits: DEFAULT_WARM_VISITS,
        }
    }
}

/// How finely a baseline is cut by time. Coarser levels learn sooner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    /// One bucket for the whole signal.
    AllTime,
    /// Twenty-four buckets, one an hour, ignoring which day it is.
    HourOfDay,
    /// A hundred and sixty-eight buckets, one an hour for each day of the week.
    HourOfWeek,
}

impl Level {
    /// Finest first, which is the order the ladder is tried in.
    pub const LADDER: [Level; 3] = [Level::HourOfWeek, Level::HourOfDay, Level::AllTime];

    /// This level's position in [`Level::LADDER`].
    fn slot(self) -> usize {
        match self {
            Level::HourOfWeek => 0,
            Level::HourOfDay => 1,
            Level::AllTime => 2,
        }
    }

    /// How many buckets this level has.
    pub fn buckets(self) -> usize {
        match self {
            Level::AllTime => 1,
            Level::HourOfDay => 24,
            Level::HourOfWeek => 168,
        }
    }

    /// Which bucket a minute falls in.
    ///
    /// `minute` is minutes since the unix epoch, matching `store::bucket_of`.
    /// 1970-01-01 was a Thursday (weekday three from Monday), so the
    /// arithmetic adds `+72` hours to put Monday 00:00 UTC at bucket zero.
    pub fn bucket_of(self, minute: u32) -> usize {
        let hour = minute / 60;
        match self {
            Level::AllTime => 0,
            Level::HourOfDay => (hour % 24) as usize,
            Level::HourOfWeek => ((hour + 72) % 168) as usize,
        }
    }

    /// The name of a bucket, for an explanation a person reads.
    pub fn label(self, bucket: usize) -> String {
        const DAYS: [&str; 7] = [
            "Monday",
            "Tuesday",
            "Wednesday",
            "Thursday",
            "Friday",
            "Saturday",
            "Sunday",
        ];
        match self {
            Level::AllTime => "any time".to_string(),
            Level::HourOfDay => format!("{:02}:00", bucket % 24),
            Level::HourOfWeek => format!("{} {:02}:00", DAYS[(bucket / 24) % 7], bucket % 24),
        }
    }
}

/// A decaying histogram of per-minute counts, in bins a fixed fraction of an
/// octave wide.
///
/// Fixed width, not sparse: it is a fixed-length row of counters, the shape
/// everything else in this store already keeps, and it decays by scaling
/// every bin by one number.
#[derive(Debug, Clone, PartialEq)]
pub struct Histogram {
    bins: [f32; BINS],
    /// Weighted count of minutes folded in.
    weight: f32,
    /// Running sum and sum of squares, for [`Band::typical`] and
    /// [`Band::deviation`]. Nothing decides on these.
    sum: f64,
    sum_squares: f64,
}

impl Default for Histogram {
    fn default() -> Self {
        Histogram {
            bins: [0.0; BINS],
            weight: 0.0,
            sum: 0.0,
            sum_squares: 0.0,
        }
    }
}

/// Which bin a count belongs in.
fn bin_of(count: u64) -> usize {
    if count < LINEAR_LIMIT {
        return count as usize;
    }
    let octave = (63 - count.leading_zeros()) as usize;
    if octave >= OCTAVES {
        return BINS - 1;
    }
    let width_shift = octave as u32 - OCTAVE_SHIFT;
    let sub = ((count >> width_shift) as usize) & (BINS_PER_OCTAVE - 1);
    (octave - OCTAVE_SHIFT as usize) * BINS_PER_OCTAVE + BINS_PER_OCTAVE + sub
}

/// The lowest count that lands in a bin.
fn bin_low(bin: usize) -> u64 {
    if (bin as u64) < LINEAR_LIMIT {
        return bin as u64;
    }
    let above = bin - BINS_PER_OCTAVE;
    let octave = above / BINS_PER_OCTAVE + OCTAVE_SHIFT as usize;
    let sub = (above % BINS_PER_OCTAVE) as u64;
    (BINS_PER_OCTAVE as u64 + sub) << (octave as u32 - OCTAVE_SHIFT)
}

/// The highest count that lands in a bin.
fn bin_high(bin: usize) -> u64 {
    if bin == BINS - 1 {
        return u64::MAX;
    }
    if (bin as u64) < LINEAR_LIMIT {
        return bin as u64;
    }
    let above = bin - BINS_PER_OCTAVE;
    let octave = above / BINS_PER_OCTAVE + OCTAVE_SHIFT as usize;
    bin_low(bin) + (1u64 << (octave as u32 - OCTAVE_SHIFT)) - 1
}

impl Histogram {
    /// Scale everything down, which is one visit's worth of forgetting.
    fn decay(&mut self, factor: f32) {
        if factor >= 1.0 {
            return;
        }
        for bin in self.bins.iter_mut() {
            *bin *= factor;
        }
        self.weight *= factor;
        self.sum *= factor as f64;
        self.sum_squares *= factor as f64;
    }

    /// Fold in one minute's count.
    fn add(&mut self, count: u64) {
        self.bins[bin_of(count)] += 1.0;
        self.weight += 1.0;
        self.sum += count as f64;
        self.sum_squares += (count as f64) * (count as f64);
    }

    /// The bin holding the given share of the weight.
    fn quantile_bin(&self, share: f32) -> usize {
        let target = share * self.weight;
        let mut seen = 0.0;
        for (bin, weight) in self.bins.iter().enumerate() {
            seen += weight;
            if seen >= target {
                return bin;
            }
        }
        BINS - 1
    }

    /// Every bin, for a caller writing the histogram out.
    pub fn bins(&self) -> &[f32] {
        &self.bins
    }
}

/// What a signal normally does in one bucket.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Band {
    /// Lowest count still counted as normal.
    pub low: u64,
    /// Highest count still counted as normal.
    pub high: u64,
    /// The mean, for a sentence a person reads. Not what the band is made of.
    pub typical: f64,
    /// The standard deviation, for the same reason and with the same caveat.
    pub deviation: f64,
    /// Minutes of evidence behind this band, after decay.
    pub observations: f32,
    /// Visits to this bucket. For [`Level::HourOfWeek`] this is weeks.
    pub visits: u32,
}

impl Band {
    /// Where a count sits relative to the band.
    pub fn position(&self, count: u64) -> Position {
        if count < self.low {
            Position::Below
        } else if count > self.high {
            Position::Above
        } else {
            Position::Inside
        }
    }
}

/// Where an observed value sits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Position {
    Below,
    Inside,
    Above,
}

/// How much the answer is worth.
///
/// Makes an unwarmed baseline visible instead of implied; a caller that
/// ignores everything else must still be able to tell these three apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confidence {
    /// No history at all. There is no band and no opinion.
    Unknown,
    /// Answered from a coarser level than the one asked for, because the exact
    /// bucket is still cold. The band is real, but it is not this hour's band.
    Provisional,
    /// The hour-of-week bucket has been visited [`Options::warm_visits`] times
    /// and speaks for itself.
    Established,
}

/// One answer: the band, where the value sits, and what that rests on.
#[derive(Debug, Clone, PartialEq)]
pub struct Verdict {
    /// Which level of the ladder answered.
    pub level: Level,
    /// The bucket within that level, named for a reader.
    pub bucket: String,
    /// How much the answer is worth.
    pub confidence: Confidence,
    /// The band, absent only when [`Confidence::Unknown`].
    pub band: Option<Band>,
    /// Where the observed count sits, absent for the same reason.
    pub position: Option<Position>,
    /// The count that was judged.
    pub observed: u64,
}

impl Verdict {
    /// One sentence, the way a person would say it.
    pub fn explain(&self) -> String {
        match (&self.band, self.confidence) {
            (None, _) => format!(
                "no history for {}; observed {} a minute",
                self.bucket, self.observed
            ),
            (Some(band), confidence) => {
                let hedge = match confidence {
                    Confidence::Established => "",
                    Confidence::Provisional => ", provisional",
                    Confidence::Unknown => "",
                };
                format!(
                    "normal for {} is {:.0} plus or minus {:.0} a minute, usually {} to {} \
                     ({} minutes over {} visits{}); this is {}",
                    self.bucket,
                    band.typical,
                    band.deviation,
                    band.low,
                    band.high,
                    band.observations.round() as u64,
                    band.visits,
                    hedge,
                    self.observed,
                )
            }
        }
    }
}

/// One signal's history, at all three levels of the ladder.
#[derive(Debug, Clone)]
struct Series {
    /// Indexed by [`Level::LADDER`] position: histogram per bucket.
    levels: [Vec<Histogram>; 3],
    /// Last hour folded into each bucket, so decay happens once a visit and not
    /// once a minute.
    last_hour: [Vec<u32>; 3],
    /// Visits to each bucket.
    visits: [Vec<u32>; 3],
}

impl Series {
    fn new() -> Self {
        let sized = |level: Level| vec![Histogram::default(); level.buckets()];
        let hours = |level: Level| vec![u32::MAX; level.buckets()];
        let zeros = |level: Level| vec![0u32; level.buckets()];
        Series {
            levels: [
                sized(Level::HourOfWeek),
                sized(Level::HourOfDay),
                sized(Level::AllTime),
            ],
            last_hour: [
                hours(Level::HourOfWeek),
                hours(Level::HourOfDay),
                hours(Level::AllTime),
            ],
            visits: [
                zeros(Level::HourOfWeek),
                zeros(Level::HourOfDay),
                zeros(Level::AllTime),
            ],
        }
    }
}

/// Baselines for a set of named signals.
///
/// A signal is whatever the caller wants one line about: a service, a
/// service and a severity, a declared `logpress.anomaly.name`. This holds no
/// opinion about what should be baselined.
#[derive(Debug, Clone)]
pub struct Baseline {
    options: Options,
    series: HashMap<String, Series>,
}

impl Baseline {
    /// An empty baseline, which answers [`Confidence::Unknown`] to everything.
    pub fn new(options: Options) -> Self {
        Baseline {
            options,
            series: HashMap::new(),
        }
    }

    /// The settings in force, so a report can print them.
    pub fn options(&self) -> Options {
        self.options
    }

    /// Fold one minute of one signal into the history.
    ///
    /// `minute` is minutes since the unix epoch, matching `rollup_1m`'s
    /// `bucket_min`. Minutes may arrive in any order: decay is keyed on the
    /// hour a bucket last saw, not on arrival order, so a replay and a live
    /// feed produce the same state.
    ///
    /// **A minute with no events is a zero and must be passed as one.**
    /// `rollup_1m` stores only non-empty minutes, so a caller reading it must
    /// fill the gaps; skipping them teaches the baseline that the signal is
    /// always busy.
    pub fn observe(&mut self, signal: &str, minute: u32, count: u64) {
        let decay = self.options.decay;
        let series = self
            .series
            .entry(signal.to_string())
            .or_insert_with(Series::new);
        let hour = minute / 60;
        for (slot, level) in Level::LADDER.iter().enumerate() {
            let bucket = level.bucket_of(minute);
            if series.last_hour[slot][bucket] != hour {
                series.levels[slot][bucket].decay(decay);
                series.last_hour[slot][bucket] = hour;
                series.visits[slot][bucket] += 1;
            }
            series.levels[slot][bucket].add(count);
        }
    }

    /// The band for one signal at one minute, from the finest level that has
    /// enough evidence.
    ///
    /// Returns the level that answered alongside the band, because a band
    /// without its level is a number a caller cannot check.
    pub fn band_at(&self, signal: &str, minute: u32) -> Option<(Level, Band)> {
        let series = self.series.get(signal)?;
        for (slot, level) in Level::LADDER.iter().enumerate() {
            let bucket = level.bucket_of(minute);
            let visits = series.visits[slot][bucket];
            let histogram = &series.levels[slot][bucket];
            if histogram.weight < 1.0 {
                continue;
            }
            let established = *level == Level::HourOfWeek && visits >= self.options.warm_visits;
            let coarsest = *level == Level::AllTime;
            if established || coarsest || visits >= self.options.warm_visits {
                return Some((*level, self.band_of(histogram, visits)));
            }
        }
        None
    }

    /// Judge one observed count against its own history.
    ///
    /// This does not fold the count in. A caller deciding whether a minute is
    /// normal and then recording it does both, in that order; the split is so
    /// that a value is never judged against a band it is already part of.
    pub fn judge(&self, signal: &str, minute: u32, count: u64) -> Verdict {
        match self.band_at(signal, minute) {
            None => Verdict {
                level: Level::HourOfWeek,
                bucket: Level::HourOfWeek.label(Level::HourOfWeek.bucket_of(minute)),
                confidence: Confidence::Unknown,
                band: None,
                position: None,
                observed: count,
            },
            Some((level, band)) => {
                let confidence = if level == Level::HourOfWeek {
                    Confidence::Established
                } else {
                    Confidence::Provisional
                };
                Verdict {
                    level,
                    bucket: level.label(level.bucket_of(minute)),
                    confidence,
                    band: Some(band),
                    position: Some(band.position(count)),
                    observed: count,
                }
            }
        }
    }

    /// Signals with any history, in no particular order.
    pub fn signals(&self) -> impl Iterator<Item = &str> {
        self.series.keys().map(|s| s.as_str())
    }

    /// Every stored bin, for a caller persisting the baseline.
    ///
    /// Yields `(signal, level, bucket, bins)`: a fixed-width row of counters
    /// per bucket, the format the rest of this store already uses.
    pub fn rows(&self) -> impl Iterator<Item = (&str, Level, usize, &[f32])> {
        self.series.iter().flat_map(|(signal, series)| {
            Level::LADDER
                .iter()
                .enumerate()
                .flat_map(move |(slot, level)| {
                    series.levels[slot]
                        .iter()
                        .enumerate()
                        .filter(|(_, histogram)| histogram.weight > 0.0)
                        .map(move |(bucket, histogram)| {
                            (signal.as_str(), *level, bucket, histogram.bins())
                        })
                })
        })
    }

    /// How many buckets hold anything, per level. For a warm-up report.
    pub fn covered(&self, signal: &str, level: Level) -> usize {
        let Some(series) = self.series.get(signal) else {
            return 0;
        };
        series.levels[level.slot()]
            .iter()
            .filter(|histogram| histogram.weight > 0.0)
            .count()
    }

    /// Visits to the bucket a minute falls in, at one level. For a warm-up
    /// report, and for a test that wants to pin the cold case.
    pub fn visits(&self, signal: &str, level: Level, minute: u32) -> u32 {
        let Some(series) = self.series.get(signal) else {
            return 0;
        };
        series.visits[level.slot()][level.bucket_of(minute)]
    }

    fn band_of(&self, histogram: &Histogram, visits: u32) -> Band {
        let tail = (1.0 - self.options.coverage) / 2.0;
        let low = bin_low(histogram.quantile_bin(tail));
        let high = bin_high(histogram.quantile_bin(1.0 - tail));
        let weight = histogram.weight as f64;
        let mean = histogram.sum / weight;
        let variance = (histogram.sum_squares / weight - mean * mean).max(0.0);
        Band {
            low,
            high,
            typical: mean,
            deviation: variance.sqrt(),
            observations: histogram.weight,
            visits,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minutes since the epoch for a given weekday and hour, where day 0 is the
    /// Monday of the first full week after the epoch.
    fn minute_at(week: u32, day: u32, hour: u32, minute: u32) -> u32 {
        // 1970-01-05 was the first Monday.
        const FIRST_MONDAY_DAYS: u32 = 4;
        ((FIRST_MONDAY_DAYS + week * 7 + day) * 24 + hour) * 60 + minute
    }

    fn steady(baseline: &mut Baseline, signal: &str, weeks: u32, day: u32, hour: u32, rate: u64) {
        for week in 0..weeks {
            for minute in 0..60 {
                baseline.observe(signal, minute_at(week, day, hour, minute), rate);
            }
        }
    }

    #[test]
    fn monday_midnight_utc_is_bucket_zero() {
        assert_eq!(Level::HourOfWeek.bucket_of(minute_at(0, 0, 0, 0)), 0);
        assert_eq!(Level::HourOfWeek.bucket_of(minute_at(3, 0, 0, 30)), 0);
        assert_eq!(Level::HourOfWeek.label(0), "Monday 00:00");
    }

    #[test]
    fn tuesday_1400_is_the_bucket_the_docs_name() {
        let bucket = Level::HourOfWeek.bucket_of(minute_at(0, 1, 14, 0));
        assert_eq!(Level::HourOfWeek.label(bucket), "Tuesday 14:00");
    }

    /// A band is read straight off these edges: an off-by-one here is an
    /// off-by-one in every answer.
    #[test]
    fn the_bins_tile_the_range_with_no_gap_and_no_overlap() {
        for bin in 0..BINS - 1 {
            assert!(
                bin_low(bin) <= bin_high(bin),
                "bin {bin} is empty: {} to {}",
                bin_low(bin),
                bin_high(bin)
            );
            assert_eq!(
                bin_high(bin) + 1,
                bin_low(bin + 1),
                "gap or overlap between bin {bin} and {}",
                bin + 1
            );
        }
        for count in [0u64, 1, 2, 3, 7, 8, 12, 100, 4095, 65_536, 1_000_000] {
            let bin = bin_of(count);
            assert!(
                bin_low(bin) <= count && count <= bin_high(bin),
                "{count} fell in bin {bin}, which is {}..={}",
                bin_low(bin),
                bin_high(bin)
            );
        }
    }

    #[test]
    fn a_count_past_the_last_octave_still_lands_somewhere() {
        assert_eq!(bin_of(u64::MAX), BINS - 1);
        assert_eq!(bin_high(BINS - 1), u64::MAX);
    }

    /// An unwarmed baseline has to be distinguishable from a warm one in the
    /// output, not by inference.
    #[test]
    fn an_unwarmed_baseline_says_so_and_a_warm_one_does_not() {
        let mut baseline = Baseline::new(Options::default());
        let cold = minute_at(0, 1, 14, 0);

        // Nothing at all.
        let verdict = baseline.judge("checkout", cold, 500);
        assert_eq!(verdict.confidence, Confidence::Unknown);
        assert!(verdict.band.is_none());
        assert!(verdict.explain().contains("no history"));

        // One week of Tuesdays is not eight, so the answer is real but coarse.
        steady(&mut baseline, "checkout", 1, 1, 14, 12);
        let verdict = baseline.judge("checkout", minute_at(1, 1, 14, 0), 500);
        assert_eq!(verdict.confidence, Confidence::Provisional);
        assert_ne!(verdict.level, Level::HourOfWeek);
        assert!(verdict.band.is_some());
        assert!(verdict.explain().contains("provisional"));

        // Eight makes it established, and the hedge goes away.
        steady(
            &mut baseline,
            "checkout",
            DEFAULT_WARM_VISITS + 1,
            1,
            14,
            12,
        );
        let verdict = baseline.judge("checkout", minute_at(20, 1, 14, 0), 500);
        assert_eq!(verdict.confidence, Confidence::Established);
        assert_eq!(verdict.level, Level::HourOfWeek);
        assert!(!verdict.explain().contains("provisional"));
    }

    #[test]
    fn a_steady_signal_gets_a_band_that_holds_it_and_excludes_a_spike() {
        let mut baseline = Baseline::new(Options::default());
        steady(&mut baseline, "checkout", 12, 1, 14, 12);
        let verdict = baseline.judge("checkout", minute_at(20, 1, 14, 0), 12);
        assert_eq!(verdict.position, Some(Position::Inside));
        assert_eq!(
            baseline
                .judge("checkout", minute_at(20, 1, 14, 0), 510)
                .position,
            Some(Position::Above)
        );
        assert_eq!(
            baseline
                .judge("checkout", minute_at(20, 1, 14, 0), 0)
                .position,
            Some(Position::Below)
        );
    }

    /// The reason the bucket is hour-of-week and not a flat average: a busy
    /// Tuesday afternoon must not be an anomaly just because nights are quiet.
    #[test]
    fn a_busy_hour_is_not_an_anomaly_merely_because_the_average_is_low() {
        let mut baseline = Baseline::new(Options::default());
        for week in 0..12 {
            for hour in 0..24 {
                let rate = if hour == 14 { 500 } else { 5 };
                for day in 0..7 {
                    for minute in 0..60 {
                        baseline.observe("api", minute_at(week, day, hour, minute), rate);
                    }
                }
            }
        }
        let busy = baseline.judge("api", minute_at(20, 1, 14, 0), 500);
        assert_eq!(busy.level, Level::HourOfWeek);
        assert_eq!(busy.position, Some(Position::Inside));

        // The same 500 at 03:00 is not normal, and only the weekly bucket knows.
        let quiet = baseline.judge("api", minute_at(20, 1, 3, 0), 500);
        assert_eq!(quiet.position, Some(Position::Above));
    }

    /// Replay order must not change the answer, because a catch-up walk and a
    /// live feed see the same minutes in different orders.
    #[test]
    fn folding_the_same_minutes_in_a_different_order_gives_the_same_band() {
        let mut forwards = Baseline::new(Options::default());
        let mut backwards = Baseline::new(Options::default());
        let mut minutes: Vec<(u32, u64)> = Vec::new();
        for week in 0..10 {
            for minute in 0..60 {
                minutes.push((minute_at(week, 1, 14, minute), 10 + u64::from(minute % 7)));
            }
        }
        for (minute, count) in &minutes {
            forwards.observe("s", *minute, *count);
        }
        for (minute, count) in minutes.iter().rev() {
            backwards.observe("s", *minute, *count);
        }
        let at = minute_at(20, 1, 14, 0);
        let (level_a, band_a) = forwards.band_at("s", at).expect("band");
        let (level_b, band_b) = backwards.band_at("s", at).expect("band");
        assert_eq!(level_a, level_b);
        assert_eq!((band_a.low, band_a.high), (band_b.low, band_b.high));
        assert_eq!(band_a.visits, band_b.visits);
    }

    /// An empty minute is evidence. A caller that drops it teaches the baseline
    /// the signal is always busy; this pins the difference so nobody "tidies"
    /// the zero-filling away.
    #[test]
    fn a_zero_minute_is_evidence_and_moves_the_band() {
        let busy_only = {
            let mut baseline = Baseline::new(Options::default());
            for week in 0..12 {
                for minute in 0..10 {
                    baseline.observe("s", minute_at(week, 1, 14, minute), 100);
                }
            }
            baseline
        };
        let with_zeros = {
            let mut baseline = Baseline::new(Options::default());
            for week in 0..12 {
                for minute in 0..60 {
                    let count = if minute < 10 { 100 } else { 0 };
                    baseline.observe("s", minute_at(week, 1, 14, minute), count);
                }
            }
            baseline
        };
        let at = minute_at(20, 1, 14, 0);
        let quiet = with_zeros.judge("s", at, 0);
        let loud = busy_only.judge("s", at, 0);
        assert_eq!(
            quiet.position,
            Some(Position::Inside),
            "a mostly-idle hour must count 0 as normal"
        );
        assert_eq!(
            loud.position,
            Some(Position::Below),
            "dropping the empty minutes makes 0 look like an outage"
        );
    }

    #[test]
    fn decay_forgets_an_old_level_and_perfect_memory_does_not() {
        let mut forgetful = Baseline::new(Options {
            decay: 0.5,
            ..Options::default()
        });
        let mut perfect = Baseline::new(Options {
            decay: 1.0,
            ..Options::default()
        });
        for baseline in [&mut forgetful, &mut perfect] {
            steady(baseline, "s", 10, 1, 14, 1000);
            for week in 10..20 {
                for minute in 0..60 {
                    baseline.observe("s", minute_at(week, 1, 14, minute), 10);
                }
            }
        }
        let at = minute_at(30, 1, 14, 0);
        let (_, forgetful_band) = forgetful.band_at("s", at).expect("band");
        let (_, perfect_band) = perfect.band_at("s", at).expect("band");
        assert!(
            forgetful_band.high < perfect_band.high,
            "forgetting must narrow the band onto the new level: {} vs {}",
            forgetful_band.high,
            perfect_band.high
        );
    }

    #[test]
    fn coverage_is_a_setting_and_a_wider_one_gives_a_wider_band() {
        let build = |coverage: f32| {
            let mut baseline = Baseline::new(Options {
                coverage,
                ..Options::default()
            });
            for week in 0..12 {
                for minute in 0..60 {
                    let count = if minute == 0 { 900 } else { 10 };
                    baseline.observe("s", minute_at(week, 1, 14, minute), count);
                }
            }
            baseline
                .band_at("s", minute_at(20, 1, 14, 0))
                .expect("band")
        };
        let (_, narrow) = build(0.90);
        let (_, wide) = build(0.999);
        assert!(
            wide.high > narrow.high,
            "0.999 must reach the rare busy minute where 0.90 does not: {} vs {}",
            wide.high,
            narrow.high
        );
    }

    #[test]
    fn the_ladder_answers_from_the_coarsest_level_that_has_anything() {
        let mut baseline = Baseline::new(Options::default());
        // One hour, once. Only AllTime can speak.
        for minute in 0..60 {
            baseline.observe("s", minute_at(0, 1, 14, minute), 7);
        }
        let verdict = baseline.judge("s", minute_at(0, 1, 15, 0), 7);
        assert_eq!(verdict.level, Level::AllTime);
        assert_eq!(verdict.confidence, Confidence::Provisional);
        assert_eq!(verdict.bucket, "any time");
    }

    #[test]
    fn rows_yield_only_buckets_that_hold_something() {
        let mut baseline = Baseline::new(Options::default());
        for minute in 0..60 {
            baseline.observe("s", minute_at(0, 1, 14, minute), 3);
        }
        let rows: Vec<_> = baseline.rows().collect();
        assert_eq!(rows.len(), 3, "one bucket at each of the three levels");
        assert!(rows.iter().all(|(_, _, _, bins)| bins.len() == BINS));
        assert_eq!(baseline.covered("s", Level::HourOfWeek), 1);
        assert_eq!(baseline.covered("s", Level::AllTime), 1);
    }

    #[test]
    fn a_report_can_print_the_settings_and_list_the_signals_it_holds() {
        let options = Options {
            decay: 1.0,
            ..Options::default()
        };
        let mut baseline = Baseline::new(options);
        assert_eq!(baseline.options(), options);
        assert_eq!(baseline.signals().count(), 0);
        for minute in 0..60 {
            baseline.observe("api", minute_at(0, 1, 14, minute), 4);
            baseline.observe("worker", minute_at(0, 1, 14, minute), 9);
        }
        let mut signals: Vec<&str> = baseline.signals().collect();
        signals.sort_unstable();
        assert_eq!(signals, ["api", "worker"]);
    }

    /// A histogram's weight is the minutes behind it, so sixty minutes folded
    /// in with no decay must weigh sixty.
    #[test]
    fn a_histograms_weight_counts_the_minutes_behind_it() {
        let mut histogram = Histogram::default();
        assert_eq!(histogram.weight, 0.0);
        for _ in 0..60 {
            histogram.add(3);
        }
        assert_eq!(histogram.weight, 60.0);
        histogram.decay(0.5);
        assert_eq!(histogram.weight, 30.0);
        assert_eq!(histogram.bins().len(), BINS);
    }

    #[test]
    fn an_unknown_signal_is_unknown_rather_than_an_error() {
        let baseline = Baseline::new(Options::default());
        let verdict = baseline.judge("never-seen", minute_at(0, 1, 14, 0), 99);
        assert_eq!(verdict.confidence, Confidence::Unknown);
        assert_eq!(verdict.observed, 99);
        assert_eq!(baseline.covered("never-seen", Level::HourOfWeek), 0);
        assert_eq!(baseline.visits("never-seen", Level::HourOfWeek, 0), 0);
    }

    #[test]
    fn a_visit_is_an_hour_not_a_minute() {
        let mut baseline = Baseline::new(Options::default());
        for minute in 0..60 {
            baseline.observe("s", minute_at(0, 1, 14, minute), 1);
        }
        assert_eq!(
            baseline.visits("s", Level::HourOfWeek, minute_at(0, 1, 14, 0)),
            1,
            "sixty minutes in one hour is one visit"
        );
        for minute in 0..60 {
            baseline.observe("s", minute_at(1, 1, 14, minute), 1);
        }
        assert_eq!(
            baseline.visits("s", Level::HourOfWeek, minute_at(0, 1, 14, 0)),
            2
        );
    }

    #[test]
    fn the_explanation_reads_like_the_sentence_the_brief_asked_for() {
        let mut baseline = Baseline::new(Options::default());
        steady(&mut baseline, "checkout", 12, 1, 14, 12);
        let text = baseline
            .judge("checkout", minute_at(20, 1, 14, 0), 510)
            .explain();
        assert!(
            text.starts_with("normal for Tuesday 14:00 is 12 plus or minus 0 a minute"),
            "{text}"
        );
        assert!(text.ends_with("this is 510"), "{text}");
    }
}
