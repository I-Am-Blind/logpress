//! One query's fields, parsed once for both front ends, and what a
//! field nobody can act on is told.

use super::*;

/// What a query that does not say resolves to, in the one place both
/// front ends read it.
///
/// `main`'s clap attributes name these rather than repeating the values,
/// since a default that moved on one side and not the other would silently
/// answer the same request two different ways.
pub const DEFAULT_SINCE: &str = "24h";
pub const DEFAULT_ORDER: &str = "asc";
pub const DEFAULT_LIMIT: usize = 100;

/// A query in the words a person wrote it in, before anything is parsed.
///
/// The CLI and this server ask the same question with the same vocabulary:
/// the parameter names above are the flags of `logpress query`. Both
/// resolve to one [`query::QueryOpts`] through this single path, so the
/// same defaults are not copied twice and cannot drift apart invisibly.
///
/// Lives here rather than beside `QueryOpts` in [`query::scan`] because
/// none of it is the engine's business: the scan takes nanoseconds, bytes
/// and enums, with no opinion about the spelling `24h` or which parameter
/// a message should blame. That is front-end policy.
///
/// Every field is what the caller actually supplied, `None` where they
/// said nothing; what counts as nothing differs per front end, since the
/// command hands over clap's defaults and `QueryRequest` hands over
/// `given`.
#[derive(Debug, Default)]
pub struct QueryParts {
    pub since: Option<String>,
    pub until: Option<String>,
    pub contains: Option<String>,
    pub service: Option<String>,
    pub host: Option<String>,
    pub min_severity: Option<i32>,
    pub trace_id: Option<String>,
    pub order: Option<String>,
    pub histogram: Option<String>,
    pub group_by: Option<String>,
    pub limit: Option<usize>,
    /// Already a `bool` where every filter above is still a string: this is
    /// a switch each front end has already parsed in its own grammar
    /// (clap's flag, or the query string's `1`/`true`).
    pub skip_corrupt: Option<bool>,
}

impl QueryParts {
    /// Resolves the defaults and parses every field that needs it.
    ///
    /// `now` is a parameter, not a clock read in here, so a query resolves
    /// `24h` against the same instant the rest of the request used, and a
    /// test can hold both front ends to one clock.
    pub fn into_opts(self, now: u64) -> std::result::Result<query::QueryOpts, FieldError> {
        let since = self.since.unwrap_or_else(|| DEFAULT_SINCE.to_string());
        let order = self.order.unwrap_or_else(|| DEFAULT_ORDER.to_string());
        let newest_first = match order.as_str() {
            "asc" => false,
            "desc" => true,
            // Unreachable from the CLI, where clap refuses the value first.
            // Over HTTP there is no such gate, so an unknown order must be
            // refused rather than silently read as ascending.
            other => {
                return Err(FieldError {
                    // The message names the parameter itself; see [`FieldError`].
                    field: None,
                    err: anyhow::anyhow!("order must be asc or desc, not {other:?}"),
                });
            }
        };
        // One window helper for both, so `--until` before `--since` is an
        // error, not an empty result. `u64::MAX` as default since a store
        // can hold events stamped in the future.
        let w = FieldError::at(
            "since/until",
            logpress_util::time::window(&since, self.until.as_deref(), u64::MAX, now),
        )?;
        Ok(query::QueryOpts {
            since: Some(w.since),
            until: Some(w.until),
            contains: self.contains,
            service: self.service,
            host: self.host,
            min_severity: self.min_severity,
            trace_id: match &self.trace_id {
                Some(t) => Some(FieldError::at("trace_id", query::parse_trace_id(t))?),
                None => None,
            },
            newest_first,
            bucket_ns: match &self.histogram {
                Some(h) => Some(FieldError::at(
                    "histogram",
                    logpress_util::time::parse_duration(h),
                )?),
                None => None,
            },
            group_by: match &self.group_by {
                Some(g) => Some(FieldError::at("group_by", query::GroupBy::parse(g))?),
                None => None,
            },
            limit: self.limit.unwrap_or(DEFAULT_LIMIT),
            // Not a field of [`QueryParts`]: a cursor is not shared
            // vocabulary, since `logpress query` has none. Filled in by
            // [`handle_request`] once the cursor is checked against this.
            after: None,
            skip_corrupt: self.skip_corrupt.unwrap_or(false),
        })
    }
}

/// A parameter that would not parse, and the name to hang it on.
///
/// A type, not a message, because the two front ends want different
/// halves: an HTTP caller sees nothing but the 400 body, so it must name
/// the parameter; a person at a terminal has the command in front of them
/// and gets the message alone.
///
/// `field` is `None` for a message that already names its own parameter,
/// rather than have the body say it twice.
#[derive(Debug)]
pub struct FieldError {
    pub(super) field: Option<&'static str>,
    pub(super) err: anyhow::Error,
}

impl FieldError {
    /// Blame `field` for whatever went wrong inside.
    fn at<T>(field: &'static str, r: Result<T>) -> std::result::Result<T, FieldError> {
        r.map_err(|err| FieldError {
            field: Some(field),
            err,
        })
    }

    /// The failure alone, for a caller who can see what they asked for.
    pub fn into_error(self) -> anyhow::Error {
        self.err
    }
}

impl std::fmt::Display for FieldError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.field {
            Some(name) => write!(f, "{name}: {:#}", self.err),
            None => write!(f, "{:#}", self.err),
        }
    }
}
