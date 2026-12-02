//! Noise control on a real pile: what `crates/detect/src/findings.rs` does to
//! the first-occurrence stream from production Hadoop logs.
//!
//! The findings are the corpus's own new paths. The change events are its own
//! MapReduce job launches, the only real change event HDFS.log records.
//!
//! ```sh
//! cargo build --release --example findings-hdfs
//! ./target/release/examples/findings-hdfs \
//!     --input bench/data/HDFS.log --out bench/out/findings/hdfs.json
//! ```

// Each module is one API; this harness uses only part of it.
use logpress_detect::{findings, fingerprint};

use findings::{
    reduce, Change, ChangeKind, Config, Evidence, Finding, Inputs, Reduced, Suppressions,
    ANY_SERVICE,
};
use fingerprint::{fingerprint_with, Canon, Registry, Step};
use logpress_codec::drain::{DrainConfig, Miner, Parsed};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;

const HOUR_NANOS: u64 = 3_600_000_000_000;

/// Template id standing for a line the miner would store raw.
const OVERFLOW: u32 = u32::MAX;

/// `Canon::Regions` over the coarse emitter, which for HDFS is the component.
/// Changing it changes the stream being measured.
const CANON: Canon = Canon::Regions;

/// What one HDFS line contributes.
///
/// `081109 203518 143 INFO dfs.DataNode$DataXceiver: Receiving block blk_-16...`
/// Session: the block id, which is what HDFS itself groups work by. Emitter and
/// service: the component, which is the coarse emitter the measurement used.
struct Fields<'a> {
    session: &'a str,
    component: &'a str,
    job: Option<&'a str>,
    ts_nanos: u64,
}

fn fields(line: &str) -> Option<Fields<'_>> {
    let mut it = line.splitn(6, ' ');
    let (date, time, _thread, _level, component) =
        (it.next()?, it.next()?, it.next()?, it.next()?, it.next()?);
    Some(Fields {
        session: find_token(line, "blk_")?,
        component: component.trim_end_matches(':'),
        job: find_job(line),
        ts_nanos: hdfs_time(date, time)?,
    })
}

/// The first token starting with `prefix`.
///
/// Matches `examples/path-fingerprints.rs` character for character: a
/// different rule for where a block id ends is a different set of requests.
fn find_token<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    let at = line.find(prefix)?;
    let head = &line[at..];
    let end = head
        .find(|c: char| c.is_whitespace() || c == ']' || c == ',')
        .unwrap_or(head.len());
    Some(&head[..end])
}

/// The MapReduce job id, which unlike a block id sits inside a path
/// (`/mnt/hadoop/mapred/system/job_200811092030_0001/job.jar`) and inside other
/// names built from it (`job_200811092030_0001_conf.xml`).
///
/// A job id is `job_` and then digits and underscores, so it ends at the first
/// character that is neither. Without that rule, one job launch would be
/// counted twice: once as itself and once as its config file.
fn find_job(line: &str) -> Option<&str> {
    let at = line.find("job_")?;
    let head = &line[at..];
    let end = head["job_".len()..]
        .find(|c: char| !c.is_ascii_digit() && c != '_')
        .map(|i| i + "job_".len())
        .unwrap_or(head.len());
    Some(head[..end].trim_end_matches('_'))
}

/// `081109 203518`: two-digit year, no timezone. Read as UTC, same as every
/// other harness in this tree.
fn hdfs_time(date: &str, time: &str) -> Option<u64> {
    if date.len() != 6 || time.len() != 6 {
        return None;
    }
    let n = |s: &str| s.parse::<i64>().ok();
    let (y, mo, d) = (2000 + n(&date[0..2])?, n(&date[2..4])?, n(&date[4..6])?);
    let (h, mi, s) = (n(&time[0..2])?, n(&time[2..4])?, n(&time[4..6])?);
    let secs = days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + s;
    Some(secs as u64 * 1_000_000_000)
}

/// Howard Hinnant's days-from-civil. No date library enters the tree for a
/// bench harness.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Same rule as `crates/ingest/src/mined.rs`. Duplicated here since a binary
/// crate can't be linked from an example.
fn severity_of(body: &str) -> i32 {
    let mut cut = body.len().min(80);
    while cut > 0 && !body.is_char_boundary(cut) {
        cut -= 1;
    }
    for (n, v) in [
        ("TRACE", 1),
        ("DEBUG", 5),
        ("INFO", 9),
        ("WARN", 13),
        ("ERROR", 17),
        ("FATAL", 21),
    ] {
        if body[..cut].contains(n) {
            return v;
        }
    }
    9
}

/// Records from the input, continuation lines folded in, exactly as
/// `crates/ingest/src/mined.rs` folds them: a stack trace is one record.
fn for_each_record(path: &PathBuf, limit: u64, mut f: impl FnMut(&str)) -> std::io::Result<u64> {
    let mut pending = String::new();
    let mut line = String::new();
    let mut n = 0u64;
    let mut reader = BufReader::with_capacity(1 << 20, File::open(path)?);
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let trimmed = line.strip_suffix('\n').unwrap_or(&line);
        if (trimmed.starts_with(' ') || trimmed.starts_with('\t')) && !pending.is_empty() {
            pending.push('\n');
            pending.push_str(trimmed);
            continue;
        }
        if !pending.is_empty() {
            f(&pending);
            n += 1;
            if limit > 0 && n >= limit {
                return Ok(n);
            }
        }
        pending.clear();
        pending.push_str(trimmed);
    }
    if !pending.is_empty() {
        f(&pending);
        n += 1;
    }
    Ok(n)
}

/// Interns strings to dense ids, and remembers the names for the report.
#[derive(Default)]
struct Intern {
    ids: HashMap<String, u32>,
    names: Vec<String>,
}

impl Intern {
    fn id(&mut self, s: &str) -> u32 {
        if let Some(&id) = self.ids.get(s) {
            return id;
        }
        let id = self.names.len() as u32;
        self.ids.insert(s.to_string(), id);
        self.names.push(s.to_string());
        id
    }

    fn name(&self, id: u32) -> &str {
        self.names
            .get(id as usize)
            .map(|s| s.as_str())
            .unwrap_or("?")
    }
}

struct Session {
    /// `(template id, component id)` per line, in arrival order.
    lines: Vec<(u32, u32)>,
    service: u32,
    first_ts: u64,
}

fn percentile(sorted: &[u64], q: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let i = ((sorted.len() - 1) as f64 * q).round() as usize;
    sorted[i]
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// One hour's worth of the digest.
struct Hour {
    bucket: u64,
    requests: u64,
    findings: usize,
    members: usize,
    cards: usize,
    shown: usize,
    with_a_change: usize,
}

/// The entry points a card covers, as mined template text, so a reader can see
/// what the card is about without holding a template id in their head.
fn entry_points(card: &findings::Card, routes: &HashMap<u32, String>) -> Vec<String> {
    let mut r: Vec<String> = card
        .members
        .iter()
        .filter_map(|m| routes.get(&m.route).cloned())
        .collect();
    r.sort();
    r.dedup();
    r.truncate(4);
    r
}

fn card_json(
    card: &findings::Card,
    services: &Intern,
    routes: &HashMap<u32, String>,
) -> serde_json::Value {
    serde_json::json!({
        "headline": card.headline(|id| services.name(id).to_string()),
        "services": card.services.iter().map(|s| services.name(*s)).collect::<Vec<_>>(),
        "findings_in_this_card": card.members.len(),
        "occurrences": card.occurrences,
        "spans_seconds": (card.last_at_nanos - card.first_at_nanos) / 1_000_000_000,
        "after_the_nearest_change": card.after.as_ref().map(|a| a.sentence()),
        "score": round2(card.rank.score),
        "score_terms": card.rank.terms.iter().map(|t| serde_json::json!({
            "term": t.name,
            "value": round2(t.value),
            "why": t.why,
        })).collect::<Vec<_>>(),
        "leading_evidence": card.lead().evidence.sentence(),
        "entry_points": entry_points(card, routes),
    })
}

struct Args {
    input: PathBuf,
    out: PathBuf,
    limit: u64,
}

fn parse_args() -> anyhow::Result<Args> {
    let (mut input, mut out, mut limit) = (None, None, 0u64);
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut next = || {
            it.next()
                .ok_or_else(|| anyhow::anyhow!("{a} needs a value"))
        };
        match a.as_str() {
            "--input" => input = Some(PathBuf::from(next()?)),
            "--out" => out = Some(PathBuf::from(next()?)),
            "--limit" => limit = next()?.parse()?,
            other => anyhow::bail!("unknown argument {other}"),
        }
    }
    Ok(Args {
        input: input.ok_or_else(|| anyhow::anyhow!("--input is required"))?,
        out: out.ok_or_else(|| anyhow::anyhow!("--out is required"))?,
        limit,
    })
}

fn main() -> anyhow::Result<()> {
    let args = parse_args()?;
    let started = std::time::Instant::now();

    // Pass one mines. A shape needs several sightings before Drain gives it a
    // template, so a single pass reports the head of the corpus as unminable.
    let mut miner = Miner::new(DrainConfig::default());
    for_each_record(&args.input, args.limit, |rec| {
        miner.parse("hdfs", severity_of(rec), rec);
    })?;

    // Pass two reads the settled miner, builds the requests, and picks up the
    // change events on the way past.
    let mut sessions: HashMap<String, Session> = HashMap::new();
    let mut components = Intern::default();
    let mut job_first_seen: HashMap<String, u64> = HashMap::new();
    let mut records = 0u64;
    let mut ungrouped = 0u64;
    for_each_record(&args.input, args.limit, |rec| {
        records += 1;
        let template_id = match miner.parse("hdfs", severity_of(rec), rec) {
            Parsed::Template { template_id, .. } => template_id,
            Parsed::Overflow => OVERFLOW,
        };
        let Some(f) = fields(rec) else {
            ungrouped += 1;
            return;
        };
        if let Some(job) = f.job {
            let at = job_first_seen.entry(job.to_string()).or_insert(f.ts_nanos);
            *at = (*at).min(f.ts_nanos);
        }
        let component = components.id(f.component);
        let entry = sessions.entry(f.session.to_string()).or_insert(Session {
            lines: Vec::new(),
            service: component,
            first_ts: f.ts_nanos,
        });
        if f.ts_nanos < entry.first_ts {
            entry.first_ts = f.ts_nanos;
            entry.service = component;
        }
        entry.lines.push((template_id, component));
    })?;

    // Requests in the order they started, which is the order a store would see
    // them close in and the only order a first-occurrence signal is defined in.
    let mut ordered: Vec<&Session> = sessions.values().collect();
    ordered.sort_by_key(|s| s.first_ts);
    let corpus_start = ordered.first().map(|s| s.first_ts).unwrap_or(0);

    // The pile: one finding per path taken for the first time.
    let mut registry = Registry::new(HOUR_NANOS);
    let mut scratch = Vec::new();
    let mut steps: Vec<Step> = Vec::new();
    let mut route_names: HashMap<u32, String> = HashMap::new();
    let mut pile: Vec<Finding> = Vec::new();
    for s in &ordered {
        steps.clear();
        steps.extend(s.lines.iter().map(|&(t, e)| Step::from(t, e)));
        let route = s.lines.first().map(|&(t, _)| t).unwrap_or(OVERFLOW);
        let fp = fingerprint_with(&steps, CANON, &mut scratch);
        if registry.observe(route, fp, s.first_ts).lifetime_count == 1 {
            route_names.entry(route).or_insert_with(|| {
                miner
                    .template(route)
                    // HDFS.log is CRLF; trim here, not in `for_each_record`,
                    // since trimming earlier would change what gets mined.
                    .map(|t| t.text.trim_end().to_string())
                    .unwrap_or_else(|| "unminable line".to_string())
            });
            pile.push(Finding {
                at_nanos: s.first_ts,
                kind: "first-occurrence",
                service: s.service,
                subject: fp.0,
                route,
                trace: None,
                evidence: Evidence::FirstSeen {
                    history_nanos: s.first_ts - corpus_start,
                },
            });
        }
    }

    // The change stream: the only real change event this corpus records is a
    // MapReduce job launch, and it applies cluster-wide, not per component.
    let mut changes: Vec<Change> = job_first_seen
        .iter()
        .map(|(job, &at)| Change {
            at_nanos: at,
            kind: ChangeKind::Deploy,
            service: ANY_SERVICE,
            label: job.clone(),
        })
        .collect();
    changes.sort_by(|a, b| a.at_nanos.cmp(&b.at_nanos).then(a.label.cmp(&b.label)));

    // The digest a person would be handed: one list an hour.
    let cfg = Config::default();
    let none = Suppressions::new();
    let mut by_hour: HashMap<u64, Vec<Finding>> = HashMap::new();
    for f in &pile {
        by_hour
            .entry(f.at_nanos / HOUR_NANOS)
            .or_default()
            .push(f.clone());
    }
    // Every hour with traffic, not only hours that produced a finding:
    // skipping quiet hours would flatter every number below.
    let mut requests_per_hour: HashMap<u64, u64> = HashMap::new();
    for s in &ordered {
        *requests_per_hour
            .entry(s.first_ts / HOUR_NANOS)
            .or_insert(0) += 1;
    }
    let mut buckets: Vec<u64> = requests_per_hour.keys().copied().collect();
    buckets.sort_unstable();

    let empty: Vec<Finding> = Vec::new();
    let mut hours: Vec<Hour> = Vec::new();
    let mut typical: Option<(u64, Reduced)> = None;
    for &bucket in &buckets {
        let hour_findings = by_hour.get(&bucket).unwrap_or(&empty);
        let r = reduce(
            &cfg,
            Inputs {
                findings: hour_findings,
                changes: &changes,
                suppressions: &none,
            },
        );
        hours.push(Hour {
            bucket,
            requests: requests_per_hour[&bucket],
            findings: hour_findings.len(),
            members: r.cards.iter().map(|c| c.members.len()).sum(),
            cards: r.produced,
            shown: r.cards.len(),
            with_a_change: r.cards.iter().filter(|c| c.after.is_some()).count(),
        });
        // One hour whose finding count is near the median, kept so the report
        // shows what an ordinary hour looks like and not only the worst one.
        if typical.is_none() && (5..=20).contains(&hour_findings.len()) {
            typical = Some((bucket, r));
        }
    }

    // The first hour is warm-up: every path is new since there is no history
    // yet, so it is skipped from the per-hour stats below.
    let after_first: Vec<&Hour> = hours.iter().skip(1).collect();
    let mut findings_per_hour: Vec<u64> = after_first.iter().map(|h| h.findings as u64).collect();
    let mut cards_per_hour: Vec<u64> = after_first.iter().map(|h| h.cards as u64).collect();
    let mut shown_per_hour: Vec<u64> = after_first.iter().map(|h| h.shown as u64).collect();
    findings_per_hour.sort_unstable();
    cards_per_hour.sort_unstable();
    shown_per_hour.sort_unstable();

    let peak = hours
        .iter()
        .skip(1)
        .max_by_key(|h| h.findings)
        .map(|h| h.bucket)
        .map(|b| {
            let r = reduce(
                &cfg,
                Inputs {
                    findings: &by_hour[&b],
                    changes: &changes,
                    suppressions: &none,
                },
            );
            (b, r)
        });

    // Cost: a thousand findings (the gate) and the whole pile (what a caller
    // gets).
    let time_reduce = |findings: &[Finding]| -> Vec<u64> {
        let mut ns: Vec<u64> = Vec::new();
        for _ in 0..7 {
            let t = std::time::Instant::now();
            let r = reduce(
                &cfg,
                Inputs {
                    findings,
                    changes: &changes,
                    suppressions: &none,
                },
            );
            ns.push(t.elapsed().as_nanos() as u64);
            std::hint::black_box(r.produced);
        }
        ns.sort_unstable();
        ns
    };
    let thousand = &pile[..pile.len().min(1_000)];
    let thousand_ns = time_reduce(thousand);
    let reduce_ns = time_reduce(&pile);
    let whole = reduce(
        &cfg,
        Inputs {
            findings: &pile,
            changes: &changes,
            suppressions: &none,
        },
    );

    let out = serde_json::json!({
        "corpus": args.input.display().to_string(),
        "records": records,
        "records_with_no_block_id": ungrouped,
        "requests": ordered.len(),
        "templates_mined": miner.templates().len(),
        "canonicalisation": "regions over the coarse emitter (the HDFS component)",
        "hours_with_traffic": hours.len(),
        "hours_that_produced_a_finding": hours.iter().filter(|h| h.findings > 0).count(),
        "changes": {
            "what_they_are": "the first line naming each MapReduce job, which is the only real change event HDFS.log records",
            "count": changes.len(),
            "per_hour": round2(changes.len() as f64 / hours.len().max(1) as f64),
        },
        "the_pile": {
            "findings": pile.len(),
            "per_hour_after_the_first": {
                "median": percentile(&findings_per_hour, 0.5),
                "max": findings_per_hour.last().copied().unwrap_or(0),
                "mean": round2(findings_per_hour.iter().sum::<u64>() as f64
                    / findings_per_hour.len().max(1) as f64),
            },
        },
        "cards_per_hour_after_the_first": {
            "median": percentile(&cards_per_hour, 0.5),
            "p90": percentile(&cards_per_hour, 0.9),
            "max": cards_per_hour.last().copied().unwrap_or(0),
            "median_shown": percentile(&shown_per_hour, 0.5),
            "max_shown": shown_per_hour.last().copied().unwrap_or(0),
            "cap": cfg.max_cards,
        },
        "reduction_ladder": {
            "findings": after_first.iter().map(|h| h.findings).sum::<usize>(),
            "after_deduplication": after_first.iter().map(|h| h.members).sum::<usize>(),
            "after_incident_grouping": after_first.iter().map(|h| h.cards).sum::<usize>(),
            "after_the_cap": after_first.iter().map(|h| h.shown).sum::<usize>(),
        },
        "cards_stamped_with_a_change": {
            "cards": after_first.iter().map(|h| h.cards).sum::<usize>(),
            "with_a_change_within_the_lookback": after_first.iter().map(|h| h.with_a_change).sum::<usize>(),
            "lookback_minutes": cfg.change_lookback_nanos / 60_000_000_000,
        },
        "per_hour_series": hours.iter().map(|h| serde_json::json!({
            "hour_since_epoch": h.bucket,
            "requests": h.requests,
            "findings": h.findings,
            "after_deduplication": h.members,
            "cards": h.cards,
            "shown": h.shown,
            "cards_with_a_change": h.with_a_change,
        })).collect::<Vec<_>>(),
        "the_hour_with_the_most_findings": peak.as_ref().map(|(bucket, r)| serde_json::json!({
            "hour_since_epoch": bucket,
            "findings": by_hour[bucket].len(),
            "cards": r.produced,
            "shown": r.cards.len(),
            "list": r.cards.iter().map(|c| card_json(c, &components, &route_names)).collect::<Vec<_>>(),
        })),
        "a_typical_hour": typical.as_ref().map(|(bucket, r)| serde_json::json!({
            "hour_since_epoch": bucket,
            "findings": by_hour[bucket].len(),
            "cards": r.produced,
            "shown": r.cards.len(),
            "list": r.cards.iter().map(|c| card_json(c, &components, &route_names)).collect::<Vec<_>>(),
        })),
        "churn_measured_from_the_pile": {
            "note": "Distinct subjects an hour per service, over the whole pile. \
                     This is what the churn term reads.",
            "per_service": whole.churn.iter().map(|&(service, rate)| serde_json::json!({
                "service": components.name(service),
                "new_subjects_per_hour": round2(rate),
            })).collect::<Vec<_>>(),
        },
        "cost": {
            "method": "best of 7, single thread, the same pile each time",
            "a_thousand_findings": {
                "findings": thousand.len(),
                "best_ns": thousand_ns.first().copied().unwrap_or(0),
                "median_ns": percentile(&thousand_ns, 0.5),
            },
            "the_whole_pile": {
                "findings": pile.len(),
                "best_ns": reduce_ns.first().copied().unwrap_or(0),
                "median_ns": percentile(&reduce_ns, 0.5),
                "ns_per_1000_findings": round2(
                    reduce_ns.first().copied().unwrap_or(0) as f64 * 1000.0
                        / pile.len().max(1) as f64
                ),
            },
        },
        "settings": {
            "note": "The reducer's defaults, read off the struct rather than retyped.",
            "dedup_window_minutes": cfg.dedup_window_nanos / 60_000_000_000,
            "incident_window_minutes": cfg.incident_window_nanos / 60_000_000_000,
            "change_lookback_minutes": cfg.change_lookback_nanos / 60_000_000_000,
            "churn_free_subjects_per_hour": cfg.churn_free_per_hour,
            "max_cards": cfg.max_cards,
            "weights": {
                "certainty": cfg.weights.certainty,
                "deviation": cfg.weights.deviation,
                "breadth": cfg.weights.breadth,
                "volume": cfg.weights.volume,
                "change": cfg.weights.change,
                "churn": cfg.weights.churn,
            },
        },
        "seconds": round2(started.elapsed().as_secs_f64()),
    });

    if let Some(dir) = args.out.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&args.out, serde_json::to_string_pretty(&out)? + "\n")?;
    println!("wrote {}", args.out.display());
    Ok(())
}
