//! The writer: the single owner of all mutable ingest state.
//!
//! Template ids, attribute key ids and the open block are global and must be
//! allocated in one order, so instead of sharing them behind locks, exactly
//! one thread owns them and connections talk to it over a channel. That also
//! keeps the blocking SQLite and fsync calls off the async runtime: the
//! writer is a plain OS thread, not a task.

//! Where code lives:
//!
//! - `msg.rs`: the inbox, what may be asked of this thread
//! - `lifecycle.rs`: opening, replaying the WAL, committing
//! - `run.rs`: the dispatch loop
//! - `ingest_paths.rs`: the OTLP and SDK doors, and the push they share
//! - `seal.rs`, `maintenance.rs`, `dicts.rs`: closing blocks and keeping up
//! - `forward.rs`, `peer.rs`, `admit.rs`: the fleet link, both directions
//! - `capture.rs`, `trace_context.rs`: what is kept below the severity floor
//! - `health.rs`, `conn.rs`, `promote.rs`

mod admit;
mod capture;
mod conn;
mod dicts;
mod forward;
mod health;
mod ingest_paths;
mod lifecycle;
mod maintenance;
mod msg;
mod peer;
mod promote;
mod run;
mod seal;
mod trace_context;

#[cfg(test)]
mod tests;

use super::outbox::SendQueue;
use admit::*;
use capture::*;
pub(crate) use capture::{mined_shape_key, Capture};
use conn::*;
pub use health::StoreStall;
pub use msg::{Msg, OtlpAck, WAL_OTLP};
pub use promote::PromoteConfig;
pub use seal::{promote_recurring_into, roll_block_sightings};
use trace_context::*;

use crate::wal::{Wal, WalRecord};
use anyhow::Result;
use logpress_codec::block::{BlockBuilder, BlockConfig, TextFacts, ZDicts};
use logpress_codec::column::GlobalDict;
use logpress_codec::drain::Miner;
use logpress_codec::event::{AttrValue, Body, Event};
use logpress_codec::hash::FxHashSet;
use logpress_codec::keys::KeyDict;
use logpress_config::Config;
use logpress_store::Store;
use logpress_util::fmt::{format_hex, parse_hex16};
use logpress_wire::proto::{self, LogBatch, Record};
use logpress_wire::templates::{self, literal_bytes, render};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit};

pub struct Writer {
    miner: Miner,
    keys: KeyDict,
    builder: BlockBuilder,
    store: Store,
    wal: Wal,
    dicts: ZDicts,
    global_dict: GlobalDict,
    persisted_global: usize,
    /// Hashes of long strings seen in *earlier* blocks, and in the current one.
    /// Promotion requires a sighting in a different block than the first, since
    /// a value that only recurs inside one block is already cheap there and
    /// gains nothing from a global entry.
    seen_prev_blocks: FxHashSet<u64>,
    seen_this_block: FxHashSet<u64>,
    /// Uncompressed column samples per role, held only until a dictionary for
    /// that role has been trained.
    zsamples: HashMap<(u8, u8), Vec<Vec<u8>>>,
    zsample_bytes: HashMap<(u8, u8), usize>,
    /// Column kinds a dictionary has already been trained for, so samples are
    /// not collected forever.
    ztrained: std::collections::HashSet<(u8, u8)>,
    next_zdict_id: u32,
    blocks_sealed: u64,
    conns: HashMap<u64, Conn>,
    /// Rebuilt after every seal, because sealing clears the builder's tables.
    res_cache: HashMap<String, u32>,
    scope_idx: Option<u32>,
    persisted_templates: usize,
    block_started: Instant,
    max_block_age: Duration,
    retention: logpress_config::Retention,
    /// How long the minute rollups outlive the raw they summarise.
    ///
    /// Its own limit, not the raw one, because a summary that expires
    /// with what it summarises buys nothing. See [`logpress_store::RollupRetention`].
    rollup_retention: logpress_store::RollupRetention,
    compaction: logpress_config::Compaction,
    compaction_checked: Instant,
    /// Kept so compaction can build a second builder with the same settings.
    block_config: BlockConfig,
    /// Events per block, for the compaction threshold and the merge target.
    block_events: usize,
    /// This instance's stable identity, persisted so a forwarder can tell it
    /// has been re-pointed at a different collector and reset what it believes
    /// was acknowledged.
    receiver_id: [u8; 16],
    /// Set when `[forward]` names an upstream. `None` is the standalone
    /// case, which is the default and must stay on exactly the same code
    /// path.
    forward: Option<SendQueue>,
    /// Backfill requests from the forwarder. See [`Msg::Backfill`].
    ///
    /// A second inbox, not the main one, because the forwarder task is
    /// spawned before the main one exists; the receiver arrives with the send
    /// queue in [`Writer::attach_forwarder`].
    backfill: Option<mpsc::UnboundedReceiver<Msg>>,
    /// Sequences the forwarder asked for that this store could no longer
    /// produce, continued from what the store already held.
    ///
    /// The only remaining loss on the forwarding path, and the reason it is
    /// counted here, not in the forwarder: this end is the one that
    /// knows whether the block was compacted away or expired, and how many
    /// events went with it. The other three counters live in
    /// [`super::outbox::ForwardState`] and are read from there on the tick.
    forward_unresolved: u64,
    forward_loss_published: logpress_store::ForwardLoss,
    /// Monotone within this data directory, and the unit the receiver
    /// acknowledges and resumes from. Persisted at seal so a restart does not
    /// reuse a sequence the receiver has already accepted under a different
    /// meaning.
    block_seq: u64,
    origin_host: String,
    /// One loud warning per process for dropped records, then counting only.
    warned_dropped: bool,
    /// `ingest.otlp_templates`.
    otlp_templates: bool,
    /// `ingest.threads`, resolved. Used for the parallel body analysis in
    /// [`Writer::apply_export`] and nothing else here; the seal reads the
    /// config directly.
    ingest_threads: usize,
    /// OTLP responders waiting for the fsync that makes their 200 true.
    ///
    /// Held, not answered on acceptance: `Writer::admit_block` already
    /// refuses to acknowledge a forwarded block before fsync on the grounds
    /// that "acknowledging here would promise durability a crash could take
    /// back", and an HTTP 200 is the same promise to a different client.
    otlp_waiters: Vec<(oneshot::Sender<OtlpAck>, OtlpAck)>,
    /// Last value written to the `dropped_records` counter, so an idle
    /// process does not rewrite it every tick.
    dropped_published: u64,
    /// `[capture]`: which lines are kept, and which are deleted at ingest.
    capture: Capture,
    /// What ingest has kept and thrown away, continued from what the store
    /// already held. Published on the tick; see [`Writer::publish_counters`].
    counters: logpress_store::IngestCounters,
    counters_published: logpress_store::IngestCounters,
    /// Set while the write-ahead log is being replayed.
    ///
    /// Replayed lines are stored again but must not be *counted* again: the
    /// store's counters were published on the tick, so everything up to the
    /// last tick before the crash is already in them. Counting the replay
    /// would double it.
    recovering: bool,
    /// One warning per process for a store that cannot be forwarded, not
    /// one per sealed block.
    warned_zdict_forward: bool,
    retention_checked: Instant,
    promote: PromoteConfig,
    /// Whether to collect samples and train per-role zstd dictionaries.
    /// Resolved once at startup, not per seal.
    zdict_training: bool,
    /// Per-role byte totals, accumulated only when `LOGPRESS_BREAKDOWN=1`.
    /// Attribution beats guesswork when deciding what to optimise next.
    breakdown: Option<HashMap<String, (u64, u64)>>,
    pub dropped_records: u64,
    /// Something became durable since the last ACK round. Set by an fsync *or*
    /// by a seal: sealing resets the WAL, so a tick that seals may have nothing
    /// left to fsync and still owe ACKs.
    durable_pending: bool,
    /// A block the store would not take, waiting to be offered again.
    ///
    /// Keeps a failed `write_block` from losing a whole block's worth of
    /// events: `BlockBuilder::seal` leaves the builder empty and reusable,
    /// so those events live only here until the next attempt succeeds. A
    /// restart also recovers them from the write-ahead log, but a full disk
    /// is exactly the condition under which nobody restarts the process for
    /// hours.
    ///
    /// Also keeps the bound `ingest/wal.rs` promises in its own module doc:
    /// "the log is truncated whenever a block is sealed and stored, so it
    /// stays roughly one block's worth of bytes instead of growing without
    /// bound". `Wal::reset` is only reached after `write_block` returns, so
    /// a failed write that is not retried from here would let the log grow
    /// past that bound, onto the same disk that just refused the block.
    ///
    /// At most one. [`Writer::store_pending`] runs before anything seals, so a
    /// second block cannot be built on top of a first one that is still
    /// waiting; see [`Writer::handle_batch`] for what happens to records that
    /// arrive meanwhile.
    pending: Option<logpress_codec::block::SealedBlock>,
    /// A run of consecutive failures on the store-write path.
    ///
    /// One tracker and not one per call site, because the caller cannot tell
    /// them apart and neither can the disk: a tick that fails to commit and a
    /// seal that fails to store are the same episode of the same problem. See
    /// [`logpress_util::stall`] for the reporting cadence and why it is bounded.
    stall: logpress_util::stall::Stall,
    /// Records turned away while `pending` was stuck, counted, not
    /// logged.
    ///
    /// Logging the refusal per batch would be the same flood the stall
    /// tracker exists to prevent, one level down. This is reported inside the
    /// stall's own lines and reset when it clears.
    refused_records: u64,
    /// [`Writer::store_is_stalled`], published where something outside this
    /// thread can read it.
    ///
    /// Created here, not handed in, because the writer is constructed
    /// and given its thread before the process knows whether anything will
    /// report its health. A caller takes a clone off the writer before the
    /// thread starts; when nothing does, the clone is simply never taken and
    /// this costs one relaxed store a tick.
    store_stall: StoreStall,
}

// A `Writer` holds the open block, the column samples waiting for dictionary
// training and one `Conn` per connected peer, all of it records that arrived
// over a socket. Printing them would copy somebody's log data into this
// process's own log and would run to megabytes, so what prints is the
// bookkeeping a question about a writer is actually about, and the rest is
// elided.
impl std::fmt::Debug for Writer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Writer")
            .field("blocks_sealed", &self.blocks_sealed)
            .field("block_events", &self.block_events)
            .field("block_age", &self.block_started.elapsed())
            .field("conns", &self.conns.len())
            .field("block_seq", &self.block_seq)
            .field("forwarding", &self.forward.is_some())
            .finish_non_exhaustive()
    }
}

#[cfg(any(test, feature = "testkit"))]
/// A few hundred lines under one service, enough to seal on demand.
///
/// At file scope beside [`break_store_writes`] and for the same reason: a test
/// outside this crate needs it to give a writer something to fail to store.
///
/// Stamped from the clock, not from a fixed instant, because the
/// default `retention.max_age_days` is 30 and the first tick runs
/// retention: a fixed 2023 timestamp produces a day file that is stored
/// and then correctly deleted a moment later, which reads in a test as the
/// block never having been stored at all.
pub fn small_export(n: u64) -> logpress_otlp::Export {
    let base = logpress_util::time::now_nanos();
    let events = (0..n)
        .map(|i| {
            let mut ev = Event {
                time_unix_nano: base + i * 1_000_000,
                observed_time_unix_nano: base + i * 1_000_000,
                severity_number: 9,
                body: Body::Text(format!("handled task {i} in {}ms", i % 97)),
                ..Default::default()
            };
            ev.resource = logpress_otlp::UNSET;
            logpress_otlp::Record {
                event: ev,
                template: None,
            }
        })
        .collect();
    logpress_otlp::Export {
        groups: vec![logpress_otlp::Group {
            resource: b"service.name=checkout".to_vec(),
            service: "checkout".to_string(),
            scope: Vec::new(),
            events,
        }],
    }
}

/// Make `Store::write_block` fail the way a full disk makes it fail.
///
/// The store refusal a test can produce deterministically, portably and
/// without privileges is `Store::still_ours`: it compares the inode of the
/// data directory's `lock` against the one this process locked and bails, on
/// the very first line of `write_block`. Putting a *different* file at that
/// path gives a store that refuses exactly the block write and nothing
/// else, the same call, at the same point, with the same consequences for
/// the caller as `ENOSPC`.
///
/// It is a stand-in and worth saying so. A genuinely full filesystem needs
/// either a loopback mount and root, or a `setrlimit` that also raises
/// `SIGXFSZ` at the process; both make a fast unit test into a fragile
/// system test, and neither exercises a line of `Writer` that this does
/// not. What is being tested is the writer's response to a store that says
/// no.
///
/// The real lock file is moved aside, not deleted: a `rename` keeps the
/// inode, which is what lets [`heal_store_writes`] put back the file the
/// store will accept again.
///
/// At file scope, not inside this file's `mod tests`, because it has
/// callers in two crates: the writer's own tests, and a test outside this
/// crate that needs the same refusal to watch `logpress_writer_store_stalled`
/// move. A second copy of a two-line helper is how the two drift into
/// testing different things under one name.
#[cfg(any(test, feature = "testkit"))]
pub fn break_store_writes(dir: &std::path::Path) -> std::io::Result<()> {
    std::fs::rename(dir.join("lock"), dir.join("lock.aside"))?;
    std::fs::write(dir.join("lock"), b"not the lock this process took")
}

/// Undo [`break_store_writes`], so a test can watch the recovery as well as
/// the failure. A stall that never clears is half the story.
#[cfg(any(test, feature = "testkit"))]
pub fn heal_store_writes(dir: &std::path::Path) -> std::io::Result<()> {
    std::fs::remove_file(dir.join("lock"))?;
    std::fs::rename(dir.join("lock.aside"), dir.join("lock"))
}
/// A random 16-byte identity for this data directory, minted once and kept.
///
/// It names the *directory*, not the process: block sequence numbers are scoped
/// to it, so an instance that reintroduced itself as someone new after a restart
/// would defeat duplicate suppression on both sides.
pub(crate) fn stable_instance_id(store: &mut Store) -> Result<[u8; 16]> {
    if let Some(v) = store.meta_get("instance_id")? {
        if let Some(bytes) = parse_hex16(&v) {
            return Ok(bytes);
        }
    }
    // Seeded from the clock and the address of a local allocation: enough for
    // an identifier that only has to be distinct among a fleet, and it avoids a
    // dependency for a value generated once per data directory.
    let mut id = [0u8; 16];
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
        ^ (&id as *const _ as u64);
    let mut x = seed;
    for chunk in id.chunks_mut(8) {
        x = logpress_codec::hash::fnv1a64(&x.to_le_bytes());
        chunk.copy_from_slice(&x.to_le_bytes()[..chunk.len()]);
    }
    store.meta_set("instance_id", &format_hex(&id))?;
    Ok(id)
}

/// Split a template scope back into its parts. See
/// [`logpress_codec::drain::Template::scope`].
pub(crate) fn split_scope(scope: &str) -> (String, i32) {
    match scope.split_once('\u{1}') {
        Some((svc, sev)) => (svc.to_string(), sev.parse().unwrap_or(0)),
        None => (scope.to_string(), 0),
    }
}

/// This host's name, as the origin claim on forwarded blocks:
/// `LOGPRESS_HOSTNAME` when it is set and not empty, else the name the
/// operating system reports, else `unknown`.
///
/// A claim, not an authentication: a receiver records it and may override it
/// with something it actually knows, such as the peer address.
pub(crate) fn hostname() -> String {
    std::env::var("LOGPRESS_HOSTNAME")
        .ok()
        .filter(|h| !h.is_empty())
        .or_else(logpress_util::host::name)
        .unwrap_or_else(|| "unknown".to_string())
}
