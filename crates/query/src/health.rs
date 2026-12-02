//! `/healthz`, `/readyz` and `/metrics` -- the three questions an
//! operator's tooling asks that are not a query.
//!
//! # Which process this reports on
//!
//! These endpoints live on the query API, not on `logpress run`:
//! `logpress query-server` opens the store through `Store::open_readonly`,
//! so it takes no writer lock and can serve a directory another process is
//! writing to. `/healthz` here is this process's liveness, not the ingest
//! writer's; the writer has its own three routes on its own port, and a
//! deployment that needs both answers has to scrape both.
//!
//! `/metrics` is unaffected: the writer publishes its counters into
//! `meta.db` (see `Writer::publish_counters`), and `Store::stats` reads
//! them back, the same path `logpress stats` walks. So the numbers are the
//! store's own figures from either process, not a second set to keep
//! honest against the first.
//!
//! # Why they are behind the credential
//!
//! Everything on this server is. A probe can carry a header (Kubernetes
//! `httpGet.httpHeaders`, or a reverse proxy per `docs/TOPOLOGY.md`), so
//! the credential is a configuration detail, not a wall -- and the
//! conservative choice anyway, since `/readyz` names a data directory and
//! `/metrics` reports how much a fleet logs.
//!
//! # Why the exposition is written by hand
//!
//! The Prometheus text format is a few lines of code; a dependency would
//! cost more in binary size and licence tracking than it would save.

use anyhow::Result;
use logpress_config::Storage;
use logpress_config::SEVERITY_BANDS;
use logpress_store::{Stats, Store};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// What `/healthz` answers with.
///
/// A constant, not a computed value: a liveness probe must fail only for
/// reasons a restart fixes. Touching the store here would turn a full disk
/// or a slow fsync into a restart loop. Readiness is where that belongs.
pub const LIVE_BODY: &str = "alive";

/// The content type a Prometheus scraper expects. The version is the text
/// exposition format's, not this project's.
pub const METRICS_CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// Whether this process could answer a query right now.
///
/// Checks the one thing every query begins with: opening the data
/// directory read-only. That catches a misconfigured `server.data_dir`, a
/// permissions problem, and a `meta.db` SQLite will not open -- the states
/// in which `/v1/query` would return a 500.
///
/// A store that does not exist yet is not ready. `logpress stats` reports
/// an empty directory instead of refusing, since a person ran it to find
/// that out; a load balancer asking this question wants a no.
pub fn readiness(dir: &Path, storage: &Storage) -> Result<()> {
    Store::open_readonly(dir, storage).map(|_| ())
}

/// The rendered `/metrics` body, and how long one may be reused.
///
/// `Store::stats` is not free: it opens a connection per day file and
/// aggregates that day's `blocks` table, so a thirty-day store costs
/// thirty file opens. Several scrapers on a timer need that cost bounded.
#[derive(Debug)]
pub struct Metrics {
    /// How long a rendered body is served again before the store is re-read.
    window: Duration,
    /// The last body and when it was built. `None` until the first scrape.
    cached: Mutex<Option<(Instant, Arc<str>)>>,
}

impl Metrics {
    /// A cache whose window is `storage.block_max_age_ms`.
    ///
    /// That is the interval on which a quiet store's figures can change at
    /// all: nothing enters `blocks` until a partial block seals on that
    /// timer. A busy store seals faster and is re-read that often too, so
    /// the bound self-adjusts with the storage profile.
    pub fn new(storage: &Storage) -> Metrics {
        Metrics::with_window(Duration::from_millis(storage.block_max_age_ms))
    }

    /// The same thing with the window given directly, for tests that need a
    /// scrape to see the store as it is now.
    pub fn with_window(window: Duration) -> Metrics {
        Metrics {
            window,
            cached: Mutex::new(None),
        }
    }

    /// The exposition text, reading the store only if the cached body has
    /// aged out.
    ///
    /// Blocking: it is SQLite. Every caller here is inside
    /// `tokio::task::spawn_blocking`, the same as the scan.
    pub fn text(&self, dir: &Path, storage: &Storage, version: &str) -> Result<Arc<str>> {
        // Two separate locks, not one held across the read: holding it
        // would serialise concurrent scrapes behind one store read. Two
        // scrapes both missing just means the store gets read twice.
        if let Some(hit) = self.fresh() {
            return Ok(hit);
        }
        let text: Arc<str> = Arc::from(render(dir, storage, version)?);
        if let Ok(mut slot) = self.cached.lock() {
            *slot = Some((Instant::now(), text.clone()));
        }
        Ok(text)
    }

    /// The cached body, if it is still inside the window.
    fn fresh(&self) -> Option<Arc<str>> {
        let slot = self.cached.lock().ok()?;
        let (at, text) = slot.as_ref()?;
        (at.elapsed() < self.window).then(|| text.clone())
    }
}

/// Build the exposition for the store at `dir`.
fn render(dir: &Path, storage: &Storage, version: &str) -> Result<String> {
    let mut out = String::with_capacity(2048);
    family(
        &mut out,
        "logpress_build_info",
        "gauge",
        "The version of the binary answering this scrape, as a label.",
    );
    sample_str(
        &mut out,
        "logpress_build_info",
        &format!("version=\"{}\"", escape(version)),
        1,
    );

    // An empty directory is not a failure, just a store nothing has
    // written to yet. Reported as a value, not an absent metric, so a
    // scraper can alert on "nothing has arrived" -- an absent series and
    // a zero series are not the same thing.
    if !logpress_store::is_data_dir(dir) {
        family(
            &mut out,
            "logpress_store_present",
            "gauge",
            "1 when the data directory holds a store, 0 before anything is ingested.",
        );
        sample(&mut out, "logpress_store_present", 0);
        return Ok(out);
    }
    let s = Store::open_readonly(dir, storage)?.stats()?;
    family(
        &mut out,
        "logpress_store_present",
        "gauge",
        "1 when the data directory holds a store, 0 before anything is ingested.",
    );
    sample(&mut out, "logpress_store_present", 1);
    write_store(&mut out, &s);
    write_ingest(&mut out, &s);
    write_forward(&mut out, &s);
    Ok(out)
}

/// What the store holds. Every one is a gauge, not a counter: retention
/// deletes whole day files, so blocks, events and bytes can all go down,
/// and a scraper told otherwise would read each deletion as a reset.
fn write_store(out: &mut String, s: &Stats) {
    for (name, help, value) in [
        (
            "logpress_store_blocks",
            "Blocks currently in the store.",
            s.blocks,
        ),
        (
            "logpress_store_events",
            "Events currently in the store.",
            s.events,
        ),
        (
            "logpress_store_raw_bytes",
            "What the stored events would cost unpacked. Not the size of any file that \
             was ingested -- see `logpress stats`.",
            s.raw_bytes,
        ),
        (
            "logpress_store_block_bytes",
            "Bytes of encoded blocks. Divide raw_bytes by this for the ratio.",
            s.stored_bytes,
        ),
        (
            "logpress_store_db_bytes",
            "Bytes on disk under the data directory, excluding the query cache.",
            s.db_bytes,
        ),
        (
            "logpress_store_cache_bytes",
            "Bytes the query result cache holds, bounded by query.result_cache_max_bytes.",
            s.cache_bytes,
        ),
        (
            "logpress_store_day_files",
            "Day files in the store. Retention deletes these whole.",
            s.day_files,
        ),
        (
            "logpress_store_templates",
            "Mined message templates in meta.db.",
            s.templates,
        ),
        (
            "logpress_store_attr_keys",
            "Distinct attribute keys in meta.db.",
            s.attr_keys,
        ),
        (
            "logpress_store_global_dict_entries",
            "Entries in the database-wide dictionary. Retention never prunes these, so \
             this only grows.",
            s.global_dict,
        ),
    ] {
        family(out, name, "gauge", help);
        sample(out, name, value);
    }
}

/// What ingest kept and what it threw away.
fn write_ingest(out: &mut String, s: &Stats) {
    family(
        out,
        "logpress_dropped_records_total",
        "counter",
        "Records the agent refused, most often a template/argument arity mismatch. The \
         sender cannot see these: the batch carrying one is still acknowledged.",
    );
    sample(out, "logpress_dropped_records_total", s.dropped_records);

    family(
        out,
        "logpress_capture_dropped_lines_total",
        "counter",
        "Lines [capture] deleted at ingest, by severity band. There is no copy of these \
         anywhere.",
    );
    for (band, name) in SEVERITY_BANDS.iter().enumerate() {
        sample_str(
            out,
            "logpress_capture_dropped_lines_total",
            &format!("severity=\"{}\"", name.to_ascii_lowercase()),
            s.ingest.capture_dropped[band],
        );
    }

    // One family with a label, not two metrics: the pair exists to be
    // divided (`traced / sum without(traced)`), and one family makes that
    // a PromQL expression instead of a join.
    family(
        out,
        "logpress_ingested_lines_total",
        "counter",
        "Lines that arrived, split by whether they carried a trace id.",
    );
    sample_str(
        out,
        "logpress_ingested_lines_total",
        "traced=\"true\"",
        s.ingest.traced_lines,
    );
    sample_str(
        out,
        "logpress_ingested_lines_total",
        "traced=\"false\"",
        s.ingest.untraced_lines,
    );

    for (name, help, value) in [
        (
            "logpress_trace_context_lines_total",
            "Lines capture.trace_context put back after capture.min_severity deleted them.",
            s.ingest.trace_context_lines,
        ),
        (
            "logpress_trace_context_requests_total",
            "Failed requests whose context was put back.",
            s.ingest.trace_context_requests,
        ),
        (
            "logpress_trace_context_governed_total",
            "Failed requests the storm governor turned down. Rising outside an incident \
             means capture.trace_context_requests is below the error rate.",
            s.ingest.trace_context_governed,
        ),
    ] {
        family(out, name, "counter", help);
        sample(out, name, value);
    }
}

/// What forwarding did not deliver first time.
fn write_forward(out: &mut String, s: &Stats) {
    family(
        out,
        "logpress_forward_blocks_total",
        "counter",
        "Blocks the forwarding path did not deliver on its first attempt, by outcome. \
         Every one is a block this store holds and the upstream does not, until a \
         backfill says otherwise.",
    );
    for (outcome, value) in [
        ("dropped", s.forward.dropped),
        ("oversize", s.forward.oversize),
        ("unresolved", s.forward.unresolved),
        ("backfilled", s.forward.backfilled),
        ("superseded", s.forward.superseded),
    ] {
        sample_str(
            out,
            "logpress_forward_blocks_total",
            &format!("outcome=\"{outcome}\""),
            value,
        );
    }
}

/// The two lines that introduce a metric family.
pub fn family(out: &mut String, name: &str, kind: &str, help: &str) {
    out.push_str("# HELP ");
    out.push_str(name);
    out.push(' ');
    out.push_str(&escape(help));
    out.push('\n');
    out.push_str("# TYPE ");
    out.push_str(name);
    out.push(' ');
    out.push_str(kind);
    out.push('\n');
}

/// One unlabelled sample.
pub fn sample(out: &mut String, name: &str, value: u64) {
    out.push_str(name);
    out.push(' ');
    out.push_str(&value.to_string());
    out.push('\n');
}

/// One unlabelled sample whose value is a duration, in seconds as the
/// exposition format expects, converted from the milliseconds it is held
/// in.
///
/// Three decimals, matching the millisecond resolution of the source;
/// printing more would imply precision that is not there. Unused by this
/// server's own `/metrics`, but kept beside the other exposition writers
/// so they stay one implementation.
pub fn sample_secs(out: &mut String, name: &str, value: Duration) {
    out.push_str(name);
    out.push(' ');
    out.push_str(&format!("{:.3}", value.as_secs_f64()));
    out.push('\n');
}

/// One sample carrying `labels`, already written as `k="v"` pairs.
pub fn sample_str(out: &mut String, name: &str, labels: &str, value: u64) {
    out.push_str(name);
    out.push('{');
    out.push_str(labels);
    out.push_str("} ");
    out.push_str(&value.to_string());
    out.push('\n');
}

/// The exposition format's escaping, for a `HELP` text or a label value.
///
/// Three characters, the whole of what the format defines. Applied to the
/// version string too, since `build.rs` composes it from a git description
/// that could contain a quote.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats() -> Stats {
        let mut s = Stats {
            blocks: 3,
            events: 1_500,
            raw_bytes: 400_000,
            stored_bytes: 5_000,
            templates: 7,
            attr_keys: 4,
            global_dict: 9,
            dropped_records: 2,
            db_bytes: 20_000,
            cache_bytes: 1_000,
            day_files: 1,
            ..Default::default()
        };
        s.ingest.capture_dropped[4] = 11;
        s.ingest.traced_lines = 300;
        s.ingest.untraced_lines = 1_200;
        s.forward.oversize = 1;
        s
    }

    /// Every line is a comment, or a name and a value that parses -- the
    /// whole of what a scraper requires. Getting it wrong is a silently
    /// empty target, not an error anyone sees.
    #[test]
    fn every_sample_line_is_a_name_and_a_number() {
        let mut out = String::new();
        write_store(&mut out, &stats());
        write_ingest(&mut out, &stats());
        write_forward(&mut out, &stats());
        let mut samples = 0;
        for line in out.lines() {
            if line.starts_with('#') {
                continue;
            }
            let (name, value) = line.rsplit_once(' ').unwrap_or_else(|| {
                panic!("no value on {line:?}");
            });
            value
                .parse::<u64>()
                .unwrap_or_else(|e| panic!("{line:?} does not end in a number: {e}"));
            assert!(
                name.starts_with("logpress_"),
                "{name:?} is not in this project's namespace"
            );
            samples += 1;
        }
        assert!(samples > 20, "only {samples} samples");
    }

    /// A second `# TYPE` for the same name makes a scraper drop the whole
    /// target.
    #[test]
    fn each_family_is_declared_exactly_once_and_before_its_samples() {
        let mut out = String::new();
        write_store(&mut out, &stats());
        write_ingest(&mut out, &stats());
        write_forward(&mut out, &stats());
        let mut declared: Vec<&str> = Vec::new();
        for line in out.lines() {
            if let Some(rest) = line.strip_prefix("# TYPE ") {
                let name = rest.split(' ').next().unwrap();
                assert!(!declared.contains(&name), "{name} declared twice");
                declared.push(name);
                continue;
            }
            if line.starts_with('#') {
                continue;
            }
            let name = line.split(['{', ' ']).next().unwrap();
            assert!(
                declared.contains(&name),
                "{name} has a sample before its # TYPE"
            );
        }
    }

    /// The label a scraper reads back has to be the value that went in.
    #[test]
    fn a_version_carrying_a_quote_is_escaped_rather_than_written_raw() {
        assert_eq!(escape(r#"0.1.0 ("odd")"#), r#"0.1.0 (\"odd\")"#);
        assert_eq!(escape("a\\b"), "a\\\\b");
        assert_eq!(escape("two\nlines"), "two\\nlines");
    }

    /// The severity label set is the store's own band table, so a band added
    /// there cannot go missing here.
    #[test]
    fn every_severity_band_gets_a_sample() {
        let mut out = String::new();
        write_ingest(&mut out, &stats());
        for band in SEVERITY_BANDS {
            let want = format!("severity=\"{}\"", band.to_ascii_lowercase());
            assert!(out.contains(&want), "no sample for {band}: {out}");
        }
        assert!(out.contains("logpress_capture_dropped_lines_total{severity=\"error\"} 11"));
    }

    #[test]
    fn an_empty_data_directory_scrapes_as_a_store_that_is_not_there_yet() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let text = render(tmp.path(), &Storage::default(), "0.0.0-test").expect("render");
        assert!(text.contains("logpress_store_present 0"), "{text}");
        assert!(
            text.contains("logpress_build_info{version=\"0.0.0-test\"} 1"),
            "{text}"
        );
        // Nothing was read, so nothing may be reported.
        assert!(!text.contains("logpress_store_events"), "{text}");
    }

    /// A zero-length window is not a cache: every read misses.
    #[test]
    fn the_window_is_what_decides_whether_the_store_is_read_again() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let m = Metrics::with_window(Duration::from_secs(3600));
        let first = m
            .text(tmp.path(), &Storage::default(), "v1")
            .expect("first");
        let second = m
            .text(tmp.path(), &Storage::default(), "v2")
            .expect("second");
        // Same Arc, so the second scrape did not re-render -- which is also
        // why it still says v1.
        assert!(Arc::ptr_eq(&first, &second));

        let m = Metrics::with_window(Duration::ZERO);
        let a = m.text(tmp.path(), &Storage::default(), "v1").expect("a");
        let b = m.text(tmp.path(), &Storage::default(), "v2").expect("b");
        assert!(!Arc::ptr_eq(&a, &b));
        assert!(b.contains("v2"), "{b}");
    }

    /// Readiness is about the store, so it must fail where a query would.
    #[test]
    fn a_directory_with_no_store_in_it_is_not_ready() {
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(readiness(tmp.path(), &Storage::default()).is_err());
    }
}
