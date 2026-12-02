//! What every rule shares: which detectors to run, the thing one watches
//! over time, and the id a signal is deduplicated on.

use super::*;

/// Nanoseconds in one minute bucket.
///
/// The same arithmetic `store::bucket_start` does, spelled again because this
/// module is compiled by the bench harness without the store.
/// `cmd::tests::the_two_minute_clocks_agree` pins the two together.
pub const MINUTE_NANOS: u64 = 60_000_000_000;

/// Bucket width for the path registry's counters.
///
/// One hour: no path rule asks for a finer grain, and a finer one would
/// multiply the counter rows for the same information.
pub const PATH_BUCKET_NANOS: u64 = 3_600_000_000_000;

/// Which detectors to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Class {
    /// Rows at or above the error severity, per service per minute.
    Failures,
    /// Rows of any severity, per service per minute.
    Volume,
    /// The code path a request took, from the template ids it left behind.
    Paths,
    /// One metric series' value, per minute.
    Metrics,
    /// A declared invariant, and how often it did not hold.
    Invariants,
    /// A declared checkpoint that some requests reached and others did not.
    Checkpoints,
    /// A declared value, against its own history.
    Baselines,
}

impl Class {
    /// The name that goes on the card, and into the JSON.
    pub fn kind(self) -> &'static str {
        match self {
            Class::Failures => "error-rate",
            Class::Volume => "rate-shift",
            Class::Paths => "first-occurrence",
            Class::Metrics => "resource-drift",
            Class::Invariants => "invariant",
            Class::Checkpoints => "stopped-early",
            Class::Baselines => "declared-baseline",
        }
    }

    /// True for the classes that have to open block payloads.
    pub fn reads_blocks(self) -> bool {
        !matches!(self, Class::Failures | Class::Volume)
    }

    /// True for the three classes that read `logpress.anomaly.*`.
    pub fn is_declared(self) -> bool {
        matches!(
            self,
            Class::Invariants | Class::Checkpoints | Class::Baselines
        )
    }

    /// The three declared classes, which one flag turns on together.
    ///
    /// One scan answers all three, so there is nothing to gain by asking for
    /// them separately and a flag per class to explain if they were split.
    pub const DECLARED: [Class; 3] = [Class::Invariants, Class::Checkpoints, Class::Baselines];
}

/// One thing a detector watches over time.
///
/// The name is both the baseline's key and the words a person reads, and the
/// subject is the number the reducer deduplicates and suppresses on. The
/// subject has to mean the same thing on the next run or a suppression rule
/// written today stops matching tomorrow, so it is a stable hash of the name
/// and never a position in a list.
#[derive(Debug, Clone)]
pub struct Watched {
    pub name: String,
    pub service: u32,
    pub subject: u64,
    pub kind: &'static str,
    /// What the numbers are counted over, for the sentence.
    pub per: &'static str,
    /// Multiplies a baseline unit back into the signal's own units. One for a
    /// row count; see `step_for` for a metric.
    pub step: f64,
}

impl Watched {
    pub fn counts(name: String, service: u32, class: Class, per: &'static str) -> Self {
        Watched {
            subject: subject_of(&name),
            name,
            service,
            kind: class.kind(),
            per,
            step: 1.0,
        }
    }
}

/// The stable id a signal is deduplicated and suppressed on.
///
/// `fnv1a64` is this store's stable hash, the same one a path fingerprint and a
/// stack hash use. It does not move between builds, which is what a
/// suppression rule in a file needs.
pub fn subject_of(name: &str) -> u64 {
    fnv1a64(name.as_bytes())
}
