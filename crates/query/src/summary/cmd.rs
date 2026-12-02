//! The `diff`, `first-seen` and `facets` commands: their flags, and
//! what each one runs.

use super::*;

/// The exact test sums one term per row across both windows, so this
/// ceiling bounds how long one template's p-value may take, not a matter
/// of taste.
const EXACT_MAX_CEILING: u64 = 1_000_000;

#[derive(clap::Args, Debug, Clone)]
pub struct DiffArgs {
    /// Lower bound of the window being asked about: a relative age like 15m,
    /// 2h, 7d, or an RFC 3339 time.
    #[arg(long, default_value = "1h")]
    pub(super) since: String,

    /// Upper bound of that window, same forms as --since. Defaults to now.
    #[arg(long)]
    pub(super) until: Option<String>,

    /// Lower bound of the baseline. Defaults to the window of the same length
    /// immediately before --since.
    #[arg(long)]
    pub(super) baseline_since: Option<String>,

    /// Upper bound of the baseline. Defaults to --since.
    #[arg(long)]
    pub(super) baseline_until: Option<String>,

    /// Only blocks carrying this service. A block is taken whole, including
    /// rows belonging to another service in it -- which `query --service` does
    /// not do: that one judges every row.
    #[arg(long)]
    pub(super) service: Option<String>,

    /// The share of the templates called changed that may be false calls.
    /// Controlled across every template tested, not per template.
    #[arg(long, default_value_t = 0.01)]
    pub(super) alpha: f64,

    /// Templates with at most this many rows across both windows get the exact
    /// two-sided binomial test. Above it, the normal approximation, which is
    /// marked in the output.
    #[arg(long, default_value_t = 1000)]
    pub(super) exact_max: u64,

    /// Show every tested template with its p-value, not only the ones that
    /// cleared the threshold.
    #[arg(long)]
    pub(super) all: bool,

    /// Templates to show per section.
    #[arg(long, default_value_t = 20)]
    pub(super) limit: usize,

    /// Emit JSON instead of a table.
    #[arg(long)]
    pub(super) json: bool,

    /// Print to stderr what was read to answer this.
    #[arg(long)]
    pub(super) explain: bool,
}

pub fn run_diff(args: &DiffArgs, dir: &Path, cfg: &Config) -> Result<()> {
    if !(0.0..1.0).contains(&args.alpha) || args.alpha <= 0.0 {
        anyhow::bail!("--alpha is a probability: it has to be above 0 and below 1");
    }
    if args.exact_max > EXACT_MAX_CEILING {
        anyhow::bail!(
            "--exact-max above {EXACT_MAX_CEILING} would make one template's exact \
             p-value cost more than the whole diff; the normal approximation is \
             accurate to well under a part in a thousand long before there"
        );
    }
    let now = logpress_util::time::now_nanos();
    let current = logpress_util::time::window(&args.since, args.until.as_deref(), now, now)?;
    // Defaults to the window of the same length immediately before: equal
    // lengths make two counts comparable at a glance.
    let baseline = Window {
        until: match &args.baseline_until {
            Some(u) => parse_time(u, now)?,
            None => current.since,
        },
        since: match &args.baseline_since {
            Some(s) => parse_time(s, now)?,
            None => current.since.saturating_sub(current.until - current.since),
        },
    };
    if baseline.until < baseline.since {
        anyhow::bail!("--baseline-until is before --baseline-since");
    }

    let summaries = Summaries::open(dir, cfg)?;
    let report = summaries.diff(&DiffOpts {
        baseline,
        current,
        service: args.service.as_deref(),
        alpha: args.alpha,
        exact_max: args.exact_max,
        all: args.all,
        limit: args.limit,
    })?;
    print_diff(&report, args.json)?;
    if args.explain {
        explain(&report.stats);
    }
    Ok(())
}

#[derive(clap::Args, Debug, Clone)]
pub struct FirstSeenArgs {
    /// Substring of the template's text, with `<*>` where a value was masked --
    /// the form `query --group-by template` prints.
    pub(super) pattern: Option<String>,

    /// Exactly this template id, instead of a text match.
    #[arg(long, conflicts_with = "pattern")]
    pub(super) id: Option<u32>,

    /// Templates to show.
    #[arg(long, default_value_t = 20)]
    pub(super) limit: usize,

    /// Emit JSON instead of a table.
    #[arg(long)]
    pub(super) json: bool,

    /// Print to stderr what was read to answer this.
    #[arg(long)]
    pub(super) explain: bool,
}

pub fn run_first_seen(args: &FirstSeenArgs, dir: &Path, cfg: &Config) -> Result<()> {
    if args.pattern.is_none() && args.id.is_none() {
        anyhow::bail!(
            "give a template to look up: a substring of its text, or --id <n>. \
             `logpress query --group-by template` lists the texts."
        );
    }
    let summaries = Summaries::open(dir, cfg)?;
    let report = summaries.first_seen(&FirstSeenOpts {
        id: args.id,
        contains: args.pattern.as_deref(),
        limit: args.limit,
    })?;
    print_first_seen(&report, args.json)?;
    if args.explain {
        explain(&report.stats);
    }
    Ok(())
}

#[derive(clap::Args, Debug, Clone)]
pub struct FacetArgs {
    /// Lower bound: a relative age like 15m, 2h, 7d, or an RFC 3339 time.
    #[arg(long, default_value = "24h")]
    pub(super) since: String,

    /// Upper bound, same forms as --since. Defaults to now.
    #[arg(long)]
    pub(super) until: Option<String>,

    /// Which axis to break the window down by.
    #[arg(long, value_parser = ["service", "host"], default_value = "service")]
    pub(super) field: String,

    /// Only rows whose resource names this service.
    #[arg(long)]
    pub(super) service: Option<String>,

    /// Only rows whose resource names this host.
    #[arg(long)]
    pub(super) host: Option<String>,

    /// Values to show.
    #[arg(long, default_value_t = 20)]
    pub(super) limit: usize,

    /// Emit JSON instead of a table.
    #[arg(long)]
    pub(super) json: bool,

    /// Print to stderr what was read to answer this.
    #[arg(long)]
    pub(super) explain: bool,
}

pub fn run_facets(args: &FacetArgs, dir: &Path, cfg: &Config) -> Result<()> {
    let now = logpress_util::time::now_nanos();
    let window = logpress_util::time::window(&args.since, args.until.as_deref(), now, now)?;
    let summaries = Summaries::open(dir, cfg)?;
    let report = summaries.facets(&FacetOpts {
        window,
        field: Facet::parse(&args.field)?,
        service: args.service.as_deref(),
        host: args.host.as_deref(),
        limit: args.limit,
    })?;
    print_facets(&report, args.json)?;
    if args.explain {
        explain(&report.stats);
    }
    Ok(())
}
