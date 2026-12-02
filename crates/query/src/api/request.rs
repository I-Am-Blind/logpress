//! A request as it arrived: which endpoint, and the words the caller
//! wrote, before anything is parsed.

use super::*;

/// Which endpoint was asked for.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Route {
    /// `/v1/query`: rows, then the aggregate if one was asked for.
    Rows,
    /// `/v1/aggregate`: the aggregate alone.
    Aggregate,
}

/// A query, in the CLI's own flag names.
///
/// `deny_unknown_fields` for the same reason the config uses it: a misspelled
/// filter that is silently ignored returns a plausible and wrong answer.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct QueryRequest {
    pub(super) since: Option<String>,
    pub(super) until: Option<String>,
    pub(super) contains: Option<String>,
    pub(super) service: Option<String>,
    pub(super) host: Option<String>,
    pub(super) min_severity: Option<i32>,
    pub(super) trace_id: Option<String>,
    pub(super) order: Option<String>,
    pub(super) histogram: Option<String>,
    pub(super) group_by: Option<String>,
    pub(super) limit: Option<usize>,
    /// Serve the rows either side of a block that cannot be read, instead of
    /// failing on it. See [`query::QueryOpts::skip_corrupt`] for why this is
    /// a parameter and not the default, and [`write_partial`] for what the
    /// answer then carries.
    pub(super) skip_corrupt: Option<bool>,
    /// The one parameter that is not a flag of `logpress query`: a cursor
    /// is the state of a conversation, which the CLI has none of. Handled
    /// entirely on this side of [`QueryParts`], the vocabulary both front
    /// ends share.
    pub(super) cursor: Option<String>,
}

impl QueryRequest {
    pub(super) fn from_query_string(qs: &str) -> std::result::Result<QueryRequest, String> {
        let mut r = QueryRequest::default();
        for (k, v) in http::parse_query(qs)? {
            match k.as_str() {
                "since" => r.since = Some(v),
                "until" => r.until = Some(v),
                "contains" => r.contains = Some(v),
                "service" => r.service = Some(v),
                "host" => r.host = Some(v),
                "trace_id" => r.trace_id = Some(v),
                "order" => r.order = Some(v),
                "histogram" => r.histogram = Some(v),
                "group_by" => r.group_by = Some(v),
                "cursor" => r.cursor = Some(v),
                "min_severity" => {
                    let n = v
                        .parse::<i32>()
                        .map_err(|_| format!("min_severity={v:?} is not a severity number"))?;
                    r.min_severity = Some(n);
                }
                "limit" => {
                    let n = v
                        .parse::<usize>()
                        .map_err(|_| format!("limit={v:?} is not a whole number"))?;
                    r.limit = Some(n);
                }
                // Same spellings the config's own booleans take, so writing
                // `1` in a TOML-adjacent place does not need relearning.
                "skip_corrupt" => {
                    r.skip_corrupt = Some(match v.as_str() {
                        "1" | "true" | "yes" | "on" => true,
                        "0" | "false" | "no" | "off" | "" => false,
                        other => {
                            return Err(format!(
                                "skip_corrupt={other:?} is not a boolean (try 1 or 0)"
                            ))
                        }
                    });
                }
                other => {
                    return Err(format!(
                        "no such parameter {other:?}; the names are the flags of \
                         `logpress query`: since, until, contains, service, host, \
                         min_severity, trace_id, order, histogram, group_by, limit, \
                         skip_corrupt, and cursor, which has no flag"
                    ))
                }
            }
        }
        Ok(r)
    }

    pub(super) fn to_opts(&self, now: u64) -> std::result::Result<query::QueryOpts, String> {
        // What reading a query over HTTP adds to reading one off a command
        // line: [`given`], since a request can carry a parameter and still
        // not mean it. Defaults and parsing are [`QueryParts::into_opts`].
        QueryParts {
            since: given(&self.since),
            until: given(&self.until),
            contains: given(&self.contains),
            service: given(&self.service),
            host: given(&self.host),
            min_severity: self.min_severity,
            trace_id: given(&self.trace_id),
            order: given(&self.order),
            histogram: given(&self.histogram),
            group_by: given(&self.group_by),
            limit: self.limit,
            skip_corrupt: self.skip_corrupt,
        }
        .into_opts(now)
        .map_err(|e| e.to_string())
    }
}

/// A value that was actually given.
///
/// An empty string counts as absent, since a UI that sends every filter on
/// every request leaves the unused ones empty. Not pushed into
/// [`QueryParts`]: on a command line `--service ""` is typed on purpose,
/// so the two front ends treat it differently.
pub(super) fn given(v: &Option<String>) -> Option<String> {
    v.as_deref().filter(|s| !s.is_empty()).map(str::to_string)
}
