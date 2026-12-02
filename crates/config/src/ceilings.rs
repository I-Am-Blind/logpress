//! The upper bounds: what one setting may ask this machine for.
//!
//! Separate from `validate.rs`: that checks what a setting means, this
//! checks arithmetic, a count times a per-unit cost against a share of the
//! host. [`Config::check_ceilings`] multiplies the per-unit costs below
//! against each setting.

use anyhow::{bail, Result};

use super::Config;

// Per-unit costs the ceilings below are built from, each cited where it
// came from: an undocumented derivation is a number nobody can safely change.

/// The most permits a `tokio::sync::Semaphore` will hold.
///
/// Restated instead of read from tokio, so configuration does not depend on
/// an async runtime to check a number. A compile-time assertion elsewhere
/// keeps this equal to `Semaphore::MAX_PERMITS`, so it cannot drift silently.
pub const MAX_SEMAPHORE_PERMITS: usize = usize::MAX >> 3;

/// Bytes an event costs resident inside an open block.
///
/// From `docs/CONFIGURATION.md`'s measurement; used for a compaction pass's
/// materialized events too, for the same reason.
const BYTES_PER_EVENT: u64 = 200;

/// Bytes a query connection may hold: the request head and the body behind it.
///
/// The sum of the two constants that bound it, not a copy of their sum: both
/// halves are reachable from here, so this cannot drift from what a
/// connection is actually allowed to hold.
const QUERY_CONN_BYTES: u64 =
    logpress_wire::http1::MAX_HEAD as u64 + super::query::QUERY_MAX_BODY as u64;

/// Bytes one promotion sighting costs.
///
/// Twice "roughly 8 bytes per entry", the two sighting sets measured in
/// `docs/CONFIGURATION.md`.
const PROMOTE_BYTES_PER_ENTRY: u64 = 16;

/// Ids held across all traces, as a multiple of the trace bound.
///
/// The trace count is the knob an operator reasons about; memory is really a
/// function of ids. A corpus that exceeds 32 spans per trace falls back
/// instead of growing without limit.
pub const IDS_PER_TRACE_BUDGET: usize = 32;

/// Bytes one trace costs in the span renumbering table, at its ceiling.
///
/// The table bounds each trace at [`IDS_PER_TRACE_BUDGET`] ids and
/// `Ingest::span_id_traces` documents "sixteen bytes or so per id", so a trace
/// tops out at that product. The number of *traces* is what nothing else
/// bounds.
const SPAN_TABLE_BYTES_PER_TRACE: u64 = IDS_PER_TRACE_BUDGET as u64 * BYTES_PER_SPAN_ID;

/// Bytes a span id costs in the renumbering table, from the field's own
/// documentation.
const BYTES_PER_SPAN_ID: u64 = 16;

/// Bytes a line costs while `capture.trace_context` is holding it.
///
/// "The cost is roughly 200 bytes a line on the writer thread", from
/// `Capture::trace_context_hold_lines`. A different measurement from
/// [`BYTES_PER_EVENT`] that lands on the same figure; they are two numbers
/// about two things and must not be folded into one.
const HELD_LINE_BYTES: u64 = 200;

/// Memory assumed when the machine will not say what it has.
///
/// 4 GiB, the smallest host anyone would deploy this on. The fallback matters
/// less than it looks: at 4 GiB the budget below still admits
/// `block_events = 5,368,709`, twenty times the default, so even the assumed
/// figure only refuses configurations that are absurd on any machine.
const ASSUMED_MEMORY_BYTES: u64 = 4 << 30;

/// The share of the machine one setting may ask for.
///
/// A quarter. The agent is one process on a host that has other work; SQLite
/// wants page cache it does not allocate itself; and every setting bounded
/// here is one allocation among several the agent makes. A single knob asking
/// for more than a quarter of the machine is a mistake even where it fits.
const MEMORY_BUDGET_DIVISOR: u64 = 4;

/// The most any one setting may ask this host for.
fn memory_budget() -> u64 {
    machine_memory() / MEMORY_BUDGET_DIVISOR
}

#[cfg(not(test))]
fn machine_memory() -> u64 {
    logpress_util::limits::physical_memory_bytes().unwrap_or(ASSUMED_MEMORY_BYTES)
}

/// Tests judge every ceiling on the smallest supported host, whatever machine runs them.
#[cfg(test)]
fn machine_memory() -> u64 {
    ASSUMED_MEMORY_BYTES
}

/// Refuse `key` when what it asks for is past what this host can give one
/// setting.
///
/// The error shows the arithmetic: the value, what it costs, what the
/// machine has, and the largest value that would fit. A bare "too large"
/// tells the reader nothing about which way to move.
fn fits(budget: u64, key: &str, wanted: u64, what: &str, value: u64) -> Result<()> {
    if wanted <= budget {
        return Ok(());
    }
    let per_unit = (wanted / value.max(1)).max(1);
    bail!(
        "{key} = {} asks for {} of {}, and no single setting may ask for more than \
         {} — a quarter of this machine's {} of memory. The largest value that fits \
         here is {}.",
        logpress_util::fmt::commas(value),
        size(wanted),
        what,
        size(budget),
        size(budget * MEMORY_BUDGET_DIVISOR),
        logpress_util::fmt::commas(budget / per_unit)
    );
}

/// A byte count at the scale a person reads it at.
///
/// "19 GiB" and not "19073 MiB". These numbers exist to be compared against
/// what someone knows about their machine, and nobody knows their machine in
/// megabytes past about a thousand of them.
fn size(bytes: u64) -> String {
    let mib = logpress_util::fmt::as_mib(bytes);
    if mib >= 1024.0 {
        format!("{:.1} GiB", mib / 1024.0)
    } else {
        format!("{} MiB", mib.round())
    }
}

impl Config {
    /// The upper bounds a plain `== 0` or floor check cannot express: a
    /// count times a per-event cost that can still exceed what the host
    /// has.
    ///
    /// Each setting is checked on its own against a share of the machine,
    /// not summed with the others, since they are not all resident at the
    /// same moment.
    pub(super) fn check_ceilings(&self) -> Result<()> {
        let budget = memory_budget();

        // An open block holds every event it has taken, unencoded, plus its
        // dictionaries; see BYTES_PER_EVENT.
        fits(
            budget,
            "storage.block_events",
            self.storage.block_events as u64 * BYTES_PER_EVENT,
            "one open block",
            self.storage.block_events as u64,
        )?;

        // A compaction pass decodes candidate blocks into memory, costing
        // the same per event as an open block; the bound tracks block_events.
        let per_candidate = self.compaction.threshold(self.storage.block_events) * BYTES_PER_EVENT;
        fits(
            budget,
            "compaction.max_blocks_per_pass",
            self.compaction.max_blocks_per_pass as u64 * per_candidate,
            "one compaction pass",
            self.compaction.max_blocks_per_pass as u64,
        )?;

        // Already bytes of real queued data, with nothing to derive: just a
        // ceiling to apply.
        fits(
            budget,
            "ingest.max_queued_bytes",
            self.ingest.max_queued_bytes as u64,
            "the ingest queue",
            self.ingest.max_queued_bytes as u64,
        )?;
        fits(
            budget,
            "forward.max_queued_bytes",
            self.forward.max_queued_bytes as u64,
            "the forwarding queue",
            self.forward.max_queued_bytes as u64,
        )?;

        // A connection's fixed cost, from the listener that allocates it.
        fits(
            budget,
            "ingest.max_connections",
            self.ingest.max_connections as u64 * super::ingest::INGEST_CONN_FIXED_BYTES as u64,
            "the ingest listener's read buffers",
            self.ingest.max_connections as u64,
        )?;
        fits(
            budget,
            "query.max_connections",
            self.query.max_connections as u64 * QUERY_CONN_BYTES,
            "the query API's request buffers",
            self.query.max_connections as u64,
        )?;

        // See PROMOTE_BYTES_PER_ENTRY: two sighting sets at roughly 8 bytes each.
        fits(
            budget,
            "ingest.promote_max_seen",
            self.ingest.promote_max_seen as u64 * PROMOTE_BYTES_PER_ENTRY,
            "the promotion sighting sets",
            self.ingest.promote_max_seen as u64,
        )?;

        // Bounded per trace, but not the number of traces: memory is
        // `span_id_traces` times the per-trace ceiling (see SPAN_TABLE_BYTES_PER_TRACE).
        fits(
            budget,
            "ingest.span_id_traces",
            self.ingest.span_id_traces as u64 * SPAN_TABLE_BYTES_PER_TRACE,
            "the span renumbering table",
            self.ingest.span_id_traces as u64,
        )?;

        // See HELD_LINE_BYTES: a different measurement from BYTES_PER_EVENT
        // that happens to land on the same figure.
        fits(
            budget,
            "capture.trace_context_hold_lines",
            self.capture.trace_context_hold_lines as u64 * HELD_LINE_BYTES,
            "the held-line buffer",
            self.capture.trace_context_hold_lines as u64,
        )?;

        // No memory ceiling here: nothing measures what a running query's
        // decode buffers actually cost. Instead, a hard limit that is fatal:
        // `Semaphore::new` panics above `MAX_PERMITS`, and a TOML i64 can
        // reach past it before anything is logged.
        if self.query.max_concurrent > MAX_SEMAPHORE_PERMITS {
            bail!(
                "query.max_concurrent is {} and the most a semaphore can hold is {}; \
                 above that the agent panics on startup rather than refusing. Note that \
                 a useful value is nowhere near either: a query saturates \
                 query.threads cores while it runs.",
                self.query.max_concurrent,
                MAX_SEMAPHORE_PERMITS
            );
        }

        // The one disk ceiling here: the result cache lives in the data
        // directory but is not stored data, so `retention.max_disk_bytes`
        // does not bound it. A cache limit above the disk limit lets
        // retention delete real days to make room for cached answers.
        if let Some(disk) = self.retention.max_disk_bytes {
            if self.query.result_cache && self.query.result_cache_max_bytes > disk {
                bail!(
                    "query.result_cache_max_bytes is {} and retention.max_disk_bytes is \
                     {}, so the cache alone may fill the volume retention exists to \
                     bound -- and retention would then delete stored days to make room \
                     for cached answers. The cache is not stored data and is not counted \
                     against the disk limit; `logpress stats` reports them apart. Lower \
                     the cache, raise the disk limit, or set query.result_cache = false.",
                    logpress_util::fmt::commas(self.query.result_cache_max_bytes),
                    logpress_util::fmt::commas(disk)
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Ingest;

    /// `block_events = 100000000` passes every other check and OOMs on the
    /// first seal; the refusal must say enough to pick a value, not just
    /// guess again.
    #[test]
    fn a_block_size_that_would_oom_on_the_first_seal_is_refused_with_the_arithmetic() {
        let e = format!(
            "{:#}",
            Config::parse("[storage]\nblock_events = 100000000\n", None).unwrap_err()
        );
        assert!(e.contains("storage.block_events"), "{e}");
        // What it asks for, what the machine has, and what would fit. Without
        // the last of those the reader is still guessing.
        assert!(
            e.contains("100,000,000"),
            "the value is not quoted back: {e}"
        );
        assert!(e.contains("GiB of one open block"), "{e}");
        assert!(
            e.contains("The largest value that fits here is"),
            "the error must name a value that works: {e}"
        );
    }

    /// Every bounded setting must accept its own default on the machine
    /// running this test, and refuse a thousand times it.
    ///
    /// The first half is the one that matters: a ceiling that refuses the
    /// shipped default is a ceiling that breaks every install, and it is the
    /// mistake this whole approach invites.
    #[test]
    fn every_ceiling_admits_its_default_and_refuses_a_thousand_times_it() {
        let d = Config::default();
        let cases: Vec<(&str, &str, u64)> = vec![
            ("storage", "block_events", d.storage.block_events as u64),
            (
                "compaction",
                "max_blocks_per_pass",
                d.compaction.max_blocks_per_pass as u64,
            ),
            (
                "ingest",
                "max_queued_bytes",
                d.ingest.max_queued_bytes as u64,
            ),
            (
                "forward",
                "max_queued_bytes",
                d.forward.max_queued_bytes as u64,
            ),
            ("ingest", "max_connections", d.ingest.max_connections as u64),
            ("query", "max_connections", d.query.max_connections as u64),
            (
                "ingest",
                "promote_max_seen",
                d.ingest.promote_max_seen as u64,
            ),
            ("ingest", "span_id_traces", d.ingest.span_id_traces as u64),
        ];
        for (section, key, default) in cases {
            let at_default = format!("[{section}]\n{key} = {default}\n");
            Config::parse(&at_default, None)
                .unwrap_or_else(|e| panic!("{section}.{key} refuses its own default: {e:#}"));

            let absurd = format!("[{section}]\n{key} = {}\n", default * 1000);
            let e = format!(
                "{:#}",
                Config::parse(&absurd, None)
                    .err()
                    .unwrap_or_else(|| panic!("{section}.{key} accepted 1000x its default"))
            );
            assert!(
                e.contains(&format!("{section}.{key}")),
                "{section}.{key}: {e}"
            );
        }
    }

    /// `capture.trace_context_hold_lines` needs the rest of the section set
    /// before it is reachable, so it is checked apart from the loop above.
    #[test]
    fn the_held_line_buffer_has_a_ceiling_too() {
        let on = "[capture]\nmin_severity = \"warn\"\ntrace_context = \"error\"\n";
        Config::parse(&format!("{on}trace_context_hold_lines = 65536\n"), None)
            .expect("the default must be accepted");
        let e = format!(
            "{:#}",
            Config::parse(&format!("{on}trace_context_hold_lines = 500000000\n"), None)
                .unwrap_err()
        );
        assert!(e.contains("capture.trace_context_hold_lines"), "{e}");
    }

    /// A semaphore built from this panics above `MAX_PERMITS`, and a TOML
    /// integer reaches past it. A panic before the first log line is a worse
    /// failure than any refusal.
    #[test]
    fn a_concurrency_that_would_panic_the_semaphore_is_refused_instead() {
        let toml = format!("[query]\nmax_concurrent = {}\n", i64::MAX);
        let e = format!("{:#}", Config::parse(&toml, None).unwrap_err());
        assert!(e.contains("query.max_concurrent"), "{e}");
        // The boundary itself is legal, absurd though it is: the check is
        // about what panics, not about what is sensible.
        let ok = format!("[query]\nmax_concurrent = {}\n", MAX_SEMAPHORE_PERMITS);
        Config::parse(&ok, None).expect("MAX_PERMITS itself must be accepted");
    }

    /// The cache is not stored data, so `retention.max_disk_bytes` does not
    /// bound it: a cache limit above the disk limit lets it fill the volume
    /// retention exists to protect.
    #[test]
    fn a_cache_larger_than_the_disk_limit_is_a_dead_combination() {
        let toml = "[retention]\nmax_disk_bytes = 104857600\n\
                    [query]\nresult_cache_max_bytes = 268435456\n";
        let e = format!("{:#}", Config::parse(toml, None).unwrap_err());
        assert!(e.contains("result_cache_max_bytes"), "{e}");
        assert!(e.contains("max_disk_bytes"), "{e}");
        // Turning the cache off resolves it, and so does lowering it.
        Config::parse(&format!("{toml}result_cache = false\n"), None)
            .expect("a cache that is off cannot fill anything");
        let smaller = "[retention]\nmax_disk_bytes = 104857600\n\
                       [query]\nresult_cache_max_bytes = 10485760\n";
        Config::parse(smaller, None).expect("a cache under the disk limit is fine");
    }

    /// `QUERY_CONN_BYTES` and `QUERY_MAX_CONNECTIONS` are derived from the same
    /// two constants, so they cannot disagree about what a connection costs.
    /// What they spell separately is the 64 MiB budget, and this holds those
    /// two literals together.
    #[test]
    fn the_query_connection_cost_matches_the_cap_derived_from_it() {
        assert_eq!(
            (64 << 20) / QUERY_CONN_BYTES as usize,
            super::super::query::QUERY_MAX_CONNECTIONS,
            "the connection cost and the connection cap disagree about the budget"
        );
    }

    /// The span table's per-trace cost is derived from a constant in the
    /// module that enforces it, not from a copy.
    #[test]
    fn the_span_table_cost_follows_the_bound_that_enforces_it() {
        assert_eq!(
            SPAN_TABLE_BYTES_PER_TRACE,
            IDS_PER_TRACE_BUDGET as u64 * BYTES_PER_SPAN_ID
        );
        // The default's total, which docs/CONFIGURATION.md puts near 50 MB.
        let total = Ingest::default().span_id_traces as u64 * SPAN_TABLE_BYTES_PER_TRACE;
        assert!((30 << 20..=64 << 20).contains(&total), "{total}");
    }

    /// Below the largest frame, a maximum-size frame waits for permits that
    /// can never all be free at once: a deadlock, not backpressure.
    #[test]
    fn a_queue_budget_too_small_for_one_frame_is_rejected() {
        let e = Config::parse("[ingest]\nmax_queued_bytes = 1024\n", None).unwrap_err();
        assert!(format!("{e:#}").contains("max_queued_bytes"), "{e:#}");
        // Exactly one frame is the boundary, and must be accepted.
        let ok = format!(
            "[ingest]\nmax_queued_bytes = {}\n",
            logpress_wire::proto::MAX_FRAME_LEN
        );
        Config::parse(&ok, None).expect("a budget of exactly one frame must be allowed");
    }

    /// A message count is not a memory bound, and this is the arithmetic that
    /// shows it.
    #[test]
    fn the_default_budget_is_a_memory_bound_not_a_message_count() {
        let c = Config::default();
        assert_eq!(c.ingest.max_queued_bytes, 64 << 20);
        assert!(
            c.ingest.max_queued_bytes >= logpress_wire::proto::MAX_FRAME_LEN,
            "must admit one largest frame"
        );
    }
}
