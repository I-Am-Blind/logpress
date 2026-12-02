//! logpress: collector, storage engine and query API in one binary.
//!
//! - `cli.rs`: the command line, every subcommand and its flags
//! - `serve.rs`: the agent running, which is what `Cmd`'s absence means
//!
//! Everything else is a module directory, listed below.

// Denied for the binary, allowed in tests where `assert!` expands to `panic!`.
#![cfg_attr(
    not(test),
    deny(
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::dbg_macro,
        clippy::mem_forget,
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::too_many_lines,
        clippy::cognitive_complexity,
        unreachable_pub
    )
)]

// logpress-config restates tokio's semaphore limit instead of depending on
// an async runtime to check a number; change either and the build stops.
const _: () = assert!(
    logpress_config::MAX_SEMAPHORE_PERMITS == tokio::sync::Semaphore::MAX_PERMITS,
    "config's copy of Semaphore::MAX_PERMITS has drifted from tokio's"
);

mod advise;
mod auth;
mod cli;
mod logging;
mod probe;
mod serve;

pub(crate) use cli::AuthCmd;
use cli::{Cli, Cmd};
use logpress_detect as detect;
use logpress_ingest as ingest;
use logpress_query as query;
use logpress_receivers::{net, otlp_receiver};
use logpress_store as store;
use serve::run;

use anyhow::Result;
use clap::{Parser, Subcommand};
use logpress_config::{CliOverrides, Config};
use std::path::{Path, PathBuf};

/// jemalloc, configured to return freed pages to the operating system at
/// once.
///
/// The default allocator frees pages but doesn't return them, so a container
/// limit or an OOM killer sees a burst's high-water mark instead of what the
/// agent is actually using. That matters most for a sidecar sharing a memory
/// limit with the application it observes.
///
/// The decay settings below return memory promptly, not the allocator
/// itself. See `docs/adr/0008-jemalloc-and-its-decay-settings.md`.
///
/// Not in a test build: `query.rs` puts a counting allocator in front of the
/// same jemalloc there, so "grouping allocates nothing per row" is a number
/// from the allocator, not a reading of the code. Two `#[global_allocator]`s
/// in one crate don't compile, so this cfg must exclude tests too.
#[cfg(all(unix, not(test)))]
#[global_allocator]
static ALLOC: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// Read by jemalloc at startup, so this needs no environment variable to work.
#[cfg(unix)]
#[allow(non_upper_case_globals)]
#[export_name = "_rjem_malloc_conf"]
pub static MALLOC_CONF: &[u8] = b"dirty_decay_ms:0,muzzy_decay_ms:0\0";

/// Discover the config file, apply the process environment and the CLI
/// overrides for the chosen subcommand, and return the resolved config
/// together with the file it was discovered from, if any.
fn load_config(cli: &Cli) -> Result<(Config, Option<PathBuf>)> {
    let (mut cfg, from) = Config::discover(cli.config.as_deref())?;
    cfg.apply_process_env()?;
    // Before the flags, so `--listen` still wins over the collector default.
    if matches!(cli.cmd, Some(Cmd::Collector { .. })) {
        cfg.use_collector_defaults();
    }
    cfg.apply_cli(&CliOverrides {
        data_dir: cli.data.clone(),
        // Only the two server commands take a listen address; for every other
        // subcommand the file and the environment decide.
        socket: match &cli.cmd {
            Some(Cmd::Run { socket, .. }) => socket.clone(),
            Some(Cmd::Collector { listen, .. }) => listen.as_deref().map(PathBuf::from),
            _ => None,
        },
        otlp_listen: match &cli.cmd {
            Some(Cmd::Run { otlp_listen, .. }) | Some(Cmd::Collector { otlp_listen, .. }) => {
                otlp_listen.clone()
            }
            _ => None,
        },
        otlp_grpc_listen: match &cli.cmd {
            Some(Cmd::Run {
                otlp_grpc_listen, ..
            })
            | Some(Cmd::Collector {
                otlp_grpc_listen, ..
            }) => otlp_grpc_listen.clone(),
            _ => None,
        },
        probe_listen: match &cli.cmd {
            Some(Cmd::Run { probe_listen, .. }) | Some(Cmd::Collector { probe_listen, .. }) => {
                probe_listen.clone()
            }
            _ => None,
        },
        log_level: cli.log_level.clone(),
        log_format: cli.log_format.clone(),
        ingest_threads: match &cli.cmd {
            Some(Cmd::IngestFile { threads, .. }) => *threads,
            _ => None,
        },
    })?;
    Ok((cfg, from))
}

/// Set up the tracing subscriber, writing to stderr in the format and at the
/// level `cfg` resolved to, then log where that config came from.
fn init_logging(cfg: &Config, from: Option<PathBuf>) {
    // Diagnostics go to stderr because stdout is data: `query --json` and
    // `stats --json` each emit JSON there, and a log line landing in either
    // would make the output unparseable.
    //
    // The filter is built once and handed to whichever format is configured.
    // Both branches call `.init()` themselves: the builder's type carries the
    // event format, so the two branches are different types with no common
    // subscriber value to name.
    let filter = tracing_subscriber::EnvFilter::try_new(&cfg.logging.level)
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let fmt = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(filter);
    match cfg.logging.format {
        logpress_config::LogFormat::Text => fmt.init(),
        logpress_config::LogFormat::Json => fmt.event_format(logging::Json).init(),
    }
    match &from {
        Some(p) => tracing::debug!("configuration from {}", p.display()),
        None => tracing::debug!("no configuration file found; using defaults"),
    }
}

/// Run `ingest-file`: load records from `file` into the store under `data`,
/// then print throughput, template and scan-phase statistics to stdout.
fn run_ingest_file(
    data: &Path,
    cfg: &Config,
    file: PathBuf,
    service: String,
    max_events: Option<usize>,
) -> Result<()> {
    let t = std::time::Instant::now();
    let s = ingest::ingest_file(data, &file, &service, max_events, cfg)?;
    let secs = t.elapsed().as_secs_f64();
    println!(
        "ingested {} records ({} raw bytes) into {} blocks in {secs:.1}s ({:.0} rec/s)",
        s.records,
        s.raw_bytes,
        s.blocks,
        s.records as f64 / secs
    );
    println!("templates {} (overflow sinks {})", s.templates, s.overflow);
    let threads = cfg.ingest.effective_threads();
    println!(
        "sealing {:.1}s ({:.1}% of the run) on {threads} thread{}",
        s.seal_secs,
        100.0 * s.seal_secs / secs,
        if threads == 1 { "" } else { "s" }
    );
    // Free, so it prints every run: `offered` is what a leaf scan with no
    // pruning would have compared, `compared` is what this run did.
    let per = |n: u64| match s.scan.scans {
        0 => 0.0,
        d => n as f64 / d as f64,
    };
    println!(
        "leaf scan {} scans, {} clusters for {} templates, per line: \
         {:.1} offered, {:.1} reached, {:.1} compared, {:.1} tokens",
        s.scan.scans,
        s.clusters,
        s.templates,
        per(s.scan.offered),
        per(s.scan.visited),
        per(s.scan.compared),
        per(s.scan.tokens_compared),
    );
    // Where the mining work goes: ruling a candidate out by parameter count
    // is one `u32` read, reaching `matched_tokens` is a string walk.
    println!(
        "  ruled out on the parameter count {:.1}%, \
         on the word fingerprint {:.1}%, \
         reached a string comparison {:.1}%, \
         {:.1} tokens per comparison",
        match s.scan.visited {
            0 => 0.0,
            // Everything the cheap check rejected: what the fingerprint
            // took is its own column, not part of this one.
            n => 100.0 * (n - s.scan.fingerprinted - s.scan.compared) as f64 / n as f64,
        },
        match s.scan.visited {
            0 => 0.0,
            n => 100.0 * s.scan.fingerprinted as f64 / n as f64,
        },
        match s.scan.visited {
            0 => 0.0,
            n => 100.0 * s.scan.compared as f64 / n as f64,
        },
        match s.scan.compared {
            0 => 0.0,
            n => s.scan.tokens_compared as f64 / n as f64,
        },
    );
    if logpress_codec::drain::phases_on() {
        let pct = |ns: u64| 100.0 * ns as f64 / 1e9 / secs;
        let mine = s.scan.mine_ns;
        // build_ns contains mine_ns, so the column share is the
        // difference. Reported already subtracted, because a reader
        // who adds these up should get the run.
        let columns = s.phases.build_ns.saturating_sub(mine);
        println!(
            "phases read {:.1}% prepare {:.1}% mine {:.1}% columns {:.1}% \
             promote {:.1}% seal {:.1}%",
            pct(s.read_ns),
            pct(s.prepare_ns),
            pct(mine),
            pct(columns),
            pct(s.phases.promote_ns),
            100.0 * s.seal_secs / secs,
        );
    }
    Ok(())
}

fn main() -> Result<()> {
    // The command line is parsed first because it says where the config file
    // is, and the config file says how to set up logging.
    let cli = Cli::parse();

    let (cfg, from) = load_config(&cli)?;
    init_logging(&cfg, from);

    let data = cfg.server.data_dir.clone();
    match cli.cmd {
        Some(Cmd::Advise(args)) => advise::run(&args, &cfg),
        Some(Cmd::Diff(args)) => query::summary::run_diff(&args, &data, &cfg),
        Some(Cmd::FirstSeen(args)) => query::summary::run_first_seen(&args, &data, &cfg),
        Some(Cmd::Facets(args)) => query::summary::run_facets(&args, &data, &cfg),
        Some(Cmd::Waterfall(args)) => query::waterfall::run(&args, &data, &cfg),
        Some(Cmd::Profile { name }) => logpress_config::profile(name.as_deref()),
        Some(Cmd::Auth { what }) => auth::run(&data, &cfg, what),
        Some(Cmd::Stats {
            json,
            columns,
            per_column,
        }) => match columns {
            true => store::cmd::column_stats(&data, &cfg, json, per_column),
            false => store::cmd::stats(&data, &cfg, json),
        },
        Some(Cmd::Query(args)) => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0);
            let opts = args
                .parts()
                .into_opts(now)
                // Message only: naming the parameter is for the API's 400 body,
                // where that's all the caller gets. Here the flag it came from
                // is already on the terminal above.
                .map_err(query::api::FieldError::into_error)?;
            query::cmd::run_query(&data, &cfg, &opts, args.json, args.explain)
        }
        Some(Cmd::IngestFile {
            file,
            service,
            max_events,
            // Already folded into `cfg` above, with every other flag that
            // overrides a configured value.
            threads: _,
        }) => run_ingest_file(&data, &cfg, file, service, max_events),
        Some(Cmd::QueryServer { listen }) => query::cmd::query_server(&cfg, listen.as_deref()),
        Some(Cmd::Count {
            since,
            until,
            service,
            min_severity,
            buckets,
            json,
        }) => query::cmd::count(
            &data,
            &cfg,
            &since,
            until.as_deref(),
            service.as_deref(),
            min_severity,
            buckets,
            json,
        ),
        Some(Cmd::Rate {
            since,
            until,
            error_severity,
            json,
        }) => query::cmd::rate(&data, &cfg, &since, until.as_deref(), error_severity, json),
        Some(Cmd::Detect(args)) => detect::cmd::run(&args, &data, &cfg),
        Some(Cmd::Verify { since, until }) => {
            store::cmd::verify(&data, &cfg, &since, until.as_deref())
        }
        Some(Cmd::Reindex) => store::cmd::reindex(&data, &cfg),
        // Every listen address these two take (socket, both OTLP endpoints,
        // the probe) is already folded into the config, so both arms share
        // one resolved value.
        Some(Cmd::Run { .. }) | Some(Cmd::Collector { .. }) => run(&cfg),
        None => run(&cfg),
    }
}
