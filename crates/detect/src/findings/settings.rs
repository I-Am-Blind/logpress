//! The windows and the weights, as data.

use super::*;

/// What orders the list, as numbers instead of code.
///
/// A stated policy: nothing in this tree carries labelled incidents, so
/// none of these are fitted, and presenting them as if they were would be
/// dishonest. Every term they weight is printed on the card, so a person
/// who disagrees can point at the term, not the total.
#[derive(Clone, Copy, Debug)]
pub struct Weights {
    /// What kind of evidence this is, before any number in it is read.
    pub certainty: f64,
    /// How far outside normal, from [`Evidence::strength`].
    pub deviation: f64,
    /// How many distinct subjects and services the card covers.
    pub breadth: f64,
    /// How many times it happened, log-scaled.
    pub volume: f64,
    /// How close in time the card is to a change.
    pub change: f64,
    /// How much the service's own subject churn discounts it. Negative.
    pub churn: f64,
}

impl Default for Weights {
    fn default() -> Self {
        Weights {
            certainty: 1.0,
            deviation: 1.0,
            breadth: 1.0,
            volume: 0.5,
            // Two, so a card sitting right behind a deploy outranks an
            // otherwise equal card that is not explained by anything.
            change: 2.0,
            churn: -1.5,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    /// Two findings about one subject closer together than this are one
    /// finding with a count.
    pub dedup_window_nanos: u64,
    /// A gap longer than this ends an incident. Anything still arriving inside
    /// it joins the incident it shares a trace, a service or a route with.
    pub incident_window_nanos: u64,
    /// How far back to look for the change that explains a card. Past this the
    /// card is stamped with nothing, because a stamp that always fires carries
    /// no information.
    pub change_lookback_nanos: u64,
    /// Distinct subjects per hour a service may produce before its findings
    /// start ranking down.
    pub churn_free_per_hour: f64,
    /// How many cards the list holds. The rest are counted, not shown.
    pub max_cards: usize,
    pub weights: Weights,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            // Five minutes. Long enough that a retry loop folds into one line,
            // short enough that this morning's outage and this afternoon's are
            // two.
            dedup_window_nanos: 5 * MINUTE_NANOS,
            incident_window_nanos: 5 * MINUTE_NANOS,
            // One hour. A deploy that broke something breaks it in minutes; by
            // an hour later the next thing that happened is at least as likely
            // an explanation, and this module does not get to guess between
            // them.
            change_lookback_nanos: HOUR_NANOS,
            // Four an hour: above what a settled service produces, and far
            // below a noisy hour.
            churn_free_per_hour: 4.0,
            // Ten. A person scanning a list reads about this many before they
            // stop reading, and a list longer than that is a pager again.
            max_cards: 10,
            weights: Weights::default(),
        }
    }
}
