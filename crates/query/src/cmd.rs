//! The `logpress query`, `count`, `rate` and `query-server` command bodies:
//! turn parsed arguments into a `QueryOpts`, call the engine in
//! [`super::scan`], render what comes back.

use crate as query;
use anyhow::Result;
use logpress_config::Config;
use logpress_store as store;
use logpress_util::time::format_time;

mod args;

pub use args::QueryArgs;

pub fn run_query(
    dir: &std::path::Path,
    cfg: &Config,
    opts: &query::QueryOpts,
    json: bool,
    explain: bool,
) -> Result<()> {
    let st = render_rows(dir, cfg, opts, json)?;
    report_result(dir, cfg, &st, json, explain)
}

/// Run the query and write each matched row to stdout as it comes in,
/// returning the stats the engine collected.
///
/// Rows are written as JSON when `json` is set, otherwise as a plain table
/// with a bracketed trace id when the event carries one.
fn render_rows(
    dir: &std::path::Path,
    cfg: &Config,
    opts: &query::QueryOpts,
    json: bool,
) -> Result<query::QueryStats> {
    use std::io::Write;
    // Locked once for the whole run: at a hundred thousand matches, a
    // per-line lock dominates the time.
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    // No cursor here: `logpress query` is one command that prints one
    // answer. See `docs/QUERY-API.md` for paging over HTTP.
    let st = query::run(dir, cfg, opts, |ev, _at| {
        if json {
            query::api::write_row(&mut out, ev)?;
        } else {
            match ev.trace_id {
                Some(t) => writeln!(
                    out,
                    "{}  {:<5}  [{}]  {}",
                    format_time(ev.time_unix_nano),
                    ev.severity_name(),
                    &logpress_util::fmt::format_hex(&t)[..16],
                    ev.body
                )?,
                None => writeln!(
                    out,
                    "{}  {:<5}  {}",
                    format_time(ev.time_unix_nano),
                    ev.severity_name(),
                    ev.body
                )?,
            }
        }
        Ok(true)
    })?;
    out.flush()?;
    Ok(st)
}

/// Print everything a query owes an operator after the rows themselves:
/// corrupt-block warnings, the empty-result note, `--json` aggregates, the
/// histogram and group bars, the `--explain` breakdown or one-line summary,
/// and the `LOGPRESS_QUERY_STATS_JSON` dump.
///
/// The blocks below run in the order they print output; do not reorder them.
fn report_result(
    dir: &std::path::Path,
    cfg: &Config,
    st: &query::QueryStats,
    json: bool,
    explain: bool,
) -> Result<()> {
    use std::io::Write;
    // Printed first: it changes what the counts and histogram below mean,
    // since "no events matched" may describe missing blocks, not an empty
    // window. Goes to stderr unconditionally, including under `--json`, and
    // never changes the exit status.
    if st.blocks_skipped_corrupt > 0 {
        eprintln!(
            "WARNING: {} block(s) in this range could not be read and were skipped, so \
             this answer is missing whatever they held. First: {}. Every one of them is \
             named at warn level in the agent's own log; `logpress reindex` decodes the \
             whole store and is how to find the rest.",
            st.blocks_skipped_corrupt,
            st.first_corrupt.as_deref().unwrap_or("(unrecorded)"),
        );
    }
    // Also in stdout's JSON stream, for a consumer that never reads stderr;
    // the same bytes the HTTP API sends (see [`query::api::write_partial`]).
    // Printed before `_summary`, which it qualifies.
    if json && st.blocks_skipped_corrupt > 0 {
        let mut o = std::io::stdout().lock();
        query::api::write_partial(&mut o, st)?;
        o.flush()?;
    }

    // An empty result is ambiguous: no data, or data outside the window.
    // The second is usually a mis-set --since.
    if st.events_matched == 0 {
        if let Ok(store) = store::Store::open_readonly(dir, &cfg.storage) {
            if let Ok(Some((lo, hi))) = store.time_span() {
                eprintln!(
                    "no events matched. This store holds data from {} to {} — \
                     widen the window with --since if that is outside it.",
                    format_time(lo),
                    format_time(hi)
                );
            }
        }
    }

    // With --json, aggregates go to stdout as one final object, not a bar
    // chart on stderr, so a consumer never has to parse one.
    //
    // Tagged `_summary` and emitted last, so a reader that only wants rows
    // can skip it on the key. Only when an aggregate was asked for: plain
    // `--json` stays one row per line. `--explain` does not trigger it;
    // diagnostics stay on stderr.
    if json && query::api::has_summary(st) {
        let mut o = std::io::stdout().lock();
        query::api::write_summary(&mut o, st)?;
        o.flush()?;
    }

    // The histogram is the answer, not diagnostics, but still goes to
    // stderr so `--json` output stays one object per line.
    if !st.buckets.is_empty() && !json {
        let peak = st.buckets.values().copied().max().unwrap_or(1).max(1);
        let total: u64 = st.buckets.values().sum();
        eprintln!();
        for (idx, count) in &st.buckets {
            let at = idx * st.bucket_ns;
            // Unicode eighths, so a bucket holding one event is still
            // visible instead of rounding away to "no data here".
            let filled = (*count as f64 / peak as f64) * 40.0;
            let full = filled as usize;
            let rem = ((filled - full as f64) * 8.0).round() as usize;
            let mut bar = "\u{2588}".repeat(full);
            if rem > 0 {
                bar.push(
                    [
                        '\u{258f}', '\u{258e}', '\u{258d}', '\u{258c}', '\u{258b}', '\u{258a}',
                        '\u{2589}',
                    ][(rem - 1).min(6)],
                );
            }
            if bar.is_empty() && *count > 0 {
                bar.push('\u{258f}');
            }
            eprintln!("{}  {:>9}  {}", format_time(at), count, bar);
        }
        eprintln!(
            "{total} matched across {} buckets of {}",
            st.buckets.len(),
            logpress_util::time::format_duration(st.bucket_ns)
        );
    }
    if !st.groups.is_empty() && !json {
        let rows = query::api::groups_ranked(&st.groups);
        let total: u64 = st.groups.values().sum();
        let peak = rows.first().map(|(_, c)| **c).unwrap_or(1).max(1);
        eprintln!();
        for (label, count) in rows.iter().take(40) {
            let bar = "\u{2588}".repeat(((**count as f64 / peak as f64) * 24.0).round() as usize);
            let shown: String = label.chars().take(88).collect();
            eprintln!("{:>10}  {:<24}  {}", count, bar, shown);
        }
        if rows.len() > 40 {
            eprintln!("{:>10}  ({} more groups)", "", rows.len() - 40);
        }
        eprintln!("{total} matched across {} groups", rows.len());
    }
    if explain {
        print_explain(st);
    } else {
        // Printed on every query by default; suppressed under `--explain`,
        // which already covers everything in it and more.
        eprintln!("{}", summary_line(st));
    }
    print_querystats_json(st);
    Ok(())
}

/// Print the `--explain` breakdown: block counts, the decode split, table
/// load times and where the first result landed, one paragraph on stderr.
///
/// Called only when `--explain` was given; the plain run prints
/// [`summary_line`] instead.
fn print_explain(st: &query::QueryStats) {
    eprintln!(
        "scanned {} blocks ({} decoded, {} skipped by service, {} by trace bloom, \
         {} by severity, {} by byte pairs, {} by tokens), {} events, {} matched, \
         {:.1} MiB decoded, {:.0} ms",
        st.blocks_total,
        st.blocks_decoded,
        st.blocks_pruned_service,
        st.blocks_pruned_bloom,
        st.blocks_pruned_severity,
        st.blocks_pruned_bigram,
        st.blocks_pruned_token,
        st.events_scanned,
        st.events_matched,
        logpress_util::fmt::as_mib(st.bytes_decoded),
        st.elapsed_ms
    );
    eprintln!(
        "  of which {:.0} ms decoding blocks and {:.0} ms applying filters",
        st.decode_ms, st.filter_ms
    );
    // Only when the probe ran, since it's off by default. Both numbers
    // matter: a probe that pruned nothing still cost its walk.
    if st.probe_ms > 0.0 || st.blocks_pruned_contains > 0 {
        eprintln!(
            "  substring probe: {} block(s) skipped unread, {:.1} ms spent probing",
            st.blocks_pruned_contains, st.probe_ms
        );
    }
    // Only when the cache took part. The two numbers are separate facts:
    // what this query skipped reading, and what the next one will.
    if st.blocks_from_cache > 0 || st.blocks_cached > 0 {
        eprintln!(
            "  result cache: {} block(s) served without a read, {} stored",
            st.blocks_from_cache, st.blocks_cached
        );
    }
    // A skipped block is inside the scan total but outside the decoded and
    // pruning counts; without this line it is unaccounted for.
    if st.blocks_skipped_corrupt > 0 {
        eprintln!(
            "  {} of those block(s) could not be read at all, and are counted in the \
             scan total and in nothing else",
            st.blocks_skipped_corrupt
        );
    }
    // Only for an aggregate, the only shape with partials to merge.
    // `filter_ms` above is summed across decode threads and exceeds the
    // total; this number is not, and shows whether merging left one thread.
    if st.bucket_ns > 0 || !st.groups.is_empty() {
        eprintln!(
            "  merging the blocks' counts: {:.2} ms of {:.0} ms",
            st.merge_ms, st.elapsed_ms
        );
    }
    // Two lines, not one: `startup` is what a query pays before it knows
    // whether it has any work, `tables` is the cost of the first real
    // block decoded. A query the result cache answers whole pays neither.
    eprintln!("  startup: {:.1} ms before the first block", st.startup_ms);
    eprintln!(
        "  tables: {:.1} ms templates, {:.1} ms stacks, {:.1} ms dictionary, \
         {:.1} ms zstd dictionaries",
        st.templates_ms, st.stacks_ms, st.gdict_ms, st.zdicts_ms
    );
    // `values` and `predicate` are reported apart: folded together, the
    // predicate would look more expensive than it is and hide the
    // allocator cost inside it.
    let d = &st.decode;
    eprintln!(
        "  decode: {:.0} ms decompress, {:.0} ms columns, {:.0} ms values, \
         {:.0} ms predicate, {:.0} ms building events",
        d.decompress_ns as f64 / 1e6,
        d.columns_ns as f64 / 1e6,
        d.vars_ns as f64 / 1e6,
        d.predicate_ns as f64 / 1e6,
        d.materialise_ns as f64 / 1e6,
    );
    // Only when the projection dropped a column; a row query reads every
    // column and has nothing to report here.
    if d.columns_skipped > 0 {
        eprintln!(
            "  projection: {} column(s) stepped over without decompressing, \
             {:.1} MiB of stored bytes never touched",
            d.columns_skipped,
            logpress_util::fmt::as_mib(d.bytes_skipped),
        );
    }
    eprintln!(
        "  {} columns, {:.1} MiB compressed -> {:.1} MiB",
        d.columns,
        logpress_util::fmt::as_mib(d.compressed_bytes),
        logpress_util::fmt::as_mib(d.uncompressed_bytes),
    );
    // Only for a histogram, the only shape that buckets. Printed even when
    // both counts are zero, since that is what a --group-by or --host
    // filter looks like here.
    if st.bucket_ns > 0 {
        if st.histogram_from_counters {
            eprintln!(
                "  bucketing: from the minute counters; {} block(s) read for the page",
                st.blocks_decoded
            );
        } else {
            eprintln!(
                "  bucketing: {} blocks counted by popcount, {} row by row",
                st.blocks_bucketed_by_popcount, st.blocks_bucketed_by_scan
            );
        }
    }
    match st.first_result_ms {
        Some(ms) => eprintln!("  first result after {ms:.0} ms"),
        None => eprintln!("  first result: never (nothing matched)"),
    }
}

/// Print the `LOGPRESS_QUERY_STATS_JSON` line, or nothing when that
/// variable is unset.
fn print_querystats_json(st: &query::QueryStats) {
    // Machine-readable, for a benchmark script that needs the numbers, not
    // the sentence. Printed on stderr with the rest of --explain, so it
    // cannot land in --json output on stdout.
    if std::env::var_os("LOGPRESS_QUERY_STATS_JSON").is_some() {
        let d = &st.decode;
        let first = match st.first_result_ms {
            Some(v) => format!("{v:.3}"),
            None => "null".to_string(),
        };
        eprintln!(
            concat!(
                r#"QUERYSTATS {{"elapsed_ms":{:.3},"first_result_ms":{},"#,
                r#""decode_ms":{:.3},"filter_ms":{:.3},"merge_ms":{:.3},"#,
                r#""startup_ms":{:.3},"templates_ms":{:.3},"stacks_ms":{:.3},"#,
                r#""gdict_ms":{:.3},"zdicts_ms":{:.3},"#,
                r#""decompress_ms":{:.3},"columns_ms":{:.3},"vars_ms":{:.3},"#,
                r#""columns_skipped":{},"bytes_skipped":{},"#,
                r#""predicate_ms":{:.3},"materialise_ms":{:.3},"rows_materialised":{},"#,
                r#""rows_unjudged":{},"#,
                r#""blocks_total":{},"blocks_decoded":{},"blocks_from_cache":{},"#,
                r#""blocks_cached":{},"blocks_pruned_service":{},"#,
                r#""blocks_pruned_bloom":{},"blocks_pruned_severity":{},"#,
                r#""blocks_pruned_bigram":{},"blocks_pruned_token":{},"#,
                r#""blocks_pruned_contains":{},"probe_ms":{:.3},"#,
                r#""blocks_bucketed_by_popcount":{},"blocks_bucketed_by_scan":{},"#,
                r#""histogram_from_counters":{},"groups_from_counters":{},"#,
                r#""events_scanned":{},"events_matched":{},"bytes_decoded":{},"columns":{}}}"#
            ),
            st.elapsed_ms,
            first,
            st.decode_ms,
            st.filter_ms,
            st.merge_ms,
            st.startup_ms,
            st.templates_ms,
            st.stacks_ms,
            st.gdict_ms,
            st.zdicts_ms,
            d.decompress_ns as f64 / 1e6,
            d.columns_ns as f64 / 1e6,
            d.vars_ns as f64 / 1e6,
            d.columns_skipped,
            d.bytes_skipped,
            d.predicate_ns as f64 / 1e6,
            d.materialise_ns as f64 / 1e6,
            d.rows_materialised,
            d.rows_unjudged,
            st.blocks_total,
            st.blocks_decoded,
            st.blocks_from_cache,
            st.blocks_cached,
            st.blocks_pruned_service,
            st.blocks_pruned_bloom,
            st.blocks_pruned_severity,
            st.blocks_pruned_bigram,
            st.blocks_pruned_token,
            st.blocks_pruned_contains,
            st.probe_ms,
            st.blocks_bucketed_by_popcount,
            st.blocks_bucketed_by_scan,
            st.histogram_from_counters,
            st.groups_from_counters,
            st.events_scanned,
            st.events_matched,
            st.bytes_decoded,
            d.columns,
        );
    }
}

/// What one query cost, in one line, for stderr.
///
/// Never in the `_summary` object stdout carries for `--json` (see
/// [`super::api::has_summary`]): `docs/QUERY-API.md` promises that a plain
/// row query returns rows and nothing else.
fn summary_line(st: &query::QueryStats) -> String {
    let pruned = st.blocks_pruned_service
        + st.blocks_pruned_bloom
        + st.blocks_pruned_severity
        + st.blocks_pruned_bigram
        + st.blocks_pruned_token;
    // Left off when nothing matched, since the counts already say so;
    // never printed as "never".
    let first = match st.first_result_ms {
        Some(ms) => format!(", first result {ms:.0} ms"),
        None => String::new(),
    };
    format!(
        "{} matched of {} scanned, {} shown; {} of {} blocks decoded, \
         {} from cache, {} pruned; {:.0} ms{first}",
        st.events_matched,
        st.events_scanned,
        st.events_emitted,
        st.blocks_decoded,
        st.blocks_total,
        st.blocks_from_cache,
        pruned,
        st.elapsed_ms,
    )
}

/// `logpress query-server`: the query API as its own process.
///
/// Separate from `run`: a query takes no writer lock, so this can serve a
/// directory another process is writing to, or one nothing is writing to.
pub fn query_server(cfg: &Config, listen: Option<&str>) -> Result<()> {
    let target = listen.unwrap_or(&cfg.query.listen);
    let ep = logpress_wire::transport::Endpoint::parse(target)
        .map_err(|e| anyhow::anyhow!("query.listen: {e}"))?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let server =
            query::api::Server::bind(&ep, cfg.server.data_dir.clone(), cfg.clone()).await?;
        tracing::info!("query API on {} — GET /v1/query", server.describe());
        server.serve().await
    })
}

/// `logpress count`: the alert path, answered from the minute counters.
#[allow(clippy::too_many_arguments)]
pub fn count(
    dir: &std::path::Path,
    cfg: &Config,
    since: &str,
    until: Option<&str>,
    service: Option<&str>,
    min_severity: Option<i32>,
    buckets: bool,
    json: bool,
) -> Result<()> {
    let now = logpress_util::time::now_nanos();
    let w = logpress_util::time::window(since, until, now, now)?;
    let (since_nanos, until_nanos) = (w.since, w.until);

    let store = store::Store::open_readonly(dir, &cfg.storage)?;
    let answer = store.rollup_query(&store::RollupQuery {
        since_nanos,
        until_nanos,
        service,
        min_severity,
    })?;

    // Both questions live on the answer's reach, so `count` and `rate` cannot
    // disagree about whether the same window is trustworthy.
    let reach = answer.reach();
    let incomplete = reach.counters_are_short(since_nanos);
    let raw_gone = reach.raw_is_gone(since_nanos);

    // The span the counters actually answered, not always the one asked
    // for. Always included here, unlike the printed note, so no consumer
    // has to branch on whether the field is present.
    let (answered_since, answered_until) = store::answered_window(since_nanos, until_nanos);

    if json {
        let rows: Vec<String> = answer
            .buckets
            .iter()
            .map(|b| query::api::bucket_json(store::bucket_start(b.bucket_min), b.n))
            .collect();
        println!(
            r#"{{"since":"{}","until":"{}","total":{},"counters_cover_the_whole_range":{},"raw_still_here":{},"buckets":[{}]}}"#,
            format_time(answered_since),
            format_time(answered_until),
            answer.total,
            !incomplete,
            !raw_gone,
            if buckets {
                rows.join(",")
            } else {
                String::new()
            }
        );
        return Ok(());
    }

    if buckets {
        for b in &answer.buckets {
            println!(
                "{}  {}",
                format_time(store::bucket_start(b.bucket_min)),
                b.n
            );
        }
    }
    print_answered_window(since_nanos, until_nanos, None);
    println!("total          {}", answer.total);
    print_window_notes(since_nanos, until_nanos);
    print_reach_notes(&reach, since_nanos);
    Ok(())
}

/// The span the minute counters actually answered, printed as one line of
/// the same table as `total`.
///
/// Counters floor to whole minutes, so this usually differs from the window
/// asked for; see [`print_window_notes`] for the one case worth explaining.
///
/// `minutes` is the rate denominator, included here so `rate` needs only
/// one `window` line. Shared by `count` and `rate`, like
/// [`print_reach_notes`], so the two cannot describe the same store
/// differently.
pub(crate) fn print_answered_window(since_nanos: u64, until_nanos: u64, minutes: Option<u64>) {
    let (from, to) = store::answered_window(since_nanos, until_nanos);
    let denominator = match minutes {
        Some(m) => format!("  ({m} minute(s))"),
        None => String::new(),
    };
    println!(
        "window         {} to {}{denominator}",
        format_time(from),
        format_time(to)
    );
}

/// The prose behind the widened front edge, when there is one.
///
/// Fires only when the counters start earlier than `--since`: that pulls in
/// rows the caller did not ask for, unlike the unsurprising widening at the
/// end of a closed range. Separate from [`print_answered_window`] and
/// printed after the last figure, since a paragraph in the middle of a
/// table breaks the table.
pub(crate) fn print_window_notes(since_nanos: u64, until_nanos: u64) {
    let (from, _) = store::answered_window(since_nanos, until_nanos);
    if from >= since_nanos {
        return;
    }
    println!();
    println!("A counter holds a whole minute or none of it, so this window starts at the");
    println!("top of the minute --since falls in. Rows stamped before --since, back to");
    println!("{}, are in these numbers.", format_time(from));
}

/// What a counter answer needs said beside it when it is not the whole truth.
///
/// Shared by `count` and `rate` so the two cannot describe the same store
/// differently.
pub(crate) fn print_reach_notes(reach: &store::RollupReach, since_nanos: u64) {
    if reach.counters_are_short(since_nanos) {
        println!();
        println!("The counters do not cover the whole range asked for, so this is a");
        println!("lower bound rather than an answer. Run `logpress reindex` to rebuild");
        println!("them from the blocks that are still here.");
    } else if reach.raw_is_gone(since_nanos) {
        println!();
        println!("The blocks for part of this range have been deleted by retention.");
        println!("The counts are exact -- the counters outlive the raw on purpose -- but");
        println!("`logpress query` cannot show you the lines behind them.");
    }
}

/// `logpress rate`: rate and error rate per service, from the minute counters.
pub fn rate(
    dir: &std::path::Path,
    cfg: &Config,
    since: &str,
    until: Option<&str>,
    error_severity: i32,
    json: bool,
) -> Result<()> {
    let now = logpress_util::time::now_nanos();
    let w = logpress_util::time::window(since, until, now, now)?;
    let (since_nanos, until_nanos) = (w.since, w.until);

    let store = store::Store::open_readonly(dir, &cfg.storage)?;
    let answer = store.red_query(&store::RedQuery {
        since_nanos,
        until_nanos,
        error_severity,
    })?;
    let minutes = answer.minutes;

    if json {
        let rows: Vec<String> = answer
            .services
            .iter()
            .map(|r| {
                format!(
                    r#"{{"service":{},"events":{},"errors":{},"per_second":{:.4},"error_fraction":{:.6}}}"#,
                    serde_json::Value::from(r.service.as_str()),
                    r.rows,
                    r.errors,
                    r.per_second(minutes),
                    r.error_fraction().unwrap_or(0.0)
                )
            })
            .collect();
        // Through the same function that decides the widened span elsewhere,
        // not reimplemented here. `bucket_end` also saturates where
        // `bucket_start(n + 1) - 1` would overflow on the last minute a u64
        // can hold.
        let (answered_since, answered_until) = store::answered_window(since_nanos, until_nanos);
        println!(
            r#"{{"since":"{}","until":"{}","minutes":{},"events":{},"errors":{},"error_severity":{},"counters_cover_the_whole_range":{},"raw_still_here":{},"services":[{}]}}"#,
            format_time(answered_since),
            format_time(answered_until),
            minutes,
            answer.rows,
            answer.errors,
            error_severity,
            !answer.reach.counters_are_short(since_nanos),
            !answer.reach.raw_is_gone(since_nanos),
            rows.join(",")
        );
        return Ok(());
    }

    println!(
        "{:<24}{:>12}{:>10}{:>12}{:>12}",
        "service", "events", "per sec", "errors", "error rate"
    );
    for r in &answer.services {
        println!(
            "{:<24}{:>12}{:>10.2}{:>12}{:>11.2}%",
            r.service,
            r.rows,
            r.per_second(minutes),
            r.errors,
            r.error_fraction().unwrap_or(0.0) * 100.0
        );
    }
    if answer.services.is_empty() {
        println!("(no service has a row in this window)");
    }
    println!();
    print_answered_window(since_nanos, until_nanos, Some(minutes));
    let overall = if answer.rows > 0 {
        answer.errors as f64 / answer.rows as f64 * 100.0
    } else {
        0.0
    };
    println!(
        "total          {} event(s), {} at severity >= {error_severity} ({overall:.2}%)",
        answer.rows, answer.errors
    );
    print_window_notes(since_nanos, until_nanos);
    print_reach_notes(&answer.reach, since_nanos);
    Ok(())
}
