//! Choosing what answers a request, and the two short replies that
//! are not a query.

use super::*;

pub(super) async fn handle_request<W>(
    wr: &mut W,
    head: &http::Head,
    body: Vec<u8>,
    state: &State,
) -> Result<Served>
where
    W: AsyncWrite + Unpin,
{
    let keep = head.keep_alive;
    let route = match (head.method.as_str(), head.path.as_str()) {
        ("GET" | "POST", "/v1/query") => Route::Rows,
        ("POST", "/v1/aggregate") => Route::Aggregate,
        // The three operational routes, handled here rather than folded
        // into `Route`: everything below this match is about a query, and
        // none of it means anything to a probe. `/healthz` alone is
        // reachable without a credential; see [`exempt_from_credential`],
        // which matches on this same pair.
        ("GET", "/healthz") => return healthz(wr, state, keep).await,
        ("GET", "/readyz") => return readyz(wr, state, keep).await,
        ("GET", "/metrics") => return metrics(wr, state, keep).await,
        (_, "/v1/query") => return refuse(wr, state, 405, "GET or POST /v1/query", keep).await,
        (_, "/v1/aggregate") => return refuse(wr, state, 405, "POST /v1/aggregate", keep).await,
        (_, "/healthz" | "/readyz" | "/metrics") => {
            let msg = "GET /healthz, GET /readyz or GET /metrics";
            return refuse(wr, state, 405, msg, keep).await;
        }
        _ => {
            let msg = "no such endpoint; try GET /v1/query, POST /v1/query, \
                       POST /v1/aggregate, GET /healthz, GET /readyz or GET /metrics";
            return refuse(wr, state, 404, msg, keep).await;
        }
    };

    // A POST carries parameters in the body; a query string on one is a
    // mistake, and ignoring it would silently answer a different question.
    if head.method != "GET" && !head.query.is_empty() {
        let msg = "parameters go in the body of a POST, not the query string";
        return refuse(wr, state, 400, msg, keep).await;
    }

    let parsed = if head.method == "GET" {
        QueryRequest::from_query_string(&head.query)
    } else if !head.content_type.is_empty() && head.content_type != "application/json" {
        let msg = "the body of a POST is JSON: Content-Type: application/json";
        return refuse(wr, state, 415, msg, keep).await;
    } else if body.is_empty() {
        // An empty body is an empty object, so `POST /v1/query` with nothing at
        // all means the same as `logpress query` with no flags.
        Ok(QueryRequest::default())
    } else {
        serde_json::from_slice(&body).map_err(|e| e.to_string())
    };
    let req = match parsed {
        Ok(r) => r,
        Err(msg) => return refuse(wr, state, 400, &msg, keep).await,
    };

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut opts = match req.to_opts(now) {
        Ok(o) => o,
        Err(msg) => return refuse(wr, state, 400, &msg, keep).await,
    };

    // The fingerprint below covers the parsed window, not the words it was
    // written in, so `since=2h` and the RFC 3339 time it resolves to are
    // one query and not two.
    let paging = match given(&req.cursor) {
        None => Paging {
            on: false,
            fingerprint: 0,
        },
        Some(text) => {
            if route == Route::Aggregate {
                let msg = "/v1/aggregate returns one object and no rows, so there is \
                           nothing on it to page through; POST /v1/query for rows";
                return refuse(wr, state, 400, msg, keep).await;
            }
            // An aggregate's rows are merged from every contributing block
            // and capped by what was left of the page, so there is no
            // "the row after that one" for a second scan to find.
            if opts.bucket_ns.is_some() || opts.group_by.is_some() {
                let msg = "cursor cannot be combined with histogram or group_by: an \
                           aggregate counts the whole range and shows a sample of it, \
                           and the rows in that sample have no position to resume \
                           from. Ask once with the aggregate, then page with the same \
                           filters and no aggregate.";
                return refuse(wr, state, 400, msg, keep).await;
            }
            let fingerprint = fingerprint(&opts);
            if text != CURSOR_START {
                match parse_cursor(&text, fingerprint) {
                    Ok(at) => opts.after = Some(at),
                    Err(msg) => return refuse(wr, state, 400, &msg, keep).await,
                }
            }
            Paging {
                on: true,
                fingerprint,
            }
        }
    };

    if route == Route::Aggregate {
        if opts.bucket_ns.is_none() && opts.group_by.is_none() {
            let msg = "/v1/aggregate needs histogram or group_by; POST /v1/query for rows";
            return refuse(wr, state, 400, msg, keep).await;
        }
        // One object, no rows: this route's answer shape, not something the
        // caller asked for. The scan still counts the whole range; with no
        // row to build, only the matching is paid for.
        opts.limit = 0;
    }

    stream_query(wr, opts, paging, state, keep).await
}

/// A refusal that leaves the connection usable, which every 4xx here is: the
/// request was read to its end, so the next one can follow it.
pub(super) async fn refuse<W>(
    wr: &mut W,
    state: &State,
    code: u16,
    msg: &str,
    keep: bool,
) -> Result<Served>
where
    W: AsyncWrite + Unpin,
{
    plain(wr, state, code, msg, keep).await
}

/// A status and a sentence, on a connection the next request can follow.
///
/// [`refuse`] is this at a 4xx, reading better at refusal call sites; the
/// operational routes use this name directly since they answer with 200.
pub(super) async fn plain<W>(
    wr: &mut W,
    state: &State,
    code: u16,
    msg: &str,
    keep: bool,
) -> Result<Served>
where
    W: AsyncWrite + Unpin,
{
    status_with(wr, state, code, msg, keep, &[]).await?;
    Ok(Served {
        stats: None,
        reusable: true,
    })
}
