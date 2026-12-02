//! What the store can say about itself: `logpress stats` and the counters
//! behind it.
//!
//! The counters are cumulative and persistent, stored instead of held in
//! memory: the question they answer is "has this directory ever dropped
//! anything", and a figure that resets on restart cannot answer it.
//! Retention never prunes them, for the same reason it never prunes the
//! template table (a day file ages out, `meta.db` only grows), so they
//! describe every line this directory has ever been offered.

use super::day_file::day_stamp_of;
use super::forward::ForwardLoss;
use super::Store;
use anyhow::Result;
use logpress_config::{severity_band, SEVERITY_BANDS};
use rusqlite::{params, Connection, OpenFlags};

#[derive(Debug, Default, Clone)]
pub struct Stats {
    pub blocks: u64,
    pub events: u64,
    /// What the events would cost unpacked, from `Event::raw_byte_len`: the
    /// body, the severity text, the attributes, and a flat 24 bytes an event
    /// for the timestamps and severity number.
    ///
    /// Not the size of the file that was ingested: the 24 bytes an event
    /// are counted here and the newlines are not, so the ratio derived
    /// from this is not the published compression ratio. See
    /// `docs/BENCHMARKS.md` §0, which defines that ratio and is the only
    /// place it is stated.
    pub raw_bytes: u64,
    pub stored_bytes: u64,
    pub templates: u64,
    pub attr_keys: u64,
    /// Entries in the database-wide dictionary. Reported because retention
    /// never prunes it: day files age out, meta.db only grows.
    pub global_dict: u64,
    /// Records the agent refused, most often an arity mismatch between a
    /// template and the arguments sent with it. Reported because the sending
    /// side cannot see it: the batch carrying a refused record is still
    /// acknowledged.
    pub dropped_records: u64,
    /// Every regular file directly inside the data directory, not only the
    /// `.db` ones: the day files, `meta.db`, the `lock`, and the `-wal`/`-shm`
    /// SQLite opens beside each database.
    ///
    /// This is the denominator `docs/BENCHMARKS.md` publishes its
    /// compression ratio against, so narrowing it (to just the `.db`
    /// files, say, or to exclude the `-shm` scratch) would silently move
    /// every published ratio. `cache_bytes` is that subdirectory, reported
    /// beside this instead of folded in.
    ///
    /// A `-shm` file is 32 KiB per database and is not removed when a
    /// read-only connection closes. This figure is summed before the day
    /// files are opened, so the first `logpress stats` on a quiet store
    /// reports the directory as it found it, then leaves it 32 KiB per
    /// database larger for whoever measures next.
    pub db_bytes: u64,
    /// Bytes the query result cache holds under `<data_dir>/query-cache/`.
    ///
    /// Kept outside `db_bytes` and reported beside it instead of folded
    /// in: `db_bytes` is what the store is, this is what answering
    /// questions about it has cost so far. Bounded by
    /// `query.result_cache_max_bytes`; deleting all of it loses nothing
    /// but time.
    pub cache_bytes: u64,
    pub day_files: u64,
    /// What ingest kept and what it threw away. See [`IngestCounters`].
    pub ingest: IngestCounters,
    /// What forwarding did not deliver first time. See [`ForwardLoss`].
    pub forward: ForwardLoss,
}

/// The counter each band's drops are stored under, indexed as
/// [`SEVERITY_BANDS`].
const CAPTURE_DROP_COUNTERS: [&str; 6] = [
    "capture_dropped_trace",
    "capture_dropped_debug",
    "capture_dropped_info",
    "capture_dropped_warn",
    "capture_dropped_error",
    "capture_dropped_fatal",
];

/// Lines that arrived carrying a trace id, and lines that did not.
const TRACED_LINES: &str = "traced_lines";
const UNTRACED_LINES: &str = "untraced_lines";

/// What `capture.trace_context` put back, and what the governor refused.
const TRACE_CONTEXT_LINES: &str = "trace_context_lines";
const TRACE_CONTEXT_REQUESTS: &str = "trace_context_requests";
const TRACE_CONTEXT_GOVERNED: &str = "trace_context_governed";

/// What ingest kept and what it threw away, tallied for the whole data
/// directory.
///
/// Cumulative and persistent: loaded from the store when the writer starts
/// and written back on the tick, so a restart continues the tally instead
/// of resetting it to zero. Retention never prunes these, for the same
/// reason it never prunes the template table (a day file ages out,
/// meta.db only grows), so they describe every line the directory has
/// ever been offered, not the lines it still holds.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct IngestCounters {
    /// Lines `[capture]` dropped, per severity band, indexed as
    /// [`SEVERITY_BANDS`].
    ///
    /// Exact. A feature that deletes data has to be able to say how much, or
    /// there is no way to tell a working filter from a broken one.
    pub capture_dropped: [u64; SEVERITY_BANDS.len()],
    /// Lines that arrived with a trace id set, and lines that did not.
    ///
    /// The pair exists to answer one question from an operator's own data:
    /// what fraction of this fleet's logs could a trace-keyed feature ever
    /// reach? The reduction such a feature can offer is `1 / untraced_fraction`,
    /// and nothing else in this repo can measure that fraction.
    pub traced_lines: u64,
    pub untraced_lines: u64,
    /// Lines `capture.trace_context` put back, and the failed requests they
    /// belong to. These are lines `capture.min_severity` had already deleted,
    /// so they are the other side of `capture_dropped`.
    pub trace_context_lines: u64,
    pub trace_context_requests: u64,
    /// Failed requests the storm governor turned down, whose context was not
    /// put back. Rising during an incident is the governor doing its job;
    /// rising the rest of the time means `capture.trace_context_requests` is
    /// below the error rate, and failures are losing context they needed.
    pub trace_context_governed: u64,
}

impl IngestCounters {
    /// Count one arriving line, before `[capture]` has had a look at it.
    pub fn observe(&mut self, has_trace_id: bool) {
        if has_trace_id {
            self.traced_lines += 1;
        } else {
            self.untraced_lines += 1;
        }
    }

    /// Count one line `[capture]` dropped.
    pub fn note_drop(&mut self, severity: i32) {
        if let Some(band) = severity_band(severity) {
            self.capture_dropped[band] += 1;
        }
    }

    pub fn capture_dropped_total(&self) -> u64 {
        self.capture_dropped.iter().sum()
    }

    /// Share of arriving lines that carried a trace id, or `None` before any
    /// line has arrived: a different thing from zero coverage, and must
    /// not be reported as it.
    pub fn trace_coverage(&self) -> Option<f64> {
        let seen = self.traced_lines + self.untraced_lines;
        (seen > 0).then(|| self.traced_lines as f64 / seen as f64)
    }
}

impl Stats {
    /// The ingest counters as `stats --json` members: no leading comma, no
    /// trailing one, so a caller splices them into its object with `,{}`.
    ///
    /// Written here, not at the call site, because the shape is a
    /// contract: every severity band is present whatever the filter is
    /// set to, so a reader gets the same keys from a store that has
    /// dropped nothing as from one that has dropped everything.
    pub fn ingest_json(&self) -> String {
        let mut bands = String::from("{");
        for (i, name) in SEVERITY_BANDS.iter().enumerate() {
            if i > 0 {
                bands.push(',');
            }
            bands.push_str(&format!("\"{name}\":{}", self.ingest.capture_dropped[i]));
        }
        bands.push('}');
        format!(
            "\"capture_dropped\":{},\"capture_dropped_total\":{},\"trace_id_lines\":{},\
             \"untraced_lines\":{},\"trace_coverage\":{:.4},\"trace_context_lines\":{},\
             \"trace_context_requests\":{},\"trace_context_governed\":{}",
            bands,
            self.ingest.capture_dropped_total(),
            self.ingest.traced_lines,
            self.ingest.untraced_lines,
            self.ingest.trace_coverage().unwrap_or(0.0),
            self.ingest.trace_context_lines,
            self.ingest.trace_context_requests,
            self.ingest.trace_context_governed,
        )
    }
}

impl Store {
    /// A counter's value, or zero if it has never been set.
    pub fn counter(&self, name: &str) -> Result<u64> {
        let mut q = self
            .meta
            .prepare("SELECT value FROM counters WHERE name = ?1")?;
        let mut rows = q.query(params![name])?;
        Ok(match rows.next()? {
            Some(r) => r.get::<_, i64>(0)? as u64,
            None => 0,
        })
    }

    /// Record a counter's value.
    ///
    /// Absolute, not incremental: the writer holds the authority on the
    /// number, and this is only its externally visible copy.
    pub fn set_counter(&mut self, name: &str, value: u64) -> Result<()> {
        self.meta.execute(
            "INSERT INTO counters(name, value) VALUES (?1, ?2)
             ON CONFLICT(name) DO UPDATE SET value = excluded.value",
            params![name, value as i64],
        )?;
        Ok(())
    }

    /// Every ingest counter, as the last writer left them.
    ///
    /// Read at startup so the tally continues across a restart. A counter that
    /// has never been written reads as zero, which is what a fresh store
    /// should say.
    pub fn load_ingest_counters(&self) -> Result<IngestCounters> {
        let mut c = IngestCounters::default();
        for (band, name) in CAPTURE_DROP_COUNTERS.iter().enumerate() {
            c.capture_dropped[band] = self.counter(name)?;
        }
        c.traced_lines = self.counter(TRACED_LINES)?;
        c.untraced_lines = self.counter(UNTRACED_LINES)?;
        c.trace_context_lines = self.counter(TRACE_CONTEXT_LINES)?;
        c.trace_context_requests = self.counter(TRACE_CONTEXT_REQUESTS)?;
        c.trace_context_governed = self.counter(TRACE_CONTEXT_GOVERNED)?;
        Ok(c)
    }

    /// Write one counter if it has moved, and record that it was written.
    pub(super) fn publish_counter(
        &mut self,
        name: &str,
        now: u64,
        published: &mut u64,
    ) -> Result<()> {
        if now != *published {
            self.set_counter(name, now)?;
            *published = now;
        }
        Ok(())
    }

    /// Write back only the counters that moved.
    ///
    /// `published` is what this writer last stored, so an idle agent writes
    /// nothing and a busy one writes only the two or three counters that
    /// are actually changing. It is updated in place, so a counter whose
    /// write failed is retried on the next tick instead of being silently
    /// skipped forever.
    pub fn save_ingest_counters(
        &mut self,
        published: &mut IngestCounters,
        now: &IngestCounters,
    ) -> Result<()> {
        for (band, name) in CAPTURE_DROP_COUNTERS.iter().enumerate() {
            let last = &mut published.capture_dropped[band];
            self.publish_counter(name, now.capture_dropped[band], last)?;
        }
        self.publish_counter(TRACED_LINES, now.traced_lines, &mut published.traced_lines)?;
        self.publish_counter(
            UNTRACED_LINES,
            now.untraced_lines,
            &mut published.untraced_lines,
        )?;
        self.publish_counter(
            TRACE_CONTEXT_LINES,
            now.trace_context_lines,
            &mut published.trace_context_lines,
        )?;
        self.publish_counter(
            TRACE_CONTEXT_REQUESTS,
            now.trace_context_requests,
            &mut published.trace_context_requests,
        )?;
        self.publish_counter(
            TRACE_CONTEXT_GOVERNED,
            now.trace_context_governed,
            &mut published.trace_context_governed,
        )?;
        Ok(())
    }

    /// Aggregate across every day file plus metadata.
    pub fn stats(&self) -> Result<Stats> {
        let mut s = Stats {
            templates: self
                .meta
                .query_row("SELECT count(*) FROM templates", [], |r| r.get::<_, i64>(0))?
                as u64,
            attr_keys: self
                .meta
                .query_row("SELECT count(*) FROM attr_keys", [], |r| r.get::<_, i64>(0))?
                as u64,
            global_dict: self.meta.query_row(
                "SELECT coalesce(sum(n),0) FROM global_dict",
                [],
                |r| r.get::<_, i64>(0),
            )? as u64,
            dropped_records: self.counter("dropped_records")?,
            ingest: self.load_ingest_counters()?,
            forward: self.load_forward_loss()?,
            // The cache is a subdirectory, so the file-by-file walk below never
            // sees it (answers are not stored data), but it must still be
            // visible, or a directory could hold hundreds of megabytes
            // `logpress stats` never mentioned.
            cache_bytes: super::query_cache_bytes(&self.dir),
            ..Default::default()
        };

        for entry in std::fs::read_dir(&self.dir)? {
            let path = entry?.path();
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if let Ok(md) = std::fs::metadata(&path) {
                if md.is_file() {
                    s.db_bytes += md.len();
                }
            }
            if day_stamp_of(name).is_none() {
                continue;
            }
            s.day_files += 1;
            let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            let (n, ev, raw, stored): (i64, i64, i64, i64) = conn.query_row(
                "SELECT count(*), coalesce(sum(n_events),0), coalesce(sum(raw_bytes),0),
                        coalesce(sum(stored_bytes),0) FROM blocks",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?;
            s.blocks += n as u64;
            s.events += ev as u64;
            s.raw_bytes += raw as u64;
            s.stored_bytes += stored as u64;
        }
        Ok(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::*;
    use logpress_config::Storage;

    #[test]
    fn the_ingest_counters_survive_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let mut want = IngestCounters::default();
        {
            let mut st = Store::open_with(dir.path(), &Storage::default()).unwrap();
            let mut published = IngestCounters::default();
            want.note_drop(9); // INFO
            want.note_drop(9);
            want.note_drop(5); // DEBUG
            want.observe(true);
            want.observe(false);
            st.save_ingest_counters(&mut published, &want).unwrap();
            assert_eq!(published, want, "what was written is what is now published");
        }
        let st = Store::open_with(dir.path(), &Storage::default()).unwrap();
        assert_eq!(st.load_ingest_counters().unwrap(), want);
        assert_eq!(st.stats().unwrap().ingest, want);
    }

    /// Only what moved is written. A counter per line would make a filtered
    /// stream cost more than an unfiltered one.
    #[test]
    fn publishing_writes_only_the_counters_that_moved() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(dir.path(), &Storage::default()).unwrap();
        let mut published = IngestCounters::default();
        let mut now = IngestCounters::default();
        now.note_drop(17); // ERROR
        st.save_ingest_counters(&mut published, &now).unwrap();

        // A second pass with nothing changed must leave the store alone, which
        // is observable as the published snapshot still matching.
        st.save_ingest_counters(&mut published, &now).unwrap();
        assert_eq!(published, now);
        assert_eq!(st.counter("capture_dropped_error").unwrap(), 1);
        assert_eq!(st.counter("capture_dropped_info").unwrap(), 0);
    }

    /// A severity nobody set has no band, so nothing can be counted under it.
    /// The filter never drops one either; the two facts are the same rule.
    #[test]
    fn an_unset_severity_lands_in_no_band() {
        let mut c = IngestCounters::default();
        c.note_drop(0);
        c.note_drop(99);
        assert_eq!(c.capture_dropped_total(), 0);
    }

    #[test]
    fn trace_coverage_is_none_before_a_line_has_arrived() {
        let mut c = IngestCounters::default();
        assert_eq!(c.trace_coverage(), None, "no lines is not zero coverage");
        c.observe(true);
        c.observe(true);
        c.observe(false);
        c.observe(false);
        assert_eq!(c.trace_coverage(), Some(0.5));
    }

    /// Every band is present whatever the filter dropped, so anything reading
    /// `stats --json` gets one fixed shape, not a set of keys that appear
    /// and disappear.
    #[test]
    fn the_stats_json_carries_every_band() {
        let mut s = Stats::default();
        s.ingest.note_drop(13);
        s.ingest.observe(true);
        s.ingest.observe(false);
        let j = s.ingest_json();
        let parsed: serde_json::Value = serde_json::from_str(&format!("{{{j}}}")).unwrap();
        for band in SEVERITY_BANDS {
            assert!(parsed["capture_dropped"][band].is_number(), "{band} in {j}");
        }
        assert_eq!(parsed["capture_dropped"]["WARN"], 1);
        assert_eq!(parsed["capture_dropped_total"], 1);
        assert_eq!(parsed["trace_id_lines"], 1);
        assert_eq!(parsed["untraced_lines"], 1);
        assert_eq!(parsed["trace_coverage"], 0.5);
    }
}
