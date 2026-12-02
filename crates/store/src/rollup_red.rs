//! Rate and errors per service, and the per-minute series a detector trains on.
//!
//! The same rows [`Store::rollup_query`] reads, cut the other way: grouped by
//! service for a dashboard, or kept at minute grain for a detector that needs
//! months of history without opening a day file.
//!
//! Why there is no duration in any of it is on [`RedAnswer`].

use super::buckets::answered_buckets;
use super::{RollupReach, Store};
use anyhow::Result;
use logpress_util::time::day_start_nanos;
use rusqlite::params;

/// Every minute of every service, as a detector needs to see it.
///
/// The same rows [`Store::red_query`] reads, cut the other way: one row per
/// minute per service, so a detector can compare a minute against its history
/// without scanning once per service.
#[derive(Debug, Clone, Copy)]
pub struct SeriesQuery {
    pub since_nanos: u64,
    pub until_nanos: u64,
    /// Rows at this OTLP severity number or above are counted as failures. 17
    /// is ERROR, which is also what a failed span carries.
    pub error_severity: i32,
}

/// One service's counts for one minute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeriesRow {
    pub bucket_min: u32,
    pub service: String,
    /// Rows of any severity.
    pub rows: u64,
    /// Rows at or above [`SeriesQuery::error_severity`], a subset of `rows`.
    pub errors: u64,
}

/// A dashboard's opening question: how much traffic each service is taking, and
/// how much of it is failing.
#[derive(Debug, Clone, Copy)]
pub struct RedQuery {
    pub since_nanos: u64,
    pub until_nanos: u64,
    /// Rows at this OTLP severity number or above are counted as errors. 17 is
    /// ERROR, which is also what a failed span carries.
    pub error_severity: i32,
}

/// One service's rate and error rate over the window asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedRow {
    pub service: String,
    pub rows: u64,
    pub errors: u64,
}

impl RedRow {
    /// Rows per second, over the whole minutes the window covers.
    pub fn per_second(&self, minutes: u64) -> f64 {
        self.rows as f64 / (minutes.max(1) * 60) as f64
    }

    /// Share of rows that were errors, or `None` for a service with no rows in
    /// the window (not the same as a clean one).
    pub fn error_fraction(&self) -> Option<f64> {
        (self.rows > 0).then(|| self.errors as f64 / self.rows as f64)
    }
}

/// Rate and errors per service, and what the answer can be trusted for.
///
/// # Why there is no duration in it
///
/// `rollup_1m` is keyed by minute, service and severity; none of those
/// distinguishes a span or carries its end timestamp, so duration cannot be
/// recovered from it. There is no per-route breakdown either: a route is a
/// span attribute, not a column.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RedAnswer {
    /// One row per service that had rows in the window, busiest first.
    pub services: Vec<RedRow>,
    pub rows: u64,
    pub errors: u64,
    /// Whole minutes the window covers, which is the denominator for a rate.
    pub minutes: u64,
    pub reach: RollupReach,
}

impl Store {
    /// Rate and error rate per service, from the minute counters and nothing
    /// else.
    ///
    /// Reads the same rows [`Store::rollup_query`] does, grouped by service
    /// instead of by minute, and never opens a block. See [`RedAnswer`] for
    /// why duration is not in it.
    ///
    /// Costs what it scans: the counters are keyed by minute first, so an
    /// hour reads a few thousand rows and a month reads all of them.
    pub fn red_query(&self, q: &RedQuery) -> Result<RedAnswer> {
        self.require_rollup()?;
        let (from, to) = answered_buckets(q.since_nanos, q.until_nanos);
        // Cached: a dashboard issues this shape on a timer.
        let mut stmt = self.meta.prepare_cached(
            "SELECT s.name, sum(r.n), sum(CASE WHEN r.severity >= ?3 THEN r.n ELSE 0 END)
               FROM rollup_1m r JOIN services s ON s.id = r.service_id
              WHERE r.bucket_min >= ?1 AND r.bucket_min <= ?2
              GROUP BY r.service_id
              ORDER BY sum(r.n) DESC, s.name",
        )?;
        let mut answer = RedAnswer {
            minutes: u64::from(to.saturating_sub(from)) + 1,
            reach: RollupReach {
                counters: self.rollup_span()?,
                // From the day files' names, not their contents: retention
                // deletes a whole UTC day, the finest grain this can answer.
                raw_from: self.day_stamps()?.first().copied().map(day_start_nanos),
                deleted_through: self.deleted_through()?,
            },
            ..Default::default()
        };
        let mut rows = stmt.query(params![from as i64, to as i64, q.error_severity as i64])?;
        while let Some(r) = rows.next()? {
            let row = RedRow {
                service: r.get(0)?,
                rows: r.get::<_, i64>(1)? as u64,
                errors: r.get::<_, i64>(2)? as u64,
            };
            answer.rows += row.rows;
            answer.errors += row.errors;
            answer.services.push(row);
        }
        Ok(answer)
    }

    /// Every service's per-minute counts over a range, oldest minute first.
    ///
    /// Reads one contiguous stretch of one index and never opens a day file,
    /// so a detector can look at months of history without touching a block.
    ///
    /// Minutes a service had no rows in are absent, not zero: the caller must
    /// decide which it means, since training only on busy minutes teaches a
    /// baseline the service is never idle.
    pub fn rollup_series(&self, q: &SeriesQuery) -> Result<Vec<SeriesRow>> {
        self.require_rollup()?;
        let (from, to) = answered_buckets(q.since_nanos, q.until_nanos);
        let mut stmt = self.meta.prepare_cached(
            "SELECT r.bucket_min, s.name, sum(r.n),
                    sum(CASE WHEN r.severity >= ?3 THEN r.n ELSE 0 END)
               FROM rollup_1m r JOIN services s ON s.id = r.service_id
              WHERE r.bucket_min >= ?1 AND r.bucket_min <= ?2
              GROUP BY r.bucket_min, r.service_id
              ORDER BY r.bucket_min, s.name",
        )?;
        let mut rows = stmt.query(params![from as i64, to as i64, q.error_severity as i64])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(SeriesRow {
                bucket_min: r.get::<_, i64>(0)? as u32,
                service: r.get(1)?,
                rows: r.get::<_, i64>(2)? as u64,
                errors: r.get::<_, i64>(3)? as u64,
            });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::{minutes_of, walk_rows};
    use crate::testkit::*;
    use crate::*;
    use logpress_codec::block::ZDicts;
    use logpress_codec::column::GlobalDict;
    use logpress_codec::drain::Miner;
    use logpress_codec::keys::KeyDict;
    use logpress_config::Storage;
    use std::collections::BTreeMap;

    #[test]
    fn a_red_answer_matches_a_full_scan_service_by_service() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        let rows = rollup_corpus(&mut st, &mut fx, 3, 400);
        let span = 3 * 400 * 20_000_000_000u64;

        let mut seed = 20_260_822u64;
        for _ in 0..100 {
            let a = ROLLUP_BASE + lcg(&mut seed) % span;
            let b = ROLLUP_BASE + lcg(&mut seed) % span;
            let (since, until) = (a.min(b), a.max(b));
            let error_severity = ROLLUP_SEVERITIES[(lcg(&mut seed) % 5) as usize];

            // Whole minutes: that is the window a rollup answer covers, so the
            // scan must be asked the same window.
            let (from, to) = (bucket_of(since), bucket_of(until));
            let scanned = scan_red(
                &st,
                &fx,
                bucket_start(from),
                bucket_start(to + 1) - 1,
                error_severity,
            );
            let answer = st
                .red_query(&RedQuery {
                    since_nanos: since,
                    until_nanos: until,
                    error_severity,
                })
                .unwrap();

            let got: BTreeMap<String, (u64, u64)> = answer
                .services
                .iter()
                .map(|r| (r.service.clone(), (r.rows, r.errors)))
                .collect();
            assert_eq!(
                got, scanned,
                "rollup and scan disagree per service at severity >= {error_severity} \
                 over buckets {from}..={to}"
            );
            assert_eq!(
                answer.rows,
                scanned.values().map(|(n, _)| n).sum::<u64>(),
                "the total has to be the rows it is reported beside"
            );
            assert_eq!(answer.errors, scanned.values().map(|(_, n)| n).sum::<u64>());
            assert_eq!(
                answer.minutes,
                u64::from(to - from) + 1,
                "a rate needs the number of minutes it is over"
            );
        }
        assert!(
            rows > 1000,
            "the corpus has to be big enough to be worth it"
        );
    }

    #[test]
    fn a_red_answer_survives_every_day_file_being_deleted() {
        let d = tempfile::tempdir().unwrap();
        let mut st = Store::open_with(d.path(), &Storage::default()).unwrap();
        let mut fx = Fixture::new();
        rollup_corpus(&mut st, &mut fx, 2, 300);

        let query = RedQuery {
            since_nanos: ROLLUP_BASE,
            until_nanos: ROLLUP_BASE + 600 * 20_000_000_000,
            error_severity: 17,
        };
        let before = st.red_query(&query).unwrap();
        assert_eq!(before.services.len(), ROLLUP_SERVICES.len());
        assert!(before.errors > 0 && before.errors < before.rows);

        for stamp in st.day_stamps().unwrap() {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(d.path().join(format!("logs-{stamp}.db{suffix}")));
            }
        }
        st.day = None;
        let after = st.red_query(&query).unwrap();
        assert_eq!(
            after.services, before.services,
            "the answer came out of meta.db, so deleting the blocks cannot change it"
        );
        assert!(
            after.reach.raw_is_gone(query.since_nanos),
            "an answer whose raw is gone has to say so"
        );
    }

    /// The RED gates, on a store built from a real load.
    ///
    /// ```text
    /// LOGPRESS_ROLLUP_STORE=<dir> cargo test --release -p logpress-agent \
    ///     --bin logpress -- --ignored --nocapture a_supplied_store_answers_a_dashboard
    /// ```
    #[test]
    #[ignore = "needs a store supplied through LOGPRESS_ROLLUP_STORE"]
    fn a_supplied_store_answers_a_dashboard_without_reading_a_block() {
        let Some(dir) = supplied_rollup_store() else {
            return;
        };
        let st = Store::open_readonly(&dir, &Storage::default()).unwrap();
        assert_eq!(
            st.rollup_index().unwrap(),
            RollupIndex::Current,
            "{} has no rollup",
            dir.display()
        );
        let (span_from, span_to) = st.rollup_span().unwrap().expect("an empty rollup");
        const HOUR: u64 = 3_600_000_000_000;

        // GATE 1: rate and error rate per service over the last hour, repeated
        // over different hours so it isn't one sample or one cached page.
        let mut latencies_us: Vec<u128> = Vec::new();
        let mut services = 0usize;
        let mut answered = 0u64;
        for i in 0..200u64 {
            let until = span_to - (i % 24) * HOUR;
            let q = RedQuery {
                since_nanos: until.saturating_sub(HOUR),
                until_nanos: until,
                error_severity: 17,
            };
            let t0 = std::time::Instant::now();
            let a = st.red_query(&q).unwrap();
            latencies_us.push(t0.elapsed().as_micros());
            services = services.max(a.services.len());
            answered += a.rows;
        }
        latencies_us.sort_unstable();
        let p50 = latencies_us[latencies_us.len() / 2];
        let p99 = latencies_us[latencies_us.len() * 99 / 100];
        let worst = *latencies_us.last().unwrap();
        assert!(services > 0, "no service answered");
        assert!(answered > 0, "the last day of this store holds nothing");
        // Budget: a few ms for the whole question, since a dashboard asks this
        // per panel on a timer. p99, since this runs on a shared machine.
        assert!(
            p99 < 5_000,
            "rate and errors per service over an hour took {p99} us at p99, over the 5 ms budget"
        );

        // GATE 2: a hundred windows, per service, rollup against a full decode
        // of every block. Exact equality, never closeness.
        let templates = Miner::restore(Default::default(), st.load_templates().unwrap()).unwrap();
        let keys = KeyDict::restore(st.load_keys().unwrap());
        let mut dicts = ZDicts::default();
        for (id, role, vtype, data) in st.load_zdicts().unwrap() {
            dicts.insert(id, data);
            dicts.assign(role, vtype, id);
        }
        let fx = Fixture {
            miner: templates,
            keys,
            dicts,
            global: GlobalDict::restore(st.load_global_dict().unwrap()),
        };

        let mut seed = 20_260_822u64;
        let span = span_to - span_from;
        let windows: Vec<(u64, u64, i32)> = (0..100)
            .map(|_| {
                let a = span_from + lcg(&mut seed) % span;
                let width = (1 + lcg(&mut seed) % 120) * 60_000_000_000;
                let severity = [1i32, 5, 9, 13, 17, 21][(lcg(&mut seed) % 6) as usize];
                (a, (a + width).min(span_to), severity)
            })
            .collect();

        let scan_started = std::time::Instant::now();
        let scanned = scan_red_windows(&st, &fx, &windows);
        let scan_ms = scan_started.elapsed().as_secs_f64() * 1000.0;

        let mut compared_services = 0u64;
        let mut compared_rows = 0u64;
        for ((since, until, error_severity), scanned) in windows.iter().zip(&scanned) {
            let answer = st
                .red_query(&RedQuery {
                    since_nanos: *since,
                    until_nanos: *until,
                    error_severity: *error_severity,
                })
                .unwrap();
            let got: BTreeMap<String, (u64, u64)> = answer
                .services
                .iter()
                .map(|r| (r.service.clone(), (r.rows, r.errors)))
                .collect();
            assert_eq!(
                &got,
                scanned,
                "rollup and scan disagree per service at severity >= {error_severity} \
                 over buckets {}..={}",
                bucket_of(*since),
                bucket_of(*until)
            );
            compared_services += got.len() as u64;
            compared_rows += answer.rows;
        }

        // What the write path does not pay: reading every block back and
        // bucketing it a second time. The seal hands both over.
        let mut walk_ns = 0u128;
        let mut bucket_ns = 0u128;
        let mut walked = 0u64;
        for stamp in st.day_stamps().unwrap() {
            let conn = st.open_day_readonly(stamp).unwrap();
            let mut q = conn
                .prepare("SELECT payload FROM blocks ORDER BY id")
                .unwrap();
            let mut r = q.query([]).unwrap();
            while let Some(row) = r.next().unwrap() {
                let payload: Vec<u8> = row.get(0).unwrap();
                let t0 = std::time::Instant::now();
                let block = walk_rows(&payload, fx.tables()).unwrap();
                walk_ns += t0.elapsed().as_nanos();
                let t1 = std::time::Instant::now();
                let walk = minutes_of(&block);
                bucket_ns += t1.elapsed().as_nanos();
                walked += walk.rows;
            }
        }

        println!(
            "RED_GATES {{\"red_query_us\":{{\"p50\":{p50},\"p99\":{p99},\"worst\":{worst},\
             \"n\":200}},\"services\":{services},\
             \"equality\":{{\"windows\":100,\"service_rows_compared\":{compared_services},\
             \"events_compared\":{compared_rows},\"scan_ms\":{scan_ms:.0}}},\
             \"write_path_walk_removed_ns_per_event\":{{\"decode_walk\":{:.0},\
             \"minute_buckets\":{:.0}}},\"blocks_walked_rows\":{walked}}}",
            walk_ns as f64 / walked.max(1) as f64,
            bucket_ns as f64 / walked.max(1) as f64,
        );
    }
}
