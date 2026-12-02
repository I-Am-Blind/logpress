//! The two doors a record arrives by: an OTLP export and an SDK batch, and
//! the single push they both end in.

use super::*;

/// Whether the producer's own template will be used, so the body never needs
/// masking.
///
/// Shared by [`Writer::apply_export`], [`Writer::push_export_record`] and
/// [`Writer::export_shape`], so the three agree on it. Returns the template
/// itself, not a verdict, since two of the three callers go on to use it.
pub(super) fn winning_template(
    template: Option<&logpress_otlp::Templated>,
    otlp_templates: bool,
) -> Option<&logpress_otlp::Templated> {
    template.filter(|_| otlp_templates)
}

impl Writer {
    pub(super) fn register_template(&mut self, id: u64, reg: proto::TemplateReg) {
        let Some(conn) = self.conns.get_mut(&id) else {
            return;
        };
        let converted = logpress_wire::templates::template_to_codec(&reg.template);
        let (codec_text, n_params) = match converted {
            Some((t, n)) => (Some(t), n),
            None => {
                // Does not guess which of the three reasons applied: naming
                // one would send a debugger looking for a cause that isn't
                // there.
                tracing::warn!(
                    "template {:?} cannot be stored in codec form -- it contains a codec \
                     marker, or a malformed or truncated placeholder. Storing the rendered \
                     text instead: still lossless, but this site forgoes the columnar path.",
                    reg.template
                );
                (None, reg.param_names.len())
            }
        };
        let literal_len = literal_bytes(&reg.template);
        conn.sites.insert(
            reg.site_id,
            Site {
                codec_text,
                sdk_template: reg.template,
                n_params,
                literal_len,
                by_severity: HashMap::new(),
            },
        );
    }

    /// Log an OTLP export, apply it, and park the responder until it is durable.
    pub(super) fn handle_otlp(
        &mut self,
        raw: Vec<u8>,
        export: logpress_otlp::Export,
        done: oneshot::Sender<OtlpAck>,
    ) {
        // Empty exports have nothing to make durable, so answer now instead
        // of parking the responder for a fsync interval that writes nothing.
        if export.is_empty() {
            let _ = done.send(OtlpAck::default());
            return;
        }

        // `[capture]` before the log, same as `handle_batch`: nothing below
        // the minimum severity is written, so there is nothing to wait a
        // fsync interval to make durable.
        //
        // Still answered 200: accepted and discarded by policy, not durable.
        // Not a `partial_success` rejection, since a rejection is what an
        // exporter retries, and retrying would just resend lines to drop.
        if self.all_below_minimum(export.groups.iter().flat_map(|g| {
            g.events
                .iter()
                .map(|r| (r.event.severity_number, r.event.trace_id.is_some()))
        })) {
            let (accepted, rejected) = self.apply_export(export);
            debug_assert_eq!(
                (accepted, rejected),
                (0, 0),
                "every record was below the minimum severity, so none can have been stored"
            );
            let _ = done.send(OtlpAck::default());
            return;
        }

        // Same backpressure as `handle_batch`, but OTLP can say so: a refusal
        // makes the exporter retry, where a 200 would tell it to discard the
        // only remaining copy.
        if self.store_is_stalled() {
            self.refused_records += export.records() as u64;
            let _ = done.send(OtlpAck {
                accepted: 0,
                rejected: export.records() as u64,
                error: Some("the store is not accepting writes; see the agent log".into()),
            });
            return;
        }

        // Durability first, same as `handle_batch`: if the log write fails,
        // the records are not applied either, so the WAL and the response
        // never disagree about what was stored.
        if let Err(e) = self.wal.append(WAL_OTLP, 0, &raw) {
            tracing::error!("could not log an OTLP export: {e:#}");
            let _ = done.send(OtlpAck {
                accepted: 0,
                rejected: export.records() as u64,
                error: Some(format!("write-ahead log: {e}")),
            });
            return;
        }

        let (accepted, rejected) = self.apply_export(export);
        self.otlp_waiters.push((
            done,
            OtlpAck {
                accepted,
                rejected,
                error: (rejected > 0).then(|| {
                    format!("{rejected} record(s) could not be stored; see the agent log")
                }),
            },
        ));
    }

    /// Push a decoded export into the open block.
    ///
    /// `intern_resource`/`intern_scope` return indices into this block's
    /// tables, and `seal_if_any` clears them, so `res` and `scope` are
    /// re-interned after every seal instead of hoisted out of the loop.
    /// Getting this wrong attaches one service's events to another
    /// service's resource, silently.
    pub(super) fn apply_export(&mut self, mut export: logpress_otlp::Export) -> (u64, u64) {
        let (mut accepted, mut rejected) = (0u64, 0u64);
        // Analysed across the whole request, not per group: a group is one
        // (resource, scope) pair, and real requests hold many with few
        // events each, too few to clear the parallel floor on their own.
        //
        // Masking is pure, so one pass covers every record in order; the
        // flattened order matches the loops below, keeping one iterator in
        // step and preserving the arrival order the miner's ids depend on.
        let threads = self.ingest_threads;
        let otlp_templates = self.otlp_templates;
        let facts = {
            let mut recs: Vec<&mut logpress_otlp::Record> = export
                .groups
                .iter_mut()
                .flat_map(|g| g.events.iter_mut())
                .collect();
            crate::mined::map_in_order(&mut recs, threads, |r| {
                match winning_template(r.template.as_ref(), otlp_templates) {
                    Some(_) => None,
                    None => TextFacts::of_body(&r.event.body),
                }
            })
        };
        let mut facts = facts.into_iter();
        for g in export.groups {
            if g.events.is_empty() {
                continue;
            }
            let mut res = self.builder.intern_resource(&g.resource, &g.service);
            let mut scope = self.builder.intern_scope(&g.scope);
            // Cloned at most once per group, only if a line is held: the
            // flush re-interns against it, since the block may have sealed.
            let mut held_group: Option<Arc<HeldGroup>> = None;
            for rec in g.events {
                let logpress_otlp::Record {
                    event: mut ev,
                    template,
                } = rec;
                // One per record, in step with the loop, so a `continue` below
                // discards this record's slot along with the record.
                let facts = facts.next().flatten();
                debug_assert_eq!(
                    ev.resource,
                    logpress_otlp::UNSET,
                    "logpress_otlp::Group must hand over uninterned events"
                );
                ev.resource = res;
                ev.scope = scope;
                self.observe(ev.trace_id.is_some());
                if self.capture.admits(ev.severity_number) {
                    // A line kept because its request failed brings the rest of
                    // that request back with it.
                    if self.capture.trace.is_failure(ev.severity_number) {
                        if let Some(trace) = ev.trace_id {
                            let shape = self
                                .export_shape(&g.service, &ev, template.as_ref())
                                .unwrap_or(SHAPELESS);
                            let held = self.capture.trace.failed(trace, shape);
                            self.flush_held(held);
                        }
                    }
                } else {
                    let mut keep = self.floor_keeps_export(&g.service, &ev, template.as_ref());
                    if !keep {
                        keep = match ev.trace_id {
                            None => false,
                            Some(trace) => match self.capture.trace.follow(&trace) {
                                Follow::Store => true,
                                Follow::Discard => false,
                                Follow::Hold => {
                                    let group = held_group
                                        .get_or_insert_with(|| {
                                            Arc::new(HeldGroup {
                                                resource: g.resource.clone(),
                                                service: g.service.clone(),
                                                scope: g.scope.clone(),
                                            })
                                        })
                                        .clone();
                                    self.capture.trace.hold(
                                        trace,
                                        HeldLine::Otlp {
                                            group,
                                            event: Box::new(ev),
                                            template: template.map(Box::new),
                                        },
                                    );
                                    continue;
                                }
                            },
                        };
                    }
                    if !keep {
                        self.note_drop(ev.severity_number);
                        continue;
                    }
                }
                if self.push_export_record(&g.service, &ev, template.as_ref(), facts) {
                    accepted += 1;
                } else {
                    rejected += 1;
                }
                if self.builder.is_full() {
                    if let Err(e) = self.seal_if_any() {
                        tracing::error!("seal during OTLP ingest failed: {e:#}");
                    }
                    // Sealing cleared the block-local resource and scope
                    // tables; reusing the old indices here would corrupt silently.
                    res = self.builder.intern_resource(&g.resource, &g.service);
                    scope = self.builder.intern_scope(&g.scope);
                }
            }
        }
        (accepted, rejected)
    }

    pub(super) fn handle_batch(&mut self, id: u64, raw: &[u8], batch: LogBatch) -> Result<()> {
        // Backpressure: `pending` is `Some` only between a failed store write
        // and the retry that succeeds (the tick retries ten times a second),
        // so a transient failure refuses about a tenth of a second of batches.
        //
        // For the real case, a full disk: refusing is the safer loss.
        // Accepting would grow the WAL and the builder past their bounds for
        // records that still cannot become queryable. Refusing leaves them at
        // the sender, which already tracks and reports its own drops.
        //
        // Not acknowledged or logged: no ACK, so the sender's retry stays
        // intact; no log line, to avoid the flood `note_store_failure` exists
        // to prevent. The count reaches the operator through those lines.
        if self.store_is_stalled() {
            self.refused_records += batch.records.len() as u64;
            return Ok(());
        }
        // `[capture]` before the log: a line about to be deleted must not be
        // fsynced first, and a frame with nothing surviving has nothing to
        // make durable.
        //
        // Still acknowledged, immediately instead of waiting for the next
        // fsync: an ACK promises the sender need not resend, and a line
        // dropped by policy is not something a crash can take back.
        if self.all_below_minimum(
            batch
                .records
                .iter()
                .map(|r| (r.severity as i32, r.trace_id.is_some())),
        ) {
            self.durable_pending = true;
            return self.apply_batch(id, batch);
        }
        // Durability first: the client is only told a batch is safe once this
        // has been fsynced on the next tick.
        self.wal.append(proto::T_LOG_BATCH, id, raw)?;
        self.apply_batch(id, batch)
    }

    pub(super) fn apply_batch(&mut self, id: u64, batch: LogBatch) -> Result<()> {
        let service = match self.conns.get(&id) {
            Some(c) => c.service.clone(),
            None => return Ok(()),
        };
        let mut res = self.resource_for(&service);
        let mut scope = self.scope_index();

        for rec in batch.records {
            self.observe(rec.trace_id.is_some());
            let severity = rec.severity as i32;
            if self.capture.admits(severity) {
                if self.capture.trace.is_failure(severity) {
                    if let Some(trace) = rec.trace_id {
                        let shape = self.site_shape(id, &service, &rec).unwrap_or(SHAPELESS);
                        let held = self.capture.trace.failed(trace, shape);
                        self.flush_held(held);
                    }
                }
            } else {
                let mut keep = self.floor_keeps_site(id, &service, &rec);
                if !keep {
                    keep = match rec.trace_id {
                        None => false,
                        Some(trace) => match self.capture.trace.follow(&trace) {
                            Follow::Store => true,
                            Follow::Discard => false,
                            Follow::Hold => {
                                self.capture.trace.hold(
                                    trace,
                                    HeldLine::Sdk {
                                        conn: id,
                                        rec: Box::new(rec),
                                    },
                                );
                                continue;
                            }
                        },
                    };
                }
                if !keep {
                    self.note_drop(severity);
                    continue;
                }
            }
            self.push_sdk_record(id, &service, res, scope, rec);
            if self.builder.is_full() {
                self.seal_if_any()?;
                // Sealing cleared the block-local resource and scope tables;
                // reusing the old indices would attach records to whatever
                // the new block interns first, same hazard as `apply_export`.
                res = self.resource_for(&service);
                scope = self.scope_index();
            }
        }
        if let Some(c) = self.conns.get_mut(&id) {
            c.high_seq = c.high_seq.max(batch.batch_seq);
        }
        Ok(())
    }

    /// Push one OTLP record into the open block. `false` means it was refused,
    /// counted and reported.
    pub(super) fn push_export_record(
        &mut self,
        service: &str,
        ev: &Event,
        template: Option<&logpress_otlp::Templated>,
        facts: Option<TextFacts>,
    ) -> bool {
        // Fast path: a producer-sent template needs no masking or mining,
        // and gives the right identity, not a mined approximation (the miner
        // sometimes splits one real template into several).
        let pushed = match winning_template(template, self.otlp_templates) {
            Some(t) => {
                let tid = self
                    .miner
                    .intern_template(service, ev.severity_number, &t.codec_text);
                self.builder.push_templated(
                    ev,
                    tid,
                    t.vars.clone(),
                    t.body_bytes,
                    &self.miner,
                    &mut self.keys,
                )
            }
            // Facts arrive already computed: `apply_export` computes a
            // whole request's worth across threads before this loop starts,
            // instead of serializing that work in here.
            None => {
                let facts = facts.or_else(|| TextFacts::of_body(&ev.body));
                self.builder.push_analysed(
                    ev.clone(),
                    facts.as_ref(),
                    &mut self.miner,
                    &mut self.keys,
                )
            }
        };
        match pushed {
            Ok(()) => {
                promote_recurring_into(
                    &mut self.global_dict,
                    &mut self.seen_prev_blocks,
                    &mut self.seen_this_block,
                    self.builder.last_vars(),
                    self.promote,
                );
                true
            }
            Err(e) => {
                self.dropped_records += 1;
                if !self.warned_dropped {
                    self.warned_dropped = true;
                    tracing::warn!(
                        "dropping OTLP records from service {service:?}: {e}. Further drops \
                         are counted, not logged; `logpress stats` reports the total, and \
                         the export's response carries the count."
                    );
                } else {
                    tracing::debug!("OTLP record dropped: {e}");
                }
                false
            }
        }
    }

    /// Push one SDK record into the open block, reporting a refusal the sending
    /// side never can.
    pub(super) fn push_sdk_record(
        &mut self,
        id: u64,
        service: &str,
        res: u32,
        scope: u32,
        rec: Record,
    ) {
        let Err(e) = self.push_record(id, service, res, scope, rec) else {
            return;
        };
        self.dropped_records += 1;
        // The first drop is loud: it's invisible to the application, since
        // an ACK covers a sequence number, not a record, so at `debug` a
        // whole service's telemetry could vanish silently. Usually an arity
        // mismatch between a template and its arguments.
        if !self.warned_dropped {
            self.warned_dropped = true;
            tracing::warn!(
                "dropping records from service {service:?}: {e}. The batch is still \
                 acknowledged -- an acknowledgement covers a sequence number, not a \
                 record -- so nothing on the sending side will report this. Further \
                 drops are counted, not logged; `logpress stats` reports the total."
            );
        } else {
            tracing::debug!("record dropped: {e}");
        }
    }

    /// Whether `[capture]` will drop every line in a frame, so the frame need
    /// not be logged at all.
    ///
    /// Severity alone would decide this (see [`Capture::severity_is_final`])
    /// if not for trace context, which can store a line below the minimum
    /// once its request fails, so a frame carrying one must be durable
    /// first. A line with no trace id has no request to be put back with.
    ///
    /// Short-circuits on the default configuration before checking a
    /// single record.
    pub(super) fn all_below_minimum(&self, lines: impl Iterator<Item = (i32, bool)>) -> bool {
        self.capture.severity_is_final()
            && lines.into_iter().all(|(severity, traced)| {
                !(self.capture.admits(severity) || traced && self.capture.trace.is_on())
            })
    }

    /// The shape key for an SDK record, or `None` when its site has not
    /// been registered (`push_record` refuses that anyway).
    ///
    /// The site's own template text is the identity `push_record` interns,
    /// so one key here is one template there, including the split by
    /// severity that the miner makes too.
    pub(super) fn site_shape(&self, id: u64, service: &str, rec: &Record) -> Option<u64> {
        let site = self.conns.get(&id)?.sites.get(&rec.site_id)?;
        let text = site.codec_text.as_deref().unwrap_or(&site.sdk_template);
        Some(shape_key(service, rec.severity as i32, text))
    }

    /// The shape key for an OTLP record, or `None` when it has no text to name
    /// a shape with.
    pub(super) fn export_shape(
        &self,
        service: &str,
        ev: &Event,
        template: Option<&logpress_otlp::Templated>,
    ) -> Option<u64> {
        match winning_template(template, self.otlp_templates) {
            Some(t) => Some(shape_key(service, ev.severity_number, &t.codec_text)),
            None => match &ev.body {
                Body::Text(text) => Some(mined_shape_key(service, ev.severity_number, text)),
                // Stored with no template at all, so there is no registry entry
                // for the floor to keep meaningful.
                Body::Other(_) => None,
            },
        }
    }

    pub(super) fn push_record(
        &mut self,
        id: u64,
        service: &str,
        res: u32,
        scope: u32,
        rec: Record,
    ) -> Result<()> {
        let conn = self
            .conns
            .get(&id)
            .ok_or_else(|| anyhow::anyhow!("unknown connection"))?;
        let site = conn
            .sites
            .get(&rec.site_id)
            .ok_or_else(|| anyhow::anyhow!("site {} used before registration", rec.site_id))?;

        if rec.args.len() != site.n_params {
            anyhow::bail!(
                "site {} expects {} args, got {}",
                rec.site_id,
                site.n_params,
                rec.args.len()
            );
        }

        let vars: Vec<String> = rec.args.iter().map(templates::value_text).collect();
        // Length of the line this record logged. No rendered message exists
        // on this socket, so `push_templated` is told the length instead of
        // the body, and priced from it like every other push.
        let body_bytes = site.literal_len + vars.iter().map(|v| v.len()).sum::<usize>();
        let attributes: Vec<(String, AttrValue)> = rec
            .attrs
            .iter()
            .map(|(k, v)| {
                let name = conn
                    .keys
                    .get(k)
                    .cloned()
                    .unwrap_or_else(|| format!("key.{k}"));
                (name, v.clone())
            })
            .collect();
        // Neither template string is cloned on the path that doesn't read it:
        // `sdk_template` is read only by the mining fallback, and `codec_text`
        // only the first time a (site, severity) pair is interned. Cloning
        // both unconditionally would allocate for nothing on the hottest path.
        let cached_tid = site.by_severity.get(&rec.severity).copied();
        let templated = site.codec_text.is_some();
        let codec_text = if templated && cached_tid.is_none() {
            site.codec_text.clone()
        } else {
            None
        };
        let sdk_template = if templated {
            String::new()
        } else {
            site.sdk_template.clone()
        };
        // After the borrow of `conn` above has ended.
        promote_recurring_into(
            &mut self.global_dict,
            &mut self.seen_prev_blocks,
            &mut self.seen_this_block,
            &vars,
            self.promote,
        );

        let ev = Event {
            time_unix_nano: rec.ts_unix_nanos,
            observed_time_unix_nano: rec.ts_unix_nanos,
            severity_number: rec.severity as i32,
            // Empty: the SDK sends only a severity number, and storing a
            // synthesized text here would be redundant. Readers derive the
            // text from the number.
            severity_text: String::new(),
            body: Body::Text(String::new()),
            attributes,
            trace_id: rec.trace_id,
            span_id: rec.span_id,
            resource: res,
            scope,
            ..Default::default()
        };

        if templated {
            let tid = match (cached_tid, codec_text) {
                (Some(t), _) => t,
                (None, None) => {
                    anyhow::bail!("site {} has no template text to intern", rec.site_id)
                }
                (None, Some(text)) => {
                    let t = self
                        .miner
                        .intern_template(service, rec.severity as i32, &text);
                    if let Some(s) = self
                        .conns
                        .get_mut(&id)
                        .and_then(|c| c.sites.get_mut(&rec.site_id))
                    {
                        s.by_severity.insert(rec.severity, t);
                    }
                    t
                }
            };
            self.builder
                .push_templated(&ev, tid, vars, body_bytes, &self.miner, &mut self.keys)?;
        } else {
            // Fallback: render the line and mine it like any external log.
            let rendered = render(&sdk_template, &vars);
            let mut ev = ev;
            ev.body = Body::Text(rendered);
            self.builder.push(&ev, &mut self.miner, &mut self.keys)?;
        }
        Ok(())
    }
}
