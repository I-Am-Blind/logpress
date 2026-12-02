//! One candidate finding: what it is about, and the evidence that justifies
//! it.

use super::*;

/// One candidate finding, as a detector hands it over.
#[derive(Clone, Debug)]
pub struct Finding {
    /// When it happened. Nanoseconds since the Unix epoch.
    pub at_nanos: u64,
    /// Which detector said so, e.g. `"first-occurrence"`. Names the row on the
    /// card, and is part of the deduplication key so two detectors firing on
    /// one subject stay two findings.
    pub kind: &'static str,
    /// The service the finding is about.
    pub service: u32,
    /// The thing the finding is about: a template id, a path fingerprint, the
    /// hash of an invariant name. Whatever it is, it has to be the same number
    /// next time the same thing happens, or nothing here deduplicates.
    pub subject: u64,
    /// The request path it came from, or [`ANY_ROUTE`].
    pub route: u32,
    /// The trace it came from, where there is one.
    pub trace: Option<u64>,
    /// The numbers that justify it, in a form that renders to a sentence.
    pub evidence: Evidence,
}

/// Why a detector thinks this is worth saying.
///
/// Every variant renders to a sentence, because a card carrying a score and no
/// derivation is a card nobody can argue with.
#[derive(Clone, Debug, PartialEq)]
pub enum Evidence {
    /// A rate compared with what the baseline expected for this time of week.
    Rate {
        observed: f64,
        expected: f64,
        /// The spread the baseline reported around `expected`.
        spread: f64,
        /// What the numbers are counted over, e.g. `"a minute"`.
        per: &'static str,
        /// What the baseline was drawn from, e.g. `"Tuesday 14:00"`.
        when: String,
        /// The band did not come from the bucket it was asked for.
        ///
        /// An hour-of-week bucket is visited once a week, so a young store
        /// answers from a coarser bucket instead; that answer is real but
        /// weaker, and this field says which. See `PROVISIONAL_CERTAINTY`.
        ///
        /// A plain flag, not the three-state `baseline::Confidence`: there
        /// is no third case here, since a baseline with no history produces
        /// no band and so no finding at all.
        provisional: bool,
    },
    /// Something with no history at all.
    FirstSeen {
        /// How long there has been history to not see it in.
        history_nanos: u64,
    },
    /// A fact the code asserts about itself that did not hold.
    ///
    /// The top rung of the certainty ladder, and the only one the
    /// application wrote instead of a detector inferring it. The contract
    /// is `docs/ANOMALY-ATTRIBUTES.md`: a violation arrives as an ordinary
    /// log record carrying `logpress.anomaly.class = "invariant"` and a
    /// typed `logpress.anomaly.held`, with both outcomes recorded, so the
    /// violation count is a rate, not a bare count.
    Invariant {
        name: String,
        violations: u64,
        occurrences: u64,
    },
    /// A declared checkpoint that some requests reached and others did not.
    ///
    /// The checkpoints of one request are the records sharing its trace id
    /// in timestamp order; a request that stopped early is one missing a
    /// checkpoint its peers have. The denominator is a count of real
    /// requests, not a model.
    ///
    /// Weaker than an invariant and stronger than a rate: the application
    /// named the checkpoint, so it means something, but asserted nothing
    /// about whether missing it was wrong; that inference is the
    /// detector's.
    Missing {
        /// The checkpoint that was not reached.
        checkpoint: String,
        /// The checkpoint they all did reach, and after which the paths part.
        after: String,
        /// Requests that reached `after`.
        peers: u64,
        /// Those of them that never reached `checkpoint` at all.
        missing: u64,
    },
}

impl Evidence {
    /// The evidence as a sentence, for the card.
    pub fn sentence(&self) -> String {
        match self {
            Evidence::Rate {
                observed,
                expected,
                spread,
                per,
                when,
                provisional,
            } => format!(
                "normal for {when} is {} plus or minus {} {per}, this is {}{}",
                number(*expected),
                number(*spread),
                number(*observed),
                if *provisional {
                    " (provisional: that bucket has not been seen often enough yet, \
                     so this is the coarser band)"
                } else {
                    ""
                }
            ),
            Evidence::FirstSeen { history_nanos } => format!(
                "never seen before in {} of history",
                duration_words(*history_nanos)
            ),
            Evidence::Invariant {
                name,
                violations,
                occurrences,
            } => format!("{name} was checked {occurrences} times and did not hold {violations}"),
            Evidence::Missing {
                checkpoint,
                after,
                peers,
                missing,
            } => format!(
                "{missing} of the {peers} request{} that reached {after} never reached \
                 {checkpoint}",
                if *peers == 1 { "" } else { "s" }
            ),
        }
    }

    /// How far outside normal this is, on one scale across every variant.
    ///
    /// For a rate it is the real thing: distance from the baseline in units
    /// of the baseline's own spread. The other variants have no spread to
    /// divide by, so the number is a stated mapping onto the same range
    /// instead of a measurement.
    ///
    /// A first sighting is capped at `MAX_NOVELTY_STRENGTH`, a fifth of what
    /// the others can reach: a thing never seen before is the weakest
    /// evidence there is, and must not push a fact or a measured spike down
    /// the list.
    pub fn strength(&self) -> f64 {
        let raw = match self {
            Evidence::Rate {
                observed,
                expected,
                spread,
                ..
            } => {
                // Floored at one, or a spread of zero (no variation at all)
                // would make any difference infinitely surprising.
                (observed - expected).abs() / spread.max(1.0)
            }
            // The longer it has been watched without appearing, the more its
            // appearance means: logarithmic, so a month of history is worth
            // more than a day but not thirty times more.
            Evidence::FirstSeen { history_nanos } => {
                let hours = *history_nanos as f64 / HOUR_NANOS as f64;
                MAX_NOVELTY_STRENGTH * (1.0 + hours).ln() / (1.0 + NOVELTY_FULL_HISTORY_HOURS).ln()
            }
            Evidence::Invariant { violations, .. } => (1.0 + *violations as f64).ln(),
            // The same stated mapping as an invariant's: no spread to divide
            // by, so log-scaled count is what's left to go on.
            Evidence::Missing { missing, .. } => (1.0 + *missing as f64).ln(),
        };
        raw.clamp(0.0, MAX_STRENGTH)
    }

    /// How much the evidence is worth being right about, before any number in
    /// it is read.
    ///
    /// An invariant is the application saying what mattered, so a violation
    /// is a fact. A missing checkpoint is the application naming the step
    /// and the detector counting who reached it. A rate against a baseline
    /// is a measurement with an error bar. A first sighting is none of
    /// those, and sits at the bottom.
    pub(super) fn certainty(&self) -> f64 {
        match self {
            Evidence::Invariant { .. } => 3.0,
            Evidence::Missing { .. } => MISSING_CHECKPOINT_CERTAINTY,
            Evidence::Rate {
                provisional: false, ..
            } => 2.0,
            Evidence::Rate {
                provisional: true, ..
            } => PROVISIONAL_CERTAINTY,
            Evidence::FirstSeen { .. } => 1.0,
        }
    }

    pub(super) fn certainty_words(&self) -> &'static str {
        match self {
            Evidence::Invariant { .. } => "the code asserted this and it did not hold",
            Evidence::Missing { .. } => {
                "the application declared this checkpoint and these requests never reached it"
            }
            Evidence::Rate {
                provisional: false, ..
            } => "measured against a baseline",
            Evidence::Rate {
                provisional: true, ..
            } => "measured against a baseline that is not warm for this hour yet",
            Evidence::FirstSeen { .. } => "novelty, which on real logs is mostly benign",
        }
    }
}

/// A deploy, a config flip, a scaling event or a migration.
///
/// These arrive as ordinary events. Nothing here detects them; the caller
/// recognises them and hands them over, because what counts as a deploy is a
/// property of a deployment and not of this code.
#[derive(Clone, Debug)]
pub struct Change {
    pub at_nanos: u64,
    pub kind: ChangeKind,
    /// The service it touched, or [`ANY_SERVICE`] for one that touched
    /// everything.
    pub service: u32,
    /// What to call it on the card, e.g. `"v2.14"`.
    pub label: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    Deploy,
    Config,
    Scaling,
    Migration,
}

impl ChangeKind {
    /// The verb that reads correctly after the label: "v2.14 went out".
    pub fn happened(self) -> &'static str {
        match self {
            ChangeKind::Deploy => "went out",
            ChangeKind::Config => "changed",
            ChangeKind::Scaling => "scaled",
            ChangeKind::Migration => "ran",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ChangeKind::Deploy => "deploy",
            ChangeKind::Config => "config",
            ChangeKind::Scaling => "scaling",
            ChangeKind::Migration => "migration",
        }
    }
}
