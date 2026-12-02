//! The cursor: what it encodes, when it appears, and what resuming
//! with it returns.

use super::*;

/// One page: its rows, and the cursor for the next one if there is one.
pub(super) struct Page {
    pub(super) rows: Vec<String>,
    pub(super) cursor: Option<String>,
}

/// Split a response body into rows and the trailing `_cursor` line.
///
/// Strict about where the cursor is: anywhere but the last line would mean rows after it
/// that the cursor does not cover, and a client following it would skip them.
pub(super) fn split_page(body: &str) -> Page {
    let mut rows: Vec<String> = Vec::new();
    let mut cursor = None;
    for (i, line) in body.lines().enumerate() {
        let v: serde_json::Value =
            serde_json::from_str(line).unwrap_or_else(|e| panic!("line {i} is not JSON: {e}"));
        match v.get("_cursor") {
            Some(c) => {
                assert!(cursor.is_none(), "two cursors in one page:\n{body}");
                assert_eq!(
                    i + 1,
                    body.lines().count(),
                    "the cursor must be the last line:\n{body}"
                );
                cursor = Some(c.as_str().expect("the cursor is a string").to_string());
            }
            None => {
                assert!(cursor.is_none(), "a row after the cursor:\n{body}");
                rows.push(line.to_string());
            }
        }
    }
    Page { rows, cursor }
}

/// Page a query to its end and return every row, in the order it arrived.
///
/// Returns the pages as well as the rows: how many requests a walk took is
/// part of what is being asserted, and an off-by-one in the "is this page
/// full?" test shows up there and nowhere else.
pub(super) async fn walk(state: Arc<State>, filters: &str, limit: usize) -> (Vec<String>, usize) {
    let mut rows = Vec::new();
    let mut cursor = "start".to_string();
    let mut pages = 0;
    loop {
        let qs = format!("{filters}&limit={limit}&cursor={cursor}");
        let (resp, _) = roundtrip(state.clone(), &get(&qs)).await;
        assert_eq!(resp.status, 200, "page {pages}: {}", resp.text());
        let page = split_page(&resp.text());
        assert!(
            page.rows.len() <= limit,
            "page {pages} returned {} rows for limit {limit}",
            page.rows.len()
        );
        rows.extend(page.rows);
        pages += 1;
        assert!(pages < 200, "the walk is not terminating");
        match page.cursor {
            Some(c) => cursor = c,
            None => return (rows, pages),
        }
    }
}

/// Every row, once, in the same order, however the answer is cut into pages.
///
/// Checked against the same query asked in one go, not a count: a gap and a repeat of the
/// same size would cancel in a count but show up here.
///
/// The window is `min_severity=17` over the whole fixture: 2,400 rows over 48 blocks of
/// 500, so every page size below spans several blocks and lands its boundary inside one.
#[tokio::test]
async fn paging_returns_every_row_exactly_once_across_block_boundaries() {
    let f = fixture();
    let filters = format!("since={ALL}&min_severity=17");

    let state = state_for(&f.dir, |_| {});
    let (resp, _) = roundtrip(state.clone(), &get(&format!("{filters}&limit=100000"))).await;
    assert_eq!(resp.status, 200, "{}", resp.text());
    let whole: Vec<String> = resp.text().lines().map(str::to_string).collect();
    assert_eq!(whole.len(), 2_400, "the fixture should hold 2,400 errors");

    // A limit that divides the answer exactly is included on purpose: the last full page
    // cannot know it is the last, so it still carries a cursor and pays for one empty
    // request. That is the honest behaviour.
    //
    // The last case exercises resuming straight from the result cache (a page as large as
    // a block's share) versus decoding the block (a page smaller than it); narrowed to one
    // service to keep the walk to sixty requests.
    let cases: [(&str, &str, usize, bool); 5] = [
        ("ascending", "", 250, true),
        ("ascending, exact multiple", "", 240, true),
        ("descending", "&order=desc", 250, true),
        ("ascending, cold", "", 250, false),
        (
            "page smaller than a block's share",
            "&service=checkout",
            20,
            true,
        ),
    ];
    for (name, extra, limit, cache) in cases {
        let state = state_for(&f.dir, |cfg| cfg.query.result_cache = cache);
        let filters = format!("{filters}{extra}");
        // Fetched per case, not reversed from the ascending answer: descending reverses
        // block order and each block's rows, with two services interleaved, so reversing
        // the ascending list would compare against an order nothing produces.
        let (resp, _) = roundtrip(state.clone(), &get(&format!("{filters}&limit=100000"))).await;
        assert_eq!(resp.status, 200, "{name}: {}", resp.text());
        let want: Vec<String> = resp.text().lines().map(str::to_string).collect();
        assert!(!want.is_empty(), "{name}: nothing to page through");

        let (walked, pages) = walk(state, &filters, limit).await;
        assert_eq!(
            walked.len(),
            want.len(),
            "{name}: paged {} rows out of an answer of {}",
            walked.len(),
            want.len()
        );
        // Named before the whole-vector compare, because "row 1,317 differs"
        // is a sentence and a 2,400-element diff is not.
        for (i, (got, want)) in walked.iter().zip(want.iter()).enumerate() {
            assert_eq!(
                got, want,
                "{name}: row {i} of the walk is not row {i} of the answer"
            );
        }
        let expected = want.len().div_ceil(limit) + usize::from(want.len().is_multiple_of(limit));
        assert_eq!(
            pages,
            expected,
            "{name}: {pages} requests for {} rows",
            want.len()
        );
    }
}

/// A cursor names a block, and a block does not live forever.
///
/// Compaction replaces blocks with merged ones under new ids, and retention unlinks whole
/// day files, so a client paging at human speed will meet this. Simulated by moving the
/// cursor onto an id nothing holds, the same state compaction leaves replaced ids in.
#[tokio::test]
async fn a_cursor_whose_block_is_gone_is_refused_rather_than_answered() {
    let f = fixture();
    let state = state_for(&f.dir, |_| {});
    let filters = format!("since={ALL}&min_severity=17");

    let (resp, _) = roundtrip(
        state.clone(),
        &get(&format!("{filters}&limit=5&cursor=start")),
    )
    .await;
    assert_eq!(resp.status, 200, "{}", resp.text());
    let real = split_page(&resp.text())
        .cursor
        .expect("a full page owes a cursor");

    // The fingerprint covers the query, not the position, so moving the position leaves a
    // cursor this server still accepts as its own: what is tested is the missing block,
    // not a bad token.
    let moved = |field: usize, to: &str| {
        let mut parts: Vec<String> = real.split(':').map(str::to_string).collect();
        parts[field] = to.to_string();
        parts.join(":")
    };
    for (case, cursor) in [
        ("a block id nothing holds", moved(3, "999999999")),
        ("a day file that is gone", moved(2, "20200101")),
    ] {
        let (resp, stats) = roundtrip(
            state.clone(),
            &get(&format!("{filters}&limit=5&cursor={cursor}")),
        )
        .await;
        assert_eq!(resp.status, 410, "{case}: {}", resp.text());
        assert!(
            resp.text().contains("no longer in the store"),
            "{case}: {}",
            resp.text()
        );
        // A status, not a truncated stream: nothing was emitted, so the client is told
        // instead of handed a page it would read as the end.
        assert_eq!(
            stats.first().map(|s| s.events_emitted),
            Some(0),
            "{case}: a refused cursor must show no rows"
        );
    }
}

/// A short page is the end of the answer, and says so by carrying no cursor.
///
/// The other half of the walk's termination: a cursor on a page that cannot
/// be followed by anything would send every client round once more for nothing.
#[tokio::test]
async fn a_cursor_appears_only_when_it_was_asked_for_and_may_lead_somewhere() {
    let f = fixture();
    let state = state_for(&f.dir, |_| {});
    let filters = format!("since={ALL}&min_severity=17");

    // Asked for, and the answer is shorter than the page.
    let (resp, _) = roundtrip(
        state.clone(),
        &get(&format!("{filters}&limit=100000&cursor=start")),
    )
    .await;
    assert_eq!(resp.status, 200, "{}", resp.text());
    assert!(
        split_page(&resp.text()).cursor.is_none(),
        "a page shorter than its limit is the end of the answer"
    );

    // Not asked for, and the page is full. `docs/QUERY-API.md` promises a plain row query
    // returns rows and nothing else, which is why paging is opt-in, not automatic.
    let (resp, _) = roundtrip(state.clone(), &get(&format!("{filters}&limit=5"))).await;
    assert_eq!(resp.status, 200, "{}", resp.text());
    let body = resp.text();
    assert_eq!(body.lines().count(), 5, "{body}");
    assert!(!body.contains("_cursor"), "an unasked-for cursor: {body}");

    // And the same query the CLI can express still answers byte for byte as
    // the CLI does, which is what the `cursor` parameter must not disturb.
    assert_eq!(
        body,
        cli_json(&["--since", ALL, "--min-severity", "17", "--limit", "5"])
    );
}
