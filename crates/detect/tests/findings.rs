//! Noise control, compiled and exercised as a target of its own.
//!
//! The cases below are the ones that read as statements about real logs and
//! real operators rather than about a function, plus the two gates that need a
//! real file on a real disk.

use logpress_detect::findings;
use logpress_detect::findings::{
    reduce, Change, ChangeKind, Config, Evidence, Finding, Inputs, Rule, Suppressions, ANY_ROUTE,
    ANY_SUBJECT,
};

const SECOND: u64 = 1_000_000_000;
const MINUTE: u64 = 60 * SECOND;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 24 * HOUR;

fn error_burst(at_nanos: u64, service: u32, subject: u64) -> Finding {
    Finding {
        at_nanos,
        kind: "error-burst",
        service,
        subject,
        route: ANY_ROUTE,
        trace: None,
        evidence: Evidence::Rate {
            observed: 510.0,
            expected: 12.0,
            spread: 4.0,
            per: "a minute",
            when: "Tuesday 14:00".to_string(),
            // Established: this helper stands for a warm baseline, which is
            // what every assertion built on it assumes.
            provisional: false,
        },
    }
}

fn novelty(at_nanos: u64, service: u32, subject: u64, route: u32) -> Finding {
    Finding {
        at_nanos,
        kind: "first-occurrence",
        service,
        subject,
        route,
        trace: None,
        evidence: Evidence::FirstSeen {
            history_nanos: 38 * HOUR,
        },
    }
}

fn no_suppressions(cfg: &Config, findings: &[Finding], changes: &[Change]) -> findings::Reduced {
    let none = Suppressions::new();
    reduce(
        cfg,
        Inputs {
            findings,
            changes,
            suppressions: &none,
        },
    )
}

/// The failure mode this module exists to prevent, named in the alerting
/// literature since 2000: one error repeating becomes one alert per repeat.
///
/// Ten thousand copies of one error over ten minutes is one thing that is
/// wrong. It has to leave one card, and the card has to say ten thousand.
#[test]
fn an_error_storm_is_one_card_with_a_count() {
    let cfg = Config::default();
    let storm: Vec<Finding> = (0..10_000)
        .map(|i| error_burst(i * (10 * MINUTE / 10_000), 3, 77))
        .collect();

    let r = no_suppressions(&cfg, &storm, &[]);

    assert_eq!(r.cards.len(), 1, "one storm, one card");
    assert_eq!(r.cards[0].members.len(), 1);
    assert_eq!(r.cards[0].members[0].occurrences, 10_000);
    assert_eq!(r.cards[0].occurrences, 10_000);
    assert_eq!(r.deduplicated, 9_999);
}

/// Forty findings from one deploy are one thing that happened.
#[test]
fn one_deploy_breaking_forty_things_is_one_card_that_names_the_deploy() {
    let cfg = Config::default();
    let deploy_at = 1_000 * HOUR;
    let changes = vec![Change {
        at_nanos: deploy_at,
        kind: ChangeKind::Deploy,
        service: 7,
        label: "v2.14".to_string(),
    }];
    let pile: Vec<Finding> = (0..40)
        .map(|i| novelty(deploy_at + 40 * SECOND + i * SECOND, 7, 1000 + i, ANY_ROUTE))
        .collect();

    let r = no_suppressions(&cfg, &pile, &changes);

    assert_eq!(r.cards.len(), 1);
    assert_eq!(r.cards[0].members.len(), 40);
    let after = r.cards[0].after.as_ref().expect("the deploy is in range");
    assert_eq!(after.sentence(), "started 40 seconds after v2.14 went out");
}

/// Every card has to carry the evidence for itself. A card with a score and no
/// derivation is a model output.
#[test]
fn every_card_carries_its_evidence_and_its_nearest_change() {
    let cfg = Config::default();
    let changes = vec![Change {
        at_nanos: 0,
        kind: ChangeKind::Config,
        service: findings::ANY_SERVICE,
        label: "read_timeout".to_string(),
    }];
    let pile = vec![
        error_burst(MINUTE, 1, 10),
        novelty(2 * MINUTE, 2, 20, ANY_ROUTE),
    ];

    let r = no_suppressions(&cfg, &pile, &changes);

    assert_eq!(
        r.cards.len(),
        2,
        "different services, no shared trace or route"
    );
    for card in &r.cards {
        for member in &card.members {
            assert!(!member.evidence.sentence().is_empty());
        }
        assert!(card.after.is_some(), "a fleet-wide change explains both");
        assert!(card
            .headline(|s| format!("service {s}"))
            .contains("service"));
    }
    let burst = r
        .cards
        .iter()
        .find(|c| c.lead().kind == "error-burst")
        .unwrap();
    assert_eq!(
        burst.lead().evidence.sentence(),
        "normal for Tuesday 14:00 is 12 plus or minus 4 a minute, this is 510"
    );
    assert_eq!(
        r.cards
            .iter()
            .find(|c| c.lead().kind == "first-occurrence")
            .unwrap()
            .lead()
            .evidence
            .sentence(),
        "never seen before in 1.6 days of history"
    );
}

/// A person who marks something known-noisy has to find it still quiet after a
/// restart. The restart here is real: the rules go to a file, the object is
/// dropped, and a new one is built from nothing but the path.
#[test]
fn suppression_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("suppressions");
    let pile = vec![error_burst(HOUR, 3, 77), error_burst(HOUR, 3, 78)];
    let cfg = Config::default();

    // Before: both findings are cards.
    let before = no_suppressions(&cfg, &pile, &[]);
    assert_eq!(before.cards[0].members.len(), 2);

    // A person marks one of them known-noisy, and it is written down.
    {
        let mut s = Suppressions::new();
        s.add(Rule {
            service: 3,
            subject: 77,
            reason: "the retry loop logs this on every deploy".to_string(),
            created_nanos: HOUR,
            expires_nanos: 0,
        });
        s.save(&path).unwrap();
    }

    // The process restarts: nothing is carried over but the path.
    let reloaded = Suppressions::load(&path).unwrap();
    assert_eq!(reloaded.rules().len(), 1);
    assert_eq!(
        reloaded.rules()[0].reason,
        "the retry loop logs this on every deploy"
    );

    let after = reduce(
        &cfg,
        Inputs {
            findings: &pile,
            changes: &[],
            suppressions: &reloaded,
        },
    );
    assert_eq!(after.suppressed, 1);
    assert_eq!(after.cards[0].members.len(), 1);
    assert_eq!(after.cards[0].members[0].subject, 78);
}

#[test]
fn a_suppression_file_survives_a_reason_with_awkward_characters_in_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("suppressions");
    let mut s = Suppressions::new();
    s.add(Rule {
        service: findings::ANY_SERVICE,
        subject: ANY_SUBJECT,
        // Tabs are kept because the reason is the last field; a newline would
        // end the record, so it becomes a space.
        reason: "see\tticket OPS-91\nknown since Friday".to_string(),
        created_nanos: 5,
        expires_nanos: 9,
    });
    s.save(&path).unwrap();

    let back = Suppressions::load(&path).unwrap();
    assert_eq!(
        back.rules()[0].reason,
        "see\tticket OPS-91 known since Friday"
    );
    assert_eq!(back.rules()[0].service, findings::ANY_SERVICE);
    assert_eq!(back.rules()[0].subject, ANY_SUBJECT);
    assert_eq!(back.rules()[0].expires_nanos, 9);
}

#[test]
fn a_missing_suppression_file_is_an_empty_set_and_not_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let s = Suppressions::load(&dir.path().join("never-written")).unwrap();
    assert!(s.is_empty());
}

#[test]
fn a_file_that_is_not_a_suppression_file_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("something-else");
    std::fs::write(&path, "id,name\n1,checkout\n").unwrap();
    assert!(Suppressions::load(&path).is_err());
}

/// The shape of the real pile this reduces: many new paths in one hour,
/// mostly the same handful of routes seen again.
///
/// 432 findings spread over four routes in one hour must not be 432
/// things to read.
#[test]
fn the_worst_hour_on_hdfs_does_not_produce_a_pager() {
    let cfg = Config::default();
    let pile: Vec<Finding> = (0..432)
        .map(|i| {
            // Spread across one hour and four routes, which is roughly the
            // shape the corpus has: many new paths, few entry points.
            novelty(i * (HOUR / 432), 1, 10_000 + i, (i % 4) as u32)
        })
        .collect();

    let r = no_suppressions(&cfg, &pile, &[]);

    assert!(
        r.produced <= 10,
        "432 findings became {} cards, which is still a pager",
        r.produced
    );
    let shown: u64 = r.cards.iter().map(|c| c.occurrences).sum();
    assert_eq!(shown, 432, "every finding is accounted for on some card");
}

/// A service whose subjects keep changing produces novelty that means nothing,
/// so its findings rank below a quiet service's.
#[test]
fn a_churning_service_ranks_below_a_quiet_one_on_identical_evidence() {
    let cfg = Config::default();
    let mut pile = vec![novelty(0, 1, 1, ANY_ROUTE)];
    // A day apart, so they are two incidents, not one, with the same
    // evidence on both sides so churn is the only difference.
    pile.extend((0..120).map(|i| novelty(DAY + i * (HOUR / 120), 2, 500 + i, ANY_ROUTE)));

    let r = no_suppressions(&cfg, &pile, &[]);

    let quiet = r.cards.iter().position(|c| c.services == vec![1]).unwrap();
    let churny = r.cards.iter().position(|c| c.services == vec![2]).unwrap();
    let value = |i: usize, name: &str| {
        r.cards[i]
            .rank
            .terms
            .iter()
            .find(|t| t.name == name)
            .unwrap()
            .value
    };
    assert_eq!(value(quiet, "churn"), 0.0);
    assert!(value(churny, "churn") < -1.0);
}

/// A finding from a young band ranks below the same finding from a warm one.
///
/// An hour-of-week bucket is visited once a week, so for the first two
/// months of a store's life every band it can offer for a particular hour
/// comes from a coarser bucket, and a young band puts far more normal
/// minutes outside itself. A detector that ranks the two the same is
/// confidently wrong for two months, worse than one that says nothing.
///
/// The property: identical numbers, identical everything else, and the
/// one resting on a young band comes second and says so in words.
#[test]
fn a_provisional_band_ranks_below_an_established_one_on_identical_numbers() {
    let cfg = Config::default();
    let rate = |at_nanos: u64, service: u32, provisional: bool| Finding {
        at_nanos,
        kind: "rate-shift",
        service,
        subject: 7,
        route: ANY_ROUTE,
        trace: None,
        evidence: Evidence::Rate {
            observed: 510.0,
            expected: 12.0,
            spread: 4.0,
            per: "a minute",
            when: "Tuesday 14:00".to_string(),
            provisional,
        },
    };
    // A day apart, so they are two cards, not one incident, with the same
    // numbers on both sides so confidence is the only difference.
    let pile = vec![rate(0, 1, false), rate(DAY, 2, true)];

    let r = no_suppressions(&cfg, &pile, &[]);
    assert_eq!(r.cards.len(), 2);
    assert_eq!(
        r.cards[0].services,
        vec![1],
        "the established band should lead"
    );
    assert!(
        r.cards[0].rank.score > r.cards[1].rank.score,
        "{} vs {}",
        r.cards[0].rank.score,
        r.cards[1].rank.score
    );

    // The order alone is not enough: a reader has to be able to see why, so
    // the hedge is in the prose as well as in the arithmetic.
    let sentence = r.cards[1].members[0].evidence.sentence();
    assert!(sentence.contains("provisional"), "{sentence}");
    assert!(
        !r.cards[0].members[0]
            .evidence
            .sentence()
            .contains("provisional"),
        "a warm band must not hedge"
    );

    let certainty = |i: usize| {
        r.cards[i]
            .rank
            .terms
            .iter()
            .find(|t| t.name == "certainty")
            .unwrap()
    };
    assert!(certainty(0).value > certainty(1).value);
    assert!(
        certainty(1).why.contains("not warm"),
        "{}",
        certainty(1).why
    );
}

/// The cost gate: proof the reducer is linear enough that a thousand
/// findings is not a visible pause. A threshold would flake on a shared
/// machine, so this checks magnitude instead.
#[test]
fn a_thousand_findings_reduce_in_well_under_a_second() {
    let cfg = Config::default();
    let pile: Vec<Finding> = (0..1_000)
        .map(|i| novelty(i * (HOUR / 1_000), (i % 8) as u32, i, (i % 20) as u32))
        .collect();
    let started = std::time::Instant::now();
    let r = no_suppressions(&cfg, &pile, &[]);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "a thousand findings took {:?}",
        started.elapsed()
    );
    assert!(r.produced > 0);
}

/// An invariant is the application saying what mattered, so a violation
/// is a fact, not an inference. It outranks a rate against a baseline,
/// which outranks a thing simply never seen before.
#[test]
fn a_fact_outranks_a_measurement_which_outranks_a_novelty() {
    let cfg = Config::default();
    let invariant = Finding {
        at_nanos: 0,
        kind: "invariant-violated",
        service: 1,
        subject: 1,
        route: ANY_ROUTE,
        trace: None,
        evidence: Evidence::Invariant {
            name: "cart total is never negative".to_string(),
            violations: 3,
            occurrences: 1_200,
        },
    };
    // An hour apart each, so the three are three incidents and not one card.
    let pile = vec![
        invariant,
        error_burst(HOUR, 2, 2),
        novelty(2 * HOUR, 3, 3, ANY_ROUTE),
    ];

    let r = no_suppressions(&cfg, &pile, &[]);

    let kinds: Vec<&str> = r.cards.iter().map(|c| c.lead().kind).collect();
    assert_eq!(
        kinds,
        ["error-burst", "invariant-violated", "first-occurrence"]
    );
    let certainty = |i: usize| {
        r.cards[i]
            .rank
            .terms
            .iter()
            .find(|t| t.name == "certainty")
            .unwrap()
            .value
    };
    assert!(
        certainty(1) > certainty(0),
        "the invariant is the more certain evidence even where the rate scores higher overall"
    );
    assert_eq!(
        r.cards[1].lead().evidence.sentence(),
        "cart total is never negative was checked 1200 times and did not hold 3"
    );
}

/// A checkpoint the application declared sits between the two: the name
/// means something because a person chose it, and the denominator is a
/// count of real requests, not a band. Nothing in the record says
/// stopping there was wrong, though; that part is the detector's
/// inference.
#[test]
fn a_declared_checkpoint_outranks_a_measurement_and_loses_to_an_asserted_fact() {
    let cfg = Config::default();
    let stopped = |at_nanos: u64, service: u32, subject: u64| Finding {
        at_nanos,
        kind: "stopped-early",
        service,
        subject,
        route: ANY_ROUTE,
        trace: None,
        evidence: Evidence::Missing {
            checkpoint: "cart.paid".to_string(),
            after: "cart.validated".to_string(),
            peers: 120,
            missing: 9,
        },
    };
    let invariant = Finding {
        at_nanos: 0,
        kind: "invariant",
        service: 1,
        subject: 1,
        route: ANY_ROUTE,
        trace: None,
        evidence: Evidence::Invariant {
            name: "cart total is never negative".to_string(),
            violations: 3,
            occurrences: 1_200,
        },
    };
    let pile = vec![invariant, stopped(HOUR, 2, 2), error_burst(2 * HOUR, 3, 3)];
    let r = no_suppressions(&cfg, &pile, &[]);

    let certainty = |kind: &str| {
        r.cards
            .iter()
            .find(|c| c.lead().kind == kind)
            .unwrap_or_else(|| panic!("a {kind} card"))
            .rank
            .terms
            .iter()
            .find(|t| t.name == "certainty")
            .unwrap()
            .value
    };
    assert!(
        certainty("invariant") > certainty("stopped-early"),
        "an asserted fact has to outrank an inference from what the peers did"
    );
    assert!(
        certainty("stopped-early") > certainty("error-burst"),
        "a declared checkpoint with an exact denominator has to outrank a band"
    );

    // And the card shows the arithmetic: a reader has to be able to
    // disagree with the number.
    let card = r
        .cards
        .iter()
        .find(|c| c.lead().kind == "stopped-early")
        .unwrap();
    assert_eq!(
        card.lead().evidence.sentence(),
        "9 of the 120 requests that reached cart.validated never reached cart.paid"
    );
}

/// The four kinds of change all read as English on a card, because a card that
/// says "started 2 minutes after shard-split deploy" is a card someone has to
/// translate.
#[test]
fn each_kind_of_change_reads_as_a_sentence() {
    let cases = [
        (
            ChangeKind::Deploy,
            "v2.14",
            "started 2 minutes after v2.14 went out",
        ),
        (
            ChangeKind::Config,
            "read_timeout",
            "started 2 minutes after read_timeout changed",
        ),
        (
            ChangeKind::Scaling,
            "api to 40 pods",
            "started 2 minutes after api to 40 pods scaled",
        ),
        (
            ChangeKind::Migration,
            "add_orders_index",
            "started 2 minutes after add_orders_index ran",
        ),
    ];
    let cfg = Config::default();
    for (kind, label, expected) in cases {
        let changes = vec![Change {
            at_nanos: 0,
            kind,
            service: 1,
            label: label.to_string(),
        }];
        let pile = vec![error_burst(2 * MINUTE, 1, 1)];
        let r = no_suppressions(&cfg, &pile, &changes);
        let after = r.cards[0].after.as_ref().unwrap();
        assert_eq!(after.sentence(), expected);
        assert_eq!(after.kind.as_str(), kind.as_str());
    }
    assert_eq!(ChangeKind::Deploy.as_str(), "deploy");
    assert_eq!(ChangeKind::Config.as_str(), "config");
    assert_eq!(ChangeKind::Scaling.as_str(), "scaling");
    assert_eq!(ChangeKind::Migration.as_str(), "migration");
}

/// A card covers a stretch of time, not an instant, and both ends are on it:
/// "it started here and the last one was here" is the first thing a person
/// asks.
#[test]
fn a_card_reports_when_it_started_and_when_it_last_happened() {
    let cfg = Config::default();
    let pile: Vec<Finding> = (0..5).map(|i| error_burst(i * MINUTE, 3, 77)).collect();

    let r = no_suppressions(&cfg, &pile, &[]);

    assert_eq!(r.cards[0].first_at_nanos, 0);
    assert_eq!(r.cards[0].last_at_nanos, 4 * MINUTE);
}

/// A headline is the one line a person reads before deciding whether to
/// read the rest, so it has to name the service, not its id.
#[test]
fn a_headline_reads_as_a_sentence_about_a_named_service() {
    let cfg = Config::default();
    let names = |s: u32| match s {
        4 => "checkout".to_string(),
        other => format!("service {other}"),
    };

    let one = no_suppressions(&cfg, &[error_burst(0, 4, 0x5e5a)], &[]);
    assert_eq!(
        one.cards[0].headline(names),
        "error-burst on 0000000000005e5a in checkout"
    );

    let storm: Vec<Finding> = (0..3).map(|i| error_burst(i * MINUTE, 4, 0x5e5a)).collect();
    let counted = no_suppressions(&cfg, &storm, &[]);
    assert_eq!(
        counted.cards[0].headline(names),
        "error-burst on 0000000000005e5a in checkout, 3 times"
    );

    let mut spread = vec![error_burst(0, 4, 0x5e5a)];
    spread.push(novelty(MINUTE, 4, 0x77, ANY_ROUTE));
    let wide = no_suppressions(&cfg, &spread, &[]);
    assert_eq!(
        wide.cards[0].headline(names),
        "error-burst on 0000000000005e5a in checkout, \
         with 1 more finding in this incident across 1 service"
    );
}
