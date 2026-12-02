//! `[ingest]`, `[capture]` and `[mining]`: the write path, from the socket
//! to the block.
//!
//! The three run over the same line in order: `[ingest]` bounds what the
//! path may hold and how often it becomes durable, `[capture]` decides
//! whether the line is kept at all, and `[mining]` decides what shape it is.
//!
//! Field order inside each struct is observable: `tests/config_example.rs`
//! reads a section's keys from serde's "expected one of" list, so fields are
//! not reordered for tidiness.

use serde::Deserialize;

use logpress_codec::drain::DrainConfig;

use super::{resolve_threads, Severity};

/// Bytes a connection holds whatever it is doing.
///
/// The read buffer the listener allocates once per connection, for its whole
/// life. In-flight frames are bounded separately, by
/// [`Ingest::max_queued_bytes`].
pub const INGEST_CONN_FIXED_BYTES: usize = 64 * 1024;

/// Ingest connections held open at once, by default.
///
/// Derived, not a round number: [`Ingest::max_queued_bytes`] (64 MiB by
/// default) divided by [`INGEST_CONN_FIXED_BYTES`] gives 1,024, so the
/// buffers a listener holds cannot outweigh the queue they feed.
///
/// A default, not a formula: lower it alongside `max_queued_bytes` on a
/// small host, raise it for many quiet clients with memory to spare.
pub const INGEST_MAX_CONNECTIONS: usize = (64 << 20) / INGEST_CONN_FIXED_BYTES;

/// `[ingest]`: how much of the machine a seal may use, how often the data
/// becomes durable, and when a long string earns a global-dictionary entry.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Ingest {
    /// Threads used to compress a block's columns when it is sealed. 0 means
    /// one per available core, which is the default; the columns are chosen
    /// sequentially and then compressed independently.
    ///
    /// Separate from `[query] threads`, which the read path takes from the
    /// write path; sharing one setting would let tuning the reader retune
    /// the writer.
    pub threads: usize,
    /// How often the writer is told to fsync and send ACKs. This is the
    /// group-commit interval: it is the floor on end-to-end ACK latency and,
    /// inversely, the size of the batch each fsync amortises.
    pub fsync_interval_ms: u64,
    /// Connections the ingest listener holds open at once. Further ones are
    /// accepted and closed immediately instead of left waiting.
    ///
    /// Distinct from `max_queued_bytes`, which bounds in-flight frames: this
    /// bounds the connections themselves, each costing memory before
    /// sending anything.
    ///
    /// See [`INGEST_MAX_CONNECTIONS`] for the default's derivation.
    pub max_connections: usize,
    /// Values shorter than this are never promoted to the global dictionary:
    /// short ones are cheap inline.
    pub promote_min_len: usize,
    /// Bound on each sighting set, so a stream of unique values cannot grow
    /// them without limit.
    pub promote_max_seen: usize,
    /// Bytes of un-applied frames that may be queued for the writer thread
    /// before the connections feeding it are made to wait.
    ///
    /// The only backpressure the agent has: past this, the reader stops
    /// reading and the socket buffer fills, pushing pressure back to the
    /// client.
    ///
    /// Bytes, not messages: frames run up to `MAX_FRAME_LEN` (16 MiB), so a
    /// message count is not a memory bound.
    pub max_queued_bytes: usize,
    /// Use a producer's own `{OriginalFormat}` message template, when it
    /// sends one, instead of mining the body. On by default.
    /// Env: `LOGPRESS_OTLP_TEMPLATES`.
    ///
    /// An escape hatch for when a producer's template convention disagrees
    /// with `otlp::detect_template`, and a way to measure what mining is
    /// worth on an identical payload by turning it off.
    pub otlp_templates: bool,
    /// Traces whose span ids are being renumbered at once.
    /// Env: `LOGPRESS_SPAN_ID_TRACES`.
    ///
    /// Each arriving span id is replaced by a dense per-trace counter (0, 1,
    /// 2, ...), since a random span id does not compress. Costs about 13 MB
    /// at the default, capped near 50 MB by a backstop on total ids.
    ///
    /// Raise it on a collector taking more than
    /// `span_id_traces / span_id_ttl_secs` new traces a second; too small
    /// means a trace falls out and keeps its real ids, not wrong data.
    pub span_id_traces: usize,
    /// How long a trace may go on arriving and still be numbered
    /// consistently. Past it, numbering is dropped and later spans keep
    /// their real ids. Default 30s. Env: `LOGPRESS_SPAN_ID_TTL_SECS`.
    ///
    /// Covers an OpenTelemetry batch processor's five-second default flush
    /// several times over, including a second service exporting the same
    /// trace.
    pub span_id_ttl_secs: u64,
    /// Also store the span ids that arrived, alongside the numbers that
    /// replaced them. Off by default. Env: `LOGPRESS_SPAN_IDS_ORIGINAL`.
    ///
    /// Needed only to find a span by an id minted elsewhere, such as one
    /// printed into an application's own log text. Everything else (the
    /// waterfall, parent links, grouping, fingerprinting, OTLP export) works
    /// off the trace id and the renumbered id alone.
    ///
    /// Off by default because storing the original id costs more per span
    /// than everything else about a span combined.
    pub span_ids_original: bool,
}

impl Default for Ingest {
    fn default() -> Self {
        Ingest {
            threads: 0,
            fsync_interval_ms: 100,
            max_connections: INGEST_MAX_CONNECTIONS,
            promote_min_len: 12,
            promote_max_seen: 4_000_000,
            // 64 MiB: room for a burst, and large enough that a maximum-size
            // frame can always be admitted (a smaller bound would deadlock).
            max_queued_bytes: 64 << 20,
            otlp_templates: true,
            span_id_traces: 65_536,
            span_id_ttl_secs: 30,
            span_ids_original: false,
        }
    }
}

impl Ingest {
    /// Threads to actually spawn for a seal, resolving 0 to the machine's
    /// parallelism.
    pub fn effective_threads(&self) -> usize {
        resolve_threads(self.threads)
    }
}

/// `[capture]`: which lines are kept, and which are dropped at ingest.
///
/// The only section that deletes data, and the reason it is off by default:
/// a dropped line is never written to the write-ahead log and never reaches
/// a block, and nothing brings it back later.
///
/// See `docs/CONFIGURATION.md` for what it saves and costs before turning
/// this on.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Capture {
    /// Drop lines below this severity. Unset by default, which keeps every
    /// line. Env: `LOGPRESS_CAPTURE_MIN_SEVERITY`.
    ///
    /// A line whose severity is outside OTLP's 1..=24 is never dropped: an
    /// unset severity does not mean unimportant. Those lines are counted,
    /// so the case is visible.
    pub min_severity: Option<Severity>,
    /// Keep the first line of each message shape whatever its severity, so
    /// the template registry still lists shapes that only ever log below
    /// the minimum. Off by default.
    /// Env: `LOGPRESS_CAPTURE_KEEP_NEW_TEMPLATES`.
    ///
    /// A floor under [`Capture::min_severity`], not a filter of its own. Not
    /// free: a line's shape is only known after the regex mask has run, the
    /// expensive half of ingest.
    pub keep_new_templates: bool,
    /// When a line at or above this severity survives the minimum and
    /// carries a trace id, keep the other lines of the same trace as well.
    /// Unset by default, which keeps nothing extra.
    /// Env: `LOGPRESS_CAPTURE_TRACE_CONTEXT`.
    ///
    /// The opposite of a saving: it puts back lines `min_severity` would
    /// have deleted, so an incident shows what led up to it, not just the
    /// failing moment.
    ///
    /// Must be at or above `min_severity`; setting it without one is a
    /// startup error, since the trigger line would never survive to fire it.
    pub trace_context: Option<Severity>,
    /// Requests that get their context back, per error message shape, per
    /// block. Env: `LOGPRESS_CAPTURE_TRACE_CONTEXT_REQUESTS`.
    ///
    /// Caps restoration during a storm, when every request is failing and
    /// restoring all of them would undo the filter. Per shape, not global,
    /// so one new error cannot be starved by the rest.
    pub trace_context_requests: u32,
    /// Lines held at once while their requests are still undecided.
    /// Env: `LOGPRESS_CAPTURE_TRACE_CONTEXT_HOLD_LINES`.
    ///
    /// Also the reach backwards in time: a line can only be put back if it
    /// is still held when its request fails. Raise it for slow requests or
    /// a high line rate; roughly 200 bytes a line on the writer thread.
    pub trace_context_hold_lines: usize,
}

impl Default for Capture {
    fn default() -> Self {
        Capture {
            min_severity: None,
            keep_new_templates: false,
            trace_context: None,
            // Measured, not guessed: low enough to bound a storm, high
            // enough that a healthy service recovers nearly all its failures.
            trace_context_requests: 64,
            // ~13 MB at the default: about a second of a busy service, well
            // past one request's lifetime.
            trace_context_hold_lines: 65_536,
        }
    }
}

/// `[mining]`: the Drain parse tree. Defaults are the paper's.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Mining {
    /// Total tree depth including root and leaf. Must be at least 3.
    pub depth: usize,
    /// Minimum similarity for a line to join an existing cluster.
    pub sim_threshold: f64,
    /// Maximum distinct children per internal node before new tokens are
    /// funnelled into that node's wildcard child.
    pub max_children: usize,
    /// A template with fewer stable tokens than this is not a template at all;
    /// its cluster becomes an overflow sink.
    pub min_stable_tokens: usize,
    /// Lines with more tokens than this skip the tree entirely.
    pub max_tokens: usize,
    /// How many lines a message shape must recur before it becomes a
    /// template. Default 2: a cluster matching one line only would fill the
    /// table with rows nothing cites again. 1 is the paper's behaviour.
    ///
    /// A burst of identical lines collapses into REPEAT bits before the
    /// miner sees it, so a repeat advances its shape's count while the
    /// shape is still waiting; a row stored raw before its shape recurred
    /// is rewritten once it does.
    ///
    /// Interacts with `sim_threshold`: above roughly 0.9, a masked position
    /// scores as a non-match, so a short line whose tokens mostly mask stops
    /// matching even itself, and nothing is mined at all.
    pub min_matches: u64,
}

impl Default for Mining {
    fn default() -> Self {
        let d = DrainConfig::default();
        Mining {
            depth: d.depth,
            sim_threshold: d.sim_threshold,
            max_children: d.max_children,
            min_stable_tokens: d.min_stable_tokens,
            max_tokens: d.max_tokens,
            min_matches: d.min_matches,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::profiles::PROFILES;
    use super::*;
    use crate::Config;

    /// The claim the whole section rests on. A setting that deletes data must
    /// not arrive by accident, so an empty file, every shipped profile, and
    /// every other section leave it off.
    #[test]
    fn capture_is_off_unless_it_is_asked_for() {
        assert_eq!(Config::parse("", None).unwrap().capture, Capture::default());
        assert!(Config::default().capture.min_severity.is_none());
        assert!(!Config::default().capture.keep_new_templates);
        for (name, ..) in PROFILES {
            let c = Config::parse(&format!("[profile]\nname = \"{name}\"\n"), None).unwrap();
            assert!(
                c.capture.min_severity.is_none(),
                "profile {name} must not turn capture on"
            );
        }
    }

    /// The cap is a division of two numbers this file already states; it
    /// must stay equal to that division, not the literal 1,024.
    #[test]
    fn the_connection_cap_is_the_budget_divided_by_what_a_connection_holds() {
        assert_eq!(INGEST_MAX_CONNECTIONS * INGEST_CONN_FIXED_BYTES, 64 << 20);
        assert_eq!(
            INGEST_MAX_CONNECTIONS,
            Ingest::default().max_queued_bytes / INGEST_CONN_FIXED_BYTES,
            "the default cap and the default queue have stopped agreeing"
        );
    }
}
