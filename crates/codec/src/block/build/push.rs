//! The four doors an event arrives by, and the template-earning rule they
//! share.
//!
//! `push_prepared` and `push` mine the body, `push_stored` re-stores an
//! already-encoded row, and `push_templated` takes a template and its
//! arguments. All four end in the same buffer.

use super::*;

impl BlockBuilder {
    /// Add a record that has already been through [`Prepared::new`].
    ///
    /// `ts` stamps both the event time and the observed time. The record
    /// gets no severity text; severity text is derived from the number
    /// when needed.
    pub fn push_prepared(
        &mut self,
        prepared: Prepared,
        ts: u64,
        res: u32,
        scope: u32,
        miner: &mut Miner,
        keys: &mut KeyDict,
    ) -> Result<()> {
        let Prepared {
            record,
            severity,
            facts,
        } = prepared;
        let ev = Event {
            time_unix_nano: ts,
            observed_time_unix_nano: ts,
            severity_number: severity,
            body: Body::Text(record),
            resource: res,
            scope,
            ..Default::default()
        };
        self.push_analysed(ev, Some(&facts), miner, keys)
    }

    /// Analyse an event and push it, both on this thread.
    ///
    /// Convenient when there's a single event in hand and nothing to gain
    /// from hoisting the analysis elsewhere.
    ///
    /// Not for an ingest hot path: computing [`TextFacts::of_body`] inside a
    /// function that must run in arrival order stops that work from being
    /// spread across threads. On a stream, call `TextFacts::of_body` ahead of
    /// time or on another thread, then [`BlockBuilder::push_analysed`] in
    /// order.
    pub fn push(&mut self, ev: &Event, miner: &mut Miner, keys: &mut KeyDict) -> Result<()> {
        let facts = TextFacts::of_body(&ev.body);
        self.push_analysed(ev.clone(), facts.as_ref(), miner, keys)
    }

    /// The one mined push: everything that mutates the builder or the miner
    /// happens here.
    ///
    /// Takes the event by value because the builder keeps it as `prev`,
    /// saving a copy of the record body.
    ///
    /// `facts` must be [`TextFacts::of_body`] of this event's body. It's a
    /// parameter, not computed here, because this function must run in
    /// arrival order (the miner mints template ids as `templates.len()`) but
    /// the analysis doesn't have to, so a caller can run it off that order.
    pub fn push_analysed(
        &mut self,
        ev: Event,
        facts: Option<&TextFacts>,
        miner: &mut Miner,
        keys: &mut KeyDict,
    ) -> Result<()> {
        self.raw_bytes += ev.raw_byte_len() as u64;

        if let Some(prev) = &self.prev {
            if prev.same_except_time(&ev) {
                if let Some(facts) = facts {
                    self.count_repeat(&ev, facts, miner);
                }
                self.events.push(Pending {
                    ts: ev.time_unix_nano,
                    obs: ev.observed_time_unix_nano,
                    repeat: true,
                    ..Default::default()
                });
                // `prev` stays the same event: `same_except_time` is the only
                // read of it, and the two timestamps it ignores are the only
                // fields that can differ.
                return Ok(());
            }
        }

        let mut p = Pending {
            ts: ev.time_unix_nano,
            obs: ev.observed_time_unix_nano,
            repeat: false,
            sev: ev.severity_number,
            sev_text: ev.severity_text.clone(),
            dropped: ev.dropped_attributes_count,
            flags: ev.flags,
            trace: ev.trace_id,
            span: ev.span_id,
            res: ev.resource,
            scope: ev.scope,
            ctx: ev.context,
            ..Default::default()
        };

        let mut shape = None;
        match (&ev.body, facts) {
            (Body::Other(bytes), _) => {
                p.kind = KIND_OTHER;
                p.other_body = bytes.clone();
                // The codec only has bytes here and can't render them, so the
                // line indexes can't cover this row.
                self.mark_unrenderable();
            }
            (Body::Text(text), Some(facts)) => {
                // Fed whole: a stacked row stores a header here and its
                // frames in a side table, but renders back to this exact string.
                self.note_line(text);
                let header = &text[..facts.header_len];
                if facts.stacked {
                    p.stack_hash = facts.stack_hash;
                    self.stacks
                        .entry(facts.stack_hash)
                        .or_insert_with(|| text[facts.header_len + 1..].to_string());
                }
                // Borrowed from `self`, not cloned: this runs once per record
                // and the miner only reads it.
                let service = service_of(&self.res_services, ev.resource);
                let mined = miner.mine_masked(service, ev.severity_number, &facts.masked);
                shape = mined.1;
                match mined.0 {
                    Parsed::Template {
                        template_id,
                        wildcards,
                        markers,
                    } => {
                        p.kind = if facts.stacked {
                            KIND_STACK_TEMPLATE
                        } else {
                            KIND_TEMPLATE
                        };
                        p.tpl = template_id;
                        p.vars = wildcards;
                        p.vars.extend(markers.into_iter().map(|m| m.raw));
                    }
                    Parsed::Overflow => {
                        p.kind = if facts.stacked {
                            KIND_STACK_OVERFLOW
                        } else {
                            KIND_OVERFLOW
                        };
                        p.raw_body = header.to_string();
                    }
                }
            }
            // Both callers analyse the text body first, so this should be
            // unreachable; it's an error, not a panic, because a builder is a
            // library.
            (Body::Text(_), None) => {
                return Err(CodecError::Corrupt(
                    "a text body reached the builder unanalysed".to_string(),
                ))
            }
        }

        for (k, v) in &ev.attributes {
            p.attr_keys.push(keys.id(k));
            p.attr_vals.push(v.clone());
        }

        let index = self.events.len();
        let templated = p.is_templated();
        self.events.push(p);
        self.prev = Some(ev);
        self.prev_tpl = None;
        self.last_shape = match shape {
            // The shape has its template, so every row that was waiting on it
            // can have one too.
            Some(shape) if templated => {
                self.earn_templates(shape, miner);
                None
            }
            // It has not yet. Hold on to this row until it does.
            Some(shape) => {
                self.awaiting.entry(shape).or_default().push(index);
                Some(shape)
            }
            None => None,
        };
        Ok(())
    }

    /// Let a repeat count as the sighting of its shape that it is.
    ///
    /// A row identical to the one above it becomes one REPEAT bit and never
    /// reaches the miner, so without this a burst of identical lines would
    /// never earn a template (`mining.min_matches`) even when the burst is
    /// itself an error storm.
    ///
    /// So only repeats of a row still waiting for a template are mined. Once
    /// the shape has its template there is nothing left to count, and a burst
    /// goes back to costing one bit a row.
    fn count_repeat(&mut self, ev: &Event, facts: &TextFacts, miner: &mut Miner) {
        let Some(waiting_on) = self.last_shape else {
            return;
        };
        let service = service_of(&self.res_services, ev.resource);
        let (parsed, shape) = miner.mine_masked(service, ev.severity_number, &facts.masked);

        // A repeat landing in a different shape (overflow generalisation, or
        // `sim_threshold` rejecting its own line) can't count: give up on it.
        if shape != Some(waiting_on) {
            self.awaiting.remove(&waiting_on);
            self.last_shape = None;
            return;
        }
        if matches!(parsed, Parsed::Template { .. }) {
            self.earn_templates(waiting_on, miner);
            self.last_shape = None;
        }
    }

    /// Give every row that was waiting on `shape` the template it has just
    /// earned.
    ///
    /// Rows that arrived before a shape earned its template were stored raw.
    /// Since nothing outside this block has seen them yet, they're rewritten
    /// in place once the template exists, instead of staying raw for good.
    fn earn_templates(&mut self, shape: Shape, miner: &Miner) {
        let Some(rows) = self.awaiting.remove(&shape) else {
            return;
        };
        for i in rows {
            let service = self
                .res_services
                .get(self.events[i].res as usize)
                .cloned()
                .unwrap_or_default();
            let row = &self.events[i];
            // Read-only: the line was counted when it arrived, and counting it
            // twice would let one line earn a template on its own.
            let Parsed::Template {
                template_id,
                wildcards,
                markers,
            } = miner.parse_again(&service, row.sev, &row.raw_body)
            else {
                continue;
            };
            let row = &mut self.events[i];
            row.kind = if row.is_stack() {
                KIND_STACK_TEMPLATE
            } else {
                KIND_TEMPLATE
            };
            row.tpl = template_id;
            row.vars = wildcards;
            row.vars.extend(markers.into_iter().map(|m| m.raw));
            row.raw_body.clear();
        }
    }

    /// Add an event decoded from a block, stored exactly as it was stored
    /// before.
    ///
    /// For re-storing already-mined data, such as a compaction re-sealing
    /// blocks. Showing a body to the miner again is not free:
    /// [`Miner::mine`] counts another sighting, so a row stored raw for lack
    /// of recurrence can earn a template on the strength of being stored
    /// twice, and folds its line into its cluster again.
    /// [`Miner::parse_again`] exists for the same reason, applied to a whole
    /// block.
    ///
    /// The decoded [`BodyOrigin`] already says how the body was stored, so
    /// there is nothing to mine. Use [`BlockBuilder::push_templated`] where
    /// [`BodyOrigin::repackable`] allows it; this handles the rest: overflow
    /// lines, non-text bodies, and stack-joined templates whose frames that
    /// path would drop.
    ///
    /// [`Miner::mine`]: crate::drain::Miner
    /// [`Miner::parse_again`]: crate::drain::Miner
    pub fn push_stored(
        &mut self,
        ev: &Event,
        origin: &BodyOrigin,
        keys: &mut KeyDict,
    ) -> Result<()> {
        self.raw_bytes += ev.raw_byte_len() as u64;

        if let Some(prev) = &self.prev {
            if prev.same_except_time(ev) {
                self.events.push(Pending {
                    ts: ev.time_unix_nano,
                    obs: ev.observed_time_unix_nano,
                    repeat: true,
                    ..Default::default()
                });
                self.prev = Some(ev.clone());
                return Ok(());
            }
        }

        let mut p = Pending {
            ts: ev.time_unix_nano,
            obs: ev.observed_time_unix_nano,
            repeat: false,
            sev: ev.severity_number,
            sev_text: ev.severity_text.clone(),
            dropped: ev.dropped_attributes_count,
            flags: ev.flags,
            trace: ev.trace_id,
            span: ev.span_id,
            res: ev.resource,
            scope: ev.scope,
            ctx: ev.context,
            ..Default::default()
        };

        match &ev.body {
            Body::Other(bytes) => {
                p.kind = KIND_OTHER;
                p.other_body = bytes.clone();
                // As in `push_analysed`: only the caller can render these bytes.
                self.mark_unrenderable();
            }
            Body::Text(text) => {
                self.note_line(text);
                // Splitting again recovers the original split: the decoder
                // rejoined what this function separated, and an unsplit body
                // simply has no frames.
                let split = split_stack(text);
                let stacked = split.frames.is_some();
                if let Some(frames) = split.frames {
                    let h = frames_hash(frames);
                    p.stack_hash = h;
                    self.stacks.entry(h).or_insert_with(|| frames.to_string());
                }
                match origin.template() {
                    Some((template_id, vars)) => {
                        p.kind = if stacked {
                            KIND_STACK_TEMPLATE
                        } else {
                            KIND_TEMPLATE
                        };
                        p.tpl = template_id;
                        p.vars = vars.to_vec();
                    }
                    None => {
                        p.kind = if stacked {
                            KIND_STACK_OVERFLOW
                        } else {
                            KIND_OVERFLOW
                        };
                        p.raw_body = split.header.to_string();
                    }
                }
            }
        }

        for (k, v) in &ev.attributes {
            p.attr_keys.push(keys.id(k));
            p.attr_vals.push(v.clone());
        }

        self.events.push(p);
        self.prev = Some(ev.clone());
        self.prev_tpl = None;
        // Nothing was mined, so no row here is waiting on a shape.
        self.last_shape = None;
        Ok(())
    }

    /// Add an event whose template the caller already knows.
    ///
    /// Skips the regex mask and the parse tree, the expensive part of
    /// mining, since an SDK supplies the template itself. The resulting
    /// block is structurally identical to one built by [`BlockBuilder::push`]
    /// (same groups, columns, roles), so nothing downstream can tell which
    /// path produced it.
    ///
    /// * `vars` - must match the arity the template declares.
    /// * `body_bytes` - byte length of the line `(template_id, vars)` render
    ///   to. The builder can't compute this itself (it holds the variables
    ///   but not the template text), so a caller with the rendered line in
    ///   hand passes `ev.body.byte_len()`.
    /// * `miner` - read-only; used to fetch the template's fixed text for the
    ///   byte-pair map, since the literal/value joins in a rendered line
    ///   aren't captured by `vars` alone.
    ///
    /// `body_bytes` is a length, not the row's raw-byte charge: that charge
    /// is computed the same way everywhere, in
    /// [`Event::raw_byte_len_of_body`], from the body length a caller gives
    /// it.
    pub fn push_templated(
        &mut self,
        ev: &Event,
        template_id: u32,
        vars: Vec<String>,
        body_bytes: usize,
        miner: &Miner,
        keys: &mut KeyDict,
    ) -> Result<()> {
        self.raw_bytes += ev.raw_byte_len_of_body(body_bytes) as u64;

        let repeats = match (&self.prev, &self.prev_tpl) {
            (Some(prev), Some((ptid, pvars))) => {
                *ptid == template_id && *pvars == vars && prev.same_except_time(ev)
            }
            _ => false,
        };
        if repeats {
            self.events.push(Pending {
                ts: ev.time_unix_nano,
                obs: ev.observed_time_unix_nano,
                repeat: true,
                ..Default::default()
            });
            self.prev = Some(ev.clone());
            return Ok(());
        }

        self.note_templated(template_id, &vars, miner);

        let mut p = Pending {
            ts: ev.time_unix_nano,
            obs: ev.observed_time_unix_nano,
            repeat: false,
            sev: ev.severity_number,
            sev_text: ev.severity_text.clone(),
            dropped: ev.dropped_attributes_count,
            flags: ev.flags,
            trace: ev.trace_id,
            span: ev.span_id,
            res: ev.resource,
            scope: ev.scope,
            ctx: ev.context,
            kind: KIND_TEMPLATE,
            tpl: template_id,
            vars,
            ..Default::default()
        };
        for (k, v) in &ev.attributes {
            p.attr_keys.push(keys.id(k));
            p.attr_vals.push(v.clone());
        }
        self.prev_tpl = Some((p.tpl, p.vars.clone()));
        self.events.push(p);
        self.prev = Some(ev.clone());
        self.last_shape = None;
        Ok(())
    }

    /// Record a templated row's byte pairs and tokens without rendering it.
    ///
    /// Walks the template with [`for_each_piece`], the same walk
    /// [`crate::drain::render`] is built on, so the bytes reaching the map
    /// are exactly what the decoder would render, not a second
    /// implementation that could drift from it. [`crate::bigram::Line`] and
    /// [`crate::token::TokenLine`] each carry state across pieces so a join
    /// spanning two pieces is counted correctly.
    ///
    /// Anything unresolved marks both structures incomplete instead of
    /// partial: a partial filter can prune a block that really holds a
    /// matching row.
    fn note_templated(&mut self, template_id: u32, vars: &[String], miner: &Miner) {
        let Some(t) = miner.template(template_id) else {
            self.mark_unrenderable();
            return;
        };
        let n_wild = t.n_wildcards();
        if n_wild > vars.len() {
            self.mark_unrenderable();
            return;
        }
        // Scoped so the lines' borrows end before the map and the set are
        // written to again below.
        let walked = {
            let mut line = self.bigrams.line();
            let mut tokens = self.tokens.line();
            for_each_piece(
                &t.text,
                vars[..n_wild].iter().map(String::as_str),
                vars[n_wild..].iter().map(String::as_str),
                |piece| {
                    line.push(piece);
                    tokens.push(piece);
                },
            )
        };
        // A row whose arity doesn't match its template is a corrupt push
        // `seal` will refuse later; until then, the map and set have seen
        // half a line, so they say so.
        if walked.is_err() {
            self.mark_unrenderable();
        }
    }

    /// Feed one rendered line to the byte-pair map and the token set.
    fn note_line(&mut self, text: &str) {
        self.bigrams.add_line(text);
        self.tokens.add_line(text);
    }

    /// Record that some row's rendered line cannot be fed to the byte-pair map
    /// and the token set, so neither may be used to prune this block.
    fn mark_unrenderable(&mut self) {
        self.bigrams.mark_incomplete();
        self.tokens.mark_incomplete();
    }
}
