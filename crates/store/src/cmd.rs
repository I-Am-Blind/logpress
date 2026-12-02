//! The `logpress stats`, `verify` and `reindex` command bodies.
//!
//! These three read or repair a store instead of querying it: `stats`
//! reports what was ingested and what it cost, `verify` checks the minute
//! counters against a full scan, and `reindex` rebuilds the per-block
//! summaries and the template registry.
//!
//! The only public module here, and the one place in the crate that
//! formats for a terminal. Everything else takes and returns values.

// So call sites here read `store::Store` and `store::reindex`.
use crate as store;
use anyhow::Result;
use logpress_config::Config;
use logpress_util::time::format_time;
use logpress_version::VERSION;

/// What one column of one block cost, accumulated across a store.
#[derive(Default, Clone, Copy)]
struct Cost {
    columns: usize,
    stored: usize,
    raw: usize,
}

impl Cost {
    fn add(&mut self, c: &logpress_codec::block::ColumnStat) {
        self.columns += 1;
        self.stored += c.stored_len;
        self.raw += c.raw_len;
    }
}

/// One row of an attribution table, ready to print or to serialise.
struct Row {
    name: String,
    /// The codes the name was built from. Compared only to break ties, so two
    /// rows of equal size never swap places between runs.
    key: (u8, u16),
    /// The identifying fields this row contributes to its JSON object, which
    /// differ per table: a single `code` for one keyed by role or by encoding,
    /// a `role` and a nullable `vtype` for the cross-tabulation.
    ids: String,
    cost: Cost,
}

/// Biggest consumer first: the question is always "what is taking the space",
/// and an ordering by code answers a different one.
fn biggest_first(mut v: Vec<Row>) -> Vec<Row> {
    v.sort_by(|a, b| b.cost.stored.cmp(&a.cost.stored).then(a.key.cmp(&b.key)));
    v
}

/// Where a store's bytes went: by column role, by chosen encoding, and by the
/// two together.
///
/// `logpress stats` answers "how much"; this answers "why". Each block's
/// directory records what every column cost and what representation it
/// chose, and the attribution is exhaustive, not approximate:
/// `roundtrip.rs` pins that a block's header bytes plus every column's
/// `stored_len` is exactly its payload length, and this reports the
/// residual so a reader can see that for themselves instead of taking it
/// on trust.
///
/// # Why three tables and not two
///
/// `role x encoding` is the one `docs/COMPRESSION-IDEAS.md` quotes (its
/// "where the bytes actually are" table is rows named `var:uuid`,
/// `var:front`, `dict`), and this is the command that produces it. The
/// two one-dimensional tables are each a projection of it, kept because
/// each answers a question on its own: "which part of a log line is
/// expensive" and "which representation is spending the most".
///
/// The encoding table counts *typed roles only*. A column's `vtype` is
/// its first uncompressed byte, and only five roles put a representation
/// tag there; for the rest that byte is data, and naming it would file
/// stored bytes under encoding names nothing chose. See
/// [`logpress_codec::column::role_is_typed`].
pub fn column_stats(
    dir: &std::path::Path,
    cfg: &Config,
    json: bool,
    per_column: bool,
) -> Result<()> {
    let store = store::Store::open_readonly(dir, &cfg.storage)?;
    let blocks = store.column_report()?;
    let report = tabulate_column_costs(&blocks);

    if json {
        return print_column_stats_json(&store, &blocks, &report, per_column);
    }

    print_column_stats_text(&store, blocks.len(), &report, per_column);
    Ok(())
}

/// What a store's columns cost, broken down by role, by chosen encoding,
/// and by the two together, with the untyped remainder and the residual
/// between the payload length and what the columns and header account for.
struct ColumnCostReport {
    roles: Vec<Row>,
    encodings: Vec<Row>,
    cross: Vec<Row>,
    untyped: Cost,
    header_bytes: usize,
    payload_bytes: usize,
    columns: usize,
    stored: usize,
    residual: i64,
    events: u64,
}

/// Attribute every column's stored and raw bytes to its role, to its
/// encoding, and to the two together, and total the header and payload
/// bytes across the given blocks.
fn tabulate_column_costs(blocks: &[crate::headers::BlockColumns]) -> ColumnCostReport {
    use logpress_codec::block::role_name;
    use logpress_codec::column::vtype_name;
    use std::collections::BTreeMap;

    let mut by_role: BTreeMap<u8, Cost> = BTreeMap::new();
    let mut by_encoding: BTreeMap<u8, Cost> = BTreeMap::new();
    let mut by_role_encoding: BTreeMap<(u8, Option<u8>), Cost> = BTreeMap::new();
    // The columns the encoding table cannot speak for, so that its rows can be
    // reconciled against the store total instead of quietly failing to add up.
    let mut untyped = Cost::default();
    let (mut header_bytes, mut payload_bytes, mut columns) = (0usize, 0usize, 0usize);
    for b in blocks {
        header_bytes += b.header_bytes;
        payload_bytes += b.payload_bytes;
        columns += b.columns.len();
        for c in &b.columns {
            by_role.entry(c.role).or_default().add(c);
            let encoding = c.encoding();
            match encoding {
                Some(_) => by_encoding.entry(c.vtype).or_default().add(c),
                None => untyped.add(c),
            }
            by_role_encoding
                .entry((c.role, encoding.map(|_| c.vtype)))
                .or_default()
                .add(c);
        }
    }
    let stored: usize = by_role.values().map(|v| v.stored).sum();
    // Header plus every column is the whole payload. Reported, not
    // asserted: a non-zero residual would mean this attribution is lying, and
    // the reader should be able to see that without reading the encoder.
    let residual = payload_bytes as i64 - (stored + header_bytes) as i64;
    let events: u64 = blocks.iter().map(|b| b.n_events).sum();

    let one_dimension = |m: &BTreeMap<u8, Cost>, name: fn(u8) -> &'static str| {
        biggest_first(
            m.iter()
                .map(|(code, cost)| Row {
                    name: name(*code).to_string(),
                    key: (*code, 0),
                    ids: format!(r#""code":{code}"#),
                    cost: *cost,
                })
                .collect(),
        )
    };
    let roles = one_dimension(&by_role, role_name);
    let encodings = one_dimension(&by_encoding, logpress_codec::column::vtype_name);
    let cross = biggest_first(
        by_role_encoding
            .iter()
            .map(|((role, vtype), cost)| Row {
                // `var:int_for` for a typed role, bare `dict` for one that
                // chooses nothing: the spelling `docs/COMPRESSION-IDEAS.md`
                // already uses.
                name: match vtype {
                    Some(v) => format!("{}:{}", role_name(*role), vtype_name(*v)),
                    None => role_name(*role).to_string(),
                },
                key: (*role, vtype.map_or(u16::MAX, u16::from)),
                ids: match vtype {
                    Some(v) => format!(r#""role":{role},"vtype":{v}"#),
                    None => format!(r#""role":{role},"vtype":null"#),
                },
                cost: *cost,
            })
            .collect(),
    );

    ColumnCostReport {
        roles,
        encodings,
        cross,
        untyped,
        header_bytes,
        payload_bytes,
        columns,
        stored,
        residual,
        events,
    }
}

/// Print a column cost report as one JSON object, with per-column detail
/// added only when `per_column` is set.
fn print_column_stats_json(
    store: &store::Store,
    blocks: &[crate::headers::BlockColumns],
    report: &ColumnCostReport,
    per_column: bool,
) -> Result<()> {
    let pct = |st: usize| {
        if report.stored == 0 {
            0.0
        } else {
            100.0 * st as f64 / report.stored as f64
        }
    };
    let j = |v: &[Row]| {
        v.iter()
            .map(|r| {
                format!(
                    r#"{{"name":{},{},"columns":{},"stored_bytes":{},"raw_bytes":{},"pct_of_stored":{:.3}}}"#,
                    serde_json::to_string(&r.name).unwrap_or_else(|_| "\"?\"".into()),
                    r.ids,
                    r.cost.columns,
                    r.cost.stored,
                    r.cost.raw,
                    pct(r.cost.stored)
                )
            })
            .collect::<Vec<_>>()
            .join(",")
    };
    let detail = match per_column {
        false => String::new(),
        true => format!(
            r#","columns_detail":[{}]"#,
            blocks
                .iter()
                .flat_map(|b| b.columns.iter().map(move |c| format!(
                    r#"{{"day":{},"block":{},"role":{},"group":{},"index":{},"vtype":{},"typed":{},"raw_bytes":{},"stored_bytes":{}}}"#,
                    b.day, b.id, c.role, c.group, c.index, c.vtype, c.encoding().is_some(),
                    c.raw_len, c.stored_len
                )))
                .collect::<Vec<_>>()
                .join(",")
        ),
    };
    println!(
        r#"{{"data_dir":{},"blocks":{},"events":{},"columns":{},"payload_bytes":{},"header_bytes":{},"stored_bytes":{},"unaccounted_bytes":{},"untyped_columns":{},"untyped_stored_bytes":{},"by_role":[{}],"by_vtype":[{}],"by_role_vtype":[{}]{}}}"#,
        serde_json::to_string(&store.dir().display().to_string())?,
        blocks.len(),
        report.events,
        report.columns,
        report.payload_bytes,
        report.header_bytes,
        report.stored,
        report.residual,
        report.untyped.columns,
        report.untyped.stored,
        j(&report.roles),
        j(&report.encodings),
        j(&report.cross),
        detail
    );
    Ok(())
}

/// Print a column cost report as the plain-text tables: by role, by
/// encoding, and by the two together.
fn print_column_stats_text(
    store: &store::Store,
    blocks_len: usize,
    report: &ColumnCostReport,
    per_column: bool,
) {
    let pct = |st: usize| {
        if report.stored == 0 {
            0.0
        } else {
            100.0 * st as f64 / report.stored as f64
        }
    };

    println!("data dir       {}", store.dir().display());
    println!("blocks         {}", blocks_len);
    println!("events         {}", report.events);
    println!("columns        {}", report.columns);
    println!("payload        {} bytes", report.payload_bytes);
    println!("  directory    {}", report.header_bytes);
    println!("  columns      {}", report.stored);
    println!("  unaccounted  {}", report.residual);
    for (title, note, v) in [
        ("by role", None, &report.roles),
        (
            "by encoding",
            Some(format!(
                "only the roles that choose one. {} column(s), {} bytes, {:.1}% of stored,\n  \
                 are in roles whose first byte is data rather than a tag; they are in\n  \
                 \"by role x encoding\" below and nowhere in this table.",
                report.untyped.columns,
                report.untyped.stored,
                pct(report.untyped.stored)
            )),
            &report.encodings,
        ),
        ("by role x encoding", None, &report.cross),
    ] {
        // Widened to the longest name instead of fixed, because a cross-tab
        // row is two names and a colon.
        let w = v.iter().map(|r| r.name.len()).max().unwrap_or(0).max(14);
        println!("\n{title}");
        if let Some(note) = note {
            println!("  {note}");
        }
        println!(
            "  {:<w$} {:>10} {:>14} {:>14} {:>7}",
            "",
            "columns",
            "stored",
            "raw",
            "%",
            w = w
        );
        for r in v.iter() {
            println!(
                "  {:<w$} {:>10} {:>14} {:>14} {:>6.1}%",
                r.name,
                r.cost.columns,
                r.cost.stored,
                r.cost.raw,
                pct(r.cost.stored),
                w = w
            );
        }
    }
    if per_column {
        println!("\n--per-column is JSON only; pipe it to jq");
    }
}

pub fn stats(dir: &std::path::Path, cfg: &Config, json: bool) -> Result<()> {
    let store = match open_store_or_report_missing(dir, cfg, json)? {
        Some(s) => s,
        None => return Ok(()),
    };
    let s = store.stats()?;
    let ratio = if s.stored_bytes > 0 {
        s.raw_bytes as f64 / s.stored_bytes as f64
    } else {
        0.0
    };
    if json {
        println!(
            r#"{{"version":{},"events":{},"blocks":{},"raw_bytes":{},"stored_bytes":{},"db_bytes":{},"cache_bytes":{},"ratio":{:.3},"templates":{},"attr_keys":{},"global_dict":{},"day_files":{},"dropped_records":{},"forward_dropped_blocks":{},"forward_oversize_blocks":{},"forward_unresolved_blocks":{},"forward_backfilled_blocks":{},"forward_superseded_blocks":{},{}}}"#,
            serde_json::to_string(VERSION)?,
            s.events,
            s.blocks,
            s.raw_bytes,
            s.stored_bytes,
            s.db_bytes,
            s.cache_bytes,
            ratio,
            s.templates,
            s.attr_keys,
            s.global_dict,
            s.day_files,
            s.dropped_records,
            s.forward.dropped,
            s.forward.oversize,
            s.forward.unresolved,
            s.forward.backfilled,
            s.forward.superseded,
            s.ingest_json()
        );
    } else {
        print_stats_text(&store, &s, ratio);
    }
    Ok(())
}

/// Open a store read-only, or, when the directory holds none yet, print
/// that fact (in the caller's chosen format) and say so with `Ok(None)`
/// instead of treating a fresh install as an error.
fn open_store_or_report_missing(
    dir: &std::path::Path,
    cfg: &Config,
    json: bool,
) -> Result<Option<store::Store>> {
    // Read-only: `stats` is routinely run against a directory a live agent owns,
    // and the writer holds an exclusive lock on it.
    //
    // A directory with no store in it is reported, not refused. `stats` is
    // the natural first command to run, and erroring on a fresh install
    // would be unhelpful; it also makes the resolved data directory visible,
    // which is what someone checking their configuration actually wants.
    match store::Store::open_readonly(dir, &cfg.storage) {
        Ok(s) => Ok(Some(s)),
        Err(_) if !super::is_data_dir(dir) => {
            if json {
                println!(
                    r#"{{"version":{},"data_dir":{},"exists":false,"events":0,"blocks":0}}"#,
                    serde_json::to_string(VERSION)?,
                    serde_json::to_string(&dir.display().to_string())?
                );
            } else {
                println!("data dir       {}", dir.display());
                println!("no store here yet — nothing has been ingested");
            }
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Print the plain-text `stats` report: counts, sizes, the compression
/// ratio, and whichever of capture, trace context, forwarding and
/// dropped-record sections have something to say.
fn print_stats_text(store: &store::Store, s: &store::Stats, ratio: f64) {
    println!("data dir       {}", store.dir().display());
    println!("events         {}", s.events);
    println!("blocks         {}", s.blocks);
    println!("templates      {}", s.templates);
    println!("attribute keys {}", s.attr_keys);
    // Worth surfacing because retention never prunes it: day files age out,
    // meta.db only grows.
    println!("global dict    {} entries", s.global_dict);
    println!("day files      {}", s.day_files);
    println!(
        "raw bytes      {} (unpacked events, not the ingested file)",
        s.raw_bytes
    );
    println!("block bytes    {}", s.stored_bytes);
    // This counts every file in the directory, not just the `.db` files:
    // it includes the `-wal` and `-shm` files SQLite opens beside each
    // database, because this is the denominator docs/BENCHMARKS.md
    // divides into. A `-shm` file outlives the read-only connection that
    // created it, so the first run of this command can leave the
    // directory larger than the figure it just printed.
    println!(
        "on disk        {} (every file here, -wal and -shm too)",
        s.db_bytes
    );
    if s.cache_bytes > 0 {
        println!(
            "query cache    {} (answers, evicted under a cap)",
            s.cache_bytes
        );
    }
    println!("ratio          {ratio:.2}x  (unpacked events / block bytes)");
    if s.db_bytes > 0 {
        println!(
            "ratio on disk  {:.2}x  (unpacked events / on disk)",
            s.raw_bytes as f64 / s.db_bytes as f64
        );
    }
    // Neither of those is the ratio this project publishes. The published one
    // divides the *file* (which `ingest-file` prints and no store can know,
    // since an agent fed over OTLP never saw a file) by `on disk` above. Said
    // in full in docs/BENCHMARKS.md §0 and nowhere else, so there is one place
    // to fix.
    println!("               Neither is the published compression ratio, which divides");
    println!("               the ingested file (ingest-file prints it) by `on disk`.");
    // Only when there are any. A zero here every time would train people to
    // stop reading the line, which is the opposite of what it is for.
    // Only when the filter removed something. Silent deletion is the failure
    // mode `[capture]` exists to avoid, so a store that dropped lines says so
    // here as well as in the agent's own log.
    if s.ingest.capture_dropped_total() > 0 {
        println!();
        println!(
            "capture        {} line(s) dropped below capture.min_severity",
            s.ingest.capture_dropped_total()
        );
        for (i, band) in logpress_config::SEVERITY_BANDS.iter().enumerate() {
            if s.ingest.capture_dropped[i] > 0 {
                println!("               {band:<6} {}", s.ingest.capture_dropped[i]);
            }
        }
        println!("               Cumulative for this data directory. These lines were");
        println!("               never stored and cannot be recovered.");
    }
    // Printed whenever anything has arrived, filter or no filter. The number
    // exists to be read before deciding whether a trace-keyed feature is
    // worth turning on, and a store with no trace ids is exactly the answer
    // somebody needs.
    if let Some(coverage) = s.ingest.trace_coverage() {
        println!();
        println!(
            "trace ids      {:.1}% of {} line(s) that arrived",
            coverage * 100.0,
            s.ingest.traced_lines + s.ingest.untraced_lines
        );
    }
    // Only when the feature has done something, for the same reason the
    // drop counts are. This is the other side of the block above: those
    // lines were deleted, these were deleted and then put back.
    if s.ingest.trace_context_requests > 0 || s.ingest.trace_context_governed > 0 {
        println!();
        println!(
            "trace context  {} line(s) put back below capture.min_severity, for {} \
             failed request(s)",
            s.ingest.trace_context_lines, s.ingest.trace_context_requests
        );
        println!(
            "               {} failed request(s) turned down by the storm governor,",
            s.ingest.trace_context_governed
        );
        println!("               so their other lines stayed deleted.");
        if s.ingest.trace_context_governed > 0 {
            println!("               Turning requests down during an incident is the governor");
            println!("               working. Doing it the rest of the time means");
            println!("               capture.trace_context_requests is below your error rate.");
        }
    }
    // The forwarding link's own losses, and the one number here that means
    // the upstream copy is incomplete.
    //
    // Only when something happened, like the blocks above. A block
    // evicted from the send queue or too large to frame has no other
    // visible trace: once the receiver's cumulative resume mark moves
    // past the gap, nothing on either end can say a block went missing
    // except these counts.
    if !s.forward.is_quiet() {
        println!();
        println!(
            "forward        {} block(s) re-offered from local storage",
            s.forward.backfilled
        );
        println!(
            "               {} dropped from the send queue, {} too large to frame",
            s.forward.dropped, s.forward.oversize
        );
        println!(
            "               {} dropped because the upstream said it already held them",
            s.forward.superseded
        );
        if s.forward.unresolved > 0 {
            println!(
                "               {} sequence(s) COULD NOT be re-offered — compacted or",
                s.forward.unresolved
            );
            println!("               expired. The upstream copy is missing those events and");
            println!("               cannot be repaired from here. The agent's log names each");
            println!("               sequence and its event count.");
        } else {
            println!("               Nothing was lost: every one was read back and resent.");
        }
    }
    if s.dropped_records > 0 {
        println!();
        println!("dropped        {} record(s) refused", s.dropped_records);
        println!("               usually a template and its arguments disagreeing on count.");
        println!("               The sender cannot see this: the batch carrying a refused");
        println!("               record is still acknowledged. Run the agent at");
        println!("               LOGPRESS_LOG=debug to see each one.");
    }
}

/// `logpress verify`: do the counters agree with the blocks they came from.
pub fn verify(dir: &std::path::Path, cfg: &Config, since: &str, until: Option<&str>) -> Result<()> {
    let now = logpress_util::time::now_nanos();
    let w = logpress_util::time::window(since, until, now, now)?;
    let (since_nanos, until_nanos) = (w.since, w.until);

    let store = store::Store::open_readonly(dir, &cfg.storage)?;
    let c = store.rollup_verify(since_nanos, until_nanos)?;
    // Before the numbers, because it is what they are about. A minute counter
    // can only be checked a whole minute at a time, so a window given to the
    // second is answered out to both ends of the minutes it touches, and the
    // rows in the difference are in these totals.
    if let Some((lo, hi)) = c.covered {
        println!("checked        {} to {}", format_time(lo), format_time(hi));
    }
    println!("blocks read    {}", c.blocks);
    println!("rows scanned   {}", c.scanned);
    println!("rows counted   {}", c.rolled_up);
    if let Some(from) = c.unverifiable_before {
        println!(
            "unchecked      minutes before {}, whose blocks are gone",
            format_time(from)
        );
    }
    if c.agrees() {
        println!("agree          yes");
        Ok(())
    } else {
        println!(
            "agree          NO — off by {}",
            c.scanned.abs_diff(c.rolled_up)
        );
        anyhow::bail!(
            "the minute counters disagree with the blocks: {} scanned against {} counted. \
             They cannot be recomputed once the raw is gone, so this needs looking at now.",
            c.scanned,
            c.rolled_up
        )
    }
}

pub fn reindex(dir: &std::path::Path, cfg: &Config) -> Result<()> {
    let mut store = store::Store::open_with(dir, &cfg.storage)?;
    let r = store::reindex(&mut store)?;
    println!(
        "reindexed {} blocks across {} day files: {} rows, {} templates",
        r.blocks, r.days, r.rows, r.templates
    );
    Ok(())
}
