//! What the pushdown decides before a row is built: which columns are
//! needed, how many walks it takes, and which rows can be skipped.

use super::*;

/// Which column roles one walk over a block can possibly read.
///
/// A walk that decompresses every column of every block before the
/// predicate runs pays for columns a query never looks at: variable columns
/// make up most of the stored bytes, and an aggregate that never renders a
/// row never needs them at all.
///
/// The mechanism is the one [`decode_refs`] and [`block_may_contain`] use:
/// step past a column with `r.take(stored_len)` on this same directory.
///
/// A wrong projection must never be silent. The accessor below returns an
/// empty slice for a column the block doesn't hold (legitimate: a block
/// with no overflow bodies has no overflow column), which would otherwise
/// make "skipped" and "absent" indistinguishable and turn a projection bug
/// into a wrong answer, not a crash. So a skipped role is recorded, and
/// reading one is a debug assertion that fails in CI, not in a query.
#[derive(Clone, Copy)]
pub(super) struct Projection {
    /// Bit `r` set means role `r` is decompressed. Roles are `0..=63`; the
    /// largest is `ROLE_ATTREXC` at 35.
    pub(super) roles: u64,
}

impl Projection {
    /// Every role, so a walk that filters nothing decompresses all of them.
    pub(super) fn all() -> Self {
        Projection { roles: u64::MAX }
    }

    pub(super) fn holds(&self, role: u8) -> bool {
        role >= 64 || self.roles & (1u64 << role) != 0
    }

    /// What a walk under `f` can read.
    ///
    /// A deny-list, not an allow-list: that's the safety property. A role
    /// nobody thought about stays decompressed, so an incomplete rule fails
    /// as an unprojected decode, not an empty column. An allow-list fails
    /// the other way, which this function must not risk.
    ///
    /// Only two families are ever dropped, because only two are both large
    /// and read lazily instead of in the preamble walk:
    ///
    /// * the per-group value and attribute columns, read on demand by
    ///   [`GroupColumns::decode`] and the bulk of the stored bytes; the two
    ///   irregular-attribute roles stay, since the preamble reads them
    ///   unconditionally and they're too small to be worth a guard that
    ///   could be wrong;
    /// * the string dictionary they point into, guarded at its one call
    ///   site below.
    ///
    /// Everything else is read unconditionally by the preamble and is
    /// small: guarding two dozen call sites to save a few percent isn't
    /// worth the risk of a wrong guard.
    pub(super) fn for_filter(f: &RowFilter<'_>) -> Self {
        // The A/B switch, same shape as `LOGPRESS_QUERY_PUSHDOWN`, `_ROLLUP`,
        // `_CACHE` and `_PROBE`. Setting it to `0` decompresses every column of every block.
        if std::env::var("LOGPRESS_QUERY_PROJECT").as_deref() == Ok("0") {
            return Projection::all();
        }
        // A walk that may build even one row can reach any column: an
        // `Event` carries its body, attributes, resource and severity text.
        //
        // `row_details` does NOT force this: a described row is a
        // [`MatchedRow`] (four integers, no string at all), and the columns
        // dropped below are exactly the ones a built row needs. So
        // `--group-by` and `--host`, which turn `row_details` on, still keep the saving.
        if f.materialise_limit != Some(0) {
            return Projection::all();
        }
        // A `contains` is decided against the rendered body, which is exactly
        // the values and the dictionary this would drop.
        if f.contains.is_some() {
            return Projection::all();
        }
        // A walk that counts every row reads the timestamps, the REPEAT bits
        // that check the group table, and the side tables a `DecodedBlock`
        // carries. An allow-list here because `count_every_row` is the only reader.
        if f.counts_every_row() {
            return Projection {
                roles: (1u64 << ROLE_TS)
                    | (1u64 << ROLE_REPEAT)
                    | (1u64 << ROLE_RESTBL)
                    | (1u64 << ROLE_SCOPETBL)
                    | (1u64 << ROLE_CTXTBL),
            };
        }
        // What is left produces a bit per row and a timestamp: a histogram, or
        // a count. It never renders a string.
        Projection {
            roles: !((1u64 << ROLE_VAR)
                | (1u64 << ROLE_ATTR)
                | (1u64 << ROLE_DICT)
                | (1u64 << ROLE_SEVTEXT)
                | (1u64 << ROLE_OVERFLOW)),
        }
    }
}

/// Which rows one walk over the block builds.
///
/// A page taken from the front of an unbounded query is decided as the rows
/// arrive: build until the cap is reached, count the rest. Two things stop
/// it being decidable that way: a page taken from the end, since which rows
/// are last isn't known until every row has been judged, and a time window
/// landing inside the block, since the rows the caller keeps aren't the
/// ones that arrive first. Either one makes the decoder walk the block
/// twice, with [`Plan::Head`] and a cap of zero for the first walk and
/// [`Plan::Chosen`] for the second.
pub(super) enum Plan {
    /// The first `cap` rows that pass. `None` builds every row that passes.
    Head(Option<usize>),
    /// A page named row by row, after every row has been judged.
    Chosen {
        /// The rows the page shows.
        page: Bitmask,
        /// Rows built only so that a page row can be cloned from them; see
        /// [`Role::Anchor`]. Never a row `page` also holds.
        anchors: Bitmask,
    },
}

/// What the pushdown worked out about one row.
///
/// Three outcomes, not two, because a `contains` can't be tested against a
/// body the block doesn't hold whole: a stacked body's frames are in the
/// side table, and `Body::Other` is bytes only the caller can render.
/// Calling those a match overcounts a histogram, and calling them a miss
/// loses rows, so the decoder says it doesn't know and builds the row.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Verdict {
    /// The row cannot match. Neither built nor counted.
    Reject,
    /// The row matches.
    Match,
    /// Undecidable here. Built whatever the plan says, so the caller can
    /// decide; never counted, because it is not yet a match.
    Unjudged,
}

impl Verdict {
    pub(super) fn tested(matched: bool) -> Verdict {
        match matched {
            true => Verdict::Match,
            false => Verdict::Reject,
        }
    }
}

/// What one walk does with a row that passed the predicate.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Role {
    /// Count it without building it: a bit in [`DecodedBlock::counted`], and a
    /// description when the caller asked for one.
    Count,
    /// Build it into an `Event`.
    Build,
    /// Both. A page row can be a REPEAT, whose body lives in the row it
    /// repeats; that row is built so the clone has a source and dropped before
    /// the block is returned, and it is counted because it is a match the page
    /// does not show.
    Anchor,
}

impl Plan {
    /// What to do with the row at stored index `i`, given how many page rows
    /// this walk has built so far. Unjudged rows are not page rows.
    pub(super) fn role(&self, i: usize, built: usize) -> Role {
        match self {
            Plan::Head(Some(cap)) if built >= *cap => Role::Count,
            Plan::Head(_) => Role::Build,
            Plan::Chosen { page, .. } if page.get(i) => Role::Build,
            Plan::Chosen { anchors, .. } if anchors.get(i) => Role::Anchor,
            Plan::Chosen { .. } => Role::Count,
        }
    }

    /// The plan that builds `cap` of the rows in `passed` that `window`
    /// holds: the last of them when `from_end`, otherwise the first.
    ///
    /// The window is applied here and only here. It picks the page out of
    /// the rows that matched; it doesn't decide what matched, and every row
    /// of `passed` it leaves off the page is still counted by the walk that
    /// follows.
    pub(super) fn chosen(
        passed: &Bitmask,
        repeats: &[bool],
        times: &[u64],
        window: Option<TimeWindow>,
        cap: usize,
        from_end: bool,
    ) -> Plan {
        let eligible = || {
            passed
                .ones()
                .filter(|i| window.is_none_or(|w| w.holds(times[*i])))
        };
        let skip = if from_end {
            eligible().count().saturating_sub(cap)
        } else {
            0
        };

        let mut page = Bitmask::new(repeats.len());
        let mut anchors = Bitmask::new(repeats.len());
        for i in eligible().skip(skip).take(cap) {
            page.set(i);
            // A REPEAT is rebuilt by cloning the row before it, so a page
            // row whose predecessor isn't built needs the head of its run
            // as an anchor. Rows are visited in order, so every page row below `i` is already marked.
            if i > 0 && repeats[i] && !page.get(i - 1) {
                let mut head = i;
                while head > 0 && repeats[head] {
                    head -= 1;
                }
                if !page.get(head) {
                    anchors.set(head);
                }
            }
        }
        Plan::Chosen { page, anchors }
    }
}

/// How many walks this filter needs over the block, and what the first does.
///
/// One walk is the common case: the plan builds rows as they arrive. The
/// two shapes that can't be decided that way (a page from the end, and a
/// window landing inside the block) get a cap of zero for the walk that judges.
pub(super) struct Walks {
    /// The window, or `None` where it cannot change which rows are eligible.
    pub(super) window: Option<TimeWindow>,
    /// The page's size, where the page has to be chosen after judging.
    pub(super) page_size: Option<usize>,
    pub(super) judging: bool,
    pub(super) plan: Plan,
}

pub(super) fn plan_walks(filter: &RowFilter<'_>, times: &[u64], times_sorted: bool) -> Walks {
    // The window only has a say where it cuts. One that holds the whole block
    // leaves every row eligible for the page, which is what the cap already
    // assumes, so it is dropped here and nothing below pays for it.
    let window = filter.window.filter(|w| !w.holds_all(times, times_sorted));
    // A page can't be chosen as rows arrive when it comes from the end of
    // the block, or a window inside the block decides which rows belong on
    // it. Either way the block is walked twice: once judging, once building what that walk chose.
    let page_size = filter
        .page_size()
        .filter(|_| filter.materialise_last || window.is_some());
    let judging = page_size.is_some();
    // Judging is a cap of zero: every row is tested and none is built.
    let plan = match page_size {
        Some(_) => Plan::Head(Some(0)),
        None => Plan::Head(filter.materialise_limit),
    };
    Walks {
        window,
        page_size,
        judging,
        plan,
    }
}
