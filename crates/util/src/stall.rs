//! Counting a run of failures, so a caller reports the first few and then
//! backs off.
//!
//! Reports go out on failure 1, 2, 4, 8, and so on, doubling up to 1,024, then
//! every 1,024th after that. Counted, not timed, because the caller owns the
//! clock and the retry rate is the fact worth carrying.
//!
//! A tracker holds one run of attempts; it does not know what failed, so
//! unrelated failures should not share a tracker.

use std::time::{Duration, Instant};

/// After this many consecutive failures, doubling stops and the report
/// interval holds here, so a long stall keeps being heard from.
const MAX_STRIDE: u64 = 1024;

/// One repeated failure, and how long it has been repeating.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Failure {
    /// How many attempts in a row have now failed, this one included. 1 is the
    /// first failure of an episode and reads differently from the rest.
    pub consecutive: u64,
    /// How long the episode has been running.
    pub elapsed: Duration,
}

impl Failure {
    /// Whether this is the failure that opened the episode.
    ///
    /// The first failure is worth logging in full; later ones just need the
    /// count.
    pub fn is_first(&self) -> bool {
        self.consecutive == 1
    }
}

/// The end of an episode: what it cost and how long it lasted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recovery {
    pub failures: u64,
    pub elapsed: Duration,
}

/// A run of consecutive failures on one repeatedly retried operation.
#[derive(Debug, Default)]
pub struct Stall {
    consecutive: u64,
    started: Option<Instant>,
    /// The next value of `consecutive` that earns a report.
    next_report: u64,
}

impl Stall {
    pub const fn new() -> Self {
        Stall {
            consecutive: 0,
            started: None,
            next_report: 1,
        }
    }

    /// How many attempts in a row have failed. Zero when the last one worked.
    pub fn consecutive(&self) -> u64 {
        self.consecutive
    }

    /// Records one failure. Returns `Some` when this one should be reported.
    pub fn failed(&mut self) -> Option<Failure> {
        let started = *self.started.get_or_insert_with(Instant::now);
        self.consecutive += 1;
        if self.consecutive < self.next_report {
            return None;
        }
        self.next_report = match self.consecutive < MAX_STRIDE {
            true => self.consecutive * 2,
            false => self.consecutive + MAX_STRIDE,
        };
        Some(Failure {
            consecutive: self.consecutive,
            elapsed: started.elapsed(),
        })
    }

    /// Records one success. Returns `Some` when it ended a run of failures.
    pub fn recovered(&mut self) -> Option<Recovery> {
        let failures = std::mem::take(&mut self.consecutive);
        let started = self.started.take();
        self.next_report = 1;
        // A success after a success is the common case; it must cost and print nothing.
        let started = started?;
        (failures > 0).then(|| Recovery {
            failures,
            elapsed: started.elapsed(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repeating_failure_is_reported_on_a_doubling_then_fixed_cadence() {
        let mut s = Stall::new();
        let mut reported = Vec::new();
        for _ in 0..5_000 {
            if let Some(f) = s.failed() {
                reported.push(f.consecutive);
            }
        }
        // Values written out literally so the doubling is checkable by eye.
        assert_eq!(
            reported,
            vec![1, 2, 4, 8, 16, 32, 64, 128, 256, 512, 1024, 2048, 3072, 4096]
        );
        assert_eq!(
            s.consecutive(),
            5_000,
            "the count is the failures, not the lines"
        );
    }

    #[test]
    fn a_hundred_seconds_of_ticks_costs_eleven_lines() {
        let mut s = Stall::new();
        let lines = (0..MAX_STRIDE).filter(|_| s.failed().is_some()).count();
        assert_eq!(lines, 11, "1, 2, 4 ... 512, 1024");
    }

    /// Without the cap, the interval would double forever and go silent for
    /// hours at a time.
    #[test]
    fn a_long_stall_keeps_reporting_at_a_fixed_interval() {
        let mut s = Stall::new();
        for _ in 0..2_048 {
            s.failed();
        }
        let mut gaps = Vec::new();
        let mut since = 0u64;
        for _ in 0..(MAX_STRIDE * 4) {
            since += 1;
            if s.failed().is_some() {
                gaps.push(since);
                since = 0;
            }
        }
        assert!(!gaps.is_empty(), "a long stall went silent");
        assert!(
            gaps.iter().all(|g| *g == MAX_STRIDE),
            "the interval stopped being fixed: {gaps:?}"
        );
    }

    #[test]
    fn recovery_is_reported_once_and_only_after_a_failure() {
        let mut s = Stall::new();
        assert_eq!(s.recovered(), None, "a first success is not a recovery");
        s.failed();
        s.failed();
        s.failed();
        let r = s.recovered().expect("three failures then a success");
        assert_eq!(r.failures, 3);
        assert_eq!(s.recovered(), None, "recovery is reported once, not twice");
        assert_eq!(s.consecutive(), 0);
    }

    /// Reusing the tracker must reset the cadence for the next episode.
    #[test]
    fn a_second_episode_starts_over() {
        let mut s = Stall::new();
        for _ in 0..64 {
            s.failed();
        }
        s.recovered();
        assert_eq!(
            s.failed().map(|f| f.consecutive),
            Some(1),
            "the first failure of a new episode must be reported"
        );
        assert!(s.failed().expect("the second, too").consecutive == 2);
    }
}
