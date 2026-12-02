//! Measures the detectors: what they find, how much, and whether making the
//! baseline's confidence visible changes the card order.
//!
//! The same findings are ranked twice: once with the confidence flag as the
//! baseline reported it, once with every finding claiming a warm band.
//!
//! ```sh
//! cargo build --release --example detect
//! ./target/release/examples/detect --log bench/data/BGL.log \
//!     --label bgl --out bench/out/detect/bgl.json
//! python3 bench/detect/report.py
//! ```
//!
//! Runs against BGL, the only corpus here long enough to measure hour-of-week
//! warm-up. BGL is a supercomputer's hardware RAS log, not a web service: its
//! alert labels are hardware faults, not paged incidents.

use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader};
use std::path::PathBuf;

use logpress_detect::baseline::{self, Baseline};
// `rules` under the name the rest of this file already calls it.
use findings::{Evidence, Finding, Inputs, Suppressions};
use logpress_detect::findings;
use logpress_detect::rules as detect;
use logpress_detect::rules::{densify, judge_forward, Class, Watched};

/// The OTLP severity number at or above which a row is a failure.
const ERROR: i32 = 17;

/// Cards a person is handed per hour. The reducer's own default.
const MAX_CARDS: usize = 10;

/// One corpus, read once into everything the measurement needs.
#[derive(Default)]
struct Corpus {
    /// `service -> minute -> rows`, over every line.
    rows: HashMap<String, BTreeMap<u32, u64>>,
    /// `service -> minute -> rows at ERROR or above`.
    failures: HashMap<String, BTreeMap<u32, u64>>,
    /// The same two, with every line the corpus labelled as an alert removed,
    /// so a volume spike made of alert lines cannot be read as its own prediction.
    quiet_rows: HashMap<String, BTreeMap<u32, u64>>,
    quiet_failures: HashMap<String, BTreeMap<u32, u64>>,
    /// Minutes holding at least one line the corpus labelled as an alert.
    alert_minutes: BTreeSet<u32>,
    /// Every minute that held any line at all.
    busy_minutes: BTreeSet<u32>,
    lines: u64,
    labelled_lines: u64,
    first_minute: u32,
    last_minute: u32,
}

/// `- 1117838570 2005.06.03 R02-M1-N0-C:J12-U11 ... RAS KERNEL INFO message`
///
/// Field 0 is the corpus's own alert label, `-` for a line it did not flag.
/// Field 1 is a unix timestamp. Field 7 is the subsystem, which is the closest
/// thing this corpus has to a service, and field 8 is the severity word.
fn read_bgl(path: &PathBuf) -> Result<Corpus> {
    let file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut reader = BufReader::with_capacity(1 << 20, file);
    let mut line = Vec::new();
    let mut c = Corpus {
        first_minute: u32::MAX,
        ..Default::default()
    };
    while reader.read_until(b'\n', &mut line)? > 0 {
        let text = String::from_utf8_lossy(&line);
        let mut f = text.split_whitespace();
        let (Some(label), Some(seconds)) = (f.next(), f.next()) else {
            line.clear();
            continue;
        };
        let Ok(seconds) = seconds.parse::<u64>() else {
            line.clear();
            continue;
        };
        let minute = (seconds / 60) as u32;
        let service = f.nth(5).unwrap_or("UNKNOWN").to_string();
        let severity = severity_of(f.next().unwrap_or("INFO"));
        let alert = label != "-";

        c.lines += 1;
        c.first_minute = c.first_minute.min(minute);
        c.last_minute = c.last_minute.max(minute);
        c.busy_minutes.insert(minute);
        *c.rows
            .entry(service.clone())
            .or_default()
            .entry(minute)
            .or_insert(0) += 1;
        let fails = c.failures.entry(service.clone()).or_default();
        *fails.entry(minute).or_insert(0) += u64::from(severity >= ERROR);
        if alert {
            c.labelled_lines += 1;
            c.alert_minutes.insert(minute);
        } else {
            *c.quiet_rows
                .entry(service.clone())
                .or_default()
                .entry(minute)
                .or_insert(0) += 1;
            let fails = c.quiet_failures.entry(service).or_default();
            *fails.entry(minute).or_insert(0) += u64::from(severity >= ERROR);
        }
        line.clear();
    }
    anyhow::ensure!(c.lines > 0, "{} held no lines", path.display());
    Ok(c)
}

fn severity_of(word: &str) -> i32 {
    match word {
        "FATAL" => 21,
        "ERROR" | "SEVERE" => 17,
        "WARNING" => 13,
        _ => 9,
    }
}

/// Everything one pass over one pile produced.
struct Pass {
    findings: Vec<Finding>,
    /// Nanoseconds spent judging, and minutes judged.
    judge_nanos: u128,
    minutes_judged: u64,
}

/// Run both counter detectors over every service, forward in time.
///
/// Uses the shipped [`judge_forward`]: each hour is judged against a band
/// holding nothing from that hour, then folded in.
fn run_detectors(
    rows: &HashMap<String, BTreeMap<u32, u64>>,
    failures: &HashMap<String, BTreeMap<u32, u64>>,
    options: baseline::Options,
) -> Pass {
    let mut base = Baseline::new(options);
    let mut out = Vec::new();
    let mut minutes_judged = 0u64;
    let started = std::time::Instant::now();

    let mut services: Vec<&String> = rows.keys().collect();
    services.sort();
    for (id, service) in services.into_iter().enumerate() {
        let dense = densify(&rows[service]);
        minutes_judged += dense.len() as u64;
        let w = Watched::counts(service.clone(), id as u32, Class::Volume, "rows a minute");
        judge_forward(&mut base, &w, &dense, 0, &mut out);

        if let Some(f) = failures.get(service) {
            let dense = densify(f);
            minutes_judged += dense.len() as u64;
            let w = Watched::counts(
                format!("{service} failures"),
                id as u32,
                Class::Failures,
                "failures a minute",
            );
            judge_forward(&mut base, &w, &dense, 0, &mut out);
        }
    }
    Pass {
        judge_nanos: started.elapsed().as_nanos(),
        minutes_judged,
        findings: out,
    }
}

/// The same findings with every one of them claiming a warm band.
///
/// Only the provisional flag changes; the numbers are identical.
fn as_if_always_warm(findings: &[Finding]) -> Vec<Finding> {
    findings
        .iter()
        .map(|f| {
            let mut f = f.clone();
            if let Evidence::Rate { provisional, .. } = &mut f.evidence {
                *provisional = false;
            }
            f
        })
        .collect()
}

/// One hour's ranked list.
struct Hour {
    hour: u32,
    findings: usize,
    cards: usize,
    /// The lead subject of each card, best first. What the A/B compares.
    order: Vec<u64>,
    /// The minute the best card started in.
    top_minute: Option<u32>,
}

fn reduce_by_hour(findings: &[Finding], cfg: &findings::Config) -> Vec<Hour> {
    let mut by_hour: BTreeMap<u32, Vec<Finding>> = BTreeMap::new();
    for f in findings {
        let hour = (f.at_nanos / detect::MINUTE_NANOS / 60) as u32;
        by_hour.entry(hour).or_default().push(f.clone());
    }
    let none = Suppressions::new();
    by_hour
        .into_iter()
        .map(|(hour, pile)| {
            let reduced = findings::reduce(
                cfg,
                Inputs {
                    findings: &pile,
                    changes: &[],
                    suppressions: &none,
                },
            );
            Hour {
                hour,
                findings: pile.len(),
                cards: reduced.cards.len(),
                order: reduced.cards.iter().map(|c| c.lead().subject).collect(),
                top_minute: reduced
                    .cards
                    .first()
                    .map(|c| (c.first_at_nanos / detect::MINUTE_NANOS) as u32),
            }
        })
        .collect()
}

/// Share of hours whose best card lands in a minute the corpus labelled, plus
/// a control to judge that number against.
///
/// The control is the labelled share of busy minutes within the same hours
/// that produced a card, not of all busy minutes: it holds the hour fixed and
/// asks only whether the ranking picked the right minute inside it.
fn agreement(hours: &[Hour], alerts: &BTreeSet<u32>, busy: &BTreeSet<u32>) -> (u64, u64, f64) {
    let mut hit = 0;
    let mut total = 0;
    let (mut control_hit, mut control_total) = (0u64, 0u64);
    for h in hours {
        let Some(minute) = h.top_minute else {
            continue;
        };
        total += 1;
        if alerts.contains(&minute) {
            hit += 1;
        }
        for m in busy.range(h.hour * 60..(h.hour + 1) * 60) {
            control_total += 1;
            control_hit += u64::from(alerts.contains(m));
        }
    }
    (hit, total, pct(control_hit, control_total))
}

/// Hours whose pile holds both a provisional finding and an established one.
///
/// The only population where the confidence term can change anything: lowering
/// every finding's certainty by the same amount reorders nothing.
fn mixed_hours(findings: &[Finding]) -> BTreeSet<u32> {
    let mut seen: BTreeMap<u32, (bool, bool)> = BTreeMap::new();
    for f in findings {
        let Evidence::Rate { provisional, .. } = &f.evidence else {
            continue;
        };
        let hour = (f.at_nanos / detect::MINUTE_NANOS / 60) as u32;
        let e = seen.entry(hour).or_insert((false, false));
        if *provisional {
            e.0 = true;
        } else {
            e.1 = true;
        }
    }
    seen.into_iter()
        .filter(|(_, (p, w))| *p && *w)
        .map(|(h, _)| h)
        .collect()
}

/// Findings from a band that was not this hour's own.
fn provisional_share(findings: &[Finding]) -> (u64, u64) {
    let mut hedged = 0;
    let mut total = 0;
    for f in findings {
        if let Evidence::Rate { provisional, .. } = &f.evidence {
            total += 1;
            hedged += u64::from(*provisional);
        }
    }
    (hedged, total)
}

/// The same, cut by how many weeks of history the store had at the time.
fn provisional_by_week(findings: &[Finding], first_minute: u32) -> Vec<serde_json::Value> {
    let mut weeks: BTreeMap<u32, (u64, u64)> = BTreeMap::new();
    for f in findings {
        let Evidence::Rate { provisional, .. } = &f.evidence else {
            continue;
        };
        let minute = (f.at_nanos / detect::MINUTE_NANOS) as u32;
        let week = minute.saturating_sub(first_minute) / (7 * 24 * 60);
        let e = weeks.entry(week).or_insert((0, 0));
        e.0 += u64::from(*provisional);
        e.1 += 1;
    }
    weeks
        .into_iter()
        .map(|(week, (hedged, total))| {
            serde_json::json!({
                "weeks_of_history": week,
                "findings": total,
                "from_a_provisional_band": hedged,
                "provisional_pct": pct(hedged, total),
            })
        })
        .collect()
}

fn pct(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        round(100.0 * part as f64 / whole as f64, 3)
    }
}

fn round(x: f64, places: i32) -> f64 {
    let f = 10f64.powi(places);
    (x * f).round() / f
}

fn quantile(sorted: &[usize], q: f64) -> usize {
    if sorted.is_empty() {
        return 0;
    }
    let i = ((sorted.len() - 1) as f64 * q).round() as usize;
    sorted[i]
}

fn distribution(values: &[usize]) -> serde_json::Value {
    let mut v = values.to_vec();
    v.sort_unstable();
    serde_json::json!({
        "hours": v.len(),
        "median": quantile(&v, 0.5),
        "p90": quantile(&v, 0.9),
        "max": v.last().copied().unwrap_or(0),
        "total": v.iter().sum::<usize>(),
    })
}

/// What the confidence flag did to the order.
fn compare(warm: &[Hour], measured: &[Hour], only: Option<&BTreeSet<u32>>) -> serde_json::Value {
    let by_hour: BTreeMap<u32, &Hour> = warm.iter().map(|h| (h.hour, h)).collect();
    let (mut same_top, mut moved_top, mut same_order, mut reordered) = (0u64, 0u64, 0u64, 0u64);
    for h in measured {
        if only.is_some_and(|set| !set.contains(&h.hour)) {
            continue;
        }
        let Some(w) = by_hour.get(&h.hour) else {
            continue;
        };
        if w.order.first() == h.order.first() {
            same_top += 1;
        } else {
            moved_top += 1;
        }
        if w.order == h.order {
            same_order += 1;
        } else {
            reordered += 1;
        }
    }
    let hours = same_top + moved_top;
    serde_json::json!({
        "hours_compared": hours,
        "hours_whose_best_card_changed": moved_top,
        "hours_whose_best_card_changed_pct": pct(moved_top, hours),
        "hours_whose_order_changed": reordered,
        "hours_whose_order_changed_pct": pct(reordered, hours),
        "hours_unchanged": same_order,
    })
}

struct Args {
    log: PathBuf,
    label: String,
    out: Option<PathBuf>,
    limit: Option<usize>,
}

fn parse_args() -> Result<Args> {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let mut log = None;
    let mut label = "unnamed".to_string();
    let mut out = None;
    let mut limit = None;
    let mut i = 0;
    while i < raw.len() {
        let need = |i: usize| -> Result<String> {
            raw.get(i + 1)
                .cloned()
                .with_context(|| format!("{} needs a value", raw[i]))
        };
        match raw[i].as_str() {
            "--log" => log = Some(PathBuf::from(need(i)?)),
            "--label" => label = need(i)?,
            "--out" => out = Some(PathBuf::from(need(i)?)),
            "--limit" => limit = Some(need(i)?.parse().context("--limit")?),
            other => anyhow::bail!("unknown flag {other}"),
        }
        i += 2;
    }
    Ok(Args {
        log: log.context("--log is required")?,
        label,
        out,
        limit,
    })
}

fn main() -> Result<()> {
    let args = parse_args()?;
    let options = baseline::Options::default();
    let cfg = findings::Config {
        max_cards: MAX_CARDS,
        ..Default::default()
    };

    let read = std::time::Instant::now();
    let mut corpus = read_bgl(&args.log)?;
    if let Some(n) = args.limit {
        // A smoke test: keep the first `n` minutes of every service.
        for map in [
            &mut corpus.rows,
            &mut corpus.failures,
            &mut corpus.quiet_rows,
            &mut corpus.quiet_failures,
        ] {
            for series in map.values_mut() {
                let keep: Vec<u32> = series.keys().take(n).copied().collect();
                series.retain(|m, _| keep.contains(m));
            }
        }
    }
    let read_seconds = read.elapsed().as_secs_f64();

    // The pile, as the shipped detectors produce it.
    let pass = run_detectors(&corpus.rows, &corpus.failures, options);
    let warm_pile = as_if_always_warm(&pass.findings);

    let reduce_started = std::time::Instant::now();
    let measured = reduce_by_hour(&pass.findings, &cfg);
    let reduce_nanos = reduce_started.elapsed().as_nanos();
    let as_warm = reduce_by_hour(&warm_pile, &cfg);

    // The same again with every line the corpus labelled taken out, so a spike
    // made of alert lines cannot be read as a prediction of one.
    let quiet = run_detectors(&corpus.quiet_rows, &corpus.quiet_failures, options);
    let quiet_hours = reduce_by_hour(&quiet.findings, &cfg);

    let (hedged, rated) = provisional_share(&pass.findings);
    let findings_per_hour: Vec<usize> = measured.iter().map(|h| h.findings).collect();
    let cards_per_hour: Vec<usize> = measured.iter().map(|h| h.cards).collect();

    let (hit, judged, within_hour) =
        agreement(&measured, &corpus.alert_minutes, &corpus.busy_minutes);
    let (quiet_hit, quiet_judged, quiet_within_hour) =
        agreement(&quiet_hours, &corpus.alert_minutes, &corpus.busy_minutes);
    let base_rate = pct(
        corpus.alert_minutes.len() as u64,
        corpus.busy_minutes.len() as u64,
    );
    let mixed = mixed_hours(&pass.findings);

    let mut by_kind: BTreeMap<&str, usize> = BTreeMap::new();
    for f in &pass.findings {
        *by_kind.entry(f.kind).or_insert(0) += 1;
    }

    let report = serde_json::json!({
        "label": args.label,
        "corpus": {
            "path": args.log.display().to_string(),
            "lines": corpus.lines,
            "lines_the_corpus_labelled_as_an_alert": corpus.labelled_lines,
            "services": corpus.rows.len(),
            "minutes_spanned": corpus.last_minute - corpus.first_minute + 1,
            "minutes_with_any_line": corpus.busy_minutes.len(),
            "empty_minutes_pct": pct(
                (corpus.last_minute - corpus.first_minute + 1) as u64
                    - corpus.busy_minutes.len() as u64,
                (corpus.last_minute - corpus.first_minute + 1) as u64),
            "weeks": round((corpus.last_minute - corpus.first_minute + 1) as f64
                           / (7.0 * 24.0 * 60.0), 2),
            "minutes_holding_a_labelled_alert": corpus.alert_minutes.len(),
            "labelled_share_of_busy_minutes_pct": base_rate,
        },
        "settings": {
            "coverage": options.coverage,
            "decay": options.decay,
            "warm_visits": options.warm_visits,
            "max_cards": MAX_CARDS,
            "error_severity": ERROR,
        },
        "what_the_detectors_said": {
            "findings": pass.findings.len(),
            "by_kind": by_kind,
            "findings_per_hour": distribution(&findings_per_hour),
            "cards_per_hour": distribution(&cards_per_hour),
    "hours_that_hit_the_cap": cards_per_hour.iter().filter(|c| **c >= MAX_CARDS).count(),
            "the_cap_never_bit": cards_per_hour.iter().all(|c| *c < MAX_CARDS),
        },
        "warm_up": {
            "findings_from_a_provisional_band": hedged,
            "findings_with_a_band_at_all": rated,
            "provisional_pct": pct(hedged, rated),
            "by_week": provisional_by_week(&pass.findings, corpus.first_minute),
        },
        "what_confidence_did_to_the_order": {
            "every_hour": compare(&as_warm, &measured, None),
            "only_hours_that_mix_a_provisional_finding_with_an_established_one":
                compare(&as_warm, &measured, Some(&mixed)),
            "hours_with_a_mixed_pile": mixed.len(),
        },
        "agreement_with_the_corpus_own_labels": {
            "all_lines": {
                "hours_with_a_card": judged,
                "best_card_in_a_labelled_minute": hit,
                "pct": pct(hit, judged),
                "control_share_of_busy_minutes_in_the_same_hours_pct": within_hour,
            },
            "labelled_lines_removed": {
                "hours_with_a_card": quiet_judged,
                "best_card_in_a_labelled_minute": quiet_hit,
                "pct": pct(quiet_hit, quiet_judged),
                "control_share_of_busy_minutes_in_the_same_hours_pct": quiet_within_hour,
                "findings": quiet.findings.len(),
            },
            "base_rate_over_every_busy_minute_pct": base_rate,
        },
        "cost": {
            "read_seconds": round(read_seconds, 2),
            "minutes_judged": pass.minutes_judged,
            "judge_nanos": pass.judge_nanos,
            "nanoseconds_per_minute_judged": round(
                pass.judge_nanos as f64 / pass.minutes_judged.max(1) as f64, 2),
            "reduce_nanos": reduce_nanos,
            "nanoseconds_per_finding_reduced": round(
                reduce_nanos as f64 / pass.findings.len().max(1) as f64, 2),
        },
    });

    let text = serde_json::to_string_pretty(&report)?;
    match &args.out {
        Some(path) => {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(path, text + "\n")?;
            eprintln!("wrote {}", path.display());
        }
        None => println!("{text}"),
    }
    Ok(())
}
