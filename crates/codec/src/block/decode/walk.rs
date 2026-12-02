//! The row loop: routing, judging and building one stored row at a time.

use super::*;

/// Where one live row's body and attributes are stored.
#[derive(Clone, Copy)]
pub(super) struct Routed {
    /// `KIND_*`: how the body was stored.
    pub(super) k: u8,
    /// `GK_*`: the group family that kind routes to.
    pub(super) gkind: u8,
    /// Block-local template rank, or 0 for an untemplated group.
    pub(super) rank: u32,
    /// Index into the block's group table.
    pub(super) gi: usize,
    /// This row's position in that group's columns.
    pub(super) row: usize,
}

/// The read-only half of a row walk: the block as decoded, and the question
/// being asked of it.
///
/// Split from [`Walk`] so a method holding `&mut Walk` can still read the
/// block (they're disjoint borrows), and so nothing a walk does can change
/// what the block says.
pub(super) struct Decoded<'a> {
    /// Every stream a row is read out of.
    pub(super) s: &'a Streams,
    pub(super) groups: &'a [GroupInfo],
    pub(super) rank_to_id: &'a [u32],
    /// `(gkind, rank) -> group index`, mirroring the encoder's assignment.
    pub(super) gmap: &'a HashMap<(u8, u32), usize>,
    /// Per group, which of its rows carry their own attribute set.
    pub(super) g_irreg: &'a [Vec<bool>],
    pub(super) templates: &'a dyn TemplateSource,
    pub(super) stacks: &'a dyn StackSource,
    pub(super) keys: &'a KeyDict,
    pub(super) filter: &'a RowFilter<'a>,
}

/// What one pass over the block is doing, as against what it has done.
///
/// Fixed for the whole pass: a descending page walks the block twice and the
/// two walks differ only in these four.
#[derive(Clone, Copy)]
pub(super) struct PassMode<'p> {
    /// Which rows this pass builds.
    pub(super) plan: &'p Plan,
    /// The first of the two walks a chosen page takes: every row is tested and
    /// none is built.
    pub(super) judging: bool,
    /// Whether a counted row is also described.
    pub(super) describing: bool,
    /// What the judging walk found. Empty on a walk that is judging.
    pub(super) passed: &'p Bitmask,
}

/// What one or two walks over the block's rows have built, counted and learnt.
///
/// Everything here moves as rows go by. The cursors are the part most easily
/// got silently wrong; see [`Cursors`].
pub(super) struct Walk<'a> {
    pub(super) events: Vec<Event>,
    pub(super) origins: Vec<BodyOrigin>,
    pub(super) counted: Bitmask,
    pub(super) unjudged: Bitmask,
    /// How many of `events` are unjudged rows. They are built outside the
    /// plan, so they take no place on a capped page.
    pub(super) unjudged_built: usize,
    pub(super) matched_unmaterialised: Vec<MatchedRow>,
    pub(super) anchors_built: Vec<usize>,
    pub(super) cur: Cursors,
    pub(super) gcols: GroupColumns<'a>,
    pub(super) memo: TemplateMemo,
    pub(super) predicate_ns: u64,
    pub(super) vars_in_predicate: u64,
}

impl<'a> Walk<'a> {
    /// An empty walk over a block of `n` stored rows and `ranks` templates.
    pub(super) fn new(
        n: usize,
        filter: &RowFilter<'_>,
        gcols: GroupColumns<'a>,
        cur: Cursors,
        ranks: usize,
    ) -> Walk<'a> {
        // Reserved from `n` unclamped: see the note on `repeats` above. Both
        // are reached only after `repeats` is filled a bit at a time, so `n`
        // is bounded by memory already committed, not a claim.
        let events: Vec<Event> = Vec::with_capacity(n);
        let origins: Vec<BodyOrigin> = Vec::with_capacity(n);
        let predicate_ns = 0u64;
        let vars_in_predicate = 0u64;
        let matched_unmaterialised: Vec<MatchedRow> = Vec::new();
        // One bit per stored row, set for every row that matched and was
        // counted, not built. Sized for the whole block either way: 32 KiB
        // for a full one, against the cost of testing for a limit.
        let counted = Bitmask::new(n);
        // Rows the filter could not judge, carried between the two walks a
        // chosen page takes. Only a `contains` can leave a row undecided,
        // so a filter without one keeps an empty mask: a no-op to set and
        // false to read, exactly right for a block with no such rows.
        let unjudged = match filter.contains {
            Some(_) => Bitmask::new(n),
            None => Bitmask::default(),
        };
        // Where in `events` each anchor landed, so the anchors can be dropped once
        // the rows that clone from them have been built.
        let anchors_built: Vec<usize> = Vec::new();
        Walk {
            events,
            origins,
            counted,
            unjudged,
            unjudged_built: 0,
            matched_unmaterialised,
            anchors_built,
            cur,
            gcols,
            memo: TemplateMemo::new(ranks),
            predicate_ns,
            vars_in_predicate,
        }
    }

    /// One pass over every stored row of the block.
    ///
    /// Invariant: every live row advances [`Cursors`] exactly once, built,
    /// counted or rejected alike, so a second pass over the same block
    /// reads the same bytes for the same row.
    pub(super) fn pass(
        &mut self,
        d: &Decoded<'_>,
        n: usize,
        plan: &Plan,
        judging: bool,
        passed: &Bitmask,
    ) -> Result<()> {
        // Describing every row and then dropping the list is the cost
        // `row_details` exists to avoid. The judging walk doesn't yet know
        // which rows the page takes, so it leaves describing to the walk that does.
        let describing = d.filter.row_details && !judging;
        let m = PassMode {
            plan,
            judging,
            describing,
            passed,
        };
        // Whether the row before this one was filtered out. A REPEAT is its
        // predecessor with different timestamps, so it matches a *content*
        // predicate exactly when the predecessor did: that's why the answer
        // can be inherited, and why time must not be pushed down here.
        let mut prev_filtered = false;
        // Whether the row before this one was one the filter could not judge.
        // A REPEAT is that row with a different timestamp, so it is exactly as
        // undecidable, and it is built for the same reason.
        let mut prev_unjudged = false;
        // What a REPEAT inherits from the row it repeats: the same resource,
        // template and severity, with only the timestamp its own.
        //
        // Carried along the walk, not read back off the last description,
        // because built and counted rows interleave (a page chosen from
        // inside a window isn't a prefix of the block), so the last
        // description recorded can be an older row from another run. The
        // zeroes are only read by a block whose first stored row is a
        // REPEAT, which is corrupt: it has no predecessor, and the walk
        // reports that as soon as it tries to build one.
        let mut prev_match = MatchedRow {
            time_unix_nano: 0,
            resource: 0,
            template_id: None,
            severity_number: 0,
        };
        for i in 0..n {
            if d.s.repeats[i] {
                if prev_filtered {
                    continue;
                }
                self.repeat_row(d, i, m, prev_unjudged, &prev_match)?;
                continue;
            }
            let at = self.route(d)?;
            let Routed {
                k,
                gkind,
                rank,
                gi,
                row,
            } = at;
            let verdict = self.judge(d, i, at, m)?;

            if verdict == Verdict::Reject {
                self.cur.skip(k, gi, irregular_row(d.g_irreg, gi, row)?);
                prev_filtered = true;
                continue;
            }
            prev_filtered = false;
            prev_unjudged = verdict == Verdict::Unjudged;
            if prev_unjudged {
                self.unjudged.set(i);
            }
            if m.describing {
                prev_match = MatchedRow {
                    time_unix_nano: d.s.times[i],
                    resource: d.s.res_idx.at(self.cur.live) as u32,
                    template_id: if gkind == GK_TEMPLATE {
                        d.rank_to_id.get(rank as usize).copied()
                    } else {
                        None
                    },
                    severity_number: d.s.sevs[self.cur.live],
                };
            }

            // The row passed, so what happens now is the plan's decision:
            // built, counted without being built, or both (for a row the
            // page clones from but doesn't show). A row with no verdict
            // isn't the plan's to decide: building it is the only way it
            // gets one. The judging walk is the exception, since it builds
            // nothing; the walk that follows builds these rows with the page it chose.
            let role = match prev_unjudged && !m.judging {
                true => {
                    self.unjudged_built += 1;
                    Role::Build
                }
                false => m.plan.role(i, self.events.len() - self.unjudged_built),
            };
            if role != Role::Build && !prev_unjudged {
                self.counted.set(i);
                if m.describing {
                    self.matched_unmaterialised.push(prev_match);
                }
            }
            if role == Role::Count {
                // A REPEAT after this must also be counted, not built, and
                // it's not "filtered": it matched. `prev_filtered` stays
                // false and the REPEAT branch asks the plan itself.
                self.cur.skip(k, gi, irregular_row(d.g_irreg, gi, row)?);
                continue;
            }
            if role == Role::Anchor {
                self.anchors_built.push(self.events.len());
            }

            let (body, origin) = self.body(d, at)?;
            let attributes = self.attributes(d, at)?;

            self.events.push(Event {
                time_unix_nano: d.s.times[i],
                observed_time_unix_nano: d.s.times[i].wrapping_add(d.s.obs_delta.at(i) as u64),
                severity_number: d.s.sevs[self.cur.live],
                severity_text: d.s.sev_texts[self.cur.live].clone(),
                body,
                attributes,
                dropped_attributes_count: d.s.dropped.at(self.cur.live) as u32,
                flags: d.s.logflags.at(self.cur.live) as u32,
                trace_id: d.s.trace_at(self.cur.live),
                span_id: d.s.spans.get(self.cur.live).copied().flatten(),
                resource: d.s.res_idx.at(self.cur.live) as u32,
                scope: d.s.scope_idx.at(self.cur.live) as u32,
                context: d.s.ctx_of[self.cur.live],
            });
            self.origins.push(origin);
            self.cur.live += 1;
        }
        Ok(())
    }

    /// Which group the live row at the cursor belongs to, and where in that
    /// group's columns it sits.
    ///
    /// Advances that group's row cursor, so it runs once per live row and
    /// before the verdict: a rejected row still occupies a row of its group.
    pub(super) fn route(&mut self, d: &Decoded<'_>) -> Result<Routed> {
        let k = d.s.kinds[self.cur.live];
        let gkind = match k {
            KIND_TEMPLATE | KIND_STACK_TEMPLATE => GK_TEMPLATE,
            KIND_OVERFLOW | KIND_STACK_OVERFLOW => GK_OVERFLOW,
            KIND_OTHER => GK_OTHER,
            other => {
                return Err(CodecError::BadTag {
                    what: "body kind",
                    tag: other,
                })
            }
        };
        let rank = if gkind == GK_TEMPLATE {
            d.s.ranks[self.cur.live]
        } else {
            0
        };
        let gi = *d
            .gmap
            .get(&(gkind, rank))
            .ok_or_else(|| CodecError::Corrupt(format!("no group for kind {gkind} rank {rank}")))?;
        let row = self.cur.group[gi];
        self.cur.group[gi] += 1;
        Ok(Routed {
            k,
            gkind,
            rank,
            gi,
            row,
        })
    }

    /// Rebuild a REPEAT row from the row it repeats, or count it.
    ///
    /// A REPEAT stores nothing of its own but its timestamps, so nothing here
    /// advances a stream cursor.
    pub(super) fn repeat_row(
        &mut self,
        d: &Decoded<'_>,
        i: usize,
        m: PassMode<'_>,
        prev_unjudged: bool,
        prev_match: &MatchedRow,
    ) -> Result<()> {
        if prev_unjudged {
            self.unjudged.set(i);
        }
        // A REPEAT matches exactly when its predecessor did, but still
        // takes the role the plan gives it like any other row, unless
        // there's no verdict to inherit, in which case it's built so the caller can reach one.
        let role = match prev_unjudged && !m.judging {
            true => {
                self.unjudged_built += 1;
                Role::Build
            }
            false => m.plan.role(i, self.events.len() - self.unjudged_built),
        };
        if role != Role::Build && !prev_unjudged {
            self.counted.set(i);
            if m.describing {
                self.matched_unmaterialised.push(MatchedRow {
                    time_unix_nano: d.s.times[i],
                    ..*prev_match
                });
            }
        }
        if role == Role::Count {
            return Ok(());
        }
        if role == Role::Anchor {
            self.anchors_built.push(self.events.len());
        }
        let prev = self
            .events
            .last()
            .ok_or_else(|| CodecError::Corrupt("REPEAT as first event".into()))?;
        let mut e = prev.clone();
        e.time_unix_nano = d.s.times[i];
        e.observed_time_unix_nano = d.s.times[i].wrapping_add(d.s.obs_delta.at(i) as u64);
        self.events.push(e);
        // A repeat reconstructs its predecessor, so it was stored the same
        // way and re-packs the same way. `origins` moves in lockstep with
        // `events`, so the guard above already proved this is non-empty.
        self.origins
            .push(self.origins.last().cloned().unwrap_or_default());
        Ok(())
    }

    /// The pushdown's verdict on the row at stored index `i`.
    ///
    /// Invariant: a walk building a chosen page reads the judging walk's
    /// verdict instead of recomputing it, so the predicate runs exactly once
    /// per row however many walks the block takes.
    pub(super) fn judge(
        &mut self,
        d: &Decoded<'_>,
        i: usize,
        at: Routed,
        m: PassMode<'_>,
    ) -> Result<Verdict> {
        let Routed { k, .. } = at;
        // Predicate pushdown: decide before doing any expensive work.
        //
        // Timed only when there's something to time: a filter with no
        // predicates can't reject a row, so timing it would measure
        // nothing and distort what the instrument reports.
        //
        // The resource check runs first, outside the timing, since it's
        // one bitmask lookup against an index the row already carries,
        // too cheap to be worth two clock reads.
        let verdict = if let Plan::Chosen { .. } = m.plan {
            match (m.passed.get(i), self.unjudged.get(i)) {
                (true, _) => Verdict::Match,
                (false, true) => Verdict::Unjudged,
                (false, false) => Verdict::Reject,
            }
        } else if !d
            .filter
            .keeps_resource(d.s.res_idx.at(self.cur.live) as u32)
        {
            Verdict::Reject
        } else if d.filter.is_noop() {
            Verdict::Match
        } else {
            let t_pred = std::time::Instant::now();
            let vars_before = self.gcols.vars_ns;
            let verdict = if !d
                .filter
                .keep_meta(d.s.sevs[self.cur.live], d.s.trace_at(self.cur.live))
            {
                Verdict::Reject
            } else {
                match (k, d.filter.contains) {
                    (_, None) => Verdict::Match,
                    (KIND_TEMPLATE, Some(needle)) => {
                        Verdict::tested(self.templated_contains(d, at, needle)?)
                    }
                    (KIND_OVERFLOW, Some(needle)) => Verdict::tested(
                        d.s.overflow
                            .get(self.cur.overflow)
                            .is_some_and(|s| s.contains(needle)),
                    ),
                    // A stacked body appends frames from the side table,
                    // and `Body::Other` is opaque bytes the caller renders itself: neither can be tested here.
                    _ => Verdict::Unjudged,
                }
            };
            self.predicate_ns += t_pred.elapsed().as_nanos() as u64;
            self.vars_in_predicate += self.gcols.vars_ns - vars_before;
            verdict
        };
        Ok(verdict)
    }

    /// Does the rendered body of this templated row contain `needle`?
    ///
    /// Invariant: every answer is the one the rendered row would give. The two
    /// memoised shortcuts decide whole templates and never single rows, and
    /// where neither fires the matcher tests this row's own values.
    pub(super) fn templated_contains(
        &mut self,
        d: &Decoded<'_>,
        at: Routed,
        needle: &str,
    ) -> Result<bool> {
        let Routed { rank, gi, row, .. } = at;
        let id = *d
            .rank_to_id
            .get(rank as usize)
            .ok_or_else(|| CodecError::Corrupt(format!("template rank {rank} outside table")))?;
        let text = d
            .templates
            .text(id)
            .ok_or_else(|| CodecError::Corrupt(format!("unknown template id {id}")))?;
        let facts = self.memo.template_facts(rank, text, needle)?;
        let (n_wild, literal_hit) = facts;
        // The column count is in the group's own header, so a literal hit
        // answers the row without decoding a single variable.
        Ok(if literal_hit || d.groups[gi].n_vars < n_wild {
            // A literal hit means every row matches. A short column count
            // is an arity error the code below reports properly, so keep the row and let it.
            true
        } else if !self
            .memo
            .can_match(rank, text, needle, &mut self.gcols, gi, &d.groups[gi])?
        {
            // Nothing in this template can produce the needle, so this row can't either.
            false
        } else {
            let m = match &mut self.memo.matchers[rank as usize] {
                Some(m) => &*m,
                slot @ None => &*slot.insert(crate::drain::TemplateMatcher::new(text, needle)?),
            };
            self.gcols.decode(gi, &d.groups[gi])?;
            let cols = &self.gcols.vars[gi];
            let vals =
                |lo: usize, hi: usize| cols[lo..hi].iter().map(move |c| c.get(row).unwrap_or(""));
            // `None` means the needle is too long to test in stack space,
            // so the row is kept and the caller's own check decides: slow and correct, not fast and wrong.
            m.matches(vals(0, n_wild), vals(n_wild, cols.len()))
                .unwrap_or(true)
        })
    }

    /// This row's `Body`, and how it was stored so a repack can reproduce it.
    ///
    /// Advances exactly the body cursors this row consumes; a row that is
    /// never built advances the same ones through [`Cursors::skip`].
    pub(super) fn body(&mut self, d: &Decoded<'_>, at: Routed) -> Result<(Body, BodyOrigin)> {
        let Routed {
            k, rank, gi, row, ..
        } = at;
        let mut origin = BodyOrigin::Untemplated;
        // Body.
        let body =
            match k {
                KIND_TEMPLATE | KIND_STACK_TEMPLATE => {
                    let id = *d.rank_to_id.get(rank as usize).ok_or_else(|| {
                        CodecError::Corrupt(format!("template rank {rank} outside table"))
                    })?;
                    let text = d
                        .templates
                        .text(id)
                        .ok_or_else(|| CodecError::Corrupt(format!("unknown template id {id}")))?;
                    let n_wild = text.split(' ').filter(|t| *t == WILDCARD_TOKEN).count();
                    // Read off the decoded columns, not the declared
                    // `n_vars` they were sized from: then `vars` is provably long enough for the split below.
                    self.gcols.decode(gi, &d.groups[gi])?;
                    let n_vars = d.groups[gi].n_vars;
                    if n_vars < n_wild {
                        return Err(CodecError::Corrupt(format!(
                            "template {id} needs {n_wild} wildcards, block has {n_vars}"
                        )));
                    }
                    // Copied, not moved out: the column is one packed
                    // buffer, with no per-row `String` to take. Packing
                    // saves an allocation on every row that's *decoded*,
                    // far more on a filtered query than the rows that are *built*.
                    //
                    // Checked before rendering, not while, so a short
                    // column is an error, not an empty string in somebody's
                    // log line. `render` takes `&str`, so the walk hands it
                    // the packed buffer directly; the copies below exist only for `BodyOrigin`.
                    let cols = &self.gcols.vars[gi];
                    for (v, col) in cols.iter().enumerate() {
                        if col.get(row).is_none() {
                            return Err(CodecError::Corrupt(format!(
                                "variable column {v} of group {gi} has no row {row}"
                            )));
                        }
                    }
                    let header = render(
                        text,
                        cols[..n_wild].iter().map(|c| c.get(row).unwrap_or("")),
                        cols[n_wild..].iter().map(|c| c.get(row).unwrap_or("")),
                    )?;
                    // `V + 1` allocations a row; the only readers are the two
                    // repack paths, compaction and forwarding. No query reads it, and a query is what builds eleven million rows.
                    let vars: Vec<String> = match d.filter.need_origins {
                        true => cols
                            .iter()
                            .map(|c| c.get(row).unwrap_or("").to_string())
                            .collect(),
                        false => Vec::new(),
                    };
                    origin = BodyOrigin::Templated {
                        template_id: id,
                        vars,
                        stacked: k == KIND_STACK_TEMPLATE,
                    };
                    if k == KIND_STACK_TEMPLATE {
                        let h = *d.s.stack_hashes.get(self.cur.stack).ok_or_else(|| {
                            CodecError::Corrupt("stack hash stream exhausted".into())
                        })?;
                        self.cur.stack += 1;
                        let frames = d.stacks.frames(h).ok_or_else(|| {
                            CodecError::Corrupt(format!("stack frames {h:#x} not in side table"))
                        })?;
                        Body::Text(join_stack(&header, frames))
                    } else {
                        Body::Text(header)
                    }
                }
                KIND_OVERFLOW | KIND_STACK_OVERFLOW => {
                    let header =
                        d.s.overflow
                            .get(self.cur.overflow)
                            .ok_or_else(|| CodecError::Corrupt("overflow stream exhausted".into()))?
                            .clone();
                    self.cur.overflow += 1;
                    if k == KIND_STACK_OVERFLOW {
                        let h = *d.s.stack_hashes.get(self.cur.stack).ok_or_else(|| {
                            CodecError::Corrupt("stack hash stream exhausted".into())
                        })?;
                        self.cur.stack += 1;
                        let frames = d.stacks.frames(h).ok_or_else(|| {
                            CodecError::Corrupt(format!("stack frames {h:#x} not in side table"))
                        })?;
                        Body::Text(join_stack(&header, frames))
                    } else {
                        Body::Text(header)
                    }
                }
                _ => {
                    let b =
                        d.s.others
                            .get(self.cur.other)
                            .ok_or_else(|| CodecError::Corrupt("body stream exhausted".into()))?
                            .clone();
                    self.cur.other += 1;
                    Body::Other(b)
                }
            };
        Ok((body, origin))
    }

    /// This row's own attribute pairs, named through the key dictionary.
    ///
    /// Advances exactly one of the group's two attribute cursors, which is the
    /// pair [`Cursors::skip`] has to advance for a row that is not built.
    pub(super) fn attributes(
        &mut self,
        d: &Decoded<'_>,
        at: Routed,
    ) -> Result<Vec<(String, AttrValue)>> {
        let Routed { gi, row, .. } = at;
        // Attributes.
        self.gcols.decode(gi, &d.groups[gi])?;
        let attributes: Vec<(String, AttrValue)> = if irregular_row(d.g_irreg, gi, row)? {
            let pairs = self.gcols.exceptions[gi]
                .get(self.cur.irregular[gi])
                .ok_or_else(|| CodecError::Corrupt("attribute exception stream exhausted".into()))?
                .clone();
            self.cur.irregular[gi] += 1;
            pairs
                .into_iter()
                .map(|(k, v)| (d.keys.name(k).unwrap_or("").to_string(), v))
                .collect()
        } else {
            let r = self.cur.regular[gi];
            self.cur.regular[gi] += 1;
            d.groups[gi]
                .sig
                .iter()
                .enumerate()
                .map(|(j, k)| {
                    let v = self.gcols.attrs[gi][j][r].clone();
                    (d.keys.name(*k).unwrap_or("").to_string(), v)
                })
                .collect()
        };
        Ok(attributes)
    }

    /// Drop the rows built only so that a page row had a predecessor to clone.
    ///
    /// Runs once every walk is done, and after the stats have counted them:
    /// building an anchor is work this decode really paid for.
    pub(super) fn drop_anchors(&mut self) {
        // Each anchor was built so that a page row which is a REPEAT had the
        // predecessor it reconstructs. Removed from the back, so the positions
        // recorded on the way in are still the positions to remove.
        for at in self.anchors_built.iter().rev() {
            self.events.remove(*at);
            self.origins.remove(*at);
        }
    }
}

/// Charge the row loop's elapsed time to the three phases that partition it,
/// and record what the walk built.
///
/// Invariant: the three published phases sum to the loop they claim to
/// partition, with `vars_ns` split between the predicate and materialise
/// windows by where it was really spent.
pub(super) fn charge_phases(
    stats: &mut DecodeStats,
    t_materialise: std::time::Instant,
    walk: &Walk<'_>,
) {
    // The three phases partition the row loop because this arithmetic makes
    // it true, not because a comment says so.
    //
    // `vars_ns` is the whole of the lazy group decode, wherever it
    // happened: some inside the predicate window, some inside materialise.
    // Each is charged only its own share: predicate gives back what it
    // really contained, and materialise (the loop minus the raw predicate
    // window) gives back the rest.
    //
    // Subtracting the *whole* of `vars_ns` from `predicate_ns` while giving
    // `materialise_ns` none would break the invariant above: the three
    // phases would sum to more than the loop, with `predicate_ns`
    // saturating at zero instead of going negative.
    let loop_ns = t_materialise.elapsed().as_nanos() as u64;
    stats.vars_ns = walk.gcols.vars_ns;
    stats.predicate_ns = walk.predicate_ns.saturating_sub(walk.vars_in_predicate);
    stats.materialise_ns = loop_ns
        .saturating_sub(walk.predicate_ns)
        .saturating_sub(walk.gcols.vars_ns.saturating_sub(walk.vars_in_predicate));
    // Counted before the anchor is dropped, because building it is work this
    // decode paid for and this is what the decode cost.
    stats.rows_materialised = walk.events.len() as u64;
    stats.rows_unjudged = walk.unjudged.count();
}
