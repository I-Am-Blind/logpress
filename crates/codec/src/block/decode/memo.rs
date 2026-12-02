//! What the pushdown worked out about one template, worked out once.

use super::*;

/// What the pushdown has worked out about a template, so it works it out once.
///
/// Every entry is keyed by block-local template rank and filled on that
/// template's first row. Invariant: a rank is only ever indexed after
/// `rank_to_id` has been asked for it, which is what bounds it.
pub(super) struct TemplateMemo {
    /// Wildcard count and whether the needle is in the template's own
    /// literal text, which alone proves every row of the template matches.
    pub(super) facts: Vec<Option<(usize, bool)>>,
    /// Whether any row of the template could match at all: the negative
    /// shortcut, true unless no literal, value or seam between them can hit.
    pub(super) can: Vec<Option<bool>>,
    /// Prepared matcher per template rank, literals extracted, built lazily.
    pub(super) matchers: Vec<Option<crate::drain::TemplateMatcher>>,
}

impl TemplateMemo {
    /// One empty entry per template rank the block declares.
    pub(super) fn new(ranks: usize) -> TemplateMemo {
        let facts: Vec<Option<(usize, bool)>> = vec![None; ranks];
        let can: Vec<Option<bool>> = vec![None; ranks];
        let matchers: Vec<Option<crate::drain::TemplateMatcher>> =
            (0..ranks).map(|_| None).collect();
        TemplateMemo {
            facts,
            can,
            matchers,
        }
    }

    /// The wildcard count and the literal shortcut for one template.
    ///
    /// Invariant: reached through the same two functions `TemplateMatcher::new`
    /// uses, so this can never reach a different answer from the matcher it
    /// short-circuits.
    pub(super) fn template_facts(
        &mut self,
        rank: u32,
        text: &str,
        needle: &str,
    ) -> Result<(usize, bool)> {
        Ok(match self.facts[rank as usize] {
            Some(f) => f,
            None => {
                // Whether the template's own literal text contains the
                // needle: if so, every row of this template matches and none
                // needs testing. Through the same two functions
                // `TemplateMatcher::new` uses, so this can't reach a
                // different answer than the matcher it short-circuits.
                //
                // `template_literals` fuses text across a deleted wildcard,
                // so e.g. `settled <#> <#> for tenant <*>` can claim a hit on
                // "settled for tenant", which no rendered row contains. A
                // built row survives that because `keep_built_row` tests the
                // body again; a row counted but not built would not, so it
                // would silently over-count.
                let (n_wild, _) = crate::drain::slot_counts(text);
                let literal_hit = !needle.is_empty()
                    && crate::drain::template_literals(text)?
                        .iter()
                        .any(|l| l.contains(needle));
                let f = (n_wild, literal_hit);
                self.facts[rank as usize] = Some(f);
                f
            }
        })
    }

    /// Can any row of this template match at all?
    ///
    /// The negative shortcut, memoised per rank: when no literal hits, nothing
    /// in the template's own values can, and no seam between them completes,
    /// then no row of this template matches and none needs testing.
    pub(super) fn can_match(
        &mut self,
        rank: u32,
        text: &str,
        needle: &str,
        gcols: &mut GroupColumns<'_>,
        gi: usize,
        g: &GroupInfo,
    ) -> Result<bool> {
        Ok(match self.can[rank as usize] {
            Some(c) => c,
            None => {
                // One pass over this template's own values, paid on its
                // first row and never again: the values are built anyway for
                // later rows, so the only new work is one `contains` per
                // value against a flat string, instead of a walk over the
                // template's pieces with a carry window at every seam.
                //
                // Uses `learn_template`, not a loop of `learn`, because the
                // loop can't see position. `template_literals` yields an
                // empty segment wherever two values abut, so a needle can
                // straddle that boundary with no literal to hang a seam on.
                // Deciding "can't match" here without seeing that would
                // reject every row of such a template unbuilt, and
                // `keep_built_row` never gets a chance to correct it: the
                // query would silently return nothing.
                let mut seams = crate::block::probe::Seams::default();
                let lits = crate::drain::template_literals(text)?;
                let swallowed = seams.learn_template(&lits, needle);
                gcols.decode(gi, g)?;
                let c = swallowed
                    || gcols.vars[gi]
                        .iter()
                        .any(|col| col.iter().any(|v| seams.hit(v, needle)));
                self.can[rank as usize] = Some(c);
                c
            }
        })
    }
}
