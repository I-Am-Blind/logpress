//! The `[capture]` severity floor: which records are kept below the
//! configured minimum, and the shape key that decides "the same line again".

use super::*;

/// `[capture]` as the writer applies it: the policy, the floor, and nothing
/// else.
///
/// The tally lives in [`logpress_store::IngestCounters`], not here, because
/// it is persistent and this is not.
///
/// With `capture.min_severity` unset (the default), every line takes
/// [`Capture::admits`], which is one `Option` test, and no other code in this
/// module runs at all.
pub(crate) struct Capture {
    /// `capture.min_severity`, as an OTLP severity number.
    pub(super) min_severity: Option<i32>,
    /// `capture.keep_new_templates`.
    pub(crate) keep_new_templates: bool,
    /// Shapes the floor has already let one line through for.
    pub(super) seen_shapes: FxHashSet<u64>,
    /// One warning per process when the floor stops rescuing lines, not
    /// one per line.
    pub(super) warned_floor_full: bool,
    /// `capture.trace_context`: the other lines of a request that failed.
    pub(super) trace: TraceContext,
}

/// Distinct shapes the new-template floor holds at once.
///
/// Eight bytes each, so a megabyte at the cap. At the cap the floor stops
/// rescuing lines, instead of growing: a bounded loss of context is a
/// better failure than unbounded memory on the one thread all writes go
/// through.
///
/// Corpora reach it: a malformed line is a shape of its own, and some fill
/// every slot. Past that point the floor keeps one line of the first
/// 131,072 shapes, not one of each, which is one reason it is off by
/// default.
pub(super) const MAX_FLOOR_SHAPES: usize = 131_072;

impl Capture {
    pub(crate) fn from_config(cfg: &Config) -> Self {
        Capture {
            min_severity: cfg.capture.min_severity.map(|s| s.number()),
            keep_new_templates: cfg.capture.keep_new_templates,
            seen_shapes: FxHashSet::default(),
            warned_floor_full: false,
            trace: TraceContext::from_config(cfg),
        }
    }

    /// Whether the minimum severity on its own keeps a line.
    ///
    /// A severity outside OTLP's 1..=24 is kept whatever the minimum is. A
    /// producer that never fills the field in is not saying its lines do not
    /// matter, and a filter that reads an unset number as "below everything"
    /// would delete such a service entirely on a setting aimed at its debug
    /// lines.
    #[inline]
    pub(crate) fn admits(&self, severity: i32) -> bool {
        match self.min_severity {
            None => true,
            Some(min) => severity >= min || logpress_config::severity_band(severity).is_none(),
        }
    }

    /// Whether anything is being dropped at all.
    ///
    /// The guard for work that only a filtered ingest should pay for, such as
    /// reading a severity out of a line that is about to be stored anyway.
    pub(crate) fn is_on(&self) -> bool {
        self.min_severity.is_some()
    }

    /// Whether severity alone settles every line, so a whole frame can be
    /// judged without consulting the floor.
    ///
    /// The floor is stateful: it keeps the first line of a shape, so asking
    /// it a hypothetical question would spend the very sighting it exists
    /// to keep. When it is on, this is false and frames take the ordinary
    /// path.
    pub(super) fn severity_is_final(&self) -> bool {
        self.min_severity.is_some() && !self.keep_new_templates
    }

    /// Decide a line the minimum severity rejects.
    ///
    /// `shape` is the line's template identity, or `None` when the floor is
    /// off or cannot name one. Callers build it only for lines that reach
    /// here, which the filter exists to make the small minority.
    pub(crate) fn keep_below(&mut self, shape: Option<u64>) -> bool {
        let Some(key) = shape else {
            return false;
        };
        if self.seen_shapes.len() >= MAX_FLOOR_SHAPES {
            if !self.warned_floor_full {
                self.warned_floor_full = true;
                tracing::warn!(
                    "capture.keep_new_templates has reached its {MAX_FLOOR_SHAPES}-shape \
                     limit; new shapes below capture.min_severity are dropped from here on. \
                     Malformed lines are the usual cause -- each one is a shape of its own, \
                     and they are also the most expensive lines to keep -- so this is the \
                     bound doing its job rather than a setting to raise."
                );
            }
            return false;
        }
        self.seen_shapes.insert(key)
    }
}

/// A key standing for the template a line would be stored under.
///
/// Exact wherever a line carries its own template: `(service, severity,
/// template text)` is the triple `Miner::intern_template` keys on, so one key
/// here is one template there.
///
/// On the mined path the template does not exist until the miner has seen the
/// line, so the masked shape stands in for it. The miner clusters masked
/// shapes and merges several of them into one template, so where the two
/// disagree this keeps one line per shape, not one per template. It
/// over-keeps and never under-keeps, which is the safe direction for a floor.
pub(super) fn shape_key(service: &str, severity: i32, text: &str) -> u64 {
    use logpress_codec::hash::fnv1a64_seeded;
    fnv1a64_seeded(
        text.as_bytes(),
        fnv1a64_seeded(service.as_bytes(), severity as u64),
    )
}

/// The floor's key for a line the miner has not seen yet.
///
/// The header only, not the frames: `BlockBuilder::push` splits a stack trace
/// and mines its header, so keying on the whole body would make every distinct
/// exception its own shape and the floor would keep all of them.
pub(crate) fn mined_shape_key(service: &str, severity: i32, body: &str) -> u64 {
    let header = logpress_codec::stack::split_stack(body).header;
    shape_key(service, severity, &logpress_codec::mask::mask(header).text)
}

// The lines of a failed request

impl Writer {
    /// Count one arriving line, before `[capture]` has looked at it.
    ///
    /// One branch per record on the writer thread, and that is the whole cost
    /// of being able to say what fraction of a fleet's logs a trace-keyed
    /// feature could ever reach. See [`logpress_store::IngestCounters`].
    #[inline]
    pub(super) fn observe(&mut self, has_trace_id: bool) {
        if !self.recovering {
            self.counters.observe(has_trace_id);
        }
    }

    /// Count one line `[capture]` deleted.
    ///
    /// Not called for a line that goes into the hold: its fate is not settled
    /// yet, and counting it there and again when the hold lets it go would
    /// break the one property that makes the counters worth having: that
    /// every line was either stored or counted exactly once.
    pub(super) fn note_drop(&mut self, severity: i32) {
        if !self.recovering {
            self.counters.note_drop(severity);
        }
    }

    /// Whether the new-template floor keeps an SDK line the minimum rejected.
    pub(super) fn floor_keeps_site(&mut self, id: u64, service: &str, rec: &Record) -> bool {
        if !self.capture.keep_new_templates {
            return false;
        }
        let shape = self.site_shape(id, service, rec);
        self.capture.keep_below(shape)
    }

    /// Whether the new-template floor keeps an OTLP line the minimum rejected.
    pub(super) fn floor_keeps_export(
        &mut self,
        service: &str,
        ev: &Event,
        template: Option<&logpress_otlp::Templated>,
    ) -> bool {
        if !self.capture.keep_new_templates {
            return false;
        }
        let shape = self.export_shape(service, ev, template);
        self.capture.keep_below(shape)
    }

    /// Store the lines a request had waiting when it failed.
    ///
    /// Does not seal, however full the block gets: both callers hold a
    /// resource and a scope index interned into the open block, and both
    /// re-intern after their own seal check, so sealing here would leave
    /// them pointing into a block that no longer exists. Overshooting the
    /// block's event target by at most one request's worth of lines is the
    /// cheaper of the two, and the caller's own check seals on the very
    /// next line.
    pub(super) fn flush_held(&mut self, lines: Vec<HeldLine>) {
        for line in lines {
            match line {
                HeldLine::Sdk { conn, rec } => {
                    let Some(service) = self.conns.get(&conn).map(|c| c.service.clone()) else {
                        // The connection closed while the request was waiting,
                        // so the site ids the record cites no longer resolve.
                        // Counted as a deleted line, not a refused record:
                        // `dropped_records` means this process would not take
                        // it, and this one it simply can no longer read.
                        self.note_drop(rec.severity as i32);
                        continue;
                    };
                    let res = self.resource_for(&service);
                    let scope = self.scope_index();
                    self.push_sdk_record(conn, &service, res, scope, *rec);
                }
                HeldLine::Otlp {
                    group,
                    mut event,
                    template,
                } => {
                    event.resource = self
                        .builder
                        .intern_resource(&group.resource, &group.service);
                    event.scope = self.builder.intern_scope(&group.scope);
                    self.push_export_record(&group.service, &event, template.as_deref(), None);
                }
            }
        }
    }
}
