//! The raw-text ingest pipeline: log records in, sealed blocks out.
//!
//! Shared by every ingest path, so the only thing that differs between
//! callers is the store, its durability ordering, and the per-run summary.

use crate::{promote_recurring_into, roll_block_sightings, PromoteConfig};
use anyhow::Result;
use logpress_codec::block::{BlockBuilder, BlockConfig, Prepared, SealedBlock, ZDicts};
use logpress_codec::column::GlobalDict;
use logpress_codec::drain::{DrainConfig, Miner, ScanStats, Template};
use logpress_codec::hash::FxHashSet;
use logpress_codec::keys::KeyDict;
use logpress_config::{severity_band_start, SEVERITY_BANDS};
use std::io::BufRead;

/// First synthetic timestamp, and the step between records.
///
/// Synthetic but monotonic, so a log file's own timestamps stay in the body
/// and ingesting a corpus twice produces identical bytes.
const TS_BASE_NANOS: u64 = 1_700_000_000_000_000_000;
const TS_STEP_NANOS: u64 = 1_000_000;

/// Scope recorded for every record read from a file.
const SCOPE: &[u8] = b"logpress/file";

/// Severity from the head of a record.
///
/// Only the head word counts: a level word later in the body does not make
/// the line an error. The cut lands on a char boundary, never splitting a
/// multi-byte codepoint. Names come from [`SEVERITY_BANDS`]; ties go to the
/// first name found, in the table's ascending order.
pub fn severity_of(body: &str) -> i32 {
    let mut cut = body.len().min(80);
    while cut > 0 && !body.is_char_boundary(cut) {
        cut -= 1;
    }
    let head = &body[..cut];
    for (band, name) in SEVERITY_BANDS.iter().enumerate() {
        if head.contains(name) {
            return severity_band_start(band);
        }
    }
    UNLABELLED_SEVERITY
}

/// Severity given to a record with no level word in its head: INFO.
///
/// Treating an unlabelled line as unimportant would let
/// `capture.min_severity` drop most of a corpus that never labelled
/// anything.
const UNLABELLED_SEVERITY: i32 = 9;

/// Everything a record decides on its own: severity, stack split, frame
/// hash, and mask.
///
/// Pure function of its argument, so it can run on any thread. What has to
/// run in arrival order is [`MinedIngest::push`].
pub fn prepare(record: String) -> Prepared {
    let severity = severity_of(&record);
    Prepared::new(record, severity)
}

/// Records to read before handing a batch to the workers.
///
/// Large enough that spawning threads costs little against the work in a
/// batch, small enough that the records held at once are a few megabytes.
pub const PREPARE_BATCH: usize = 16_384;

/// Below this, a batch is prepared on the calling thread: handing a few
/// records to many threads costs more than it saves.
const PARALLEL_FLOOR: usize = 512;

/// Map `f` over `src` on `threads` threads, in order.
///
/// Each worker owns a contiguous slice of the output, so slot `i` always
/// holds `f(src[i])` regardless of finish order. Order must be preserved:
/// both callers feed a miner that mints template ids from `templates.len()`.
pub fn map_in_order<T, U, F>(src: &mut [T], threads: usize, f: F) -> Vec<U>
where
    T: Send,
    U: Send,
    F: Fn(&mut T) -> U + Sync,
{
    if threads <= 1 || src.len() < PARALLEL_FLOOR {
        return src.iter_mut().map(f).collect();
    }
    let mut out: Vec<Option<U>> = std::iter::repeat_with(|| None).take(src.len()).collect();
    let chunk = src.len().div_ceil(threads);
    let f = &f;
    std::thread::scope(|s| {
        for (ins, outs) in src.chunks_mut(chunk).zip(out.chunks_mut(chunk)) {
            s.spawn(move || {
                for (i, o) in ins.iter_mut().zip(outs.iter_mut()) {
                    *o = Some(f(i));
                }
            });
        }
    });
    // Every slot was written: the zip covers the whole of both, and a scope
    // joins every thread before it returns.
    out.into_iter().flatten().collect()
}

/// [`prepare`] a batch, on `threads` threads, in order.
pub fn prepare_batch(records: &mut [String], threads: usize) -> Vec<Prepared> {
    map_in_order(records, threads, |r| prepare(std::mem::take(r)))
}

/// Records from a reader, with continuation lines folded into the record
/// above them.
///
/// A continuation line starts with a space or a tab; it folds into the
/// record above it rather than starting a new one.
pub struct Records<R> {
    reader: R,
    line: String,
    /// Record being accumulated; complete once a non-continuation line or
    /// EOF arrives.
    pending: Option<String>,
    /// Bytes taken from the reader, line terminators included.
    consumed: u64,
    /// Stop at the first record boundary at or past this many bytes. 0 reads
    /// to the end of the input.
    cap: u64,
    truncated: bool,
    finished: bool,
}

// `line` and `pending` hold the record being read, which may be sensitive
// log data; print progress through the input instead.
impl<R> std::fmt::Debug for Records<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Records")
            .field("consumed", &self.consumed)
            .field("cap", &self.cap)
            .field("truncated", &self.truncated)
            .field("finished", &self.finished)
            .finish_non_exhaustive()
    }
}

impl<R: BufRead> Records<R> {
    /// Every record in `reader`.
    pub fn new(reader: R) -> Self {
        Self::capped(reader, 0)
    }

    /// Records until `cap` bytes have been read, then one more: the line
    /// that completes the record in hand is still emitted, so the read
    /// always stops on a record boundary. A `cap` of 0 reads everything.
    pub fn capped(reader: R, cap: u64) -> Self {
        Records {
            reader,
            line: String::new(),
            pending: None,
            consumed: 0,
            cap,
            truncated: false,
            finished: false,
        }
    }

    /// Whether the cap stopped the read before the end of the input.
    pub fn truncated(&self) -> bool {
        self.truncated
    }
}

impl<R: BufRead> Iterator for Records<R> {
    type Item = std::io::Result<String>;

    fn next(&mut self) -> Option<Self::Item> {
        while !self.finished {
            self.line.clear();
            let n = match self.reader.read_line(&mut self.line) {
                Ok(n) => n,
                Err(e) => {
                    // Nothing half-read may be handed out as if it were whole.
                    self.finished = true;
                    self.pending = None;
                    return Some(Err(e));
                }
            };
            let eof = n == 0;
            self.consumed += n as u64;
            let trimmed = self.line.strip_suffix('\n').unwrap_or(&self.line);

            // A continuation line: indented, not the end of the input, and with
            // a record above it to belong to.
            if !eof && (trimmed.starts_with(' ') || trimmed.starts_with('\t')) {
                if let Some(p) = self.pending.as_mut() {
                    p.push('\n');
                    p.push_str(trimmed);
                    continue;
                }
            }
            let complete = self.pending.take();
            if eof {
                self.finished = true;
                return complete.map(Ok);
            }
            if self.cap > 0 && self.consumed >= self.cap {
                self.finished = true;
                self.truncated = true;
                let last = trimmed.to_string();
                return match complete {
                    // This line ended the record in hand, so that record comes
                    // out now and the line itself is drained next.
                    Some(record) => {
                        self.pending = Some(last);
                        Some(Ok(record))
                    }
                    None => Some(Ok(last)),
                };
            }
            self.pending = Some(trimmed.to_string());
            if complete.is_some() {
                return complete.map(Ok);
            }
            // Nothing completed: this was the first line of the input, and the
            // record it starts is not whole until the next line arrives.
        }
        self.pending.take().map(Ok)
    }
}

/// What a pushed record left behind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pushed {
    /// The open block has room for more.
    Buffered,
    /// The open block has reached `max_events` and is ready to be sealed.
    BlockFull,
}

/// Nanoseconds per phase of the per-record path.
///
/// Zero unless `LOGPRESS_INGEST_PHASES=1`.
#[derive(Debug, Default, Clone, Copy)]
pub struct Phases {
    /// `prepare`: masking, stack splitting, frame hash, severity.
    pub prepare_ns: u64,
    /// `push_prepared`: template mining and column building. Contains the
    /// miner's `mine_ns` (nested, not disjoint).
    pub build_ns: u64,
    /// Promoting recurring values into the database-wide dictionary.
    pub promote_ns: u64,
}

/// The mined ingest path: records in, sealed blocks out.
///
/// Sealing is driven by the caller, not a callback: the templates,
/// attribute keys and global dictionary entries a block cites must persist
/// before the block itself, so a crash never leaves an undecodable block
/// behind. [`MinedIngest::seal`] is the point of no return.
pub struct MinedIngest {
    miner: Miner,
    phases: Phases,
    keys: KeyDict,
    builder: BlockBuilder,
    dicts: ZDicts,
    global: GlobalDict,
    seen_prev_blocks: FxHashSet<u64>,
    seen_this_block: FxHashSet<u64>,
    promote: PromoteConfig,
    ts: u64,
    /// `Resource` submessage, re-interned each block since sealing clears
    /// the block-local tables that held it.
    resource: Vec<u8>,
    service: String,
    res: u32,
    scope: u32,
}

// The miner and builder hold the corpus being ingested; a derived `Debug`
// would print it. This prints progress instead.
impl std::fmt::Debug for MinedIngest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MinedIngest")
            .field("service", &self.service)
            .field("phases", &self.phases)
            .finish_non_exhaustive()
    }
}

impl MinedIngest {
    /// A pipeline over empty id tables, as against an empty data directory.
    pub fn new(
        block: BlockConfig,
        drain: DrainConfig,
        promote: PromoteConfig,
        service: &str,
    ) -> Result<Self> {
        Self::restore(
            block,
            drain,
            promote,
            service,
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )
    }

    /// A pipeline continuing a store's existing template, attribute key and
    /// global dictionary tables.
    pub fn restore(
        block: BlockConfig,
        drain: DrainConfig,
        promote: PromoteConfig,
        service: &str,
        templates: Vec<Template>,
        keys: Vec<(String, u32)>,
        global: Vec<String>,
    ) -> Result<Self> {
        let mut builder = BlockBuilder::new(block);
        let resource = format!("service.name={service}").into_bytes();
        let res = builder.intern_resource(&resource, service);
        let scope = builder.intern_scope(SCOPE);
        Ok(MinedIngest {
            miner: Miner::restore(drain, templates)?,
            phases: Phases::default(),
            keys: KeyDict::restore(keys),
            builder,
            dicts: ZDicts::default(),
            global: GlobalDict::restore(global),
            seen_prev_blocks: FxHashSet::default(),
            seen_this_block: FxHashSet::default(),
            promote,
            ts: TS_BASE_NANOS,
            resource,
            service: service.to_string(),
            res,
            scope,
        })
    }

    /// Mine one record and add it to the open block.
    pub fn push(&mut self, record: String) -> Result<Pushed> {
        self.ts += TS_STEP_NANOS;
        if !logpress_codec::drain::phases_on() {
            self.push_inner(record)?;
        } else {
            let t = std::time::Instant::now();
            let prepared = prepare(record);
            self.phases.prepare_ns += t.elapsed().as_nanos() as u64;

            let t = std::time::Instant::now();
            self.builder.push_prepared(
                prepared,
                self.ts,
                self.res,
                self.scope,
                &mut self.miner,
                &mut self.keys,
            )?;
            self.phases.build_ns += t.elapsed().as_nanos() as u64;

            let t = std::time::Instant::now();
            self.promote_vars();
            self.phases.promote_ns += t.elapsed().as_nanos() as u64;
        }
        Ok(if self.builder.is_full() {
            Pushed::BlockFull
        } else {
            Pushed::Buffered
        })
    }

    /// Push a record whose pure analysis has already been done, possibly on
    /// another thread.
    ///
    /// This is the half of `push` that must happen in arrival order: the
    /// miner mints template ids as `templates.len()`, so arrival order is
    /// load-bearing. Preparing ahead does not change that order.
    pub fn push_prepared(&mut self, prepared: Prepared) -> Result<Pushed> {
        self.ts += TS_STEP_NANOS;
        if !logpress_codec::drain::phases_on() {
            self.builder.push_prepared(
                prepared,
                self.ts,
                self.res,
                self.scope,
                &mut self.miner,
                &mut self.keys,
            )?;
            self.promote_vars();
        } else {
            let t = std::time::Instant::now();
            self.builder.push_prepared(
                prepared,
                self.ts,
                self.res,
                self.scope,
                &mut self.miner,
                &mut self.keys,
            )?;
            self.phases.build_ns += t.elapsed().as_nanos() as u64;

            let t = std::time::Instant::now();
            self.promote_vars();
            self.phases.promote_ns += t.elapsed().as_nanos() as u64;
        }
        Ok(if self.builder.is_full() {
            Pushed::BlockFull
        } else {
            Pushed::Buffered
        })
    }

    /// `push` without the phase timers.
    fn push_inner(&mut self, record: String) -> Result<()> {
        self.builder.push_prepared(
            prepare(record),
            self.ts,
            self.res,
            self.scope,
            &mut self.miner,
            &mut self.keys,
        )?;
        self.promote_vars();
        Ok(())
    }

    fn promote_vars(&mut self) {
        promote_recurring_into(
            &mut self.global,
            &mut self.seen_prev_blocks,
            &mut self.seen_this_block,
            self.builder.last_vars(),
            self.promote,
        );
    }

    /// Where per-record time went, when `LOGPRESS_INGEST_PHASES=1` is set.
    ///
    /// All zero otherwise. `build_ns` nests the miner's `mine_ns`; subtract
    /// to get the column-building share.
    pub fn phases(&self) -> Phases {
        self.phases
    }

    /// Seal the open block and open the next one.
    ///
    /// Rolls the sighting sets over, since a global dictionary entry must
    /// earn itself across blocks, and re-interns the resource and scope
    /// that sealing cleared.
    pub fn seal(&mut self) -> Result<SealedBlock> {
        let sealed = self.builder.seal(&self.dicts, &self.global)?;
        roll_block_sightings(
            &mut self.seen_prev_blocks,
            &mut self.seen_this_block,
            self.promote,
        );
        self.res = self.builder.intern_resource(&self.resource, &self.service);
        self.scope = self.builder.intern_scope(SCOPE);
        Ok(sealed)
    }

    /// Whether the open block holds no events, i.e. there is nothing to seal.
    pub fn is_empty(&self) -> bool {
        self.builder.is_empty()
    }

    /// Every template mined so far, in id order.
    pub fn templates(&self) -> &[Template] {
        self.miner.templates()
    }

    /// What searching the miner's leaves has cost so far.
    ///
    /// `offered` is what a scan with no pruning would have compared;
    /// `compared` is what this one did.
    pub fn scan_stats(&self) -> ScanStats {
        self.miner.scan_stats()
    }

    /// Clusters the miner is holding, provisional ones included.
    ///
    /// Above `templates().len()`: a cluster earns a template only on its
    /// `min_matches`th sighting.
    pub fn cluster_count(&self) -> usize {
        self.miner.cluster_count()
    }

    /// The database-wide dictionary the open block will be sealed against.
    pub fn global(&self) -> &GlobalDict {
        &self.global
    }

    /// Attribute keys minted since the last call, for the caller to persist.
    pub fn take_pending_keys(&mut self) -> Vec<(String, u32)> {
        self.keys.take_pending()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn severity_of_survives_a_multibyte_character_across_the_cut() {
        // 'é' is two bytes; padding to 79 puts its second byte at index 80,
        // which is not a char boundary, forcing the cut to back off.
        let body = format!("{}é and then ERROR later on", "x".repeat(79));
        assert!(body.len() > 80);
        assert_eq!(
            super::severity_of(&body),
            9,
            "ERROR past the head must not count"
        );

        // And the head is still scanned when it is entirely multi-byte.
        let body = format!("{} WARN service started", "é".repeat(30));
        assert_eq!(super::severity_of(&body), 13);
    }

    use super::*;

    fn records(text: &str) -> Vec<String> {
        Records::new(std::io::Cursor::new(text.to_string()))
            .map(|r| r.unwrap())
            .collect()
    }

    #[test]
    fn indented_lines_fold_into_the_record_above() {
        assert_eq!(
            records("boom\n\tat A\n  at B\nnext\n"),
            vec!["boom\n\tat A\n  at B".to_string(), "next".to_string()]
        );
    }

    #[test]
    fn a_leading_indent_starts_a_record_of_its_own() {
        assert_eq!(
            records("  orphan\nnext\n"),
            vec!["  orphan".to_string(), "next".to_string()]
        );
    }

    #[test]
    fn a_final_line_without_a_newline_is_still_a_record() {
        assert_eq!(records("a\nb"), vec!["a".to_string(), "b".to_string()]);
        assert_eq!(records(""), Vec::<String>::new());
    }

    #[test]
    fn the_byte_cap_stops_on_a_record_boundary() {
        let text = "aaaa\nbbbb\ncccc\ndddd\n";
        let mut r = Records::capped(std::io::Cursor::new(text.to_string()), 12);
        let got: Vec<String> = (&mut r).map(|x| x.unwrap()).collect();
        assert_eq!(
            got,
            vec!["aaaa".to_string(), "bbbb".to_string(), "cccc".to_string()]
        );
        assert!(r.truncated());

        // A cap smaller than the first line still yields that whole line.
        let mut r = Records::capped(std::io::Cursor::new(text.to_string()), 1);
        let got: Vec<String> = (&mut r).map(|x| x.unwrap()).collect();
        assert_eq!(got, vec!["aaaa".to_string()]);
        assert!(r.truncated());

        // A cap the input never reaches is not a truncation.
        let mut r = Records::capped(std::io::Cursor::new(text.to_string()), 1 << 20);
        let got: Vec<String> = (&mut r).map(|x| x.unwrap()).collect();
        assert_eq!(got.len(), 4);
        assert!(!r.truncated());
    }

    #[test]
    fn severity_comes_from_the_head_of_the_record() {
        assert_eq!(severity_of("2023-11-14 ERROR boom"), 17);
        assert_eq!(severity_of("2023-11-14 WARN slow"), 13);
        assert_eq!(severity_of("no level here"), 9);
        // Past the head, a level word is just a word in the body.
        assert_eq!(severity_of(&format!("{} ERROR", "x".repeat(90))), 9);

        // Every name in the table is found, at the number the table gives it.
        for (band, name) in SEVERITY_BANDS.iter().enumerate() {
            let sev = severity_of(&format!("2023-11-14 {name} something"));
            assert_eq!(sev, severity_band_start(band), "{name}");
            assert_eq!(logpress_config::severity_name_for(sev), *name);
        }
        assert_eq!(
            logpress_config::severity_name_for(UNLABELLED_SEVERITY),
            "INFO"
        );
    }
}
