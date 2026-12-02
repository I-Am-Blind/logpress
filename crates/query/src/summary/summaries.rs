//! The connections a summary is read through, and the per-window
//! counts every report is built from.

use super::*;

/// What a summary-only answer touched.
///
/// `blocks_decoded` and `bytes_decoded` exist to be checked, not to vary:
/// no query in this module selects a block's `payload` column, so both are
/// zero by construction. `bytes_not_read` is the stored size of the blocks
/// the answer covers, what a scan would have had to read, and is what
/// makes the two zeroes mean something.
#[derive(Debug, Default, Clone, Copy, Serialize)]
pub(super) struct MetaStats {
    pub(super) day_files_opened: u64,
    /// Blocks whose summary rows were read.
    pub(super) blocks_counted: u64,
    pub(super) blocks_decoded: u64,
    pub(super) bytes_decoded: u64,
    pub(super) bytes_not_read: u64,
    pub(super) elapsed_ms: f64,
}

/// How long a window is, in seconds.
pub(super) fn seconds(w: Window) -> f64 {
    w.until.saturating_sub(w.since) as f64 / NANOS_PER_SECOND
}

/// A window in the shape this command's output prints it: text for a reader,
/// nanoseconds for anything that has to compute with it.
pub(super) fn report(w: Window) -> WindowReport {
    WindowReport {
        since: format_time(w.since),
        until: format_time(w.until),
        since_ns: w.since,
        until_ns: w.until,
        seconds: round3(seconds(w)),
    }
}

/// A window as it is printed and serialised: readable and exact, both.
#[derive(Debug, Clone, Serialize)]
pub(super) struct WindowReport {
    pub(super) since: String,
    pub(super) until: String,
    pub(super) since_ns: u64,
    pub(super) until_ns: u64,
    pub(super) seconds: f64,
}

/// What a window's counts actually cover.
#[derive(Debug, Clone, Serialize)]
pub(super) struct Coverage {
    /// The window as asked for.
    pub(super) requested: WindowReport,
    /// The span of the blocks counted, which is what the rates below divide by.
    /// `None` when the window selected no block.
    pub(super) counted: Option<WindowReport>,
    pub(super) blocks: u64,
    pub(super) rows: u64,
    /// Payload bytes in those blocks: what a scan of this window would read.
    pub(super) stored_bytes: u64,
}

impl Coverage {
    /// Seconds the counts are a rate over.
    ///
    /// The counted span when there is one, and the requested window when
    /// there is not: a window that selected nothing still looked at the
    /// time it was given, and dividing zero rows by zero seconds is not a
    /// rate.
    pub(super) fn seconds(&self) -> f64 {
        match &self.counted {
            Some(w) if w.seconds > 0.0 => w.seconds,
            _ => self.requested.seconds.max(0.0),
        }
    }
}

/// A read-only view of one store's per-block summaries.
///
/// A `Store` and the list of day files in it, and nothing else. Every table
/// this module reads is reached through an accessor on that store; no
/// connection, path or SQL statement appears below.
pub(super) struct Summaries {
    pub(super) store: Store,
    /// Day-file stamps, oldest first.
    pub(super) days: Vec<u32>,
}

impl Summaries {
    /// Open a store's summaries, refusing one whose summaries have holes.
    pub(super) fn open(dir: &Path, cfg: &Config) -> Result<Summaries> {
        let store = Store::open_readonly(dir, &cfg.storage)?;
        if let MetaIndex::Stale(found) = store.meta_index()? {
            anyhow::bail!(
                "the per-block summaries in {} are {}, so they cannot be trusted \
                 to answer this. Run `logpress reindex --data {}` to rebuild them; \
                 no agent may be running against the directory while it does. \
                 Refusing rather than answering: a half-filled summary reports \
                 missing rows as absent rows, which reads exactly like a real answer.",
                dir.display(),
                match found {
                    Some(v) => format!(
                        "stamped version {v} and this build writes version {}",
                        logpress_store::META_INDEX_VERSION
                    ),
                    None => "not stamped with any version".to_string(),
                },
                dir.display()
            );
        }
        let days = store.day_stamps()?;
        Ok(Summaries { store, days })
    }

    /// Day files that can hold a block overlapping `until` or earlier.
    ///
    /// One-sided: a block is filed under the day its *oldest* event falls
    /// in, so a file dated after the window cannot hold an overlapping
    /// block and is skipped. A file dated before it can: nothing bounds
    /// how far a block's newest event reaches past its oldest, so every
    /// earlier file is opened and the time predicate in SQL does the rest.
    pub(super) fn days_up_to(&self, until: u64) -> impl Iterator<Item = u32> + '_ {
        self.days
            .iter()
            .copied()
            .filter(move |s| day_start_nanos(*s) <= until)
    }
}

/// Accumulates one window's counts as the day files are walked.
#[derive(Default)]
pub(super) struct WindowAcc {
    pub(super) counts: BTreeMap<Shape, u64>,
    pub(super) blocks: u64,
    pub(super) rows: u64,
    pub(super) stored_bytes: u64,
    pub(super) ts_min: Option<u64>,
    pub(super) ts_max: Option<u64>,
}

impl WindowAcc {
    pub(super) fn add_block(&mut self, head: &BlockHead) {
        self.blocks += 1;
        self.stored_bytes += head.stored_bytes;
        self.ts_min = Some(self.ts_min.map_or(head.ts_min, |v| v.min(head.ts_min)));
        self.ts_max = Some(self.ts_max.map_or(head.ts_max, |v| v.max(head.ts_max)));
    }

    pub(super) fn add(&mut self, shape: Shape, n: u64) {
        *self.counts.entry(shape).or_insert(0) += n;
        self.rows += n;
    }

    /// Rows counted without a shape, for a facet, which groups by resource.
    pub(super) fn add_rows(&mut self, n: u64) {
        self.rows += n;
    }

    pub(super) fn coverage(&self, requested: Window) -> Coverage {
        let counted = match (self.ts_min, self.ts_max) {
            (Some(since), Some(until)) => Some(report(Window { since, until })),
            _ => None,
        };
        Coverage {
            requested: report(requested),
            counted,
            blocks: self.blocks,
            rows: self.rows,
            stored_bytes: self.stored_bytes,
        }
    }
}

/// What a counted row groups under.
///
/// `Untemplated` is carried, not dropped, so the arithmetic closes: a
/// window's rows add up to the `n_events` of the blocks in it, which is
/// what lets a diff be checked against a full scan's `--group-by template`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Shape {
    Template(u32),
    Untemplated,
}
