//! Noise control: turning a pile of candidate findings into a list a person
//! will read.
//!
//! This module never decides what is true, only what is worth someone's
//! attention, and says why in words a person can disagree with.
//!
//! # What it does, in order
//!
//! 1. **Suppression.** Anything a person has marked known-noisy is dropped
//!    and counted, so suppression is visible rather than silent.
//! 2. **Deduplication.** The same finding about the same subject in the same
//!    service, inside [`Config::dedup_window_nanos`], becomes one
//!    [`Member`] with a count. An error storm must not become an alert storm.
//! 3. **Incident grouping.** Members close in time that share a trace, a
//!    service or a request path become one [`Card`]. Forty findings from one
//!    deploy are one thing that happened.
//! 4. **Change stamping.** Every card is stamped with the nearest change that
//!    came before it. "Started 40 seconds after v2.14 went out" is most of a
//!    root cause and costs almost nothing.
//! 5. **Ranking.** Cards come out best first. The score is a sum of named
//!    terms, and every term is on the card with the sentence that produced it.
//!
//! Suppression runs before deduplication, not after: the cards come out the
//! same either way, and doing it first means a suppressed storm costs one
//! comparison per finding instead of a map insert.
//!
//! # Ranking
//!
//! [`Rank`] is a list of terms, each with a name, a number and a sentence
//! saying where the number came from. The weights in `settings::Weights` are
//! a stated policy, not a fit to data, so disagreeing with one is meant to be
//! easy.
//!
//! Six terms:
//!
//! * **certainty**: an invariant the code asserts about itself, a rate
//!   outside its baseline, and a thing never seen before should not rank the
//!   same.
//! * **deviation**: how far outside normal, in units of the baseline's own
//!   spread where there is one.
//! * **breadth**: one deploy breaking twelve things outranks one thing.
//! * **volume**: log-scaled, so a storm counts for more than a single
//!   occurrence but cannot flood the list on count alone.
//! * **change**: a card that starts shortly after a change is more
//!   actionable than one that starts out of nowhere.
//! * **churn**: negative. A service whose subjects keep changing produces
//!   novelty that means nothing.
//!
//! # Ids
//!
//! Services and subjects are numbers, not names, from the registries in
//! `meta.db`, which outlive the process: a suppression rule written today
//! still matches tomorrow. Rendering them back into names is the caller's
//! job.
//!
//! # Where code lives
//!
//! - `finding.rs`: one finding, and the evidence it carries
//! - `suppress.rs`: the rules a person marked known-noisy, and their file
//! - `settings.rs`: the weights and the windows, as data
//! - `card.rs`: one incident, and the terms its score is made of
//! - `shortlist.rs`: candidates in, the short ranked list out
//! - `words.rs`: numbers as a person reads them

mod card;
mod finding;
mod settings;
mod shortlist;
mod suppress;
mod words;

pub use card::{AfterChange, Member, RankTerm};
pub use card::{Card, Rank, Reduced};
pub use finding::{Change, ChangeKind, Evidence, Finding};
pub use settings::Config;
pub use shortlist::{reduce, Inputs};

pub use suppress::{Rule, Suppressions};
pub(crate) use words::plural;

use words::*;

/// Matches any service, in a suppression rule or a change.
pub const ANY_SERVICE: u32 = u32::MAX;

/// Matches any subject, in a suppression rule.
pub const ANY_SUBJECT: u64 = u64::MAX;

/// The finding is not about one request path.
pub const ANY_ROUTE: u32 = u32::MAX;

const SECOND_NANOS: u64 = 1_000_000_000;
const MINUTE_NANOS: u64 = 60 * SECOND_NANOS;
const HOUR_NANOS: u64 = 60 * MINUTE_NANOS;
const DAY_NANOS: u64 = 24 * HOUR_NANOS;

/// Ceiling on [`Evidence::strength`], in units of the baseline's spread.
///
/// Past about ten spreads the reading has stopped being a measurement and
/// become an assertion that something is very wrong, and one finding that is
/// very wrong should not be able to bury every other card by itself.
const MAX_STRENGTH: f64 = 10.0;

/// Ceiling on the strength of a first sighting, and the history at which it
/// is reached.
///
/// Novelty has no baseline to be far from, so the number below is a stated
/// policy, not a measurement. It is capped well under [`MAX_STRENGTH`] so a
/// thing never seen before can never outrank a measured spike or a violated
/// invariant on deviation alone.
const MAX_NOVELTY_STRENGTH: f64 = 2.0;
const NOVELTY_FULL_HISTORY_HOURS: f64 = 720.0;

/// What a rate measured against a band from the wrong bucket is worth.
///
/// A band from a coarser bucket is young, and a young band puts far more
/// normal minutes outside itself than a warm one. A detector that ranks the
/// two the same spends its first two months burning the reader's trust.
///
/// A stated policy, like every weight in `settings::Weights`: it sits
/// halfway between a warm measurement at 2.0 and novelty at 1.0, since a
/// provisional band is a real measurement of something coarser than what was
/// asked for.
const PROVISIONAL_CERTAINTY: f64 = 1.5;

/// What a request that stopped at a checkpoint its peers went past is worth.
///
/// Between a warm rate at 2.0 and an invariant at 3.0, a stated policy like
/// every other weight here. The checkpoint is application-declared and its
/// denominator counts real requests, not a band, which puts it above a
/// measurement; it stops short of an invariant because nothing in the record
/// says stopping there was wrong, only that peers went further.
const MISSING_CHECKPOINT_CERTAINTY: f64 = 2.5;

/// Traces remembered per member, for the incident join.
///
/// A member can aggregate thousands of occurrences, each with its own trace,
/// so the set has to be bounded or a storm pays for a hash set the size of
/// the storm. Sixteen is enough for a handful of findings on one request;
/// findings from one deploy are joined by their service anyway.
const MAX_TRACES_TRACKED: usize = 16;

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: u64 = MINUTE_NANOS;

    fn first_seen(at_nanos: u64, service: u32, subject: u64) -> Finding {
        Finding {
            at_nanos,
            kind: "first-occurrence",
            service,
            subject,
            route: ANY_ROUTE,
            trace: None,
            evidence: Evidence::FirstSeen {
                history_nanos: 7 * DAY_NANOS,
            },
        }
    }

    fn reduce_only(cfg: &Config, findings: &[Finding]) -> Reduced {
        let none = Suppressions::new();
        reduce(
            cfg,
            Inputs {
                findings,
                changes: &[],
                suppressions: &none,
            },
        )
    }

    #[test]
    fn an_empty_pile_makes_an_empty_list() {
        let r = reduce_only(&Config::default(), &[]);
        assert!(r.cards.is_empty());
        assert_eq!(r.produced, 0);
    }

    #[test]
    fn repeats_inside_the_window_are_one_member_with_a_count() {
        let cfg = Config::default();
        let pile: Vec<Finding> = (0..50).map(|i| first_seen(i * MIN / 10, 1, 7)).collect();
        let r = reduce_only(&cfg, &pile);
        assert_eq!(r.cards.len(), 1);
        assert_eq!(r.cards[0].members.len(), 1);
        assert_eq!(r.cards[0].members[0].occurrences, 50);
        assert_eq!(r.deduplicated, 49);
    }

    #[test]
    fn a_gap_longer_than_the_dedup_window_starts_a_new_member() {
        let cfg = Config::default();
        let pile = vec![
            first_seen(0, 1, 7),
            first_seen(cfg.dedup_window_nanos, 1, 7),
            // One nanosecond past the window from the second: a third
            // member, not a second occurrence.
            first_seen(2 * cfg.dedup_window_nanos + 1, 1, 7),
        ];
        let r = reduce_only(&cfg, &pile);
        let members: usize = r.cards.iter().map(|c| c.members.len()).sum();
        assert_eq!(members, 2, "the first two are inside one window");
        assert_eq!(r.deduplicated, 1);
    }

    #[test]
    fn members_sharing_a_service_and_close_in_time_are_one_card() {
        let cfg = Config::default();
        let pile: Vec<Finding> = (0..40)
            .map(|i| first_seen(i * MIN / 60, 3, 100 + i))
            .collect();
        let r = reduce_only(&cfg, &pile);
        assert_eq!(r.cards.len(), 1);
        assert_eq!(r.cards[0].members.len(), 40);
        assert_eq!(r.cards[0].occurrences, 40);
    }

    #[test]
    fn a_gap_longer_than_the_incident_window_ends_the_incident() {
        let cfg = Config::default();
        let pile = vec![
            first_seen(0, 3, 1),
            first_seen(cfg.incident_window_nanos + 1, 3, 2),
        ];
        let r = reduce_only(&cfg, &pile);
        assert_eq!(r.cards.len(), 2);
    }

    #[test]
    fn a_shared_trace_joins_two_services() {
        let cfg = Config::default();
        let mut a = first_seen(0, 1, 10);
        let mut b = first_seen(MIN, 2, 20);
        a.trace = Some(0xabc);
        b.trace = Some(0xabc);
        let r = reduce_only(&cfg, &[a, b]);
        assert_eq!(r.cards.len(), 1);
        assert_eq!(r.cards[0].services, vec![1, 2]);
    }

    #[test]
    fn a_shared_route_joins_two_services() {
        let cfg = Config::default();
        let mut a = first_seen(0, 1, 10);
        let mut b = first_seen(MIN, 2, 20);
        a.route = 9;
        b.route = 9;
        let r = reduce_only(&cfg, &[a, b]);
        assert_eq!(r.cards.len(), 1);
    }

    #[test]
    fn a_member_arriving_late_can_merge_two_open_incidents() {
        let cfg = Config::default();
        let mut a = first_seen(0, 1, 10);
        let mut b = first_seen(MIN, 2, 20);
        let mut bridge = first_seen(2 * MIN, 1, 30);
        a.route = 1;
        b.route = 2;
        bridge.route = 2;
        let r = reduce_only(&cfg, &[a, b, bridge]);
        assert_eq!(
            r.cards.len(),
            1,
            "the bridge shares a service with one and a route with the other"
        );
        assert_eq!(r.cards[0].members.len(), 3);
    }

    #[test]
    fn one_member_can_merge_three_open_incidents_at_once() {
        let cfg = Config::default();
        // Three incidents with nothing in common, then one member that shares
        // a route with each of them in turn. The index juggling that merges
        // them is the part worth a test of its own.
        let mut a = first_seen(0, 1, 10);
        let mut b = first_seen(MIN, 2, 20);
        let mut c = first_seen(2 * MIN, 3, 30);
        let mut bridge = first_seen(3 * MIN, 1, 40);
        a.route = 1;
        b.route = 2;
        c.route = 3;
        bridge.route = 2;
        // The bridge shares a service with `a`, a route with `b`, and a trace
        // with `c`, so all four end up on one card.
        c.trace = Some(0xfeed);
        bridge.trace = Some(0xfeed);

        let r = reduce_only(&cfg, &[a, b, c, bridge]);

        assert_eq!(r.cards.len(), 1);
        assert_eq!(r.cards[0].members.len(), 4);
        assert_eq!(r.cards[0].services, vec![1, 2, 3]);
    }

    #[test]
    fn the_nearest_preceding_change_is_the_one_stamped() {
        let cfg = Config::default();
        let changes = vec![
            Change {
                at_nanos: 0,
                kind: ChangeKind::Deploy,
                service: 1,
                label: "v2.13".to_string(),
            },
            Change {
                at_nanos: 10 * MIN,
                kind: ChangeKind::Deploy,
                service: 1,
                label: "v2.14".to_string(),
            },
            Change {
                at_nanos: 20 * MIN,
                kind: ChangeKind::Deploy,
                service: 1,
                label: "v2.15".to_string(),
            },
        ];
        let none = Suppressions::new();
        let pile = vec![first_seen(10 * MIN + 40 * SECOND_NANOS, 1, 5)];
        let r = reduce(
            &cfg,
            Inputs {
                findings: &pile,
                changes: &changes,
                suppressions: &none,
            },
        );
        let after = r.cards[0].after.as_ref().expect("a change is in range");
        assert_eq!(after.label, "v2.14");
        assert_eq!(after.sentence(), "started 40 seconds after v2.14 went out");
    }

    #[test]
    fn a_change_to_another_service_does_not_explain_this_one() {
        let cfg = Config::default();
        let changes = vec![Change {
            at_nanos: 0,
            kind: ChangeKind::Deploy,
            service: 99,
            label: "v2.14".to_string(),
        }];
        let none = Suppressions::new();
        let pile = vec![first_seen(MIN, 1, 5)];
        let r = reduce(
            &cfg,
            Inputs {
                findings: &pile,
                changes: &changes,
                suppressions: &none,
            },
        );
        assert!(r.cards[0].after.is_none());
    }

    #[test]
    fn a_fleet_wide_change_explains_every_service() {
        let cfg = Config::default();
        let changes = vec![Change {
            at_nanos: 0,
            kind: ChangeKind::Config,
            service: ANY_SERVICE,
            label: "read_timeout".to_string(),
        }];
        let none = Suppressions::new();
        let pile = vec![first_seen(MIN, 42, 5)];
        let r = reduce(
            &cfg,
            Inputs {
                findings: &pile,
                changes: &changes,
                suppressions: &none,
            },
        );
        assert_eq!(
            r.cards[0].after.as_ref().unwrap().sentence(),
            "started 1 minute after read_timeout changed"
        );
    }

    #[test]
    fn a_change_older_than_the_lookback_is_not_an_explanation() {
        let cfg = Config::default();
        let changes = vec![Change {
            at_nanos: 0,
            kind: ChangeKind::Deploy,
            service: 1,
            label: "v2.14".to_string(),
        }];
        let none = Suppressions::new();
        let pile = vec![first_seen(cfg.change_lookback_nanos + 1, 1, 5)];
        let r = reduce(
            &cfg,
            Inputs {
                findings: &pile,
                changes: &changes,
                suppressions: &none,
            },
        );
        assert!(r.cards[0].after.is_none());
    }

    #[test]
    fn a_rule_silences_the_subject_it_names_and_nothing_else() {
        let mut s = Suppressions::new();
        s.add(Rule {
            service: 1,
            subject: 7,
            reason: "the health check logs this".to_string(),
            created_nanos: 0,
            expires_nanos: 0,
        });
        assert!(s.covers(1, 7, 0));
        assert!(!s.covers(1, 8, 0));
        assert!(!s.covers(2, 7, 0));
    }

    #[test]
    fn a_wildcard_rule_silences_a_whole_service() {
        let mut s = Suppressions::new();
        s.add(Rule {
            service: 1,
            subject: ANY_SUBJECT,
            reason: "staging".to_string(),
            created_nanos: 0,
            expires_nanos: 0,
        });
        assert!(s.covers(1, 7, 0));
        assert!(s.covers(1, 99, 0));
        assert!(!s.covers(2, 7, 0));
    }

    #[test]
    fn an_expired_rule_stops_silencing() {
        let mut s = Suppressions::new();
        s.add(Rule {
            service: 1,
            subject: 7,
            reason: "snoozed for the migration".to_string(),
            created_nanos: 0,
            expires_nanos: 10 * MIN,
        });
        assert!(s.covers(1, 7, 5 * MIN));
        assert!(!s.covers(1, 7, 10 * MIN));
        s.drop_expired(10 * MIN);
        assert!(s.is_empty());
    }

    #[test]
    fn suppressed_findings_are_dropped_and_counted() {
        let cfg = Config::default();
        let mut s = Suppressions::new();
        s.add(Rule {
            service: 1,
            subject: 7,
            reason: "known".to_string(),
            created_nanos: 0,
            expires_nanos: 0,
        });
        let pile = vec![
            first_seen(0, 1, 7),
            first_seen(MIN, 1, 7),
            first_seen(2 * MIN, 1, 8),
        ];
        let r = reduce(
            &cfg,
            Inputs {
                findings: &pile,
                changes: &[],
                suppressions: &s,
            },
        );
        assert_eq!(r.suppressed, 2);
        assert_eq!(r.cards.len(), 1);
        assert_eq!(r.cards[0].members[0].subject, 8);
    }

    #[test]
    fn churn_is_distinct_subjects_an_hour_and_a_short_pile_is_charged_one_hour() {
        let cfg = Config::default();
        let pile: Vec<Finding> = (0..30).map(|i| first_seen(i * MIN / 60, 4, i)).collect();
        let r = reduce_only(&cfg, &pile);
        assert_eq!(
            r.churn,
            vec![(4, 30.0)],
            "half a minute is not 3600 an hour"
        );
    }

    #[test]
    fn churn_ranks_a_service_down() {
        let cfg = Config::default();
        // One finding in a quiet service, one in a service producing a new
        // subject every few seconds: same evidence, so only churn differs.
        let mut pile = vec![first_seen(0, 1, 1)];
        pile.extend((0..60).map(|i| first_seen(i * SECOND_NANOS, 2, 1000 + i)));
        let r = reduce_only(&cfg, &pile);
        let quiet = r.cards.iter().find(|c| c.services == vec![1]).unwrap();
        let noisy = r.cards.iter().find(|c| c.services == vec![2]).unwrap();
        let term = |c: &Card| {
            c.rank
                .terms
                .iter()
                .find(|t| t.name == "churn")
                .unwrap()
                .value
        };
        assert_eq!(
            term(quiet),
            0.0,
            "one subject an hour is under the free rate"
        );
        assert!(term(noisy) < 0.0, "sixty subjects an hour is not");
    }

    #[test]
    fn a_measured_rate_outranks_a_first_sighting() {
        let cfg = Config::default();
        let spike = Finding {
            at_nanos: 0,
            kind: "rate",
            service: 1,
            subject: 1,
            route: ANY_ROUTE,
            trace: None,
            evidence: Evidence::Rate {
                observed: 510.0,
                expected: 12.0,
                spread: 4.0,
                per: "a minute",
                when: "Tuesday 14:00".to_string(),
                // Established: these cases are about the reducer, not about
                // band confidence.
                provisional: false,
            },
        };
        // Far enough apart to be two incidents.
        let novel = first_seen(HOUR_NANOS, 2, 2);
        let r = reduce_only(&cfg, &[spike, novel]);
        assert_eq!(r.cards[0].lead().kind, "rate");
        assert_eq!(
            r.cards[0].rank.terms[1].why,
            "normal for Tuesday 14:00 is 12 plus or minus 4 a minute, this is 510"
        );
    }

    #[test]
    fn the_strongest_occurrence_is_the_one_reported() {
        let cfg = Config::default();
        let at = |t: u64, observed: f64| Finding {
            at_nanos: t,
            kind: "rate",
            service: 1,
            subject: 1,
            route: ANY_ROUTE,
            trace: None,
            evidence: Evidence::Rate {
                observed,
                expected: 12.0,
                spread: 4.0,
                per: "a minute",
                when: "Tuesday 14:00".to_string(),
                // Established: these cases are about the reducer, not about
                // band confidence.
                provisional: false,
            },
        };
        let r = reduce_only(&cfg, &[at(0, 20.0), at(MIN, 510.0), at(2 * MIN, 30.0)]);
        assert!(r.cards[0].members[0]
            .evidence
            .sentence()
            .ends_with("this is 510"));
    }

    #[test]
    fn every_card_carries_every_rank_term() {
        let cfg = Config::default();
        let pile: Vec<Finding> = (0..5)
            .map(|i| first_seen(i * HOUR_NANOS, i as u32, i))
            .collect();
        let r = reduce_only(&cfg, &pile);
        assert_eq!(r.cards.len(), 5);
        for c in &r.cards {
            let names: Vec<&str> = c.rank.terms.iter().map(|t| t.name).collect();
            assert_eq!(
                names,
                [
                    "certainty",
                    "deviation",
                    "breadth",
                    "volume",
                    "change",
                    "churn"
                ]
            );
            assert!(c.rank.terms.iter().all(|t| !t.why.is_empty()));
            let total: f64 = c.rank.terms.iter().map(|t| t.value).sum();
            assert!(
                (total - c.rank.score).abs() < 1e-9,
                "the score is the sum of its terms"
            );
        }
    }

    #[test]
    fn the_list_is_capped_and_says_what_it_cut() {
        let cfg = Config {
            max_cards: 3,
            ..Config::default()
        };
        let pile: Vec<Finding> = (0..20)
            .map(|i| first_seen(i * HOUR_NANOS, i as u32, i))
            .collect();
        let r = reduce_only(&cfg, &pile);
        assert_eq!(r.cards.len(), 3);
        assert_eq!(r.produced, 20);
    }

    #[test]
    fn the_same_pile_in_a_different_order_makes_the_same_list() {
        let cfg = Config::default();
        let mut pile: Vec<Finding> = (0..200)
            .map(|i| first_seen(i * MIN / 7, (i % 5) as u32, i % 31))
            .collect();
        let forwards = reduce_only(&cfg, &pile);
        pile.reverse();
        let backwards = reduce_only(&cfg, &pile);
        let shape = |r: &Reduced| {
            r.cards
                .iter()
                .map(|c| {
                    (
                        c.first_at_nanos,
                        c.lead().subject,
                        format!("{:.6}", c.rank.score),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(shape(&forwards), shape(&backwards));
        assert_eq!(forwards.produced, backwards.produced);
    }

    #[test]
    fn durations_read_like_a_person_wrote_them() {
        assert_eq!(duration_words(0), "0 seconds");
        assert_eq!(duration_words(SECOND_NANOS), "1 second");
        assert_eq!(duration_words(40 * SECOND_NANOS), "40 seconds");
        assert_eq!(duration_words(90 * SECOND_NANOS), "1.5 minutes");
        assert_eq!(duration_words(2 * HOUR_NANOS), "2 hours");
        assert_eq!(duration_words(7 * DAY_NANOS), "7 days");
    }

    #[test]
    fn numbers_lose_the_decimal_point_when_there_is_nothing_after_it() {
        assert_eq!(number(12.0), "12");
        assert_eq!(number(12.5), "12.5");
        assert_eq!(number(0.0), "0");
    }
}
