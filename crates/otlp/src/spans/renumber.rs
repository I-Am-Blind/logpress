//! The trace-scoped table that replaces an arriving span id with a number.

use super::*;

/// Bounds on `Renumber`, from `[ingest]`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Settings {
    /// Traces numbered at once.
    pub traces: usize,
    /// How long a trace may go on arriving and still be numbered consistently.
    pub ttl: Duration,
    /// Store the arriving span ids as well as the numbers replacing them.
    pub keep_original_ids: bool,
}

impl Default for Settings {
    fn default() -> Self {
        let d = logpress_config::Ingest::default();
        Settings {
            traces: d.span_id_traces,
            ttl: Duration::from_secs(d.span_id_ttl_secs),
            keep_original_ids: d.span_ids_original,
        }
    }
}

/// A trace with more ids than this stops being numbered.
///
/// A backstop: without it one runaway trace could take the whole table's
/// memory and evict every other trace.
const MAX_IDS_PER_TRACE: usize = 4096;

/// False-positive rate the evicted-trace filter is sized for.
///
/// A false positive makes a span keep its real id instead of a number: bytes,
/// never wrongness.
const EVICTED_FP: f64 = 0.01;

/// Ceiling on each filter, so a very large `span_id_traces` cannot ask for an
/// absurd allocation.
const EVICTED_MAX_BITS: u32 = 1 << 23;

/// One trace's numbering.
pub(super) struct Trace {
    pub(super) ids: HashMap<[u8; 8], u32>,
    pub(super) next: u32,
}

/// Arriving span ids, replaced by a dense counter within each trace.
///
/// A span id is unique within its trace; the identity actually wanted is
/// `(trace id, index)`.
///
/// The table is bounded by traces, total ids, and age. An evicted trace id is
/// remembered in a pair of blooms rotated every `ttl`; a span whose trace is
/// in them keeps its real id instead of being renumbered from zero, so no
/// two spans ever get the same number.
///
/// Unsafe across a restart: the table starts empty, so a trace still arriving
/// is renumbered from zero on top of numbers already on disk, bounded by the
/// traces in flight at that moment.
pub(super) struct Renumber {
    pub(super) live: HashMap<[u8; 16], Trace>,
    /// Live traces in first-seen order. A stale entry is skipped when found.
    pub(super) order: VecDeque<(u64, [u8; 16])>,
    pub(super) ids: usize,
    /// Trace ids evicted in this rotation window, and in the one before it.
    pub(super) evicted: [Bloom; 2],
    /// The eviction clock, in Unix nanoseconds: the newest event time seen,
    /// not `Instant::now()`. Makes eviction a function of the data, not of
    /// how fast the run executes, so a replay reproduces what the original
    /// run stored.
    ///
    /// `span_id_ttl_secs` is in this clock's time. The capacity bound in
    /// [`Self::sweep`] caps memory regardless, so a wrong producer clock can
    /// shift eviction timing but not blow the table.
    pub(super) clock: u64,
    /// `None` until the first event sets the clock, so the first sweep cannot
    /// mistake a Unix timestamp for an enormous elapsed time and rotate on it.
    pub(super) rotated_at: Option<u64>,
    pub(super) settings: Settings,
    pub(super) renumbered: u64,
    pub(super) fallbacks: u64,
    pub(super) lines_renumbered: u64,
    pub(super) line_fallbacks: u64,
}

impl Renumber {
    pub(crate) fn new(settings: Settings) -> Self {
        Renumber {
            live: HashMap::new(),
            order: VecDeque::new(),
            ids: 0,
            evicted: filters(settings.traces),
            clock: 0,
            rotated_at: None,
            settings,
            renumbered: 0,
            fallbacks: 0,
            lines_renumbered: 0,
            line_fallbacks: 0,
        }
    }

    /// Apply configured bounds. Called once at startup, before any traffic, so
    /// rebuilding the filters here cannot lose an eviction.
    fn apply(&mut self, settings: Settings) {
        self.evicted = filters(settings.traces);
        self.settings = settings;
    }

    /// This id's number within this trace, or `None` when the trace can no
    /// longer be numbered and the caller must keep the real id.
    ///
    /// A number is handed out on first sight of any id, span or parent
    /// reference. It is an alias, not an ordering, so a parent named before
    /// the span that carries it is fine.
    pub(super) fn index(&mut self, now: u64, trace: [u8; 16], id: [u8; 8]) -> Option<u32> {
        if let Some(t) = self.live.get_mut(&trace) {
            if let Some(&n) = t.ids.get(&id) {
                return Some(n);
            }
            if t.ids.len() >= MAX_IDS_PER_TRACE {
                return None;
            }
            let n = t.next;
            t.next += 1;
            t.ids.insert(id, n);
            self.ids += 1;
            return Some(n);
        }
        if self.evicted.iter().any(|f| f.contains(&trace)) {
            return None;
        }
        let mut ids = HashMap::new();
        ids.insert(id, 0u32);
        self.live.insert(trace, Trace { ids, next: 1 });
        self.order.push_back((now, trace));
        self.ids += 1;
        // Safe to run here: eviction takes from the front and this was just
        // pushed to the back, so it cannot drop what it created.
        self.sweep(now);
        Some(0)
    }

    /// Advance the eviction clock to the newest event time seen, and return it.
    ///
    /// A high-water mark: a late batch must not wind the clock back and
    /// resurrect traces this one already aged out.
    pub(super) fn advance(&mut self, newest: u64) -> u64 {
        self.clock = self.clock.max(newest);
        self.clock
    }

    /// Bring the table back inside its bounds, and age the filter.
    pub(super) fn sweep(&mut self, now: u64) {
        let ttl = self.settings.ttl.as_nanos().min(u64::MAX as u128) as u64;
        let rotated_at = *self.rotated_at.get_or_insert(now);
        // `saturating_sub`, not a plain subtraction: a batched event earlier
        // than the newest seen must read as no time passed, not wrap huge.
        if now.saturating_sub(rotated_at) >= ttl {
            self.evicted.swap(0, 1);
            self.evicted[0] =
                Bloom::with_capacity_max(self.settings.traces.max(1), EVICTED_FP, EVICTED_MAX_BITS);
            self.rotated_at = Some(now);
        }
        while let Some(&(at, key)) = self.order.front() {
            let over = self.live.len() > self.settings.traces
                || self.ids
                    > self
                        .settings
                        .traces
                        .saturating_mul(logpress_config::IDS_PER_TRACE_BUDGET);
            if !over && now.saturating_sub(at) < ttl {
                break;
            }
            self.order.pop_front();
            if let Some(t) = self.live.remove(&key) {
                self.ids = self.ids.saturating_sub(t.ids.len());
                self.evicted[0].insert(&key);
            }
        }
    }

    /// What renumbering has done so far.
    ///
    /// A fallback costs bytes, not correctness, so nothing fails; these
    /// counters are the only symptom.
    #[allow(dead_code)]
    pub(super) fn counters(&self) -> Counters {
        Counters {
            renumbered: self.renumbered,
            fallbacks: self.fallbacks,
            lines_renumbered: self.lines_renumbered,
            line_fallbacks: self.line_fallbacks,
            live_traces: self.live.len() as u64,
            live_ids: self.ids as u64,
        }
    }
}

/// A fresh pair of filters, sized for one table's worth of evictions per window.
pub(super) fn filters(traces: usize) -> [Bloom; 2] {
    let one = Bloom::with_capacity_max(traces.max(1), EVICTED_FP, EVICTED_MAX_BITS);
    [one.clone(), one]
}

/// What renumbering has done so far.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counters {
    /// Spans whose id became a number.
    pub renumbered: u64,
    /// Spans that kept their real id because their trace fell out of the
    /// table. A rising figure means `ingest.span_id_traces` is too small.
    pub fallbacks: u64,
    /// Log lines whose span id became a number.
    pub lines_renumbered: u64,
    /// Log lines that kept the span id they name, on the same terms as
    /// [`Counters::fallbacks`]. Counted apart because a line's trace can fall
    /// out of the table without any span of it doing so.
    pub line_fallbacks: u64,
    pub live_traces: u64,
    pub live_ids: u64,
}

/// The process's renumbering table.
///
/// One table, not one per listener: HTTP and gRPC can both carry spans of the
/// same trace, and two tables would number them independently.
static TABLE: OnceLock<Mutex<Renumber>> = OnceLock::new();

/// Fallbacks already reported, so the log warns at the first one and at each
/// order of magnitude after, not once per span.
pub(super) static REPORTED: AtomicU64 = AtomicU64::new(0);

pub(super) fn table() -> &'static Mutex<Renumber> {
    TABLE.get_or_init(|| Mutex::new(Renumber::new(Settings::default())))
}

/// Apply the configured bounds. Called once, before any listener is serving.
pub fn configure(ingest: &logpress_config::Ingest) {
    lock().apply(Settings {
        traces: ingest.span_id_traces,
        ttl: Duration::from_secs(ingest.span_id_ttl_secs),
        keep_original_ids: ingest.span_ids_original,
    });
}

/// A poisoned table is recovered, not propagated. Nothing inside the critical
/// section can panic, so a poison flag means a panic elsewhere in the same
/// thread; refusing every export over it would turn one bug into an outage.
pub(super) fn lock() -> std::sync::MutexGuard<'static, Renumber> {
    table().lock().unwrap_or_else(|e| e.into_inner())
}
