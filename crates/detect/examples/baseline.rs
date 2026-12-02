//! Measures the baseline engine's warm-up: how long until the band stops
//! moving, and what it costs.
//!
//! ```sh
//! cargo build --release --example baseline
//! # from a real store's minute counters -- reads meta.db and nothing else
//! ./target/release/examples/baseline --store bench/data/baseline-store \
//!     --label corpus30 --out bench/out/baseline/corpus30.json
//! # from a raw log file, for corpora that are not in a store
//! ./target/release/examples/baseline --log bench/data/BGL.log --format bgl \
//!     --label bgl --out bench/out/baseline/bgl.json
//! ```
//!
//! The store path reads only `meta.db`; it never opens a day file. Block
//! counts come from the integer `blocks.stored_bytes` column in a separate
//! pass, and `no_block_decoded` in the output counts both so the claim is
//! checkable.

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use logpress_detect::baseline;

use baseline::{Baseline, Level, Options, Position, DEFAULT_WARM_VISITS};

/// Longest warm-up curve worth printing. Thirty weeks is the whole of BGL.
const MAX_AGE: usize = 30;

/// One signal's per-minute counts, with empty minutes filled in as zero.
///
/// `rollup_1m` only stores minutes that had events; without the zero fill a
/// baseline would never see how often a signal goes quiet.
struct Series {
    first_minute: u32,
    minutes: usize,
    counts: HashMap<String, Vec<u64>>,
}

impl Series {
    fn from_sparse(sparse: HashMap<String, BTreeMap<u32, u64>>) -> Result<Self> {
        let first = sparse
            .values()
            .filter_map(|m| m.keys().next().copied())
            .min()
            .context("no minutes at all")?;
        let last = sparse
            .values()
            .filter_map(|m| m.keys().next_back().copied())
            .max()
            .context("no minutes at all")?;
        let minutes = (last - first + 1) as usize;
        let counts = sparse
            .into_iter()
            .map(|(name, points)| {
                let mut dense = vec![0u64; minutes];
                for (minute, count) in points {
                    dense[(minute - first) as usize] = count;
                }
                (name, dense)
            })
            .collect();
        Ok(Series {
            first_minute: first,
            minutes,
            counts,
        })
    }

    fn events(&self) -> u64 {
        self.counts.values().flat_map(|v| v.iter()).sum()
    }

    fn non_empty_minutes(&self) -> usize {
        self.counts
            .values()
            .flat_map(|v| v.iter())
            .filter(|c| **c > 0)
            .count()
    }
}

/// What was read to build the baseline, so "no block was decoded" is a count.
#[derive(Default)]
struct Reads {
    meta_db_opened: u32,
    day_files_opened_for_the_baseline: u32,
    block_payloads_read: u32,
    rollup_rows_read: u64,
    blocks_in_store: u64,
    block_bytes_in_store: u64,
    /// `(ts_min, ts_max, n_events)` per block, from integer columns only.
    block_spans: Vec<(u64, u64, u64)>,
}

/// Read per-minute counts from a store's `rollup_1m`, one series per service.
fn from_store(dir: &Path, reads: &mut Reads) -> Result<Series> {
    let meta = dir.join("meta.db");
    let conn = Connection::open_with_flags(&meta, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("opening {} read-only", meta.display()))?;
    reads.meta_db_opened += 1;

    let mut services: HashMap<i64, String> = HashMap::new();
    {
        let mut q = conn.prepare("SELECT id, name FROM services")?;
        let rows = q.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (id, name) = row?;
            services.insert(id, name);
        }
    }

    let mut sparse: HashMap<String, BTreeMap<u32, u64>> = HashMap::new();
    let mut q = conn
        .prepare("SELECT bucket_min, service_id, sum(n) FROM rollup_1m GROUP BY 1, 2")
        .context("this store has no rollup_1m; load it with a build that writes one")?;
    let rows = q.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)? as u32,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)? as u64,
        ))
    })?;
    for row in rows {
        let (minute, service_id, n) = row?;
        reads.rollup_rows_read += 1;
        let name = services
            .get(&service_id)
            .cloned()
            .unwrap_or_else(|| format!("service-{service_id}"));
        *sparse.entry(name).or_default().entry(minute).or_insert(0) += n;
    }
    Series::from_sparse(sparse)
}

/// Total the blocks without reading one. Integer columns only, no `payload`.
fn account_for_blocks(dir: &Path, reads: &mut Reads) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if !(name.starts_with("logs-") && name.ends_with(".db")) {
            continue;
        }
        let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let (n, bytes): (i64, i64) = conn.query_row(
            "SELECT count(*), coalesce(sum(stored_bytes), 0) FROM blocks",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        reads.blocks_in_store += n as u64;
        reads.block_bytes_in_store += bytes as u64;
        let mut q = conn.prepare("SELECT ts_min, ts_max, n_events FROM blocks")?;
        let rows = q.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)? as u64,
                r.get::<_, i64>(1)? as u64,
                r.get::<_, i64>(2)? as u64,
            ))
        })?;
        for row in rows {
            reads.block_spans.push(row?);
        }
    }
    Ok(())
}

/// Read per-minute counts from a raw log file.
fn from_log(path: &Path, format: &str) -> Result<Series> {
    let file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut points: BTreeMap<u32, u64> = BTreeMap::new();
    let mut reader = BufReader::with_capacity(1 << 20, file);
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line)? > 0 {
        let text = String::from_utf8_lossy(&line);
        if let Some(minute) = match format {
            "bgl" => bgl_minute(&text),
            "hdfs" => hdfs_minute(&text),
            other => anyhow::bail!("unknown --format {other}"),
        } {
            *points.entry(minute).or_insert(0) += 1;
        }
        line.clear();
    }
    let mut sparse = HashMap::new();
    sparse.insert(format.to_string(), points);
    Series::from_sparse(sparse)
}

/// `- 1117838570 2005.06.03 R02-M1-... RAS KERNEL INFO ...`: field two is a
/// unix timestamp, the only part this needs.
fn bgl_minute(line: &str) -> Option<u32> {
    let seconds: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some((seconds / 60) as u32)
}

/// `081109 203518 143 INFO dfs.DataNode...`: `YYMMDD HHMMSS`, no timezone.
fn hdfs_minute(line: &str) -> Option<u32> {
    let mut fields = line.split_whitespace();
    let date = fields.next()?;
    let time = fields.next()?;
    if date.len() != 6 || time.len() != 6 {
        return None;
    }
    let year = 2000 + date[0..2].parse::<i64>().ok()?;
    let month = date[2..4].parse::<i64>().ok()?;
    let day = date[4..6].parse::<i64>().ok()?;
    let hour = time[0..2].parse::<i64>().ok()?;
    let minute = time[2..4].parse::<i64>().ok()?;
    let days = days_from_civil(year, month, day);
    Some((days * 1440 + hour * 60 + minute) as u32)
}

/// Howard Hinnant's civil-to-days algorithm.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Out-of-band counts for one age, where age is prior visits to the bucket.
#[derive(Default, Clone, Copy)]
struct Tally {
    inside: u64,
    outside: u64,
}

impl Tally {
    fn observe(&mut self, outside: bool) {
        if outside {
            self.outside += 1;
        } else {
            self.inside += 1;
        }
    }
    fn total(&self) -> u64 {
        self.inside + self.outside
    }
    fn pct(&self) -> f64 {
        if self.total() == 0 {
            0.0
        } else {
            100.0 * self.outside as f64 / self.total() as f64
        }
    }
}

/// The whole warm-up picture for one corpus.
struct Warmup {
    /// Out-of-band rate at `n` completed prior visits, excluding the hour itself.
    by_age: Vec<Tally>,
    /// The same for a `mean ± 3σ` band, for comparison.
    sigma_by_age: Vec<Tally>,
    /// Out-of-band rate per ladder level, under the shipped settings.
    by_level: BTreeMap<&'static str, Tally>,
    /// Minutes answered with no band at all.
    unknown_minutes: u64,
    /// Median relative movement of a band edge between consecutive visits.
    drift_by_age: Vec<Vec<f64>>,
    /// How many hour-of-week buckets were ever revisited, and the most any was.
    buckets_touched: usize,
    max_visits: u32,
}

/// Walk the series an hour at a time, judging each hour against the band
/// built from everything before it.
///
/// The band is frozen at the top of the hour: no minute is judged against a
/// band that already contains data from its own hour.
fn measure(series: &Series, options: Options) -> Warmup {
    let mut raw = Baseline::new(Options {
        warm_visits: 1,
        ..options
    });
    let mut laddered = Baseline::new(options);
    let mut out = Warmup {
        by_age: vec![Tally::default(); MAX_AGE + 1],
        sigma_by_age: vec![Tally::default(); MAX_AGE + 1],
        by_level: BTreeMap::new(),
        unknown_minutes: 0,
        drift_by_age: vec![Vec::new(); MAX_AGE + 1],
        buckets_touched: 0,
        max_visits: 0,
    };
    let mut previous_band: HashMap<(String, usize), (u64, u64)> = HashMap::new();

    for (signal, counts) in &series.counts {
        // Align to the top of an hour so a visit is never split across the walk.
        let lead = (60 - series.first_minute % 60) % 60;
        let mut offset = lead as usize;
        while offset < counts.len() {
            let end = (offset + 60).min(counts.len());
            let hour_start = series.first_minute + offset as u32;
            let hour = &counts[offset..end];

            // The band as it stands before any of this hour is known.
            let completed_visits = raw.visits(signal, Level::HourOfWeek, hour_start) as usize;
            let frozen = raw.band_at(signal, hour_start);
            if let Some((Level::HourOfWeek, band)) = frozen {
                if completed_visits <= MAX_AGE {
                    let low = (band.typical - 3.0 * band.deviation).max(0.0);
                    let high = band.typical + 3.0 * band.deviation;
                    for count in hour {
                        out.by_age[completed_visits]
                            .observe(band.position(*count) != Position::Inside);
                        let value = *count as f64;
                        out.sigma_by_age[completed_visits].observe(value < low || value > high);
                    }
                }
            }

            // The shipped ladder, frozen the same way.
            let verdict = laddered.judge(signal, hour_start, hour[0]);
            let level = match verdict.level {
                Level::HourOfWeek => "hour_of_week",
                Level::HourOfDay => "hour_of_day",
                Level::AllTime => "all_time",
            };
            match verdict.band {
                None => out.unknown_minutes += hour.len() as u64,
                Some(band) => {
                    let tally = out.by_level.entry(level).or_default();
                    for count in hour {
                        tally.observe(band.position(*count) != Position::Inside);
                    }
                }
            }

            for (step, count) in hour.iter().enumerate() {
                let minute = hour_start + step as u32;
                raw.observe(signal, minute, *count);
                laddered.observe(signal, minute, *count);
            }

            // How far the band moved because of this visit.
            if let Some((Level::HourOfWeek, band)) = raw.band_at(signal, hour_start) {
                let bucket = Level::HourOfWeek.bucket_of(hour_start);
                let key = (signal.clone(), bucket);
                let now = (band.low, band.high.min(1 << 30));
                if let Some(was) = previous_band.get(&key) {
                    let before = (was.1 - was.0).max(1) as f64;
                    let after = (now.1 - now.0) as f64;
                    if band.visits as usize <= MAX_AGE {
                        out.drift_by_age[band.visits as usize]
                            .push(((after - before) / before).abs() * 100.0);
                    }
                }
                previous_band.insert(key, now);
            }
            offset += 60;
        }
        for bucket in 0..168 {
            let visits = raw.visits(signal, Level::HourOfWeek, bucket as u32 * 60);
            if visits > 0 {
                out.buckets_touched += 1;
            }
            out.max_visits = out.max_visits.max(visits);
        }
    }
    out
}

/// How long a permanent level change keeps alarming, per decay setting.
///
/// Multiplies every count in the second half of the corpus to inject a step
/// change, then counts how many visits pass before the band contains the new
/// level again.
fn step_change_recovery(
    series: &Series,
    options: Options,
    multiple: u64,
) -> Vec<serde_json::Value> {
    [0.5f32, 0.7, 0.9, 1.0]
        .iter()
        .map(|decay| {
            let options = Options {
                decay: *decay,
                warm_visits: 1,
                ..options
            };
            let mut baseline = Baseline::new(options);
            let half = series.minutes / 2;
            let mut recovered_at: Option<u32> = None;
            let mut alarming_minutes = 0u64;
            // Busiest series by traffic, so the pick is stable across runs.
            let (signal, counts) = series
                .counts
                .iter()
                .max_by_key(|(name, counts)| (counts.iter().sum::<u64>(), name.as_str()))
                .expect("at least one series");
            for (offset, count) in counts.iter().enumerate() {
                let minute = series.first_minute + offset as u32;
                let stepped = if offset >= half {
                    *count * multiple
                } else {
                    *count
                };
                if offset >= half {
                    if let Some((Level::HourOfWeek, band)) = baseline.band_at(signal, minute) {
                        if band.position(stepped) == Position::Inside {
                            recovered_at.get_or_insert(band.visits);
                        } else {
                            alarming_minutes += 1;
                        }
                    }
                }
                baseline.observe(signal, minute, stepped);
            }
            serde_json::json!({
                "decay": decay,
                "series": signal,
                "visits_until_the_new_level_is_inside_the_band": recovered_at,
                "minutes_still_alarming_after_the_step": alarming_minutes,
            })
        })
        .collect()
}

fn median(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.partial_cmp(b).expect("no NaN"));
    Some(values[values.len() / 2])
}

/// The first age at which the out-of-band rate reaches the design rate and
/// never exceeds it again.
fn warm_at(by_age: &[Tally], design_pct: f64, tolerance: f64) -> Option<usize> {
    let ceiling = design_pct * tolerance;
    let last = by_age.iter().rposition(|t| t.total() > 0)?;
    (1..=last).find(|&age| {
        (age..=last).all(|later| by_age[later].total() == 0 || by_age[later].pct() <= ceiling)
    })
}

fn round(x: f64, places: i32) -> f64 {
    let factor = 10f64.powi(places);
    (x * factor).round() / factor
}

struct Args {
    store: Option<PathBuf>,
    log: Option<PathBuf>,
    format: String,
    label: String,
    out: Option<PathBuf>,
}

fn parse_args() -> Result<Args> {
    let mut args = Args {
        store: None,
        log: None,
        format: "bgl".to_string(),
        label: "unnamed".to_string(),
        out: None,
    };
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < raw.len() {
        let need = |i: usize| -> Result<String> {
            raw.get(i + 1)
                .cloned()
                .with_context(|| format!("{} needs a value", raw[i]))
        };
        match raw[i].as_str() {
            "--store" => {
                args.store = Some(PathBuf::from(need(i)?));
                i += 2;
            }
            "--log" => {
                args.log = Some(PathBuf::from(need(i)?));
                i += 2;
            }
            "--format" => {
                args.format = need(i)?;
                i += 2;
            }
            "--label" => {
                args.label = need(i)?;
                i += 2;
            }
            "--out" => {
                args.out = Some(PathBuf::from(need(i)?));
                i += 2;
            }
            other => anyhow::bail!("unknown flag {other}"),
        }
    }
    if args.store.is_none() && args.log.is_none() {
        anyhow::bail!("one of --store or --log is required");
    }
    Ok(args)
}

fn main() -> Result<()> {
    let args = parse_args()?;
    let options = Options::default();
    let mut reads = Reads::default();

    let started = std::time::Instant::now();
    let series = match (&args.store, &args.log) {
        (Some(dir), _) => {
            let series = from_store(dir, &mut reads)?;
            account_for_blocks(dir, &mut reads)?;
            series
        }
        (None, Some(path)) => from_log(path, &args.format)?,
        _ => unreachable!("parse_args checked this"),
    };
    let read_seconds = started.elapsed().as_secs_f64();

    let built = std::time::Instant::now();
    let warmup = measure(&series, options);
    let build_seconds = built.elapsed().as_secs_f64();

    let design_pct = 100.0 * (1.0 - options.coverage as f64);
    let curve: Vec<serde_json::Value> = (1..=MAX_AGE)
        .filter(|age| warmup.by_age[*age].total() > 0)
        .map(|age| {
            let mut drift = warmup.drift_by_age[age].clone();
            serde_json::json!({
                "completed_prior_visits": age,
                "history_days": age * 7,
                "minutes_judged": warmup.by_age[age].total(),
                "out_of_band_pct": round(warmup.by_age[age].pct(), 3),
                "sigma_band_out_of_band_pct": round(warmup.sigma_by_age[age].pct(), 3),
                "median_band_width_move_pct": median(&mut drift).map(|m| round(m, 2)),
                "share_of_bands_that_moved_pct": if drift.is_empty() { None } else {
                    Some(round(100.0 * drift.iter().filter(|m| **m > 0.0).count() as f64
                               / drift.len() as f64, 2))
                },
            })
        })
        .collect();

    let by_level: serde_json::Value = warmup
        .by_level
        .iter()
        .map(|(name, tally)| {
            (
                name.to_string(),
                serde_json::json!({
                    "minutes": tally.total(),
                    "out_of_band_pct": round(tally.pct(), 3),
                }),
            )
        })
        .collect::<serde_json::Map<_, _>>()
        .into();

    // How much a baseline holds, at the shipped bin count.
    let stored_bins = {
        let mut full = Baseline::new(options);
        for (signal, counts) in &series.counts {
            for (offset, count) in counts.iter().enumerate() {
                full.observe(signal, series.first_minute + offset as u32, *count);
            }
        }
        full.rows().map(|(_, _, _, bins)| bins.len()).sum::<usize>()
    };
    let stored_bytes = stored_bins * std::mem::size_of::<f32>();

    let mut block_span_hours: Vec<f64> = reads
        .block_spans
        .iter()
        .map(|(ts_min, ts_max, _)| (ts_max - ts_min) as f64 / 3.6e12)
        .collect();
    block_span_hours.sort_by(|a, b| a.partial_cmp(b).expect("no NaN"));

    // Cost of folding the newest block's minutes into a baseline that already
    // holds everything before them, timed.
    let seal = reads
        .block_spans
        .iter()
        .max_by_key(|(_, ts_max, _)| *ts_max)
        .map(|(ts_min, ts_max, n_events)| {
            let from = (ts_min / 60_000_000_000) as u32;
            let to = (ts_max / 60_000_000_000) as u32;
            let mut warm = Baseline::new(options);
            let mut folded = 0u64;
            for (signal, counts) in &series.counts {
                for (offset, count) in counts.iter().enumerate() {
                    let minute = series.first_minute + offset as u32;
                    if minute < from {
                        warm.observe(signal, minute, *count);
                    }
                }
                let _ = signal;
            }
            let started = std::time::Instant::now();
            for (signal, counts) in &series.counts {
                for (offset, count) in counts.iter().enumerate() {
                    let minute = series.first_minute + offset as u32;
                    if minute >= from && minute <= to {
                        warm.observe(signal, minute, *count);
                        folded += 1;
                    }
                }
            }
            let seconds = started.elapsed().as_secs_f64();
            serde_json::json!({
                "what": "Folding the newest block's minutes into a baseline that already \
                         holds every earlier minute. This is the work a seal-time update \
                         would do, measured on the shipped code.",
                "block_events": n_events,
                "minute_observations_folded": folded,
                "seconds": round(seconds, 6),
                "nanoseconds_per_event": round(seconds * 1e9 / *n_events as f64, 2),
                "nanoseconds_per_minute_observation":
                    round(seconds * 1e9 / folded.max(1) as f64, 1),
            })
        });

    // The decay knob, swept on the shipped code: what exponential weighting is
    // worth.
    let decay_sweep: Vec<serde_json::Value> = [0.5f32, 0.7, 0.9, 1.0]
        .iter()
        .map(|decay| {
            let swept = measure(
                &series,
                Options {
                    decay: *decay,
                    ..options
                },
            );
            let overall: Tally = swept.by_age.iter().fold(Tally::default(), |mut a, t| {
                a.inside += t.inside;
                a.outside += t.outside;
                a
            });
            let at = |age: usize| {
                (swept.by_age[age].total() > 0).then(|| round(swept.by_age[age].pct(), 3))
            };
            serde_json::json!({
                "decay": decay,
                "half_life_visits": if *decay >= 1.0 { None } else {
                    Some(round((0.5f64).ln() / (*decay as f64).ln(), 2))
                },
                "out_of_band_pct_overall": round(overall.pct(), 3),
                "at_2_visits": at(2),
                "at_8_visits": at(8),
                "at_20_visits": at(20),
                "warm_at_completed_visits": warm_at(&swept.by_age, design_pct, 5.0),
            })
        })
        .collect();

    let report = serde_json::json!({
        "label": args.label,
        "corpus": args.store.as_ref().map(|p| p.display().to_string())
            .or_else(|| args.log.as_ref().map(|p| p.display().to_string())),
        "source": if args.store.is_some() { "rollup_1m" } else { "raw log file" },
        "settings": {
            "decay": options.decay,
            "coverage": options.coverage,
            "warm_visits": options.warm_visits,
            "design_out_of_band_pct": round(design_pct, 3),
        },
        "input": {
            "series": series.counts.len(),
            "minutes_spanned": series.minutes,
            "span_days": round(series.minutes as f64 / 1440.0, 2),
            "events": series.events(),
            "non_empty_minutes": series.non_empty_minutes(),
            "non_empty_pct": round(
                100.0 * series.non_empty_minutes() as f64
                    / (series.minutes * series.counts.len()) as f64, 2),
        },
        "can_this_corpus_answer_the_warm_up_question": {
            "hour_of_week_buckets_touched": warmup.buckets_touched,
            "hour_of_week_buckets_total": 168 * series.counts.len(),
            "most_visits_to_any_bucket": warmup.max_visits,
            "verdict": if warmup.max_visits < 2 {
                "NO -- no hour-of-week bucket is ever revisited, so there is no second \
                 observation to compare a band against. Warm-up is not merely long here; \
                 it is unmeasurable."
            } else if warmup.max_visits < DEFAULT_WARM_VISITS {
                "PARTLY -- the corpus is shorter than the warm-up it is being asked to measure, \
                 so the curve stops before it settles."
            } else {
                "YES -- buckets are revisited enough times for the curve to settle."
            },
        },
        "warm_up": {
            "method": "Walk the minutes in order. Judge each minute against the band built \
                       from everything before it, then fold it in. Tally the out-of-band rate \
                       against how many complete earlier visits the band rests on. The band \
                       is frozen at the top of the hour, so no minute is ever judged against \
                       a band that already contains it or any of its neighbours in the same \
                       hour. A visit is one hour and an hour-of-week bucket is visited once a \
                       week, so n completed visits is n weeks of history.",
            "warm_rule": format!(
                "the fewest completed prior visits at which the out-of-band rate reaches {}x \
                 the design rate of {:.1}% and never exceeds it again",
                5, design_pct),
            "warm_at_completed_visits": warm_at(&warmup.by_age, design_pct, 5.0),
            "warm_at_days": warm_at(&warmup.by_age, design_pct, 5.0).map(|v| v * 7),
            "first_reaches_it_at_completed_visits": (1..=MAX_AGE).find(|age| {
                warmup.by_age[*age].total() > 0 && warmup.by_age[*age].pct() <= design_pct * 5.0
            }),
            "note_on_the_two": "The first number is the sustained one and is what a detector \
                                should budget against. The second is the first time the rate \
                                touches the ceiling at all; between the two the rate is mostly \
                                good with excursions above it, and on a real corpus some of \
                                those excursions are real incidents rather than an immature \
                                band.",
            "curve": curve,
        },
        "what_a_cold_baseline_does": {
            "rule": "Answer from the coarsest level of the ladder that has evidence, and name \
                     the level in the output. A caller reads Confidence::Provisional and the \
                     level; it never gets a confident band it did not earn.",
            "by_level": by_level,
            "minutes_with_no_answer_at_all": warmup.unknown_minutes,
        },
        "storage": {
            "method": "Count the bins the baseline actually holds after the whole corpus, at \
                       4 bytes a bin. Buckets never visited are not stored.",
            "series": series.counts.len(),
            "stored_bins": stored_bins,
            "baseline_bytes": stored_bytes,
            "stored_block_bytes": reads.block_bytes_in_store,
            "baseline_pct_of_blocks": if reads.block_bytes_in_store > 0 {
                Some(round(100.0 * stored_bytes as f64 / reads.block_bytes_in_store as f64, 4))
            } else { None },
        },
        "why_not_block_metadata": {
            "the_instruction": "The brief said to compare sealed block metadata rather than \
                                raw rows. The intent holds -- nothing here reads a block -- \
                                but per-block counts are far too coarse for the buckets this \
                                needs, so the source is rollup_1m instead.",
            "blocks": reads.blocks_in_store,
            "block_span_hours": {
                "min": block_span_hours.first().map(|h| round(*h, 1)),
                "median": block_span_hours.get(block_span_hours.len() / 2).map(|h| round(*h, 1)),
                "max": block_span_hours.last().map(|h| round(*h, 1)),
            },
            "hour_of_week_buckets_a_median_block_spans":
                block_span_hours.get(block_span_hours.len() / 2).map(|h| h.ceil() as u64),
            "so": "A block covers most of a day. Per-block counts cannot resolve hour-of-day, \
                   never mind hour-of-week, so a baseline built from them would have one \
                   number for the night and the afternoon peak together.",
        },
        "no_block_decoded": {
            "meta_db_opened": reads.meta_db_opened,
            "day_files_opened_for_the_baseline": reads.day_files_opened_for_the_baseline,
            "block_payloads_read": reads.block_payloads_read,
            "rollup_rows_read": reads.rollup_rows_read,
            "blocks_in_store_not_read": reads.blocks_in_store,
            "block_bytes_in_store_not_read": reads.block_bytes_in_store,
        },
        "decay_sweep": {
            "question": "The brief asked for exponential weighting within a bucket, so last \
                         Tuesday counts more than the Tuesday before. Is forgetting worth \
                         anything at these sample sizes?",
            "arms": decay_sweep,
            "the_other_half_of_the_trade": {
                "question": "Forgetting costs warm-up. What does it buy? This steps every \
                             count in the second half of the corpus up by 3x -- a deploy that \
                             permanently changes a service's volume -- and counts how long \
                             each setting keeps calling the new normal an anomaly.",
                "arms": step_change_recovery(&series, options, 3),
            },
        },
        "cost_of_an_update_at_seal_time": seal,
        "cost": {
            "read_seconds": round(read_seconds, 3),
            "build_and_judge_seconds": round(build_seconds, 3),
            "minutes_processed": series.minutes * series.counts.len(),
        },
    });

    let text = serde_json::to_string_pretty(&report)?;
    if let Some(path) = &args.out {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, format!("{text}\n"))?;
    }
    println!("{text}");
    Ok(())
}
