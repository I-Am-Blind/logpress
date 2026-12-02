//! The flags of `logpress query`, and the one conversion they exist for.
//!
//! Kept apart from `cmd.rs`: the command bodies there answer a question,
//! this only says how the question was asked.

use crate as query;

/// The flags of `logpress query`.
///
/// A `clap::Args` struct of its own, like the other commands in this family
/// (`diff`, `first-seen`, `facets`, `waterfall`). Keeping it here, not
/// inline in the CLI definition, lets [`QueryArgs::parts`] be tested without
/// parsing a whole command line.
#[derive(clap::Args, Debug)]
pub struct QueryArgs {
    /// Lower bound: a relative age like 15m, 2h, 7d, or an RFC 3339 time. A
    /// zone offset is honoured; a time written without one is UTC.
    // Named, not written: the HTTP API answers from the same constants,
    // and `--help` still prints the value.
    #[arg(long, default_value = query::api::DEFAULT_SINCE)]
    since: String,
    /// Upper bound, same forms as --since. Defaults to now.
    #[arg(long)]
    until: Option<String>,
    /// Show only events whose body contains this substring.
    #[arg(long)]
    contains: Option<String>,
    /// Show only events whose resource carries this `service.name`.
    ///
    /// Applied per event, not per block: a block holds whatever was being
    /// written when sealed, so it can carry several services. The block's
    /// service list prunes first; rows in a surviving block are then
    /// judged one at a time.
    #[arg(long)]
    service: Option<String>,
    /// Show only events whose resource carries this `host.name`.
    ///
    /// Matches whenever the event's own resource names the host, however
    /// it got there: an OTLP exporter's host detector sets it directly, and
    /// a forwarder repacking the event into its own resource carries the
    /// origin host along too.
    #[arg(long)]
    host: Option<String>,
    /// Minimum OTel severity number: 9 is INFO, 13 WARN, 17 ERROR.
    #[arg(long)]
    min_severity: Option<i32>,
    /// Every line belonging to one trace. 32 hex characters; dashes are
    /// ignored, so a traceparent or a UUID-formatted id pastes in as-is.
    ///
    /// The only predicate that can skip a block without reading it: each
    /// block carries a trace-id bloom filter.
    #[arg(long)]
    trace_id: Option<String>,
    /// Newest first. The order every log UI opens with; without it
    /// `--limit N` gives the oldest N and reaching the newest lines means
    /// reading everything in between.
    #[arg(long, value_parser = ["asc", "desc"], default_value = query::api::DEFAULT_ORDER)]
    order: String,
    /// Also return a count per time bucket: 30s, 1m, 5m, 1h, 1d.
    ///
    /// Counts cover the whole range; --limit still bounds how many rows are
    /// printed, and only those rows are ever built.
    ///
    /// Buckets sit on the clock: 5m buckets start at :00, :05, :10 and so
    /// on, whatever --since is, and each is labelled by its start. The
    /// first and last buckets are clipped to the window, so they can be
    /// partial.
    #[arg(long)]
    histogram: Option<String>,
    /// Count matches per group: template, service, host or severity.
    ///
    /// `template` groups by the mined pattern, which turns "which errors
    /// are new or spiking?" into counting an integer.
    #[arg(long, value_parser = ["template", "service", "host", "severity"])]
    group_by: Option<String>,
    /// Stop after this many matches.
    #[arg(long, default_value_t = query::api::DEFAULT_LIMIT)]
    limit: usize,
    // `pub`, unlike the other twelve: these say how to print the answer
    // and never go through [`QueryArgs::parts`] to the engine.
    /// One JSON object per line instead of a readable table.
    #[arg(long)]
    pub json: bool,
    /// Print scan counters to stderr: how much was read to answer this.
    #[arg(long)]
    pub explain: bool,
    /// Answer around a block that cannot be read, instead of failing on it.
    ///
    /// Off by default, because a query that silently skips data is worse
    /// than one that fails: a short answer looks exactly like a whole one.
    /// With this, every skipped block is named on stderr and the count is
    /// part of the answer -- a `_partial` line under --json.
    #[arg(long)]
    skip_corrupt: bool,
}

impl QueryArgs {
    /// This request in the vocabulary the HTTP surface uses for the same one.
    ///
    /// Builds a `QueryParts` through the same path the HTTP API uses, so the
    /// defaults, window validation (`--until` before `--since` is an error),
    /// and parsing agree between the two. Values clap already validated,
    /// such as `--order` or `--limit`, cannot fail again here.
    pub fn parts(&self) -> query::api::QueryParts {
        query::api::QueryParts {
            since: Some(self.since.clone()),
            until: self.until.clone(),
            contains: self.contains.clone(),
            service: self.service.clone(),
            host: self.host.clone(),
            min_severity: self.min_severity,
            trace_id: self.trace_id.clone(),
            order: Some(self.order.clone()),
            histogram: self.histogram.clone(),
            group_by: self.group_by.clone(),
            limit: Some(self.limit),
            skip_corrupt: Some(self.skip_corrupt),
        }
    }
}
