//! The waterfall's own tests.

use super::*;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::{any_value, AnyValue, KeyValue};
use opentelemetry_proto::tonic::resource::v1::Resource;
use opentelemetry_proto::tonic::trace::v1 as trace_proto;

const MS: u64 = 1_000_000;

/// When every trace in here starts. Far from the epoch, because that is
/// where real timestamps are and where the column encodings are tuned.
const T0: u64 = 1_800_000_000_000_000_000;

/// A trace id of its own per test. The ingest path numbers spans in a table
/// shared by the whole process, so two tests on one trace id would be one
/// trace as far as it is concerned.
fn trace_id(tag: u8) -> [u8; 16] {
    let mut t = [0x5a; 16];
    t[0] = tag;
    t
}

fn span_id(n: u8) -> [u8; 8] {
    let mut s = [0x30; 8];
    s[0] = n;
    s
}

fn otlp_span(
    trace: [u8; 16],
    name: &str,
    id: u8,
    parent: Option<u8>,
    from_ms: u64,
    to_ms: u64,
) -> trace_proto::Span {
    trace_proto::Span {
        trace_id: trace.to_vec(),
        span_id: span_id(id).to_vec(),
        parent_span_id: parent.map_or(Vec::new(), |p| span_id(p).to_vec()),
        name: name.to_string(),
        start_time_unix_nano: T0 + from_ms * MS,
        end_time_unix_nano: T0 + to_ms * MS,
        ..Default::default()
    }
}

/// Put spans through the real ingest conversion and read back what it
/// stored.
///
/// Nothing here writes a reserved attribute by hand, so if a span were
/// stored differently tomorrow these tests would fail instead of still
/// agreeing with a copy of yesterday's format.
fn ingested(groups: &[(&str, Vec<trace_proto::Span>)]) -> Vec<Row> {
    let resource_spans = groups
        .iter()
        .map(|(service, spans)| trace_proto::ResourceSpans {
            resource: Some(Resource {
                attributes: vec![KeyValue {
                    key: "service.name".to_string(),
                    value: Some(AnyValue {
                        value: Some(any_value::Value::StringValue(service.to_string())),
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            scope_spans: vec![trace_proto::ScopeSpans {
                spans: spans.clone(),
                ..Default::default()
            }],
            ..Default::default()
        })
        .collect();
    let export = logpress_otlp::spans::from_request(ExportTraceServiceRequest { resource_spans });
    export
        .groups
        .iter()
        .flat_map(|g| {
            g.events
                .iter()
                .map(|r| Row::read(&r.event, &g.service, &[]))
        })
        .collect()
}

/// A log line as the logs path stores one: the trace and the span it was
/// written inside are record fields, and the span id is the eight bytes the
/// application minted.
fn log(trace: [u8; 16], span: Option<[u8; 8]>, at_ms: u64, service: &str, body: &str) -> Row {
    let ev = Event {
        time_unix_nano: T0 + at_ms * MS,
        observed_time_unix_nano: T0 + at_ms * MS,
        severity_number: 9,
        body: Body::Text(body.to_string()),
        trace_id: Some(trace),
        span_id: span,
        ..Default::default()
    };
    Row::read(&ev, service, &[])
}

/// A log line as ingest stores one: the span it was written inside
/// named by its number, not by the id the application minted.
fn numbered_log(trace: [u8; 16], within: u32, at_ms: u64, service: &str, body: &str) -> Row {
    let ev = Event {
        time_unix_nano: T0 + at_ms * MS,
        observed_time_unix_nano: T0 + at_ms * MS,
        severity_number: 9,
        body: Body::Text(body.to_string()),
        attributes: vec![(K_LOG_WITHIN.to_string(), AttrValue::Int(i64::from(within)))],
        trace_id: Some(trace),
        ..Default::default()
    };
    Row::read(&ev, service, &[])
}

/// A span row with a number chosen here, not by the ingest table, and
/// optionally the id it arrived with beside it: what
/// `ingest.span_ids_original` stores.
fn stored_span(
    name: &str,
    index: u32,
    parent: Option<u32>,
    arrived_as: Option<[u8; 8]>,
    from_ms: u64,
    to_ms: u64,
    service: &str,
) -> Row {
    let mut attributes = vec![(K_INDEX.to_string(), AttrValue::Int(i64::from(index)))];
    if let Some(p) = parent {
        attributes.push((K_PARENT.to_string(), AttrValue::Int(i64::from(p))));
    }
    if let Some(id) = arrived_as {
        attributes.push((K_SPAN_ID.to_string(), AttrValue::Bytes(id.to_vec())));
    }
    let ev = Event {
        time_unix_nano: T0 + from_ms * MS,
        observed_time_unix_nano: T0 + to_ms * MS,
        severity_number: 9,
        body: Body::Text(name.to_string()),
        attributes,
        ..Default::default()
    };
    Row::read(&ev, service, &[])
}

/// What a reader with no stored parent would have to fall back on: the
/// smallest stored interval that contains this one. A bracket matcher and a
/// depth counter both come to the same answer.
fn innermost_containing(rows: &[Row], of: usize) -> Option<usize> {
    rows.iter()
        .enumerate()
        .filter(|(i, r)| {
            *i != of
                && r.class() == Class::Span
                && r.time <= rows[of].time
                && r.end() >= rows[of].end()
        })
        .min_by_key(|(_, r)| r.end() - r.time)
        .map(|(i, _)| i)
}

fn row_named<'a>(rows: &'a [Row], name: &str) -> (usize, &'a Row) {
    rows.iter()
        .enumerate()
        .find(|(_, r)| r.body == name)
        .unwrap_or_else(|| panic!("no row named {name}"))
}

fn node_named<'a>(nodes: &'a [Node], name: &str) -> &'a Node {
    nodes
        .iter()
        .find(|n| n.name == name)
        .unwrap_or_else(|| panic!("no node named {name} among {:?}", names(nodes)))
}

/// The rendering with its line breaks collapsed.
///
/// A finding is wrapped to a terminal width, so a sentence in it is split
/// across lines at a point nothing should depend on.
fn flat(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn names(nodes: &[Node]) -> Vec<String> {
    let mut out = Vec::new();
    for n in nodes {
        out.push(n.name.clone());
        out.extend(names(&n.children));
    }
    out
}

#[test]
fn four_spans_across_two_services_rebuild_to_the_tree_they_were_sent_as() {
    let t = trace_id(1);
    let rows = ingested(&[
        (
            "gateway",
            vec![otlp_span(t, "GET /checkout", 1, None, 0, 100)],
        ),
        (
            "orders-api",
            vec![
                otlp_span(t, "POST /orders", 2, Some(1), 5, 90),
                otlp_span(t, "charge card", 3, Some(2), 10, 60),
                otlp_span(t, "write order", 4, Some(3), 20, 40),
            ],
        ),
    ]);
    let r = rebuild(t, rows, Scan::default());

    assert_eq!(r.counts.spans, 4);
    assert_eq!(r.counts.services, 2);
    assert_eq!(r.services, vec!["gateway", "orders-api"]);
    assert_eq!(r.counts.depth, 4);
    assert_eq!(r.roots.len(), 1, "one root: {:?}", names(&r.roots));

    let root = &r.roots[0];
    assert_eq!(root.name, "GET /checkout");
    assert_eq!(root.service, "gateway");
    assert_eq!(root.duration_ns, Some(100 * MS));
    assert_eq!(root.offset_ns, 0);

    let orders = node_named(&root.children, "POST /orders");
    assert_eq!(orders.service, "orders-api");
    assert_eq!(orders.offset_ns, 5 * MS);
    assert_eq!(orders.duration_ns, Some(85 * MS));

    let charge = node_named(&orders.children, "charge card");
    assert_eq!(charge.duration_ns, Some(50 * MS));
    let write = node_named(&charge.children, "write order");
    assert_eq!(write.duration_ns, Some(20 * MS));
    assert!(write.children.is_empty());

    assert!(r.findings.orphans.is_empty());
    assert!(r.findings.index_collisions.is_empty());
}

/// The baseline for the collision tests: two services, one trace, one
/// collector. Numbers are handed out per trace, not per service, so the
/// two services get disjoint ranges and the tree crosses the boundary.
#[test]
fn two_services_in_one_trace_are_given_different_numbers() {
    let t = trace_id(2);
    let rows = ingested(&[
        (
            "gateway",
            vec![otlp_span(t, "GET /checkout", 1, None, 0, 100)],
        ),
        (
            "orders-api",
            vec![
                otlp_span(t, "POST /orders", 2, Some(1), 5, 90),
                otlp_span(t, "charge card", 3, Some(2), 10, 60),
                otlp_span(t, "write order", 4, Some(3), 20, 40),
            ],
        ),
    ]);
    let r = rebuild(t, rows, Scan::default());

    let gateway = r
        .findings
        .index_space
        .iter()
        .find(|s| s.service == "gateway")
        .expect("gateway used the numbering");
    let orders = r
        .findings
        .index_space
        .iter()
        .find(|s| s.service == "orders-api")
        .expect("orders-api used the numbering");
    assert_eq!(
        (gateway.lowest_index, gateway.highest_index),
        (Some(0), Some(0))
    );
    assert_eq!(
        (orders.lowest_index, orders.highest_index),
        (Some(1), Some(3))
    );
    assert_eq!(gateway.unnumbered + orders.unnumbered, 0);
    assert!(
        r.findings.index_collisions.is_empty(),
        "two services in one trace do not share a number"
    );
}

/// Concurrency, and the whole reason the parent is stored.
///
/// `fetch user` and `fetch cart` are siblings that run at once, and the
/// second is inside the first by the clock. `read row` belongs to `fetch
/// user`. Every rule that reads the times instead (bracket matching, a
/// depth counter, the innermost containing interval) answers `fetch
/// cart`, so the test asserts both: what the clock would have said, and
/// what the stored parent does say.
#[test]
fn a_grandchild_follows_the_stored_parent_not_the_clock() {
    let t = trace_id(3);
    let rows = ingested(&[(
        "orders-api",
        vec![
            otlp_span(t, "handle request", 1, None, 0, 100),
            otlp_span(t, "fetch user", 2, Some(1), 10, 90),
            otlp_span(t, "fetch cart", 3, Some(1), 20, 80),
            otlp_span(t, "read row", 4, Some(2), 30, 40),
        ],
    )]);

    let (read_row, _) = row_named(&rows, "read row");
    let by_clock = innermost_containing(&rows, read_row).expect("something contains it");
    assert_eq!(
        rows[by_clock].body, "fetch cart",
        "the clock has to get this wrong, or the test is not testing anything"
    );

    let r = rebuild(t, rows, Scan::default());
    let root = &r.roots[0];
    assert_eq!(root.name, "handle request");
    let user = node_named(&root.children, "fetch user");
    let cart = node_named(&root.children, "fetch cart");
    assert!(
        cart.children.is_empty(),
        "the span the clock points at has no children"
    );
    assert_eq!(user.children.len(), 1);
    assert_eq!(user.children[0].name, "read row");
    // The siblings really do overlap, which is what makes the two answers
    // differ in the first place.
    assert!(cart.start_unix_nano > user.start_unix_nano);
    assert!(cart.end_unix_nano < user.end_unix_nano);
}

/// A fragment: the parent's block has aged out, or the trace began at a
/// service that never reached this store.
#[test]
fn a_span_whose_parent_is_not_here_becomes_a_root_that_says_why() {
    let t = trace_id(4);
    let rows = ingested(&[(
        "orders-api",
        vec![
            otlp_span(t, "POST /orders", 2, Some(1), 5, 90),
            otlp_span(t, "charge card", 3, Some(2), 10, 60),
        ],
    )]);
    let r = rebuild(t, rows, Scan::default());

    assert_eq!(r.roots.len(), 1);
    let root = &r.roots[0];
    assert_eq!(root.name, "POST /orders");
    assert!(root
        .root_because
        .as_deref()
        .expect("a root with a parent says why")
        .contains("not in this trace"));
    assert_eq!(r.findings.orphans.len(), 1);
    assert_eq!(r.findings.orphans[0].name, "POST /orders");
    // The half of the trace that is here is still a tree.
    assert_eq!(root.children.len(), 1);
    assert_eq!(root.children[0].name, "charge card");
    assert!(flat(&timeline(&r)).contains("the parent's block has aged out"));
}

/// A trace with no spans in it at all. Every line of a store that receives
/// logs and no traces looks like this, and it is a timeline like any other.
#[test]
fn a_trace_of_only_log_lines_still_draws_a_timeline() {
    let t = trace_id(5);
    let rows = vec![
        log(t, Some(span_id(1)), 0, "checkout-web", "POST /checkout"),
        log(t, Some(span_id(1)), 2, "checkout-web", "cart has 3 items"),
        log(t, None, 5, "checkout-web", "checkout finished"),
    ];
    let r = rebuild(t, rows, Scan::default());

    assert_eq!(r.counts.spans, 0);
    assert_eq!(r.counts.log_lines, 3);
    assert_eq!(r.window.duration_ns, 5 * MS);
    assert_eq!(r.loose_lines.len(), 1, "the line naming no span");

    let text = timeline(&r);
    for body in ["POST /checkout", "cart has 3 items", "checkout finished"] {
        assert!(text.contains(body), "{body} is missing from\n{text}");
    }
    // Nothing in this trace has been shown to export spans, so the line
    // naming a span nobody stored is not called a crash outright.
    assert!(
        flat(&text).contains(
            "either a request that died before any span finished, \
                                  or a service that does not export spans"
        ),
        "{text}"
    );
}

/// The case a span store cannot represent.
///
/// A span is exported when it finishes, so a request that died produced
/// no span row for the part that died. The log lines are still here and
/// name the span they were written inside, so the span that never
/// finished is an interval with an open end, not an absence.
#[test]
fn a_request_that_died_shows_its_lines_under_an_unfinished_span() {
    let t = trace_id(6);
    let rows = vec![
        stored_span(
            "GET /checkout",
            0,
            None,
            Some(span_id(1)),
            0,
            100,
            "gateway",
        ),
        log(t, Some(span_id(1)), 1, "gateway", "routing to orders"),
        log(t, Some(span_id(9)), 5, "orders-api", "charging card"),
        log(
            t,
            Some(span_id(9)),
            40,
            "orders-api",
            "connection reset by peer",
        ),
    ];
    let r = rebuild(t, rows, Scan::default());

    assert_eq!(r.findings.unfinished.len(), 1);
    assert_eq!(r.findings.unfinished[0].lines, 2);
    // Every span here carries the id it arrived with, so nothing else could
    // be the span those two lines came from.
    assert_eq!(r.findings.spans_with_no_stored_id, 0);
    assert_eq!(r.findings.unfinished_proved, 1);

    let died = r
        .roots
        .iter()
        .find(|n| n.kind == NodeKind::Unfinished)
        .expect("the span that never finished is in the timeline");
    assert!(died.end_unix_nano.is_none(), "nothing recorded an end");
    assert!(died.duration_ns.is_none());
    assert_eq!(died.lines.len(), 2);

    let finished = node_named(&r.roots, "GET /checkout");
    assert_eq!(
        finished.lines.len(),
        1,
        "the line inside the span that ended"
    );

    let text = timeline(&r);
    assert!(text.contains("unfinished"), "{text}");
    assert!(text.contains("connection reset by peer"), "{text}");
    assert!(
        flat(&text).contains("it started and never finished"),
        "{text}"
    );
}

/// The one thing renumbering cannot survive, seen from the read side.
///
/// Numbers are handed out by the collector that ingests the trace, so a
/// restart mid-trace or a second collector gives two spans the same
/// number. Nothing naming that number can be placed: a tree built over
/// it would be wrong, not merely uncertain.
#[test]
fn two_collectors_numbering_one_trace_collide_and_it_is_reported() {
    let rows = vec![
        stored_span("GET /checkout", 0, None, None, 0, 100, "gateway"),
        stored_span("POST /orders", 0, None, None, 5, 90, "orders-api"),
        stored_span("charge card", 1, Some(0), None, 10, 60, "orders-api"),
    ];
    let r = rebuild(trace_id(7), rows, Scan::default());

    assert_eq!(r.findings.index_collisions.len(), 1);
    let c = &r.findings.index_collisions[0];
    assert_eq!(c.index, 0);
    assert_eq!(c.claimed_by.len(), 2);

    assert_eq!(
        r.roots.len(),
        3,
        "nothing can be placed under a shared number"
    );
    let charge = node_named(&r.roots, "charge card");
    assert!(charge
        .root_because
        .as_deref()
        .expect("says why")
        .contains("claimed by 2"));
    assert!(flat(&timeline(&r)).contains("span number 0 is claimed by 2 spans"));
}

/// A loop cannot come out of one collector's numbering, and two of them
/// together can produce anything. A walk that did not check would not
/// finish, so the loop is cut and both spans are still shown.
#[test]
fn a_parent_chain_that_loops_is_cut_rather_than_walked_forever() {
    let rows = vec![
        stored_span("a", 0, Some(1), None, 0, 10, "svc"),
        stored_span("b", 1, Some(0), None, 1, 9, "svc"),
    ];
    let r = rebuild(trace_id(8), rows, Scan::default());

    assert_eq!(r.counts.spans, 2);
    let mut shown = names(&r.roots);
    shown.sort();
    assert_eq!(shown, vec!["a".to_string(), "b".to_string()]);
}

/// What a log line can and cannot be attached to.
///
/// A line names its span by the id the application minted. A span row
/// carries the number that replaced it, and the id itself only when
/// `ingest.span_ids_original` is on, so with the flag off there is
/// nothing to match on and the report says exactly that instead of
/// guessing.
#[test]
fn a_log_line_reaches_its_span_only_when_the_arriving_id_was_kept() {
    let t = trace_id(9);
    let kept = rebuild(
        t,
        vec![
            stored_span("GET /cart", 0, None, Some(span_id(1)), 0, 10, "gateway"),
            log(t, Some(span_id(1)), 1, "gateway", "cart loaded"),
        ],
        Scan::default(),
    );
    assert_eq!(kept.findings.lines_attached_to_a_span, 1);
    assert_eq!(kept.roots[0].lines.len(), 1);
    assert!(kept.findings.unfinished.is_empty());

    let renumbered = rebuild(
        t,
        vec![
            stored_span("GET /cart", 0, None, None, 0, 10, "gateway"),
            log(t, Some(span_id(1)), 1, "gateway", "cart loaded"),
        ],
        Scan::default(),
    );
    assert_eq!(renumbered.findings.lines_attached_to_a_span, 0);
    assert_eq!(renumbered.findings.lines_not_attached, 1);
    assert_eq!(renumbered.findings.spans_with_no_stored_id, 1);
    // One unmatched id and one span it could be: nothing is proved either
    // way, and the report claims nothing either way.
    assert_eq!(renumbered.findings.unfinished.len(), 1);
    assert_eq!(renumbered.findings.unfinished_proved, 0);
    let text = timeline(&renumbered);
    assert!(
        flat(&text).contains("only when ingest.span_ids_original is on"),
        "{text}"
    );
    assert!(text.contains("cart loaded"), "{text}");
}

/// A numbered line reaches its span, and proves a crash only in the
/// identity it named.
///
/// The pair to the test above, and the reason the pigeonhole is counted
/// per identity. A line naming a *number* that no stored span claims is
/// proof, because every span here carries a number and could be checked.
/// A line naming an *id* proves nothing against the same spans, because
/// they all discarded theirs: saying "this request crashed" there would
/// be saying it about a span that is sitting in the store.
#[test]
fn a_numbered_line_proves_a_crash_and_an_id_against_the_same_spans_does_not() {
    let t = trace_id(9);
    let attached = rebuild(
        t,
        vec![
            stored_span("GET /cart", 0, None, None, 0, 10, "gateway"),
            numbered_log(t, 0, 1, "gateway", "cart loaded"),
        ],
        Scan::default(),
    );
    assert_eq!(attached.findings.lines_attached_to_a_span, 1);
    assert_eq!(attached.roots[0].lines.len(), 1);
    assert!(attached.findings.unfinished.is_empty());

    // The same store, and a line naming a number no span claims. Number 1
    // cannot be the stored span, because the stored span is number 0.
    let crashed = rebuild(
        t,
        vec![
            stored_span("GET /cart", 0, None, None, 0, 10, "gateway"),
            numbered_log(t, 1, 1, "gateway", "charging card"),
        ],
        Scan::default(),
    );
    assert_eq!(crashed.findings.lines_not_attached, 1);
    assert_eq!(crashed.findings.unfinished.len(), 1);
    assert_eq!(crashed.findings.unfinished_proved, 1);
    assert_eq!(crashed.findings.spans_with_no_number, 0);
    // The flag has nothing to offer a line that named a number, so the
    // report must not suggest it.
    let text = timeline(&crashed);
    assert!(!flat(&text).contains("ingest.span_ids_original"), "{text}");

    // And the same store read by a line that named an id proves nothing:
    // the stored span discarded its own id and could be the one named.
    let unprovable = rebuild(
        t,
        vec![
            stored_span("GET /cart", 0, None, None, 0, 10, "gateway"),
            log(t, Some(span_id(7)), 1, "gateway", "charging card"),
        ],
        Scan::default(),
    );
    assert_eq!(unprovable.findings.unfinished.len(), 1);
    assert_eq!(unprovable.findings.unfinished_proved, 0);
}

/// Both ends of a span are on its row, so a duration is a subtraction,
/// and the awkward values are arithmetic, not special cases.
#[test]
fn a_duration_reads_in_the_unit_it_belongs_in() {
    assert_eq!(duration(0), "0ns");
    assert_eq!(duration(999), "999ns");
    assert_eq!(duration(1_500), "1.500us");
    assert_eq!(duration(32_418_000), "32.418ms");
    assert_eq!(duration(2_500_000_000), "2.500s");
}
