//! The rules' own tests.

use super::*;

/// Minutes since the epoch, counted from the first Monday after it.
fn minute_at(week: u32, day: u32, hour: u32, minute: u32) -> u32 {
    ((4 + week * 7 + day) * 24 + hour) * 60 + minute
}

fn steady(weeks: u32, per_minute: u64) -> Vec<(u32, u64)> {
    let first = minute_at(0, 0, 0, 0);
    (0..weeks * 7 * 24 * 60)
        .map(|i| (first + i, per_minute))
        .collect()
}

fn watched(name: &str) -> Watched {
    Watched::counts(name.to_string(), 1, Class::Volume, "rows a minute")
}

#[test]
fn a_steady_signal_produces_nothing_at_all() {
    let mut base = Baseline::new(Default::default());
    let w = watched("checkout");
    let mut out = Vec::new();
    judge_forward(&mut base, &w, &steady(10, 40), 0, &mut out);
    assert!(out.is_empty(), "{} findings on a flat signal", out.len());
}

/// A spike lasting most of an hour must not train the band that is
/// supposed to catch it, or folding minute by minute would make its last
/// minutes look normal.
#[test]
fn a_spike_lasting_most_of_an_hour_is_reported_for_all_of_it() {
    let mut base = Baseline::new(Default::default());
    let w = watched("checkout");
    let mut minutes = steady(10, 40);
    let spike_from = minutes.len() - 50;
    for m in minutes.iter_mut().skip(spike_from) {
        m.1 = 4_000;
    }
    let mut out = Vec::new();
    judge_forward(&mut base, &w, &minutes, minutes[spike_from].0, &mut out);
    assert_eq!(
        out.len(),
        50,
        "every minute of the spike should be reported"
    );
}

#[test]
fn a_signal_that_goes_quiet_is_a_finding_too() {
    let mut base = Baseline::new(Default::default());
    let w = watched("checkout");
    let mut minutes = steady(10, 400);
    let last = minutes.len() - 1;
    minutes[last].1 = 0;
    let mut out = Vec::new();
    judge_forward(&mut base, &w, &minutes, minutes[last].0, &mut out);
    assert_eq!(out.len(), 1);
    let Evidence::Rate {
        observed, expected, ..
    } = &out[0].evidence
    else {
        panic!("a rate finding");
    };
    assert_eq!(*observed, 0.0);
    assert!(*expected > 300.0, "{expected}");
}

/// A young store has to say so. Two months is a long time to be wrong with
/// a straight face.
#[test]
fn a_finding_from_a_young_store_is_marked_provisional_and_a_warm_one_is_not() {
    let hedged = |weeks: u32| {
        let mut base = Baseline::new(Default::default());
        let w = watched("checkout");
        let mut minutes = steady(weeks, 40);
        let last = minutes.len() - 1;
        minutes[last].1 = 9_000;
        let mut out = Vec::new();
        judge_forward(&mut base, &w, &minutes, minutes[last].0, &mut out);
        assert_eq!(out.len(), 1, "at {weeks} week(s)");
        match &out[0].evidence {
            Evidence::Rate { provisional, .. } => *provisional,
            other => panic!("a rate finding, got {other:?}"),
        }
    };
    assert!(hedged(2), "two weeks of history is not eight visits");
    assert!(!hedged(crate::baseline::DEFAULT_WARM_VISITS + 2));
}

#[test]
fn a_subject_is_the_same_number_every_run() {
    assert_eq!(subject_of("checkout"), subject_of("checkout"));
    assert_ne!(subject_of("checkout"), subject_of("checkout failures"));
    // Pinned, because a suppression rule written today has to match
    // tomorrow and a hash that moves between builds silently unsuppresses.
    assert_eq!(subject_of("checkout"), 0x42fb_b229_c28a_2459);
}

#[test]
fn the_empty_minutes_between_two_readings_are_filled_in() {
    let sparse: BTreeMap<u32, u64> = [(10, 5), (13, 7)].into_iter().collect();
    assert_eq!(
        densify(&sparse),
        vec![(10, 5), (11, 0), (12, 0), (13, 7)],
        "a counter that stores only busy minutes must not teach the \
             baseline that the service is never idle"
    );
}

#[test]
fn nothing_at_all_densifies_to_nothing_rather_than_panicking() {
    assert!(densify(&BTreeMap::new()).is_empty());
}

#[test]
fn a_path_taken_once_is_never_reported_and_the_second_time_it_is() {
    let mut registry = Registry::new(PATH_BUCKET_NANOS);
    let request = |at: u64, trace: u64, steps: &[u32]| RequestPath {
        at_nanos: at,
        trace,
        service: 1,
        steps: steps.iter().copied().map(Step::new).collect(),
    };
    let mut out = Vec::new();
    let mut names = BTreeMap::new();
    path_findings(
        &mut registry,
        Canon::Regions,
        &[request(1_000, 1, &[1, 2, 3])],
        0,
        0,
        &mut names,
        &mut out,
    );
    assert!(out.is_empty(), "one sighting is not a finding");

    path_findings(
        &mut registry,
        Canon::Regions,
        &[request(2_000, 2, &[1, 2, 3])],
        0,
        0,
        &mut names,
        &mut out,
    );
    assert_eq!(out.len(), 1, "the second sighting is");
    assert_eq!(out[0].kind, "first-occurrence");

    path_findings(
        &mut registry,
        Canon::Regions,
        &[request(3_000, 3, &[1, 2, 3])],
        0,
        0,
        &mut names,
        &mut out,
    );
    assert_eq!(out.len(), 1, "and the third is not, it is now a known path");
}

#[test]
fn a_metric_series_is_counted_in_a_step_of_its_own_size() {
    // Half a gigabyte and a CPU fraction are nine orders of magnitude
    // apart; three significant figures puts both within where a band can
    // resolve them.
    for reading in [536_870_912.0, 0.85, 31.0, 4.3e9] {
        let step = step_for(&[reading; 8]);
        let units = units_of(reading, step);
        assert!(
            (100..1_000).contains(&units),
            "{reading} became {units} units"
        );
    }
}

#[test]
fn a_metric_that_never_reads_above_zero_still_has_a_step() {
    assert_eq!(step_for(&[0.0, 0.0]), 1.0);
    assert_eq!(step_for(&[]), 1.0);
    assert_eq!(units_of(-4.0, 1.0), 0, "a baseline has no bin below zero");
    assert_eq!(units_of(f64::NAN, 1.0), 0);
}

fn invariant(at: u64, name: &str, held: bool) -> Declared {
    Declared {
        at_nanos: at,
        service: 1,
        trace: None,
        name: name.to_string(),
        what: DeclaredKind::Invariant { held },
    }
}

fn checkpoint(at: u64, trace: u64, name: &str) -> Declared {
    Declared {
        at_nanos: at,
        service: 1,
        trace: Some(trace),
        name: name.to_string(),
        what: DeclaredKind::Checkpoint,
    }
}

fn declared_findings(records: Vec<Declared>) -> (Vec<Finding>, DeclaredSeen) {
    let mut scan = DeclaredScan::default();
    for d in records {
        scan.observe("checkout", d);
    }
    let mut base = Baseline::new(Default::default());
    let mut names = BTreeMap::new();
    let mut out = Vec::new();
    let seen = scan.findings(&mut base, &mut names, 0, &mut out);
    (out, seen)
}

/// Both outcomes are recorded, so the violation count has a denominator
/// and the card can say a rate instead of a number.
#[test]
fn a_violated_invariant_carries_the_times_it_held_as_well() {
    let mut records: Vec<Declared> = (0..97)
        .map(|i| invariant(i * 1_000, "balance.non_negative", true))
        .collect();
    for i in 0..3 {
        records.push(invariant(
            500_000 + i * 1_000,
            "balance.non_negative",
            false,
        ));
    }
    records.push(invariant(9_000_000, "cart.total_matches_lines", true));

    let (out, seen) = declared_findings(records);
    assert_eq!(out.len(), 1, "only the one that failed is a finding");
    assert_eq!(out[0].kind, "invariant");
    assert_eq!(
        out[0].at_nanos, 500_000,
        "dated from the first violation, not the last"
    );
    let Evidence::Invariant {
        violations,
        occurrences,
        ..
    } = &out[0].evidence
    else {
        panic!("an invariant finding, got {:?}", out[0].evidence);
    };
    assert_eq!((*violations, *occurrences), (3, 100));
    assert_eq!(seen.invariants, 2, "both names were seen");
    assert_eq!(seen.invariant_occurrences, 101);
}

/// An invariant counted over the training range would report a rate nobody
/// asked about: the window is what the reader is looking at.
#[test]
fn an_invariant_is_counted_over_the_window_and_not_over_the_history() {
    let mut scan = DeclaredScan::new((0, 2_000_000), (1_000_000, 2_000_000));
    // Ten thousand quiet holds before the window, then ten checks inside it
    // of which two failed.
    for i in 0..10_000 {
        scan.observe("checkout", invariant(i, "balance.non_negative", true));
    }
    for i in 0..10 {
        let held = i >= 2;
        scan.observe(
            "checkout",
            invariant(1_000_000 + i, "balance.non_negative", held),
        );
    }
    let mut base = Baseline::new(Default::default());
    let mut names = BTreeMap::new();
    let mut out = Vec::new();
    scan.findings(&mut base, &mut names, 0, &mut out);
    assert_eq!(out.len(), 1);
    let Evidence::Invariant {
        violations,
        occurrences,
        ..
    } = &out[0].evidence
    else {
        panic!("an invariant finding");
    };
    assert_eq!(
        (*violations, *occurrences),
        (2, 10),
        "the history is not part of the window's rate"
    );
}

/// The contract's own definition of stopping early, and the reason the
/// denominator is exact: the requests that went on are the control.
#[test]
fn a_request_missing_a_checkpoint_its_peers_have_is_reported_with_its_peers() {
    let mut records = Vec::new();
    for trace in 0..20u64 {
        records.push(checkpoint(trace * 1_000, trace, "cart.validated"));
        records.push(checkpoint(trace * 1_000 + 1, trace, "cart.charged"));
        // Three requests never reach the last one.
        if trace % 7 != 0 {
            records.push(checkpoint(trace * 1_000 + 2, trace, "cart.confirmed"));
        }
    }
    let (out, seen) = declared_findings(records);
    assert_eq!(out.len(), 1, "one fork, one finding: {out:?}");
    assert_eq!(out[0].kind, "stopped-early");
    let Evidence::Missing {
        checkpoint,
        after,
        peers,
        missing,
    } = &out[0].evidence
    else {
        panic!("a missing-checkpoint finding, got {:?}", out[0].evidence);
    };
    assert_eq!(checkpoint, "cart.confirmed");
    assert_eq!(after, "cart.charged");
    assert_eq!((*peers, *missing), (20, 3));
    assert_eq!(seen.checkpoint_requests, 20);
    assert_eq!(seen.requests_that_stopped_early, 3);
}

/// A checkpoint every request stops at is the end of the path, not a
/// truncation: reporting it would describe the application's shape, not
/// an incident.
#[test]
fn a_checkpoint_every_request_stops_at_is_the_end_of_the_path() {
    let mut records = Vec::new();
    for trace in 0..20u64 {
        records.push(checkpoint(trace * 1_000, trace, "cart.validated"));
        records.push(checkpoint(trace * 1_000 + 1, trace, "cart.done"));
    }
    let (out, _) = declared_findings(records);
    assert!(out.is_empty(), "{out:?}");
}

/// A retry loop re-declares the same checkpoint: one point on the path
/// taken several times, not a request that stopped. A request that reaches
/// a checkpoint *again* after going elsewhere really did go past it.
#[test]
fn a_checkpoint_inside_a_retry_loop_is_one_step_and_a_cycle_is_not_a_truncation() {
    let mut records = vec![
        // A request that retried the same checkpoint four times and then
        // went on. Adjacent repeats collapse to one step.
        checkpoint(0, 1, "upload.attempted"),
        checkpoint(1, 1, "upload.attempted"),
        checkpoint(2, 1, "upload.attempted"),
        checkpoint(3, 1, "upload.attempted"),
        checkpoint(4, 1, "upload.stored"),
        // A request that went back to the first checkpoint after the
        // second and ended there. It did go past it, so it did not stop.
        checkpoint(10, 2, "upload.attempted"),
        checkpoint(11, 2, "upload.stored"),
        checkpoint(12, 2, "upload.attempted"),
    ];
    // And one that really did stop at the first.
    records.push(checkpoint(20, 3, "upload.attempted"));

    let (out, _) = declared_findings(records);
    assert_eq!(out.len(), 1, "{out:?}");
    let Evidence::Missing {
        checkpoint,
        peers,
        missing,
        ..
    } = &out[0].evidence
    else {
        panic!("a missing-checkpoint finding");
    };
    assert_eq!(checkpoint, "upload.stored");
    assert_eq!(
        (*peers, *missing),
        (3, 1),
        "the retrying request and the cycling one both reached it"
    );
}

/// The checkpoints of one request are its records in timestamp order, and a
/// block keeps rows in the order they arrived. OTLP permits them to arrive
/// out of order, so reading them in storage order reverses which checkpoint
/// follows which, and the step a request should have gone on to is the one
/// thing here that order decides.
///
/// The eight complete requests are written backwards to make the point. In
/// arrival order their path reads `confirmed, charged, validated`, so
/// `charged` is followed by `validated`, not `confirmed`, and the two
/// requests that really did stop have nothing they are missing.
#[test]
fn a_requests_checkpoints_are_ordered_by_time_and_not_by_arrival() {
    let mut records = Vec::new();
    for trace in 0..10u64 {
        if trace < 2 {
            records.push(checkpoint(trace * 1_000, trace, "cart.validated"));
            records.push(checkpoint(trace * 1_000 + 1, trace, "cart.charged"));
            continue;
        }
        let mut lines = vec![
            checkpoint(trace * 1_000, trace, "cart.validated"),
            checkpoint(trace * 1_000 + 1, trace, "cart.charged"),
            checkpoint(trace * 1_000 + 2, trace, "cart.confirmed"),
        ];
        lines.reverse();
        records.extend(lines);
    }
    let (out, _) = declared_findings(records);
    assert_eq!(out.len(), 1, "{out:?}");
    let Evidence::Missing {
        checkpoint,
        after,
        peers,
        missing,
    } = &out[0].evidence
    else {
        panic!("a missing-checkpoint finding");
    };
    assert_eq!(checkpoint, "cart.confirmed");
    assert_eq!(after, "cart.charged");
    assert_eq!((*peers, *missing), (10, 2));
}

/// A declared value is a number with no fixed threshold, so it is judged
/// against its own history and the card says how much history that was.
#[test]
fn a_declared_value_is_judged_against_its_own_history_and_hedges_while_young() {
    let mut scan = DeclaredScan::default();
    let first = minute_at(0, 0, 0, 0) as u64 * MINUTE_NANOS;
    let minutes = 2 * 7 * 24 * 60u64;
    for m in 0..minutes {
        let value = if m + 1 == minutes { 400.0 } else { 7.0 };
        scan.observe(
            "checkout",
            Declared {
                at_nanos: first + m * MINUTE_NANOS,
                service: 1,
                trace: None,
                name: "cart.items".to_string(),
                what: DeclaredKind::Baseline { value },
            },
        );
    }
    let mut base = Baseline::new(Default::default());
    let mut names = BTreeMap::new();
    let mut out = Vec::new();
    let last = ((first + (minutes - 1) * MINUTE_NANOS) / MINUTE_NANOS) as u32;
    let seen = scan.findings(&mut base, &mut names, last, &mut out);

    assert_eq!(out.len(), 1, "{out:?}");
    assert_eq!(out[0].kind, "declared-baseline");
    let Evidence::Rate {
        observed,
        expected,
        provisional,
        ..
    } = &out[0].evidence
    else {
        panic!("a rate finding, got {:?}", out[0].evidence);
    };
    assert!(*observed > 390.0 && *observed < 410.0, "{observed}");
    assert!(*expected < 10.0, "{expected}");
    assert!(*provisional, "two weeks is not eight visits to a bucket");
    assert_eq!(seen.baseline_series, 1);
    assert_eq!(seen.baseline_readings, minutes);
    assert!(
        names.values().any(|n| n == "checkout cart.items"),
        "a declared value is named per service, or two services train one band"
    );
}

/// A checkpoint outside a request cannot be sequenced against anything.
/// Counted, not dropped silently: a producer that forgot to start a span
/// gets a store full of them and no finding.
#[test]
fn a_checkpoint_with_no_trace_id_is_counted_and_not_guessed_at() {
    let mut scan = DeclaredScan::default();
    scan.observe(
        "checkout",
        Declared {
            at_nanos: 1_000,
            service: 1,
            trace: None,
            name: "cart.validated".to_string(),
            what: DeclaredKind::Checkpoint,
        },
    );
    let mut base = Baseline::new(Default::default());
    let mut names = BTreeMap::new();
    let mut out = Vec::new();
    let seen = scan.findings(&mut base, &mut names, 0, &mut out);
    assert!(out.is_empty());
    assert_eq!(seen.checkpoints_with_no_trace, 1);
    assert_eq!(seen.records, 1);
}
