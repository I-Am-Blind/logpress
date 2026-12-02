//! Three questions the store answers without decoding a block.
//!
//! Every block is stored beside a summary of what it holds: rows per
//! template, rows per `(service, host)`, rows per severity, and the
//! highest severity in it. Every template also has a row in
//! `template_registry`, which retention never prunes. `logpress query`
//! reads those summaries to skip blocks it would otherwise decode. These
//! three commands never get past them at all:
//!
//! - `diff`: which templates changed rate between two time windows.
//! - `first-seen`: when a template first appeared, and when it was last seen.
//! - `facets`: which services a window holds, and how many rows each has.
//!
//! A summary describes a whole block, so a window selects blocks and gets
//! all of every block it selects: the counts cover the span of the
//! blocks, usually wider than the window asked for, and two windows not
//! separated by a block boundary share a block and count it twice. Every
//! answer prints the span it really covered and how many blocks it
//! counted.
//!
//! A stale index is refused, not worked around: the summary tables answer
//! "no rows" for a block that has none, indistinguishable from "no
//! matching rows". A store whose blocks predate them, or were written
//! under an older version, gets an error naming `logpress reindex`, not a
//! confident wrong number.
//!
//! # Where code lives
//!
//! - `summaries.rs`: the connections, the windows, and the counts
//! - `diff.rs`: two windows, template by template
//! - `stats.rs`: the arithmetic that decides whether a difference is real
//! - `first_seen.rs`: when a template first and last appeared
//! - `facets.rs`: services or hosts in a window, with counts
//! - `print.rs`: every report as a table or as JSON
//! - `cmd.rs`: the three commands and their flags

mod cmd;
mod diff;
mod facets;
mod first_seen;
mod print;
mod stats;
mod summaries;

pub use cmd::{run_diff, run_facets, run_first_seen, DiffArgs, FacetArgs, FirstSeenArgs};
use diff::*;
use facets::*;
use first_seen::*;
use print::*;
use stats::*;
use summaries::*;

use anyhow::Result;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Instant;

use super::scan::clean_template;
use logpress_config::Config;
use logpress_store::{BlockHead, DaySummaries, MetaIndex, Store};
use logpress_util::time::format_time;
use logpress_util::time::{day_start_nanos, parse_time};

const NANOS_PER_SECOND: f64 = 1e9;

// `Window` is `logpress_util::time::Window`, not a second copy of the same
// two fields. Free functions here, not methods on it: Rust allows an
// inherent impl only in the crate that defines the type, and `report`
// returns a `WindowReport`, a shape this file invented for its own JSON.
use logpress_util::time::Window;

#[cfg(test)]
mod tests {
    use super::*;

    /// Two-sided binomial p-values, against numbers worked out by hand.
    ///
    /// At p = 1/2 the distribution is symmetric, so the method of small
    /// p-values is exactly twice the tail and the answer can be written down:
    /// ten heads out of ten is 2/1024, and fifteen or more out of twenty is
    /// twice 21,700/1,048,576.
    #[test]
    fn the_exact_test_agrees_with_arithmetic() {
        assert!((binomial_two_sided(10, 10, 0.5) - 2.0 / 1024.0).abs() < 1e-12);
        assert!((binomial_two_sided(10, 0, 0.5) - 2.0 / 1024.0).abs() < 1e-12);
        let want = 2.0 * 21_700.0 / 1_048_576.0;
        assert!((binomial_two_sided(20, 15, 0.5) - want).abs() < 1e-12);
        // The outcome the null expects is never evidence against it.
        assert!((binomial_two_sided(20, 10, 0.5) - 1.0).abs() < 1e-12);
    }

    /// An unbalanced pair of windows is the case the conditional test exists
    /// for: the same count over half the time is twice the rate.
    #[test]
    fn a_shorter_window_needs_fewer_rows_to_look_the_same() {
        let same = rate_test(100, 50, 100.0, 50.0, 10_000);
        assert!(
            same.p_value > 0.5,
            "half the rows in half the time: {same:?}",
        );
        let doubled = rate_test(100, 100, 100.0, 50.0, 10_000);
        assert!(
            doubled.p_value < 1e-4,
            "the same rows in half the time is twice the rate: {doubled:?}",
        );
        assert!((same.p_null - 1.0 / 3.0).abs() < 1e-6);
    }

    /// The two ways of getting a p-value have to agree where both are valid,
    /// or the `--exact-max` boundary would be a step in the answers.
    #[test]
    fn the_normal_approximation_tracks_the_exact_test() {
        for b in [500u64, 520, 550, 600] {
            let exact = rate_test(1000 - b, b, 50.0, 50.0, 10_000);
            let normal = rate_test(1000 - b, b, 50.0, 50.0, 0);
            assert_eq!(exact.method, Method::Exact);
            assert_eq!(normal.method, Method::Normal);
            let (x, n) = (exact.p_value, normal.p_value);
            assert!(
                (x - n).abs() <= 0.02 * x.max(n) + 1e-9,
                "b = {b}: exact {x:e} against normal {n:e}",
            );
        }
    }

    /// The complementary error function, against published values.
    #[test]
    fn the_normal_tail_is_the_tail() {
        for (x, want) in [(0.0, 1.0), (1.0, 0.157_299_2), (2.0, 0.004_677_73)] {
            let got = erfc(x);
            assert!(
                (got - want).abs() < 1.2e-7 * want.max(1.0),
                "erfc({x}) = {got}"
            );
        }
        // 1.96 sigma is the textbook 5%.
        let p = erfc(1.959_964 / std::f64::consts::SQRT_2);
        assert!((p - 0.05).abs() < 1e-6, "{p}");
    }

    /// Benjamini-Hochberg, where its definition puts the line.
    ///
    /// With five tests at alpha = 0.05 the ladder is 0.01, 0.02, 0.03, 0.04,
    /// 0.05. The largest p-value at or below its own rung is 0.03, and every
    /// p-value at or below it is called, including any that failed its own
    /// rung on the way up.
    #[test]
    fn the_multiplicity_correction_takes_the_largest_rung_that_clears() {
        let ps = [0.001, 0.008, 0.03, 0.2, 0.9];
        assert!((bh_threshold(ps.into_iter(), 0.05) - 0.03).abs() < 1e-12);
        // Nothing clears, so nothing is called: a threshold of zero marks no row.
        assert_eq!(bh_threshold([0.2, 0.3, 0.4].into_iter(), 0.01), 0.0);
        assert_eq!(bh_threshold(std::iter::empty(), 0.01), 0.0);
    }

    /// A template nobody sent in either window is not a test with an answer.
    #[test]
    fn an_empty_pair_of_counts_is_not_evidence() {
        let t = rate_test(0, 0, 60.0, 60.0, 1000);
        assert_eq!(t.p_value, 1.0);
        assert_eq!(t.z, 0.0);
    }

    /// A window with no span cannot produce a rate, and must not produce a
    /// verdict either.
    #[test]
    fn a_window_with_no_time_in_it_yields_no_verdict() {
        let t = rate_test(10, 10, 0.0, 60.0, 1000);
        assert_eq!(t.p_value, 1.0);
    }

    /// "New" is a claim about the store's history, not about window A.
    #[test]
    fn newness_is_read_from_the_registry_not_from_the_baseline() {
        let b_since = 1_000;
        // Absent from A, but the store saw it before B began.
        assert_eq!(classify(0, 5, Some(500), b_since), Change::Returned);
        // Absent from A, and the store had never seen it before B.
        assert_eq!(classify(0, 5, Some(1_000), b_since), Change::New);
        // In both, so the test decides; the verdict is set after it runs.
        assert_eq!(classify(3, 5, Some(500), b_since), Change::Shifted);
        assert_eq!(classify(3, 0, Some(500), b_since), Change::Gone);
        // No registry row is not evidence of newness.
        assert_eq!(classify(0, 5, None, b_since), Change::Returned);
    }

    /// A day-file stamp names midnight UTC, which is what prunes the files a
    /// window cannot need.
    #[test]
    fn a_day_stamp_maps_back_to_its_own_midnight() {
        for ns in [0u64, 1_700_000_000_000_000_000, 1_785_000_000_000_000_000] {
            let stamp = logpress_util::time::day_stamp(ns);
            let start = day_start_nanos(stamp);
            assert!(start <= ns, "{stamp} starts after {ns}");
            assert!(
                ns - start < logpress_util::time::NANOS_PER_DAY,
                "{stamp} is not the day of {ns}"
            );
        }
    }
}
