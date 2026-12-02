//! The detectors: seven questions asked of a signal's own history.
//!
//! This module owns neither of the two hard parts. [`super::baseline`] says
//! what a signal normally does; [`super::findings`] decides what is worth
//! showing and in what order. What is here is the middle: turn counters
//! into findings, and say what the arithmetic was.
//!
//! A pure function of its inputs: no store, no clock, no file. `cmd.rs` is
//! the half that reads a store and prints, and `logpress detect` is the two
//! of them together.
//!
//! # Rank, never page
//!
//! A first-occurrence signal on real logs fires far too often to page on,
//! so nothing here has a threshold anything fires on: it produces findings
//! and hands them to a ranker.
//!
//! # Rate, not existence
//!
//! Every detector here signals when a signal departs from *its own*
//! history, never when something is new: inserted and removed logging
//! statements are mostly a fact about a deploy, not an incident.
//!
//! [`Class::Paths`] is the one detector about novelty, and it requires a
//! second sighting before it says anything: a path taken exactly once is a
//! large share of distinct paths and almost none of the traffic, so waiting
//! for a recurrence removes most of the noise and loses almost nothing.
//!
//! # Seven classes, and what each one reads
//!
//! | class | signal | read from | decodes blocks |
//! |---|---|---|---|
//! | [`Class::Failures`] | rows at ERROR and above, per service per minute | `rollup_1m` | no |
//! | [`Class::Volume`] | all rows, per service per minute | `rollup_1m` | no |
//! | [`Class::Paths`] | the code path a request took | block payloads | yes |
//! | [`Class::Metrics`] | one metric series' value per minute | block payloads | yes |
//! | [`Class::Invariants`] | a declared invariant's violation rate | block payloads | yes |
//! | [`Class::Checkpoints`] | a declared checkpoint some requests never reached | block payloads | yes |
//! | [`Class::Baselines`] | a declared value's own history | block payloads | yes |
//!
//! The first two are on by default and read `meta.db` and nothing else. The
//! rest decode every block in the range, so they are behind `--paths`,
//! `--metrics` and `--declared`.
//!
//! # Declared beats mined, where the application bothered to declare
//!
//! Mining finds patterns in text nobody labelled: good at "this line is
//! new", bad at "this number is wrong". The last three classes cover the
//! other half: `docs/ANOMALY-ATTRIBUTES.md` is the contract for an
//! application to say what mattered, and a declared record arrives as an
//! ordinary OTLP log line carrying `logpress.anomaly.class`, `.name` and a
//! typed payload.
//!
//! Every one of them reads the attribute column and never the body, which
//! is rendered for a person, not parsed by a detector.
//!
//! # Explicit failures are a rate, not a count
//!
//! An ERROR line sounds like the strongest evidence there is, but plenty of
//! services log errors continuously and correctly. The failure detector
//! baselines the error stream on its own and reports when it departs from
//! what that service's errors normally do, which also catches the first
//! error a clean service has ever logged: a band of zero to zero puts one
//! error outside it.
//!
//! # Nothing from the hour being judged is in the band it is judged against
//!
//! Folding each minute in as it is read would judge minute 40 against a
//! band that already holds minutes 1 to 39 of the same hour, measuring how
//! self-consistent an hour is instead of how it compares to its history. The
//! whole hour is judged first and folded afterwards, so a forty-minute
//! incident cannot train the band that is supposed to catch it.
//!
//! # Warm-up is visible, and it changes the order
//!
//! An hour-of-week bucket is worth trusting after about eight visits. Until
//! then a store answers from a coarser bucket instead; that answer is real
//! but weaker, and [`crate::findings::Evidence::Rate`]'s `provisional` flag
//! carries both facts into the output, lowering the card's certainty term.
//!
//! # What is not here
//!
//! Two classes are not built, because what they need does not exist.
//!
//! * **Latency.** Duration is summarised nowhere: a span is stored as one
//!   event whose timestamp is its start and whose observed time is its end,
//!   and nothing counted at seal time is keyed by a route.
//! * **Data shape.** A template's variables decode to strings whatever they
//!   were encoded as, and no numeric aggregation over them exists anywhere.
//!
//! Invariants is a declared class, like Checkpoints and Baselines: an
//! application reports a violation rate as an ordinary declared record.
//!
//! # Where code lives
//!
//! - `common.rs`: which detectors to run, what one watches, and the id a
//!   signal is deduplicated on
//! - `rate.rs`: one signal's minutes, judged against a baseline
//! - `paths.rs`: a request path the registry has not seen before
//! - `drift.rs`: a metric series' step size, and a reading outside it
//! - `declared.rs`: what the application said about itself

mod common;
mod declared;
mod drift;
mod paths;
mod rate;

pub use common::*;
pub use declared::*;
pub use drift::*;
pub use paths::*;
pub use rate::*;

use logpress_codec::hash::fnv1a64;
use std::collections::{BTreeMap, BTreeSet};

use crate::baseline::{Baseline, Confidence, Position};
use crate::findings::{Evidence, Finding, ANY_ROUTE};
use crate::fingerprint::{self, Canon, Registry, Step};

#[cfg(test)]
mod tests;
