//! The baseline engine, compiled and exercised as a target of its own.
//!
//! The cases below are the ones that read as statements about real logs and
//! real operators rather than about the functions.

use logpress_detect::baseline::{
    Baseline, Confidence, Level, Options, Position, DEFAULT_WARM_VISITS,
};

/// Minutes since the epoch, counted from the first Monday after it.
fn minute_at(week: u32, day: u32, hour: u32, minute: u32) -> u32 {
    ((4 + week * 7 + day) * 24 + hour) * 60 + minute
}

/// A day-shaped workload: quiet at night, busy in the afternoon, lighter at
/// the weekend, without the noise, so assertions are about the mechanism
/// and not a seed.
fn diurnal(week: u32, day: u32, hour: u32) -> u64 {
    let peak = if (9..18).contains(&hour) { 400 } else { 40 };
    let weekend = if day >= 5 { 72 } else { 100 };
    let _ = week;
    peak * weekend / 100
}

fn train(weeks: u32) -> Baseline {
    let mut base = Baseline::new(Options::default());
    for week in 0..weeks {
        for day in 0..7 {
            for hour in 0..24 {
                for minute in 0..60 {
                    base.observe(
                        "checkout",
                        minute_at(week, day, hour, minute),
                        diurnal(week, day, hour),
                    );
                }
            }
        }
    }
    base
}

/// The claim the three detectors behind this need to be able to trust: a
/// baseline that has not seen enough is never mistaken for one that has.
///
/// This is the gate. If a caller can read a band without also reading how much
/// history it rests on, every detector built on this inherits a silent
/// confidence it did not earn.
#[test]
fn a_caller_can_always_tell_i_do_not_know_yet_from_this_is_normal() {
    let cold = Baseline::new(Options::default());
    let one_week = train(1);
    let warm = train(DEFAULT_WARM_VISITS + 2);

    let when = minute_at(30, 1, 14, 0);
    let normal = diurnal(0, 1, 14);

    let a = cold.judge("checkout", when, normal);
    let b = one_week.judge("checkout", when, normal);
    let c = warm.judge("checkout", when, normal);

    assert_eq!(a.confidence, Confidence::Unknown);
    assert_eq!(b.confidence, Confidence::Provisional);
    assert_eq!(c.confidence, Confidence::Established);

    // The three are distinguishable without reading the confidence field too,
    // because the prose a person sees has to carry it as well.
    assert!(a.explain().contains("no history"), "{}", a.explain());
    assert!(b.explain().contains("provisional"), "{}", b.explain());
    assert!(!c.explain().contains("provisional"), "{}", c.explain());
}

/// Warm-up is measured in visits to a bucket, and for hour-of-week a visit is
/// a week. This pins the arithmetic that makes the published warm-up figure
/// mean what it says.
#[test]
fn eight_visits_to_an_hour_of_week_bucket_is_eight_weeks() {
    let base = train(DEFAULT_WARM_VISITS);
    let when = minute_at(0, 1, 14, 0);
    assert_eq!(
        base.visits("checkout", Level::HourOfWeek, when),
        DEFAULT_WARM_VISITS
    );
    assert_eq!(
        base.visits("checkout", Level::HourOfDay, when),
        DEFAULT_WARM_VISITS * 7,
        "the same wall clock is seven times the evidence one level up"
    );
    assert_eq!(
        base.visits("checkout", Level::AllTime, when),
        DEFAULT_WARM_VISITS * 7 * 24
    );
}

/// A flat average over a week puts the afternoon peak and the small hours
/// in one number, so every weekday morning would be an anomaly.
#[test]
fn a_flat_average_would_call_every_weekday_afternoon_an_anomaly_and_this_does_not() {
    let base = train(DEFAULT_WARM_VISITS + 2);
    let busy_hour = minute_at(30, 1, 14, 0);
    let quiet_hour = minute_at(30, 1, 3, 0);

    let busy = base.judge("checkout", busy_hour, diurnal(0, 1, 14));
    assert_eq!(busy.level, Level::HourOfWeek);
    assert_eq!(busy.position, Some(Position::Inside), "{}", busy.explain());

    // The same rate at 03:00 is not normal, and the flat average cannot say so.
    let misplaced = base.judge("checkout", quiet_hour, diurnal(0, 1, 14));
    assert_eq!(
        misplaced.position,
        Some(Position::Above),
        "{}",
        misplaced.explain()
    );
}

/// The weekend is a different shape from a weekday, which is the half of the
/// weekly pattern an hour-of-day bucket cannot hold.
#[test]
fn saturday_is_its_own_bucket_and_a_weekday_rate_on_it_reads_high() {
    let base = train(DEFAULT_WARM_VISITS + 2);
    let saturday_afternoon = minute_at(30, 5, 14, 0);
    let weekday_rate = diurnal(0, 1, 14);
    let weekend_rate = diurnal(0, 5, 14);
    assert!(weekend_rate < weekday_rate);

    let normal = base.judge("checkout", saturday_afternoon, weekend_rate);
    assert_eq!(normal.position, Some(Position::Inside));
    assert!(normal.bucket.starts_with("Saturday"), "{}", normal.bucket);
}

/// A brand new service must not silently inherit another one's history.
#[test]
fn a_service_deployed_today_has_its_own_empty_history() {
    let mut base = train(DEFAULT_WARM_VISITS + 2);
    let when = minute_at(30, 1, 14, 0);
    assert_eq!(
        base.judge("checkout", when, 360).confidence,
        Confidence::Established
    );
    assert_eq!(
        base.judge("brand-new", when, 360).confidence,
        Confidence::Unknown
    );

    // And one hour in, it can speak, but only from the coarsest level.
    for minute in 0..60 {
        base.observe("brand-new", minute_at(30, 1, 13, minute), 5);
    }
    let first = base.judge("brand-new", when, 5);
    assert_eq!(first.confidence, Confidence::Provisional);
    assert_eq!(first.level, Level::AllTime);
}

/// The baseline's sentence, produced end to end.
#[test]
fn the_output_shows_its_evidence_rather_than_asserting_a_verdict() {
    let base = train(DEFAULT_WARM_VISITS + 2);
    let verdict = base.judge("checkout", minute_at(30, 1, 14, 0), 5100);
    let text = verdict.explain();

    assert!(text.contains("Tuesday 14:00"), "{text}");
    assert!(text.contains("this is 5100"), "{text}");
    assert!(text.contains("visits"), "{text}");
    assert_eq!(verdict.position, Some(Position::Above));

    let band = verdict.band.expect("a warm baseline has a band");
    assert!(band.observations > 0.0);
    assert!(band.visits >= DEFAULT_WARM_VISITS);
    assert!(band.low <= band.high, "{} to {}", band.low, band.high);
}

/// The store keeps only non-empty minutes, so a caller reading `rollup_1m` has
/// to fill the gaps. This is the case that goes wrong when it does not: a
/// baseline that never sees the empty minutes believes the machine is always
/// busy.
#[test]
fn a_mostly_idle_signal_is_only_learnt_correctly_if_the_empty_minutes_are_fed_in() {
    let mut filled = Baseline::new(Options::default());
    let mut sparse = Baseline::new(Options::default());
    for week in 0..DEFAULT_WARM_VISITS + 2 {
        for minute in 0..60 {
            let count = if minute % 12 == 0 { 30 } else { 0 };
            filled.observe("ras", minute_at(week, 1, 14, minute), count);
            if count > 0 {
                sparse.observe("ras", minute_at(week, 1, 14, minute), count);
            }
        }
    }
    let when = minute_at(30, 1, 14, 0);
    assert_eq!(
        filled.judge("ras", when, 0).position,
        Some(Position::Inside),
        "an idle minute is the common case for this signal"
    );
    assert_eq!(
        sparse.judge("ras", when, 0).position,
        Some(Position::Below),
        "dropping the empty minutes turns silence into an alert"
    );
}
