//! The `detect` subcommand's flags.

use super::*;

#[derive(clap::Args, Debug)]
pub struct Args {
    /// Lower bound of the window to report on: a relative age like 15m, 2h,
    /// 7d, or an RFC 3339 time. A zone offset is honoured; a time written
    /// without one is UTC.
    #[arg(long, default_value = "24h")]
    pub since: String,

    /// Upper bound, same forms as --since. Defaults to now.
    #[arg(long)]
    pub until: Option<String>,

    /// How far back to train the baseline before the window starts.
    ///
    /// Fifty-six days (eight weeks), the warm-up an hour-of-week bucket
    /// needs. A store younger than that still answers, from a coarser
    /// bucket, and every card it produces says so.
    ///
    /// Also what `--paths` and `--metrics` cost: both scan the training
    /// range, not just the reported window, so a shorter history makes
    /// them faster. The timer-driven detectors read no block and do not
    /// care.
    #[arg(long, default_value = "56d")]
    pub history: String,

    /// Rows at this OTLP severity number or above count as failures.
    #[arg(long, default_value_t = 17)]
    pub error_severity: i32,

    /// Share of minutes the baseline's band should contain. Two minutes in a
    /// thousand fall outside 0.998, because that is what a quantile means.
    #[arg(long, default_value_t = baseline::DEFAULT_COVERAGE)]
    pub coverage: f32,

    /// Visits to an hour-of-week bucket before it counts as warm.
    #[arg(long, default_value_t = baseline::DEFAULT_WARM_VISITS)]
    pub warm_visits: u32,

    /// Also look for request paths that have started happening.
    ///
    /// Decodes every block in the range, unlike the default detectors, because
    /// a path is the sequence of template ids one request left behind and
    /// nothing summarises that.
    #[arg(long)]
    pub paths: bool,

    /// Also look for drift in the values of OTLP metrics.
    ///
    /// Decodes every block in the range, for the same reason: a metric's value
    /// is stored as the text of the row's body and no counter holds it.
    #[arg(long)]
    pub metrics: bool,

    /// Also look for the anomalies the application declared about itself.
    ///
    /// Invariants, checkpoints and baseline values, as
    /// `docs/ANOMALY-ATTRIBUTES.md` defines them. Behind a flag because
    /// nothing indexes `logpress.anomaly.*`, so a detector that scans
    /// cannot run on a timer; on top of `--paths` or `--metrics` it is
    /// close to free, since the scan is already paid for.
    #[arg(long)]
    pub declared: bool,

    /// How much of a request path counts as the same path.
    #[arg(long, value_parser = ["sequence", "runs", "cycles", "regions", "set"],
          default_value = "regions")]
    pub canon: String,

    /// Findings a person has marked known-noisy, as written by
    /// `logpress detect --suppress`.
    #[arg(long, value_name = "PATH")]
    pub suppressions: Option<PathBuf>,

    /// Add a suppression rule for one subject in one service and exit.
    ///
    /// Takes `service:subject:days:reason`, where `subject` is the hex id the
    /// card prints. Needs --suppressions.
    #[arg(long, value_name = "RULE")]
    pub suppress: Option<String>,

    /// Deploys and config changes to stamp cards with, one per line:
    /// `nanos<TAB>deploy|config|scaling|migration<TAB>service<TAB>label`.
    ///
    /// A service of `*` means it touched everything. Nothing here detects a
    /// deploy, because what counts as one is a property of a deployment.
    #[arg(long, value_name = "PATH")]
    pub changes: Option<PathBuf>,

    /// Cards to print. The rest are counted, not shown.
    #[arg(long, default_value_t = 10)]
    pub limit: usize,

    /// Print each signal's band instead of looking for anomalies.
    #[arg(long)]
    pub bands: bool,

    /// Emit JSON instead of a readable report.
    #[arg(long)]
    pub json: bool,

    /// Print to stderr what was read to answer this.
    #[arg(long)]
    pub explain: bool,
}
