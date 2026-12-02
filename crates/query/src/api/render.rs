//! One row, one bucket and one `_summary` line, in exactly the shape
//! `logpress query --json` prints them.

use super::*;

/// One row, in exactly the shape `logpress query --json` prints.
///
/// Public so `main.rs` can share this format string instead of keeping its own copy.
pub fn write_row<W: std::io::Write>(w: &mut W, ev: &query::RenderedEvent) -> Result<()> {
    writeln!(
        w,
        r#"{{"time":"{}","severity":{},"severity_number":{},"body":{}{}{}{}}}"#,
        format_time(ev.time_unix_nano),
        // Serialized, not interpolated: severity_name is producer-controlled text and
        // may contain quotes or backslashes.
        serde_json::to_string(ev.severity_name())?,
        ev.severity_number,
        serde_json::to_string(&*ev.body)?,
        ev.trace_id
            .map(|t| format!(r#","trace_id":"{}""#, logpress_util::fmt::format_hex(&t)))
            .unwrap_or_default(),
        ev.span_id
            .map(|s| format!(r#","span_id":"{}""#, logpress_util::fmt::format_hex(&s)))
            .unwrap_or_default(),
        ev.host
            .map(|h| format!(
                r#","host":{}"#,
                serde_json::to_string(h).unwrap_or_default()
            ))
            .unwrap_or_default(),
    )?;
    Ok(())
}

/// Schema version of the `_summary` object, carried as its `v` field.
///
/// Bumped on any change to the object, additions included. A reader tests
/// `v >= N` for the field it wants; `docs/QUERY-API.md` says what each number
/// added. A server predating this field sends no `v` at all.
pub(crate) const SUMMARY_SCHEMA: u32 = 1;

/// The groups of a `--group-by`, biggest first, ties broken by label.
///
/// Label breaks ties because a `HashMap` has no order of its own. Shared by
/// `--group-by`'s bar chart and the JSON array `--json` and `/v1/query` emit,
/// so the two stay in the same order.
pub fn groups_ranked(groups: &std::collections::HashMap<String, u64>) -> Vec<(&String, &u64)> {
    let mut out: Vec<(&String, &u64)> = groups.iter().collect();
    out.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    out
}

/// One time bucket on the wire: when it starts, and how many events fell in it.
///
/// Shared by `--histogram`/`/v1/query` (via [`write_summary`]) and
/// `count --buckets`. The start time differs by source: a scan's bucket starts
/// at its clock-aligned number times the width, a counter query's at the
/// stored minute.
pub fn bucket_json(at_nanos: u64, n: u64) -> String {
    format!(r#"{{"t":"{}","n":{n}}}"#, format_time(at_nanos))
}

/// The trailing aggregate line, in exactly the shape the CLI prints.
///
/// The one emitter for both `logpress query --json` and this server; see
/// `docs/QUERY-API.md` for the byte-for-byte contract.
pub fn write_summary<W: std::io::Write>(w: &mut W, st: &query::QueryStats) -> Result<()> {
    let hist: Vec<String> = st
        .buckets
        .iter()
        .map(|(idx, n)| bucket_json(idx * st.bucket_ns, *n))
        .collect();
    let groups = groups_ranked(&st.groups);
    let gs: Vec<String> = groups
        .iter()
        .map(|(k, n)| {
            format!(
                r#"{{"key":{},"n":{n}}}"#,
                serde_json::to_string(k).unwrap_or_else(|_| "\"\"".into())
            )
        })
        .collect();
    // `v` first, so a streaming parser sees the schema version before the fields it describes.
    writeln!(
        w,
        r#"{{"_summary":{{"v":{SUMMARY_SCHEMA},"matched":{},"emitted":{},"scanned":{},"blocks_decoded":{},"blocks_from_cache":{},"blocks_pruned":{},"elapsed_ms":{:.1},"first_result_ms":{},"bucket_ns":{},"histogram":[{}],"groups":[{}]}}}}"#,
        st.events_matched,
        st.events_emitted,
        st.events_scanned,
        st.blocks_decoded,
        st.blocks_from_cache,
        st.blocks_pruned_service
            + st.blocks_pruned_bloom
            + st.blocks_pruned_severity
            + st.blocks_pruned_bigram
            + st.blocks_pruned_token,
        st.elapsed_ms,
        st.first_result_ms
            .map(|v| format!("{v:.1}"))
            .unwrap_or_else(|| "null".into()),
        st.bucket_ns,
        hist.join(","),
        gs.join(",")
    )?;
    Ok(())
}

/// The line that says this answer is missing blocks, in exactly the shape the
/// CLI prints.
///
/// ```json
/// {"_partial":{"blocks_skipped":1,"reason":"decoding block 412: corrupt block: ..."}}
/// ```
///
/// A line of its own rather than a field of `_summary`, because it applies to
/// every shape of query and `_summary` only fires on an aggregate (see
/// [`has_summary`]). A whole, healthy answer carries no `_partial` line.
///
/// Written before `_summary`, for a reader to learn the counts are short
/// before reading them. It cannot be a header or a status: the response is
/// already chunked with its status sent by the time a block fails to read.
///
/// One emitter for both front ends, like [`write_summary`].
pub fn write_partial<W: std::io::Write>(w: &mut W, st: &query::QueryStats) -> Result<()> {
    writeln!(
        w,
        r#"{{"_partial":{{"blocks_skipped":{},"reason":{}}}}}"#,
        st.blocks_skipped_corrupt,
        serde_json::to_string(st.first_corrupt.as_deref().unwrap_or("")).unwrap_or_default(),
    )?;
    Ok(())
}

/// Whether the CLI would print a `_summary` line for this result.
///
/// True whenever an aggregate was asked for, even one that matched nothing:
/// the counts are zero and the arrays empty, but the line is still there. Its
/// presence, not its counts, is what tells a client the aggregate was
/// answered rather than ignored; an empty histogram and a dropped one would
/// otherwise hold the same numbers.
///
/// Because of that, nothing should be added to `_summary` that would be worth
/// emitting on a query with no aggregate, `SUMMARY_SCHEMA` included: doing so
/// would spend the one bit this invariant relies on.
pub fn has_summary(st: &query::QueryStats) -> bool {
    st.aggregating
}
