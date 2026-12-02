//! One incident: the members joined into it, the change it is stamped with,
//! and the terms its score is made of.

use super::*;

/// One deduplicated finding inside a card.
#[derive(Clone, Debug)]
pub struct Member {
    pub kind: &'static str,
    pub service: u32,
    pub subject: u64,
    pub route: u32,
    /// Raw findings that folded into this one.
    pub occurrences: u64,
    pub first_at_nanos: u64,
    pub last_at_nanos: u64,
    /// The evidence from the most extreme occurrence, by
    /// [`Evidence::strength`]. Keeping the strongest, not the first, means a
    /// storm that gets worse is reported at its worst.
    pub evidence: Evidence,
    pub(super) traces: Vec<u64>,
}

/// The change that came before a card, and how long before.
#[derive(Clone, Debug)]
pub struct AfterChange {
    pub label: String,
    pub kind: ChangeKind,
    pub delay_nanos: u64,
}

impl AfterChange {
    pub fn sentence(&self) -> String {
        format!(
            "started {} after {} {}",
            duration_words(self.delay_nanos),
            self.label,
            self.kind.happened()
        )
    }
}

/// One term of a card's score.
#[derive(Clone, Debug)]
pub struct RankTerm {
    pub name: &'static str,
    pub value: f64,
    /// Where the number came from, in words.
    pub why: String,
}

/// Why a card is where it is in the list.
#[derive(Clone, Debug, Default)]
pub struct Rank {
    pub score: f64,
    pub terms: Vec<RankTerm>,
}

/// One thing that happened, as it goes in front of a person.
#[derive(Clone, Debug)]
pub struct Card {
    pub first_at_nanos: u64,
    pub last_at_nanos: u64,
    /// Every service the card covers, ascending.
    pub services: Vec<u32>,
    /// The deduplicated findings behind it, strongest first.
    pub members: Vec<Member>,
    /// Raw findings behind it, before deduplication.
    pub occurrences: u64,
    /// The nearest change before it, if there was one close enough to mean
    /// anything.
    pub after: Option<AfterChange>,
    pub rank: Rank,
}

impl Card {
    /// The member the card is named after: the strongest one.
    pub fn lead(&self) -> &Member {
        &self.members[0]
    }

    /// One line naming what happened, without the evidence under it.
    ///
    /// The service name has to come from the caller. This module holds ids, not
    /// names, and a headline reading "service 4" is a headline someone has to
    /// go and translate before they can act on it.
    pub fn headline(&self, service_name: impl Fn(u32) -> String) -> String {
        let lead = self.lead();
        let mut s = format!(
            "{} on {:016x} in {}",
            lead.kind,
            lead.subject,
            service_name(lead.service)
        );
        if lead.occurrences > 1 {
            s.push_str(&format!(", {} times", lead.occurrences));
        }
        let rest = self.members.len() - 1;
        if rest > 0 {
            let services = self.services.len();
            s.push_str(&format!(
                ", with {rest} more finding{} in this incident across {services} service{}",
                plural(rest as u64),
                plural(services as u64)
            ));
        }
        s
    }
}

/// What one call to [`reduce`] produced.
#[derive(Clone, Debug, Default)]
pub struct Reduced {
    /// The list, best first, at most [`Config::max_cards`] long.
    pub cards: Vec<Card>,
    /// Cards the pile made before the cap. `produced - cards.len()` is what a
    /// person is not being shown.
    pub produced: usize,
    /// Raw findings a suppression rule dropped.
    pub suppressed: usize,
    /// Raw findings that folded into an earlier one.
    pub deduplicated: usize,
    /// Distinct subjects per hour, per service, measured from this pile.
    /// Ascending by service.
    pub churn: Vec<(u32, f64)>,
}
