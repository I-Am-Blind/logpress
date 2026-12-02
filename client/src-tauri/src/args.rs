//! The engine's command lines, built from what the window asks for.
//!
//! Every function here is pure: a request in, an argument list or a plain
//! sentence out. Values the person typed are passed as `--flag=value`, so a
//! search for `-v` is a value and never a flag.

use serde::Deserialize;

/// Widths the engine accepts for `--histogram`.
pub const HISTOGRAM_WIDTHS: [&str; 5] = ["30s", "1m", "5m", "1h", "1d"];
/// Axes the engine accepts for `--group-by`.
pub const GROUP_BY: [&str; 4] = ["template", "service", "host", "severity"];
/// Axes the engine accepts for `facets --field`.
pub const FACET_FIELDS: [&str; 2] = ["service", "host"];
/// The most rows one query may ask for. A page this size is about 25 MB of
/// JSON, which the window still lists smoothly.
pub const MAX_ROWS: u32 = 100_000;
/// Rows asked for when the window does not say.
pub const DEFAULT_ROWS: u32 = 1_000;

/// A search over the store: rows, counts, or both.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QueryRequest {
    pub store: String,
    pub since: Option<String>,
    pub until: Option<String>,
    pub contains: Option<String>,
    pub service: Option<String>,
    pub host: Option<String>,
    pub trace_id: Option<String>,
    pub min_severity: Option<u8>,
    pub histogram: Option<String>,
    pub group_by: Option<String>,
    pub order: Option<String>,
    pub limit: Option<u32>,
}

/// The distinct services or hosts in a window.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FacetsRequest {
    pub store: String,
    pub field: String,
    pub since: Option<String>,
    pub until: Option<String>,
    pub limit: Option<u32>,
}

/// A store and a time window, for the commands that take nothing else.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RangeRequest {
    pub store: String,
    pub since: Option<String>,
    pub until: Option<String>,
}

/// One trace, rebuilt.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WaterfallRequest {
    pub store: String,
    pub trace_id: String,
    pub since: Option<String>,
    pub until: Option<String>,
}

/// A value the person gave, or `None` when it is absent or only whitespace.
fn given(v: &Option<String>) -> Option<&str> {
    v.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

/// `--data=` and the store's path exactly as the person chose it. A folder name
/// may begin or end with a space, so the path is never trimmed.
fn store_arg(store: &str) -> Result<String, String> {
    if store.trim().is_empty() {
        return Err("Choose a store folder first.".to_string());
    }
    Ok(format!("--data={store}"))
}

fn one_of(what: &str, value: &str, allowed: &[&str]) -> Result<(), String> {
    if allowed.contains(&value) {
        Ok(())
    } else {
        Err(format!(
            "{what} must be one of {}, not \"{value}\".",
            allowed.join(", ")
        ))
    }
}

fn push_range(args: &mut Vec<String>, since: &Option<String>, until: &Option<String>) {
    if let Some(s) = given(since) {
        args.push(format!("--since={s}"));
    }
    if let Some(u) = given(until) {
        args.push(format!("--until={u}"));
    }
}

/// `logpress query`, with every filter the request carries.
pub fn query_args(q: &QueryRequest) -> Result<Vec<String>, String> {
    let mut a = vec![store_arg(&q.store)?, "query".to_string()];
    push_range(&mut a, &q.since, &q.until);
    if let Some(c) = q.contains.as_deref().filter(|c| !c.is_empty()) {
        // Not trimmed: a leading or trailing space is part of a substring.
        a.push(format!("--contains={c}"));
    }
    if let Some(s) = given(&q.service) {
        a.push(format!("--service={s}"));
    }
    if let Some(h) = given(&q.host) {
        a.push(format!("--host={h}"));
    }
    if let Some(t) = given(&q.trace_id) {
        a.push(format!("--trace-id={t}"));
    }
    if let Some(n) = q.min_severity {
        if !(1..=24).contains(&n) {
            return Err(format!(
                "A minimum severity is a number from 1 to 24, not {n}."
            ));
        }
        a.push(format!("--min-severity={n}"));
    }
    if let Some(h) = given(&q.histogram) {
        one_of("The histogram width", h, &HISTOGRAM_WIDTHS)?;
        a.push(format!("--histogram={h}"));
    }
    if let Some(g) = given(&q.group_by) {
        one_of("Grouping", g, &GROUP_BY)?;
        a.push(format!("--group-by={g}"));
    }
    if let Some(o) = given(&q.order) {
        one_of("The order", o, &["asc", "desc"])?;
        a.push(format!("--order={o}"));
    }
    let limit = q.limit.unwrap_or(DEFAULT_ROWS);
    if limit > MAX_ROWS {
        return Err(format!(
            "One search can list at most {MAX_ROWS} lines; it asked for {limit}."
        ));
    }
    a.push(format!("--limit={limit}"));
    a.push("--json".to_string());
    Ok(a)
}

/// `logpress facets`: the services or hosts in a window, read from block
/// summaries without decoding a block.
pub fn facets_args(f: &FacetsRequest) -> Result<Vec<String>, String> {
    let field = f.field.trim();
    one_of("A facet", field, &FACET_FIELDS)?;
    let mut a = vec![
        store_arg(&f.store)?,
        "facets".to_string(),
        format!("--field={field}"),
    ];
    push_range(&mut a, &f.since, &f.until);
    a.push(format!("--limit={}", f.limit.unwrap_or(200)));
    a.push("--json".to_string());
    Ok(a)
}

/// `logpress stats`: what the store holds and what it costs on disk.
pub fn stats_args(store: &str) -> Result<Vec<String>, String> {
    Ok(vec![
        store_arg(store)?,
        "stats".to_string(),
        "--json".to_string(),
    ])
}

/// `logpress rate`: rows and errors per service, from the minute counters.
pub fn rate_args(r: &RangeRequest) -> Result<Vec<String>, String> {
    range_command("rate", r)
}

/// `logpress detect`: what is worth attention in a window, ranked.
pub fn detect_args(r: &RangeRequest) -> Result<Vec<String>, String> {
    range_command("detect", r)
}

fn range_command(cmd: &str, r: &RangeRequest) -> Result<Vec<String>, String> {
    let mut a = vec![store_arg(&r.store)?, cmd.to_string()];
    push_range(&mut a, &r.since, &r.until);
    a.push("--json".to_string());
    Ok(a)
}

/// `logpress waterfall`: one request's spans and lines as a tree.
pub fn waterfall_args(w: &WaterfallRequest) -> Result<Vec<String>, String> {
    let id = w.trace_id.trim();
    if id.is_empty() {
        return Err("Enter a trace id.".to_string());
    }
    let mut a = vec![
        store_arg(&w.store)?,
        "waterfall".to_string(),
        format!("--trace-id={id}"),
    ];
    push_range(&mut a, &w.since, &w.until);
    a.push("--json".to_string());
    Ok(a)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q() -> QueryRequest {
        QueryRequest {
            store: "/data/store".into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_bare_query_asks_for_the_default_page_as_json() {
        assert_eq!(
            query_args(&q()).unwrap(),
            ["--data=/data/store", "query", "--limit=1000", "--json"]
        );
    }

    #[test]
    fn every_filter_becomes_one_equals_form_flag() {
        let r = QueryRequest {
            since: Some("1h".into()),
            until: Some("2026-07-30T00:00:00Z".into()),
            contains: Some("timeout".into()),
            service: Some("checkout-api".into()),
            host: Some("web-1".into()),
            trace_id: Some("10c45352ed87d94d5912e3c6d9d79357".into()),
            min_severity: Some(13),
            histogram: Some("5m".into()),
            group_by: Some("severity".into()),
            order: Some("desc".into()),
            limit: Some(50),
            ..q()
        };
        assert_eq!(
            query_args(&r).unwrap(),
            [
                "--data=/data/store",
                "query",
                "--since=1h",
                "--until=2026-07-30T00:00:00Z",
                "--contains=timeout",
                "--service=checkout-api",
                "--host=web-1",
                "--trace-id=10c45352ed87d94d5912e3c6d9d79357",
                "--min-severity=13",
                "--histogram=5m",
                "--group-by=severity",
                "--order=desc",
                "--limit=50",
                "--json",
            ]
        );
    }

    #[test]
    fn a_search_that_looks_like_a_flag_stays_a_value() {
        let r = QueryRequest {
            contains: Some("--help".into()),
            ..q()
        };
        assert!(query_args(&r)
            .unwrap()
            .contains(&"--contains=--help".to_string()));
    }

    #[test]
    fn a_search_keeps_its_spaces_but_blank_filters_are_dropped() {
        let r = QueryRequest {
            contains: Some(" reset ".into()),
            service: Some("   ".into()),
            since: Some("".into()),
            ..q()
        };
        let a = query_args(&r).unwrap();
        assert!(a.contains(&"--contains= reset ".to_string()));
        assert!(!a.iter().any(|x| x.starts_with("--service")));
        assert!(!a.iter().any(|x| x.starts_with("--since")));
    }

    #[test]
    fn a_store_path_is_passed_as_it_was_chosen() {
        for path in [
            "/data/store ",
            " /data/store",
            "/data/my store",
            "/data/\tstore",
        ] {
            let r = QueryRequest {
                store: path.into(),
                ..Default::default()
            };
            assert_eq!(query_args(&r).unwrap()[0], format!("--data={path}"));
            assert_eq!(stats_args(path).unwrap()[0], format!("--data={path}"));
        }
    }

    #[test]
    fn no_store_is_a_sentence_not_a_command() {
        let r = QueryRequest {
            store: "  ".into(),
            ..Default::default()
        };
        assert_eq!(query_args(&r).unwrap_err(), "Choose a store folder first.");
    }

    #[test]
    fn values_the_engine_would_refuse_are_refused_first() {
        let bad_width = QueryRequest {
            histogram: Some("2m".into()),
            ..q()
        };
        assert!(query_args(&bad_width)
            .unwrap_err()
            .contains("30s, 1m, 5m, 1h, 1d"));
        let bad_group = QueryRequest {
            group_by: Some("tenant".into()),
            ..q()
        };
        assert!(query_args(&bad_group).is_err());
        let bad_order = QueryRequest {
            order: Some("newest".into()),
            ..q()
        };
        assert!(query_args(&bad_order).is_err());
        let bad_severity = QueryRequest {
            min_severity: Some(25),
            ..q()
        };
        assert!(query_args(&bad_severity).is_err());
        let too_many = QueryRequest {
            limit: Some(MAX_ROWS + 1),
            ..q()
        };
        assert!(query_args(&too_many).unwrap_err().contains("100000"));
    }

    #[test]
    fn a_count_only_query_asks_for_no_rows() {
        let r = QueryRequest {
            histogram: Some("1h".into()),
            limit: Some(0),
            ..q()
        };
        assert!(query_args(&r).unwrap().contains(&"--limit=0".to_string()));
    }

    #[test]
    fn facets_name_their_field_and_a_generous_limit() {
        let f = FacetsRequest {
            store: "/s".into(),
            field: "host".into(),
            since: Some("1970-01-01T00:00:00Z".into()),
            ..Default::default()
        };
        assert_eq!(
            facets_args(&f).unwrap(),
            [
                "--data=/s",
                "facets",
                "--field=host",
                "--since=1970-01-01T00:00:00Z",
                "--limit=200",
                "--json"
            ]
        );
        let bad = FacetsRequest {
            field: "tenant".into(),
            ..f
        };
        assert!(facets_args(&bad).is_err());
    }

    #[test]
    fn range_commands_carry_the_window() {
        let r = RangeRequest {
            store: "/s".into(),
            since: Some("2026-07-30T00:00:00Z".into()),
            until: Some("2026-07-31T00:00:00Z".into()),
        };
        assert_eq!(
            rate_args(&r).unwrap(),
            [
                "--data=/s",
                "rate",
                "--since=2026-07-30T00:00:00Z",
                "--until=2026-07-31T00:00:00Z",
                "--json"
            ]
        );
        assert_eq!(detect_args(&r).unwrap()[1], "detect");
        assert_eq!(stats_args("/s").unwrap(), ["--data=/s", "stats", "--json"]);
    }

    #[test]
    fn a_waterfall_needs_a_trace_id() {
        let w = WaterfallRequest {
            store: "/s".into(),
            trace_id: " 5b8efff7-9803-8103-d269-b633813fc60c ".into(),
            since: Some("2h".into()),
            until: None,
        };
        assert_eq!(
            waterfall_args(&w).unwrap(),
            [
                "--data=/s",
                "waterfall",
                "--trace-id=5b8efff7-9803-8103-d269-b633813fc60c",
                "--since=2h",
                "--json"
            ]
        );
        let none = WaterfallRequest {
            trace_id: "".into(),
            ..w
        };
        assert_eq!(waterfall_args(&none).unwrap_err(), "Enter a trace id.");
    }
}
