//! Measures request path fingerprints on a raw log corpus.
//!
//! The question: does production traffic concentrate on a few code paths, or
//! does a fingerprint just name a request? Walks a corpus, groups lines into
//! requests, canonicalises each request six ways, and reports the
//! distribution of each, under both a fine and a coarse emitter definition.
//!
//! ```text
//! cargo run --release -p logpress-detect --example path-fingerprints -- \
//!     --input bench/data/HDFS.log --format hdfs --out /tmp/hdfs.json
//! ```

// The module is one API; this harness uses only part of it.
use logpress_detect::fingerprint;

use fingerprint::{fingerprint_with, Canon, Fingerprint, Registry, Step};
use logpress_codec::drain::{DrainConfig, Miner, Parsed};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;

/// Template id standing for a line the miner would store raw.
const OVERFLOW: u32 = u32::MAX;

/// The rungs that do not look at the emitter, so the emitter definition cannot
/// flatter or spoil them.
const CANONS: [(&str, Canon); 4] = [
    ("sequence", Canon::Sequence),
    ("runs", Canon::Runs),
    ("cycles", Canon::Cycles),
    ("set", Canon::Set),
];

const HOUR_NANOS: u64 = 3_600_000_000_000;

/// How to pull a request id, an emitter and a clock out of one line.
///
/// Each arm is one corpus's line format. The session id is that corpus's own
/// idea of a request: an HDFS block, an OpenStack API request, a Hadoop
/// application, a trace id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Format {
    /// `081109 203518 143 INFO dfs.DataNode$DataXceiver: ... blk_-160899... `
    /// Session: the block id. Emitter: the thread that wrote the line.
    Hdfs,
    /// `nova-api.log... 2017-05-14 19:39:01.445 25746 INFO nova.x [req-<uuid> ...`
    /// Session: the request id. Emitter: the process id.
    OpenStack,
    /// `2015-10-18 18:01:47,978 INFO [main] org.apache.x: ... application_1445...`
    /// Session: the YARN application. Emitter: the thread name.
    Hadoop,
    /// `2026-07-01T00:00:01.216Z INFO svc [instance] body trace=<hex> span=<hex>`
    /// Session: the trace id. Emitter: the instance.
    Corpus30,
}

impl Format {
    fn parse(s: &str) -> Option<Format> {
        Some(match s {
            "hdfs" => Format::Hdfs,
            "openstack" => Format::OpenStack,
            "hadoop" => Format::Hadoop,
            "corpus30" => Format::Corpus30,
            _ => return None,
        })
    }
}

/// What one line contributes.
///
/// Two emitter identities, because the emitter is what [`Canon::Regions`]
/// partitions on, and no raw log corpus carries the `(service.name,
/// host.name)` pair a logpress event does. `fine` is the narrowest identity
/// the line names (thread or process); `coarse` is the widest (logger or
/// component). Both are measured; neither is presented as the emitter.
struct Fields<'a> {
    session: &'a str,
    fine: &'a str,
    coarse: &'a str,
    service: &'a str,
    ts_nanos: u64,
}

fn fields<'a>(fmt: Format, line: &'a str, buf: &mut String) -> Option<Fields<'a>> {
    match fmt {
        Format::Hdfs => {
            let mut it = line.splitn(6, ' ');
            let (date, time, thread, _level, component) =
                (it.next()?, it.next()?, it.next()?, it.next()?, it.next()?);
            let session = find_token(line, "blk_")?;
            let component = component.trim_end_matches(':');
            Some(Fields {
                session,
                fine: thread,
                coarse: component,
                service: component,
                ts_nanos: hdfs_time(date, time)?,
            })
        }
        Format::OpenStack => {
            let mut it = line.splitn(7, ' ');
            let (file, date, time, pid) = (it.next()?, it.next()?, it.next()?, it.next()?);
            let session = find_token(line, "req-")?;
            let daemon = file.split_once(".log").map(|(a, _)| a).unwrap_or(file);
            Some(Fields {
                session,
                fine: pid,
                coarse: daemon,
                service: daemon,
                ts_nanos: iso_time(date, time, ':', '.')?,
            })
        }
        Format::Hadoop => {
            let mut it = line.splitn(5, ' ');
            let (date, time, _level, thread, rest) =
                (it.next()?, it.next()?, it.next()?, it.next()?, it.next()?);
            let session = find_token(line, "application_")?;
            let logger = rest.split_once(':').map(|(a, _)| a).unwrap_or(rest);
            Some(Fields {
                session,
                fine: thread.trim_start_matches('[').trim_end_matches(']'),
                coarse: logger,
                service: "hadoop",
                ts_nanos: iso_time(date, time, ':', ',')?,
            })
        }
        Format::Corpus30 => {
            let mut it = line.splitn(5, ' ');
            let (stamp, _level, service, instance) =
                (it.next()?, it.next()?, it.next()?, it.next()?);
            let session = find_token(line, "trace=")?;
            let (date, rest) = stamp.split_once('T')?;
            buf.clear();
            buf.push_str(rest.trim_end_matches('Z'));
            Some(Fields {
                session,
                fine: instance.trim_start_matches('[').trim_end_matches(']'),
                coarse: service,
                service,
                ts_nanos: iso_time(date, buf.as_str(), ':', '.')?,
            })
        }
    }
}

/// The whitespace-delimited token starting with `prefix`, prefix included.
fn find_token<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    let at = line.find(prefix)?;
    let head = &line[at..];
    let end = head
        .find(|c: char| c.is_whitespace() || c == ']' || c == ',')
        .unwrap_or(head.len());
    Some(&head[..end])
}

/// `081109 203518`: two-digit year, seconds resolution.
fn hdfs_time(date: &str, time: &str) -> Option<u64> {
    if date.len() != 6 || time.len() != 6 {
        return None;
    }
    let n = |s: &str| s.parse::<i64>().ok();
    let (y, mo, d) = (n(&date[0..2])? + 2000, n(&date[2..4])?, n(&date[4..6])?);
    let (h, mi, s) = (n(&time[0..2])?, n(&time[2..4])?, n(&time[4..6])?);
    Some((days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + s) as u64 * 1_000_000_000)
}

/// `2017-05-14` plus `19:39:01.445`, where `frac` is `.` or `,`.
fn iso_time(date: &str, time: &str, colon: char, frac: char) -> Option<u64> {
    let mut d = date.split('-');
    let (y, mo, dd) = (
        d.next()?.parse::<i64>().ok()?,
        d.next()?.parse::<i64>().ok()?,
        d.next()?.parse::<i64>().ok()?,
    );
    let (hms, millis) = match time.split_once(frac) {
        Some((a, b)) => (a, b.parse::<i64>().unwrap_or(0)),
        None => (time, 0),
    };
    let mut t = hms.split(colon);
    let (h, mi, s) = (
        t.next()?.parse::<i64>().ok()?,
        t.next()?.parse::<i64>().ok()?,
        t.next()?.parse::<i64>().ok()?,
    );
    let secs = days_from_civil(y, mo, dd) * 86_400 + h * 3600 + mi * 60 + s;
    Some((secs * 1_000 + millis) as u64 * 1_000_000)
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
    let head = &body[..cut];
    for (n, v) in [
        ("TRACE", 1),
        ("DEBUG", 5),
        ("INFO", 9),
        ("WARN", 13),
        ("ERROR", 17),
        ("FATAL", 21),
    ] {
        if head.contains(n) {
            return v;
        }
    }
    9
}

struct Session {
    /// `(template id, fine emitter, coarse emitter)` per line, in arrival order.
    lines: Vec<(u32, u32, u32)>,
    service: u32,
    first_ts: u64,
}

/// Interns strings to dense ids, so a session holds numbers and not text.
#[derive(Default)]
struct Intern {
    ids: HashMap<String, u32>,
}

impl Intern {
    fn id(&mut self, s: &str) -> u32 {
        if let Some(&id) = self.ids.get(s) {
            return id;
        }
        let id = self.ids.len() as u32;
        self.ids.insert(s.to_string(), id);
        id
    }
}

/// Every file the input names: the file itself, or a directory's files in name
/// order, which for a corpus written a day to a file is time order.
fn inputs(path: &PathBuf) -> std::io::Result<Vec<PathBuf>> {
    if !path.is_dir() {
        return Ok(vec![path.clone()]);
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(path)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file())
        .collect();
    files.sort();
    Ok(files)
}

/// Records from the input, continuation lines folded in, exactly as
/// `crates/ingest/src/mined.rs` folds them: a stack trace is one record.
fn for_each_record(path: &PathBuf, limit: u64, mut f: impl FnMut(&str)) -> std::io::Result<u64> {
    let mut pending = String::new();
    let mut line = String::new();
    let mut n = 0u64;
    for file in inputs(path)? {
        let mut reader = BufReader::with_capacity(1 << 20, File::open(&file)?);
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
    }
    if !pending.is_empty() {
        f(&pending);
        n += 1;
    }
    Ok(n)
}

/// What the gate asks for, for one canonicalisation.
struct Distribution {
    requests: u64,
    distinct: usize,
    top10_share: f64,
    unique_requests: u64,
    /// Fingerprints needed to cover half, nine tenths and ninety-nine
    /// hundredths of all requests.
    cover_50: usize,
    cover_90: usize,
    cover_99: usize,
}

fn distribution(counts: &HashMap<Fingerprint, u64>) -> Distribution {
    let requests: u64 = counts.values().sum();
    let mut sorted: Vec<u64> = counts.values().copied().collect();
    sorted.sort_unstable_by(|a, b| b.cmp(a));
    let top10: u64 = sorted.iter().take(10).sum();
    let unique_requests = sorted.iter().filter(|&&n| n == 1).count() as u64;
    let cover = |frac: f64| {
        let want = (requests as f64 * frac).ceil() as u64;
        let mut acc = 0u64;
        for (i, n) in sorted.iter().enumerate() {
            acc += n;
            if acc >= want {
                return i + 1;
            }
        }
        sorted.len()
    };
    Distribution {
        requests,
        distinct: sorted.len(),
        top10_share: if requests == 0 {
            0.0
        } else {
            top10 as f64 / requests as f64
        },
        unique_requests,
        cover_50: cover(0.5),
        cover_90: cover(0.9),
        cover_99: cover(0.99),
    }
}

fn distribution_json(d: &Distribution) -> serde_json::Value {
    serde_json::json!({
        "requests": d.requests,
        "distinct_fingerprints": d.distinct,
        "top10_share": round4(d.top10_share),
        "unique_requests": d.unique_requests,
        "unique_request_share": round4(if d.requests == 0 {
            0.0
        } else {
            d.unique_requests as f64 / d.requests as f64
        }),
        "fingerprints_per_1000_requests": round4(if d.requests == 0 {
            0.0
        } else {
            d.distinct as f64 * 1000.0 / d.requests as f64
        }),
        "fingerprints_covering_50pct": d.cover_50,
        "fingerprints_covering_90pct": d.cover_90,
        "fingerprints_covering_99pct": d.cover_99,
    })
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

/// What one grain of registry costs, and what it answers in.
struct RegistrySize {
    registry_bytes: u64,
    rollup_bytes: u64,
    /// Median and worst of one first-occurrence lookup against the stored
    /// table: `SELECT first_seen_ts ... WHERE route_id=? AND fingerprint=?`.
    lookup_ns_p50: u64,
    lookup_ns_worst: u64,
    lookups: usize,
}

/// The registry's real size and real lookup cost: write the rows a store would
/// write, into the same engine a store writes them with, and measure the file
/// and the query.
///
/// Insert, `VACUUM`, then stat: a row-count estimate is not a size.
fn registry_bytes(
    reg: &Registry,
    dir: &std::path::Path,
    tag: &str,
) -> anyhow::Result<RegistrySize> {
    let path = dir.join(format!("registry-{tag}.db"));
    let _ = std::fs::remove_file(&path);
    let conn = rusqlite::Connection::open(&path)?;
    conn.execute_batch(
        "PRAGMA journal_mode=OFF;
         CREATE TABLE path_registry(
             route_id       INTEGER NOT NULL,
             fingerprint    INTEGER NOT NULL,
             first_seen_ts  INTEGER NOT NULL,
             last_seen_ts   INTEGER NOT NULL,
             lifetime_count INTEGER NOT NULL,
             PRIMARY KEY (route_id, fingerprint)
         ) WITHOUT ROWID;
         CREATE TABLE path_rollup(
             bucket     INTEGER NOT NULL,
             route_id   INTEGER NOT NULL,
             fingerprint INTEGER NOT NULL,
             n          INTEGER NOT NULL,
             PRIMARY KEY (bucket, route_id, fingerprint)
         ) WITHOUT ROWID;",
    )?;
    {
        let tx = conn.unchecked_transaction()?;
        let mut ins = tx.prepare("INSERT INTO path_registry VALUES (?,?,?,?,?)")?;
        for (route, fp, s) in reg.iter_paths() {
            ins.execute(rusqlite::params![
                route,
                fp.0 as i64,
                s.first_seen_nanos as i64,
                s.last_seen_nanos as i64,
                s.lifetime_count as i64
            ])?;
        }
        drop(ins);
        let mut ins = tx.prepare("INSERT INTO path_rollup VALUES (?,?,?,?)")?;
        for (route, fp, bucket, n) in reg.iter_buckets() {
            ins.execute(rusqlite::params![bucket, route, fp.0 as i64, n as i64])?;
        }
        drop(ins);
        tx.commit()?;
    }
    conn.execute_batch("VACUUM")?;
    let with_both = std::fs::metadata(&path)?.len();
    conn.execute_batch("DROP TABLE path_rollup; VACUUM")?;
    let registry_only = std::fs::metadata(&path)?.len();

    // First occurrence, answered off the stored table. No block is opened and
    // no column is decoded: this is a primary-key seek in meta.db.
    let probes: Vec<(u32, i64)> = reg
        .iter_paths()
        .map(|(r, fp, _)| (r, fp.0 as i64))
        .collect();
    let mut lookup_ns = Vec::with_capacity(probes.len());
    {
        let mut q = conn.prepare(
            "SELECT first_seen_ts FROM path_registry WHERE route_id=? AND fingerprint=?",
        )?;
        for (route, fp) in &probes {
            let t = std::time::Instant::now();
            let got: i64 = q.query_row(rusqlite::params![route, fp], |r| r.get(0))?;
            lookup_ns.push(t.elapsed().as_nanos() as u64);
            assert!(got >= 0);
        }
    }
    lookup_ns.sort_unstable();
    drop(conn);
    let _ = std::fs::remove_file(&path);
    Ok(RegistrySize {
        registry_bytes: registry_only,
        rollup_bytes: with_both - registry_only,
        lookup_ns_p50: lookup_ns.get(lookup_ns.len() / 2).copied().unwrap_or(0),
        lookup_ns_worst: lookup_ns.last().copied().unwrap_or(0),
        lookups: lookup_ns.len(),
    })
}

struct Args {
    input: PathBuf,
    format: Format,
    out: PathBuf,
    limit: u64,
    scratch: PathBuf,
}

fn parse_args() -> anyhow::Result<Args> {
    let mut input = None;
    let mut format = None;
    let mut out = None;
    let mut limit = 0u64;
    let mut scratch = std::env::temp_dir();
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut next = || {
            it.next()
                .ok_or_else(|| anyhow::anyhow!("{a} needs a value"))
        };
        match a.as_str() {
            "--input" => input = Some(PathBuf::from(next()?)),
            "--format" => {
                let v = next()?;
                format =
                    Some(Format::parse(&v).ok_or_else(|| anyhow::anyhow!("unknown --format {v}"))?);
            }
            "--out" => out = Some(PathBuf::from(next()?)),
            "--limit" => limit = next()?.parse()?,
            "--scratch" => scratch = PathBuf::from(next()?),
            other => anyhow::bail!("unknown argument {other}"),
        }
    }
    Ok(Args {
        input: input.ok_or_else(|| anyhow::anyhow!("--input is required"))?,
        format: format.ok_or_else(|| anyhow::anyhow!("--format is required"))?,
        out: out.ok_or_else(|| anyhow::anyhow!("--out is required"))?,
        limit,
        scratch,
    })
}

fn main() -> anyhow::Result<()> {
    let args = parse_args()?;
    let started = std::time::Instant::now();

    // Pass one mines: a shape needs `min_matches` sightings before Drain gives
    // it a template, so a single pass reports the corpus's head as unminable.
    let service = args.format_service();
    let mut miner = Miner::new(DrainConfig::default());
    let mut lines = 0u64;
    for_each_record(&args.input, args.limit, |rec| {
        lines += 1;
        miner.parse(service, severity_of(rec), rec);
    })?;
    let mined_seconds = started.elapsed().as_secs_f64();

    // Pass two reads the settled miner and builds the sessions.
    let mut sessions: HashMap<String, Session> = HashMap::new();
    let mut emitters = Intern::default();
    let mut services = Intern::default();
    let mut buf = String::new();
    let mut unparsed = 0u64;
    let mut ungrouped = 0u64;
    let mut overflow = 0u64;
    for_each_record(&args.input, args.limit, |rec| {
        let sev = severity_of(rec);
        let template_id = match miner.parse(service, sev, rec) {
            Parsed::Template { template_id, .. } => template_id,
            Parsed::Overflow => {
                overflow += 1;
                OVERFLOW
            }
        };
        let Some(f) = fields(args.format, rec, &mut buf) else {
            // A line whose format did not parse, or one with no request id: it
            // belongs to no request, so counting it as its own would invent traffic.
            if rec.len() > 1 {
                unparsed += 1;
            }
            return;
        };
        if f.session.is_empty() {
            ungrouped += 1;
            return;
        }
        let fine = emitters.id(f.fine);
        let coarse = emitters.id(f.coarse);
        let svc = services.id(f.service);
        let entry = sessions.entry(f.session.to_string()).or_insert(Session {
            lines: Vec::new(),
            service: svc,
            first_ts: f.ts_nanos,
        });
        entry.first_ts = entry.first_ts.min(f.ts_nanos);
        entry.lines.push((template_id, fine, coarse));
    })?;

    // Route: the template of the request's first line, standing in for
    // `http.route` on a corpus that has no route attribute.
    let mut scratch_ids = Vec::new();
    let mut steps: Vec<Step> = Vec::new();
    let mut overall: Vec<HashMap<Fingerprint, u64>> = vec![HashMap::new(); CANONS.len() + 2];
    // Index 0 is the fine emitter, index 1 the coarse one, all the way down:
    // emitter identity is the single biggest lever on every number below.
    let mut per_route: [HashMap<u32, HashMap<Fingerprint, u64>>; 2] = Default::default();
    let mut per_service: [HashMap<u32, HashMap<Fingerprint, u64>>; 2] = Default::default();
    let grains: [(&str, u64); 3] = [
        ("1m", 60_000_000_000),
        ("1h", HOUR_NANOS),
        ("1d", 24 * HOUR_NANOS),
    ];
    let mut registries: Vec<(usize, &str, Registry)> = grains
        .iter()
        .flat_map(|&(tag, n)| [(0, tag, Registry::new(n)), (1, tag, Registry::new(n))])
        .collect();
    let mut lengths: Vec<u32> = Vec::with_capacity(sessions.len());
    let mut emitters_per_request: [Vec<u32>; 2] = Default::default();
    let mut scratch_emitters: Vec<u32> = Vec::new();
    let count_distinct = |v: &mut Vec<u32>| {
        v.sort_unstable();
        v.dedup();
        v.len() as u32
    };

    for s in sessions.values() {
        lengths.push(s.lines.len() as u32);
        let route = s.lines.first().map(|l| l.0).unwrap_or(OVERFLOW);

        steps.clear();
        steps.extend(s.lines.iter().map(|l| Step::from(l.0, l.1)));
        for (i, (_, canon)) in CANONS.iter().enumerate() {
            let fp = fingerprint_with(&steps, *canon, &mut scratch_ids);
            *overall[i].entry(fp).or_insert(0) += 1;
        }

        for (which, emitter) in [(0usize, 1usize), (1, 2)] {
            steps.clear();
            steps.extend(
                s.lines
                    .iter()
                    .map(|l| Step::from(l.0, if emitter == 1 { l.1 } else { l.2 })),
            );
            scratch_emitters.clear();
            scratch_emitters.extend(steps.iter().map(|st| st.emitter));
            emitters_per_request[which].push(count_distinct(&mut scratch_emitters));

            let fp = fingerprint_with(&steps, Canon::Regions, &mut scratch_ids);
            *overall[CANONS.len() + which].entry(fp).or_insert(0) += 1;
            *per_route[which]
                .entry(route)
                .or_default()
                .entry(fp)
                .or_insert(0) += 1;
            *per_service[which]
                .entry(s.service)
                .or_default()
                .entry(fp)
                .or_insert(0) += 1;
            for (w, _, reg) in registries.iter_mut() {
                if *w == which {
                    reg.observe(route, fp, s.first_ts);
                }
            }
        }
    }

    lengths.sort_unstable();
    emitters_per_request[0].sort_unstable();
    emitters_per_request[1].sort_unstable();
    let pct = |v: &[u32], p: f64| -> u32 {
        if v.is_empty() {
            0
        } else {
            v[((v.len() as f64 - 1.0) * p).round() as usize]
        }
    };

    let mut by_canon = serde_json::Map::new();
    for (i, (name, _)) in CANONS.iter().enumerate() {
        by_canon.insert(
            name.to_string(),
            distribution_json(&distribution(&overall[i])),
        );
    }
    for (i, name) in ["regions_fine_emitter", "regions_coarse_emitter"]
        .iter()
        .enumerate()
    {
        by_canon.insert(
            name.to_string(),
            distribution_json(&distribution(&overall[CANONS.len() + i])),
        );
    }

    let group_json = |groups: &HashMap<u32, HashMap<Fingerprint, u64>>| {
        let mut distinct: Vec<usize> = groups.values().map(|m| m.len()).collect();
        distinct.sort_unstable();
        let as32: Vec<u32> = distinct.iter().map(|&n| n as u32).collect();
        serde_json::json!({
            "groups": groups.len(),
            "distinct_fingerprints_p50": pct(&as32, 0.5),
            "distinct_fingerprints_p90": pct(&as32, 0.9),
            "distinct_fingerprints_max": distinct.last().copied().unwrap_or(0),
            "distinct_fingerprints_total": distinct.iter().sum::<usize>(),
        })
    };

    let mut sizes = serde_json::Map::new();
    for (which, tag, reg) in registries.iter() {
        let emitter = if *which == 0 { "fine" } else { "coarse" };
        let key = format!("{emitter}_emitter_{tag}");
        let m = registry_bytes(reg, &args.scratch, &key)?;
        sizes.insert(
            key,
            serde_json::json!({
                "path_rows": reg.path_rows(),
                "bucket_rows": reg.bucket_rows(),
                "path_registry_bytes": m.registry_bytes,
                "bucket_rollup_bytes": m.rollup_bytes,
                "total_bytes": m.registry_bytes + m.rollup_bytes,
                "bytes_per_path_row":
                    round4(m.registry_bytes as f64 / reg.path_rows().max(1) as f64),
                "bytes_per_bucket_row":
                    round4(m.rollup_bytes as f64 / reg.bucket_rows().max(1) as f64),
                "first_occurrence_sqlite_ns_p50": m.lookup_ns_p50,
                "first_occurrence_sqlite_ns_worst": m.lookup_ns_worst,
                "first_occurrence_lookups": m.lookups,
            }),
        );
    }

    // How many paths are new per bucket: the number that decides whether a
    // first-occurrence alert is a signal or noise, read against that bucket's traffic.
    let mut novelty = serde_json::Map::new();
    for (which, tag, reg) in registries.iter() {
        // One minute is too fine to read and too long to publish; an hour and a
        // day between them cover a corpus of hours and a corpus of weeks.
        let grain = match *tag {
            "1h" => HOUR_NANOS,
            "1d" => 24 * HOUR_NANOS,
            _ => continue,
        };
        let mut new_paths: HashMap<u32, u64> = HashMap::new();
        for (_, _, st) in reg.iter_paths() {
            *new_paths
                .entry((st.first_seen_nanos / grain) as u32)
                .or_insert(0) += 1;
        }
        let mut traffic: HashMap<u32, u64> = HashMap::new();
        for (_, _, bucket, n) in reg.iter_buckets() {
            *traffic.entry(bucket).or_insert(0) += n;
        }
        let mut days: Vec<u32> = traffic.keys().copied().collect();
        days.sort_unstable();
        let series: Vec<serde_json::Value> = days
            .iter()
            .enumerate()
            .map(|(i, day)| {
                serde_json::json!({
                    "bucket": i,
                    "requests": traffic.get(day).copied().unwrap_or(0),
                    "new_paths": new_paths.get(day).copied().unwrap_or(0),
                })
            })
            .collect();
        // The first day is all new by definition, so the number that matters is
        // the steady state after it.
        let after_first: Vec<u64> = series
            .iter()
            .skip(1)
            .map(|d| d["new_paths"].as_u64().unwrap_or(0))
            .collect();
        let mut sorted = after_first.clone();
        sorted.sort_unstable();
        let emitter = if *which == 0 { "fine" } else { "coarse" };
        novelty.insert(
            format!("{emitter}_emitter_{tag}"),
            serde_json::json!({
                "buckets": series.len(),
                "new_paths_in_first_bucket": series.first().map(|d| d["new_paths"].clone()),
                "new_paths_per_bucket_after_the_first": {
                    "mean": round4(after_first.iter().sum::<u64>() as f64
                        / after_first.len().max(1) as f64),
                    "median": sorted.get(sorted.len() / 2).copied().unwrap_or(0),
                    "max": sorted.last().copied().unwrap_or(0),
                },
                "series": series.into_iter().take(1000).collect::<Vec<_>>(),
            }),
        );
    }

    // The first-occurrence query, timed. It reads the registry and nothing
    // else: no block is opened and no column is decoded.
    let reg = &registries[2].2;
    let mut first_seen_ns = Vec::new();
    let probes: Vec<(u32, Fingerprint)> = reg
        .iter_paths()
        .take(1000)
        .map(|(r, f, _)| (r, f))
        .collect();
    for _ in 0..20 {
        let t = std::time::Instant::now();
        let mut found = 0u64;
        for (r, f) in &probes {
            if reg.first_seen(*r, *f).is_some() {
                found += 1;
            }
        }
        assert_eq!(found as usize, probes.len());
        first_seen_ns.push(t.elapsed().as_nanos() as u64 / probes.len().max(1) as u64);
    }
    first_seen_ns.sort_unstable();

    let report = serde_json::json!({
        "corpus": args.input.to_string_lossy(),
        "format": format!("{:?}", args.format).to_lowercase(),
        "records": lines,
        "templates_mined": miner.templates().len(),
        "records_stored_raw": overflow,
        "records_with_no_request_id": ungrouped + unparsed,
        "requests": sessions.len(),
        "lines_per_request": {
            "p50": pct(&lengths, 0.5),
            "p90": pct(&lengths, 0.9),
            "p99": pct(&lengths, 0.99),
            "max": lengths.last().copied().unwrap_or(0),
            "mean": round4(lengths.iter().map(|&n| n as f64).sum::<f64>()
                / lengths.len().max(1) as f64),
        },
        "fine_emitters_per_request": {
            "p50": pct(&emitters_per_request[0], 0.5),
            "p90": pct(&emitters_per_request[0], 0.9),
            "max": emitters_per_request[0].last().copied().unwrap_or(0),
        },
        "coarse_emitters_per_request": {
            "p50": pct(&emitters_per_request[1], 0.5),
            "p90": pct(&emitters_per_request[1], 0.9),
            "max": emitters_per_request[1].last().copied().unwrap_or(0),
        },
        "by_canonicalisation": by_canon,
        "by_route_regions_fine": group_json(&per_route[0]),
        "by_route_regions_coarse": group_json(&per_route[1]),
        "by_service_regions_fine": group_json(&per_service[0]),
        "by_service_regions_coarse": group_json(&per_service[1]),
        "registry": sizes,
        "novelty_per_day": novelty,
        "first_occurrence_query_ns": {
            "p50": first_seen_ns[first_seen_ns.len() / 2],
            "worst": first_seen_ns.last().copied().unwrap_or(0),
            "probes": probes.len(),
        },
        "seconds": {
            "mine": round4(mined_seconds),
            "total": round4(started.elapsed().as_secs_f64()),
        },
    });

    std::fs::write(
        &args.out,
        format!("{}\n", serde_json::to_string_pretty(&report)?),
    )?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

impl Args {
    /// One service name for the whole file, which is how `logpress ingest-file`
    /// scopes the miner over a corpus.
    fn format_service(&self) -> &'static str {
        match self.format {
            Format::Hdfs => "hdfs",
            Format::OpenStack => "openstack",
            Format::Hadoop => "hadoop",
            Format::Corpus30 => "corpus30",
        }
    }
}
