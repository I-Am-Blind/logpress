//! The `waterfall` subcommand: its arguments, the run, and what an
//! empty answer says about where the store starts.

use super::*;

#[derive(Parser, Debug)]
pub struct Args {
    /// The trace to rebuild. 32 hex characters; dashes are ignored, so a
    /// traceparent or a UUID-formatted id pastes in as-is.
    #[arg(long)]
    pub(super) trace_id: String,

    /// Lower bound: a relative age like 15m, 2h, 7d, or an RFC 3339 time. A
    /// zone offset is honoured; a time written without one is UTC.
    #[arg(long, default_value = "24h")]
    pub(super) since: String,

    /// Upper bound, same forms as --since. Defaults to now.
    #[arg(long)]
    pub(super) until: Option<String>,

    /// Stop scanning once the trace has this many rows.
    ///
    /// A bound on memory, not a page: a partial trace makes a wrong tree,
    /// so reaching it is reported instead of passed off as the answer.
    /// Checked between blocks, so a block is always taken whole and the
    /// answer can run a little over.
    #[arg(long, default_value_t = 20_000)]
    pub(super) limit: usize,

    /// Emit JSON instead of a timeline.
    #[arg(long)]
    pub(super) json: bool,

    /// Print to stderr what was read to answer this.
    #[arg(long)]
    pub(super) explain: bool,
}

pub fn run(args: &Args, dir: &Path, cfg: &Config) -> Result<()> {
    let trace = parse_trace_id(&args.trace_id)?;
    let now = logpress_util::time::now_nanos();
    let w = logpress_util::time::window(&args.since, args.until.as_deref(), now, now)?;
    let (since, until) = (w.since, w.until);

    let (rows, scan) = collect(dir, cfg, trace, since, until, args.limit)?;
    let report = rebuild(trace, rows, scan);
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", timeline(&report));
    }
    if report.counts.rows == 0 {
        say_where_the_store_starts(dir, cfg);
    }
    if args.explain {
        eprintln!("{}", report.scan.explain());
    }
    Ok(())
}

/// An empty answer is ambiguous: the trace is not here, or it is outside the
/// window. Saying what the store holds beats letting someone conclude the
/// request was never recorded.
pub(super) fn say_where_the_store_starts(dir: &Path, cfg: &Config) {
    if let Ok(store) = Store::open_readonly(dir, &cfg.storage) {
        if let Ok(Some((lo, hi))) = store.time_span() {
            eprintln!(
                "this store holds data from {} to {} — widen the window with --since if \
                 that is outside it.",
                format_time(lo),
                format_time(hi)
            );
        }
    }
}
