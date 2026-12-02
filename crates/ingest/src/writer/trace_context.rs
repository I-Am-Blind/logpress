//! Holding the lines of a request until it is known to have failed.
//!
//! A request that succeeds is dropped; one that fails gives up the lines it
//! held, explaining itself without storing everything every request logged.

use super::*;

/// Lines one request may contribute, held and stored together.
///
/// A backstop, not a policy, like the per-trace id limit in
/// `logpress_otlp::spans`: one trace id reused for a whole session would
/// otherwise take the entire hold to itself. A thousand lines is far past
/// what anyone reads off one request.
pub(super) const MAX_LINES_PER_REQUEST: usize = 1_024;

/// Error shapes the governor tracks at once.
///
/// Its bound is per shape, so the table needs an entry per distinct error
/// in flight. Past this many, a new shape gets no context until the next
/// block (its error lines are still stored), which bounds both this table
/// and the governor's worst case.
pub(super) const MAX_GOVERNED_SHAPES: usize = 4_096;

/// The governor's key for an error with no message shape to name it by.
///
/// A body that is not text has no template, so unrelated errors share this
/// bucket and compete for one shape's budget. That is the conservative
/// direction: it grants less context, never more.
pub(super) const SHAPELESS: u64 = 0;

/// One line waiting to find out whether its request failed.
///
/// Held in the form it arrived in, not the form the block builder would
/// hold it in: a `BlockBuilder` `Pending` costs about 350 bytes an event,
/// and these are the record itself with the interning left undone.
pub(super) enum HeldLine {
    /// From an SDK connection. Flushed through the same `push_record` the
    /// live path takes, so resource and scope resolve at the flush, not
    /// the hold.
    Sdk { conn: u64, rec: Box<Record> },
    /// From an OTLP export. `group` is shared by every line of one
    /// `ResourceLogs` and is re-interned at the flush, for the same reason.
    Otlp {
        group: Arc<HeldGroup>,
        event: Box<Event>,
        template: Option<Box<logpress_otlp::Templated>>,
    },
}

impl HeldLine {
    /// The band a discarded line is counted in.
    pub(super) fn severity(&self) -> i32 {
        match self {
            HeldLine::Sdk { rec, .. } => rec.severity as i32,
            HeldLine::Otlp { event, .. } => event.severity_number,
        }
    }
}

/// The resource and scope of a held OTLP line, kept uninterned.
pub(super) struct HeldGroup {
    pub(super) resource: Vec<u8>,
    pub(super) service: String,
    pub(super) scope: Vec<u8>,
}

/// What one request is doing.
pub(super) enum Request {
    /// Lines held back, waiting to find out whether the request failed.
    Waiting(Vec<HeldLine>),
    /// It failed and the governor granted it context, so its other lines are
    /// stored as they arrive. The number is what it has spent against
    /// [`MAX_LINES_PER_REQUEST`].
    Keeping(usize),
    /// It failed and the governor turned it down, or it ran past
    /// [`MAX_LINES_PER_REQUEST`]. Nothing more is held or stored for it.
    Closed,
}

/// What to do with a line the minimum severity rejected.
pub(super) enum Follow {
    /// Store it: this request has already failed.
    Store,
    /// Hold it, and do not count it as dropped — its fate is not settled yet.
    Hold,
    /// Throw it away and count it, exactly as the minimum severity alone would.
    Discard,
}

/// What trace context has done, tallied for the whole data directory.
///
/// The hold's own copy of three [`logpress_store::IngestCounters`] fields,
/// kept here because this is where they are incremented, and handed back
/// to the store on the tick so a restart continues the tally instead of
/// resetting it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct TraceCounts {
    /// Lines stored that `capture.min_severity` would have deleted.
    pub(super) lines: u64,
    /// Requests whose other lines were put back.
    pub(super) requests: u64,
    /// Requests the governor turned down. A rising figure during an incident
    /// is the governor working; a rising figure the rest of the time means
    /// `capture.trace_context_requests` is below the error rate.
    pub(super) governed: u64,
}

impl TraceCounts {
    /// The tally the store already holds, so a restart continues it.
    pub(super) fn of(counters: &logpress_store::IngestCounters) -> Self {
        TraceCounts {
            lines: counters.trace_context_lines,
            requests: counters.trace_context_requests,
            governed: counters.trace_context_governed,
        }
    }

    /// Hand the tally to the counters the store publishes and `logpress stats`
    /// reports.
    pub(super) fn copy_into(self, counters: &mut logpress_store::IngestCounters) {
        counters.trace_context_lines = self.lines;
        counters.trace_context_requests = self.requests;
        counters.trace_context_governed = self.governed;
    }
}

/// `[capture] trace_context`: keeping the rest of a request that failed.
///
/// A line is deleted the moment it arrives, before its request is known to
/// have failed, so something must remember it until then. The store can't:
/// a sealed block can't have rows taken back out. So the lines wait here,
/// bounded three ways; a line that meets any bound is deleted and counted
/// exactly as the minimum severity alone would have:
///
/// - **The hold is full.** The oldest request is evicted first.
/// - **The request is too long.** See [`MAX_LINES_PER_REQUEST`].
/// - **The block sealed.** See [`TraceContext::on_seal`].
///
/// # The governor
///
/// Context is rationed per error shape, not by a global cap: a global cap
/// would starve every request a little during a storm, while a per-shape
/// cap keeps `capture.trace_context_requests` whole requests per block for
/// each distinct error, including a new one.
pub(super) struct TraceContext {
    /// Severity at or above which a surviving line means its request failed.
    /// `i32::MAX` when the feature is off, so the hot path is one integer
    /// comparison instead of a branch on an `Option`.
    pub(super) trigger: i32,
    pub(super) max_lines: usize,
    /// Requests tracked at once. Held to the line bound: a request with
    /// nothing waiting costs a fraction of a held line, so one number bounds
    /// both without an operator having to reason about two.
    pub(super) max_requests: usize,
    pub(super) quota: usize,
    pub(super) requests: HashMap<[u8; 16], Request, logpress_codec::hash::FxBuildHasher>,
    /// Trace ids in first-seen order, for eviction. An entry whose request
    /// has since gone is skipped, not searched for.
    pub(super) order: VecDeque<[u8; 16]>,
    pub(super) held: usize,
    /// Whole requests granted context in this block, per error shape.
    pub(super) granted: HashMap<u64, usize, logpress_codec::hash::FxBuildHasher>,
    /// Held lines thrown away, per severity band, waiting to be folded into
    /// the store's counters. Kept here because the fold has to be skipped
    /// during a write-ahead log replay, and this is the one place that knows
    /// nothing about replay.
    pub(super) discarded: [u64; logpress_config::SEVERITY_BANDS.len()],
    /// What this has done, continued from the store. See [`TraceCounts`].
    pub(super) counts: TraceCounts,
}

impl TraceContext {
    pub(super) fn from_config(cfg: &Config) -> Self {
        let lines = cfg.capture.trace_context_hold_lines;
        TraceContext {
            trigger: cfg.capture.trace_context.map_or(i32::MAX, |s| s.number()),
            max_lines: lines,
            max_requests: lines,
            quota: cfg.capture.trace_context_requests as usize,
            requests: HashMap::default(),
            order: VecDeque::new(),
            held: 0,
            granted: HashMap::default(),
            discarded: [0; logpress_config::SEVERITY_BANDS.len()],
            counts: TraceCounts::default(),
        }
    }

    pub(super) fn is_on(&self) -> bool {
        self.trigger != i32::MAX
    }

    /// Whether a line that survived the minimum says its request failed.
    ///
    /// One integer comparison, and the only cost this feature puts on the path
    /// every kept line takes. With the feature off the trigger is `i32::MAX`
    /// and no severity reaches it.
    #[inline]
    pub(super) fn is_failure(&self, severity: i32) -> bool {
        severity >= self.trigger
    }

    /// Decide a line the minimum severity rejected, and reserve room for it.
    ///
    /// With the feature off nothing is ever held, so an unknown request is
    /// [`Follow::Discard`], not [`Follow::Hold`].
    pub(super) fn follow(&mut self, trace: &[u8; 16]) -> Follow {
        if !self.is_on() {
            return Follow::Discard;
        }
        let Some(state) = self.requests.get_mut(trace) else {
            return Follow::Hold;
        };
        match state {
            Request::Closed => Follow::Discard,
            Request::Waiting(lines) if lines.len() >= MAX_LINES_PER_REQUEST => Follow::Discard,
            Request::Waiting(_) => Follow::Hold,
            Request::Keeping(spent) if *spent >= MAX_LINES_PER_REQUEST => {
                *state = Request::Closed;
                Follow::Discard
            }
            Request::Keeping(spent) => {
                *spent += 1;
                self.counts.lines += 1;
                Follow::Store
            }
        }
    }

    /// Park a line. Only called after [`Follow::Hold`].
    pub(super) fn hold(&mut self, trace: [u8; 16], line: HeldLine) {
        match self.requests.get_mut(&trace) {
            Some(Request::Waiting(lines)) => lines.push(line),
            // First line for this request: `follow` returns `Follow::Hold`
            // only for a waiting or unknown request, so settled states
            // cannot reach here.
            None => {
                self.requests.insert(trace, Request::Waiting(vec![line]));
                self.order.push_back(trace);
            }
            Some(_) => return,
        }
        self.held += 1;
        self.evict_to_fit();
    }

    /// This request failed. Returns the lines to put back, which is empty when
    /// the governor refused it or when it had already been settled.
    pub(super) fn failed(&mut self, trace: [u8; 16], shape: u64) -> Vec<HeldLine> {
        if matches!(
            self.requests.get(&trace),
            Some(Request::Keeping(_) | Request::Closed)
        ) {
            return Vec::new();
        }
        if !self.grant(shape) {
            self.counts.governed += 1;
            if let Some(state) = self.requests.insert(trace, Request::Closed) {
                self.discard(state);
            } else {
                self.order.push_back(trace);
            }
            return Vec::new();
        }
        self.counts.requests += 1;
        let lines = match self.requests.remove(&trace) {
            Some(Request::Waiting(lines)) => {
                self.held -= lines.len();
                lines
            }
            // Settled requests returned above, so this is a request whose
            // earlier lines were never held, or whose first line is the error.
            _ => {
                self.order.push_back(trace);
                Vec::new()
            }
        };
        self.counts.lines += lines.len() as u64;
        // What was held already counts against the request's own limit, so a
        // long request cannot spend it twice.
        self.requests.insert(trace, Request::Keeping(lines.len()));
        lines
    }

    /// Whether this error shape has budget left in this block.
    pub(super) fn grant(&mut self, shape: u64) -> bool {
        // `quota` and `len()` are read before the map is borrowed mutably:
        // reading either inside the match borrows `self` twice.
        let quota = self.quota;
        let at_shape_limit = self.granted.len() >= MAX_GOVERNED_SHAPES;
        match self.granted.get_mut(&shape) {
            Some(n) if *n >= quota => false,
            Some(n) => {
                *n += 1;
                true
            }
            None if at_shape_limit => false,
            None => {
                self.granted.insert(shape, 1);
                true
            }
        }
    }

    /// Bring the hold back inside its bounds, oldest request first.
    pub(super) fn evict_to_fit(&mut self) {
        while self.held > self.max_lines || self.requests.len() > self.max_requests {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(state) = self.requests.remove(&oldest) {
                self.discard(state);
            }
        }
    }

    /// Every waiting line is decided at the seal, because the write-ahead log
    /// that carries it is discarded there.
    ///
    /// Not a tuning question: a held line is durable only through the log,
    /// and the log resets once the open block is on disk. Carrying a line
    /// forward would let a crash take back a line the sender was told was
    /// safe, which an acknowledgement may never do.
    ///
    /// Costs reach: context goes back only to the start of the open block,
    /// so a request straddling a seal keeps only the part after it. At the
    /// shipped defaults a block is at most five seconds old.
    ///
    /// The governor's budgets reset here too, making the block the unit
    /// this feature is measured in.
    pub(super) fn on_seal(&mut self) {
        self.granted.clear();
        if self.held > 0 {
            let mut dropped = [0u64; logpress_config::SEVERITY_BANDS.len()];
            self.requests.retain(|_, state| match state {
                Request::Waiting(lines) => {
                    for line in lines.iter() {
                        note_band(&mut dropped, line.severity());
                    }
                    false
                }
                _ => true,
            });
            for (band, n) in dropped.iter().enumerate() {
                self.discarded[band] += n;
            }
            self.held = 0;
        }
        let requests = &self.requests;
        self.order.retain(|trace| requests.contains_key(trace));
    }

    /// Count what an evicted request was still holding.
    pub(super) fn discard(&mut self, state: Request) {
        let Request::Waiting(lines) = state else {
            return;
        };
        self.held -= lines.len();
        for line in &lines {
            note_band(&mut self.discarded, line.severity());
        }
    }

    /// Hand over the discarded tally and start a fresh one.
    pub(super) fn take_discarded(&mut self) -> [u64; logpress_config::SEVERITY_BANDS.len()] {
        std::mem::take(&mut self.discarded)
    }
}

/// Count one line in its severity band. A severity outside OTLP's range has no
/// band, and no line with one ever reaches the hold: the minimum severity keeps
/// it.
pub(super) fn note_band(bands: &mut [u64; logpress_config::SEVERITY_BANDS.len()], severity: i32) {
    if let Some(band) = logpress_config::severity_band(severity) {
        bands[band] += 1;
    }
}
