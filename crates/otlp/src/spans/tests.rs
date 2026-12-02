//! The trace receiver's own tests.

// Each test drives its own `Renumber`, not the process table: renumbering
// is stateful and `cargo test` runs these in one process.
//
// Fixtures use `..Default::default()`: the proto is still growing fields.
use super::export::{body_text, find, synth_span_id};
use super::json::read_json;
use super::*;
use opentelemetry_proto::tonic::common::v1::{
    any_value, AnyValue, ArrayValue, InstrumentationScope, KeyValue,
};
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Status};
use std::collections::{BTreeMap, HashSet};

const T: u64 = 1_700_000_000_000_000_000;
const MS: u64 = 1_000_000;
const TRACE: [u8; 16] = [
    0x5b, 0x8e, 0xff, 0xf7, 0x98, 0x03, 0x81, 0x03, 0xd2, 0x69, 0xb6, 0x33, 0x81, 0x3f, 0xc6, 0x0c,
];

fn span_id(n: u8) -> [u8; 8] {
    [n, 0, 0, 0, 0, 0, 0, n]
}

fn kv(k: &str, v: &str) -> KeyValue {
    KeyValue {
        key: k.into(),
        value: Some(AnyValue {
            value: Some(any_value::Value::StringValue(v.into())),
        }),
        ..Default::default()
    }
}

fn anykv(k: &str, v: any_value::Value) -> KeyValue {
    KeyValue {
        key: k.into(),
        value: Some(AnyValue { value: Some(v) }),
        ..Default::default()
    }
}

fn span(name: &str, id: u8, parent: Option<u8>, start: u64, end: u64) -> trace_proto::Span {
    trace_proto::Span {
        trace_id: TRACE.to_vec(),
        span_id: span_id(id).to_vec(),
        parent_span_id: parent.map(|p| span_id(p).to_vec()).unwrap_or_default(),
        name: name.into(),
        start_time_unix_nano: start,
        end_time_unix_nano: end,
        ..Default::default()
    }
}

fn request(spans: Vec<trace_proto::Span>) -> ExportTraceServiceRequest {
    ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            resource: Some(Resource {
                attributes: vec![kv("service.name", "checkout")],
                ..Default::default()
            }),
            scope_spans: vec![ScopeSpans {
                scope: Some(InstrumentationScope {
                    name: "test".into(),
                    ..Default::default()
                }),
                spans,
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
}

fn fresh() -> Renumber {
    Renumber::new(Settings::default())
}

fn import(req: ExportTraceServiceRequest) -> Export {
    convert(read_request(req), &mut fresh())
}

fn import_with(req: ExportTraceServiceRequest, ids: &mut Renumber) -> Export {
    convert(read_request(req), ids)
}

fn rows(e: &Export) -> Vec<&Event> {
    e.groups
        .iter()
        .flat_map(|g| g.events.iter().map(|r| &r.event))
        .collect()
}

fn bodies(e: &Export) -> Vec<String> {
    rows(e).iter().map(|ev| body_text(ev)).collect()
}

fn attr<'a>(ev: &'a Event, key: &str) -> Option<&'a AttrValue> {
    find(ev, key)
}

fn int(ev: &Event, key: &str) -> Option<i64> {
    match attr(ev, key) {
        Some(AttrValue::Int(i)) => Some(*i),
        _ => None,
    }
}

fn id_attr(ev: &Event, key: &str) -> Option<Vec<u8>> {
    match attr(ev, key) {
        Some(AttrValue::Bytes(b)) => Some(b.clone()),
        _ => None,
    }
}

fn text_attr(ev: &Event, key: &str) -> Option<String> {
    match attr(ev, key) {
        Some(AttrValue::Str(s)) => Some(s.clone()),
        _ => None,
    }
}

/// Each span's name against its parent's name. The numbers are an alias;
/// only the tree they encode has to survive a re-import by a different
/// table.
fn tree(e: &Export) -> BTreeMap<String, Option<String>> {
    let spans: Vec<&Event> = rows(e)
        .into_iter()
        .filter(|ev| attr(ev, K_WITHIN).is_none() && attr(ev, K_LINK_OF).is_none())
        .collect();
    let by_index: BTreeMap<i64, String> = spans
        .iter()
        .filter_map(|ev| Some((int(ev, K_INDEX)?, body_text(ev))))
        .collect();
    spans
        .iter()
        .map(|ev| {
            let parent = int(ev, K_PARENT).and_then(|p| by_index.get(&p).cloned());
            (body_text(ev), parent)
        })
        .collect()
}

#[test]
fn a_span_is_one_row_with_the_duration_in_the_observed_time() {
    let e = import(request(vec![span("charge card", 1, None, T, T + 5 * MS)]));
    assert_eq!(bodies(&e), vec!["charge card"]);

    let ev = rows(&e)[0];
    assert_eq!(ev.time_unix_nano, T);
    assert_eq!(ev.observed_time_unix_nano, T + 5 * MS);
    // The block writes `observed - timestamp`, so the duration reaches disk
    // as a small number, not a second absolute time.
    assert_eq!(ev.observed_time_unix_nano - ev.time_unix_nano, 5 * MS);
    assert_eq!(ev.trace_id, Some(TRACE));
    assert_eq!(
        ev.span_id, None,
        "the record field has no runs and no deltas in it"
    );
    assert_eq!(ev.resource, UNSET);
    assert_eq!(ev.scope, UNSET);
}

#[test]
fn span_ids_become_a_counter_within_their_trace() {
    let e = import(request(vec![
        span("root", 7, None, T, T + 40 * MS),
        span("a", 3, Some(7), T + MS, T + 30 * MS),
        span("b", 9, Some(7), T + 2 * MS, T + 35 * MS),
    ]));
    let by_body: BTreeMap<String, &Event> = bodies(&e).into_iter().zip(rows(&e)).collect();
    assert_eq!(int(by_body["root"], K_INDEX), Some(0));
    assert_eq!(int(by_body["a"], K_INDEX), Some(1));
    assert_eq!(int(by_body["b"], K_INDEX), Some(2));

    for name in ["root", "a", "b"] {
        assert_eq!(
            id_attr(by_body[name], K_SPAN_ID),
            None,
            "the arriving id must not be stored as well by default: it is \
                 half of what a span costs"
        );
    }
}

/// `Promise.all` produces exactly this bracket crossing; nesting or a
/// stored depth gets the tree wrong on it.
#[test]
fn crossing_brackets_still_give_the_right_tree() {
    let e = import(request(vec![
        span("root", 1, None, T, T + 40 * MS),
        span("a", 2, Some(1), T + MS, T + 30 * MS),
        span("b", 3, Some(1), T + 2 * MS, T + 35 * MS),
    ]));
    assert!(
        rows(&e)[1].time_unix_nano < rows(&e)[2].time_unix_nano
            && rows(&e)[1].observed_time_unix_nano > rows(&e)[2].time_unix_nano,
        "a and b must overlap, or this tests nothing"
    );
    assert_eq!(
        tree(&e),
        BTreeMap::from([
            ("root".into(), None),
            ("a".into(), Some("root".into())),
            ("b".into(), Some("root".into())),
        ])
    );
}

/// A number is handed out on first sight of any id, so a child can arrive
/// before its parent, the ordinary case when two services export one trace.
#[test]
fn a_parent_named_before_its_span_gets_the_same_number() {
    let mut ids = fresh();
    // The child first, naming a parent nothing has seen.
    let first = import_with(
        request(vec![span("child", 2, Some(1), T + MS, T + 2 * MS)]),
        &mut ids,
    );
    let parent_index = int(rows(&first)[0], K_PARENT).expect("the parent must be numbered");

    // Its parent, in a later request.
    let second = import_with(
        request(vec![span("root", 1, None, T, T + 9 * MS)]),
        &mut ids,
    );
    assert_eq!(
        int(rows(&second)[0], K_INDEX),
        Some(parent_index),
        "the number is an alias for the id, so both sightings must agree"
    );
}

#[test]
fn each_trace_is_numbered_from_zero() {
    let mut other = span("other", 9, None, T, T + MS);
    other.trace_id = vec![0xaa; 16];
    let e = import(request(vec![span("mine", 1, None, T, T + MS), other]));
    let by_body: BTreeMap<String, &Event> = bodies(&e).into_iter().zip(rows(&e)).collect();
    assert_eq!(int(by_body["mine"], K_INDEX), Some(0));
    assert_eq!(int(by_body["other"], K_INDEX), Some(0));
}

/// Two batches: what a second service exporting its own half looks like.
#[test]
fn a_trace_split_across_requests_keeps_one_numbering() {
    let mut ids = fresh();
    let a = import_with(
        request(vec![span("root", 1, None, T, T + 9 * MS)]),
        &mut ids,
    );
    let b = import_with(
        request(vec![span("child", 2, Some(1), T + MS, T + 3 * MS)]),
        &mut ids,
    );
    assert_eq!(int(rows(&a)[0], K_INDEX), Some(0));
    assert_eq!(int(rows(&b)[0], K_INDEX), Some(1));
    assert_eq!(int(rows(&b)[0], K_PARENT), Some(0));
    assert_eq!(ids.counters().fallbacks, 0);
}

/// A trace pushed out of the table keeps its real ids; renumbering it from
/// zero would put two spans on the same number and no reader could tell.
#[test]
fn an_evicted_trace_keeps_its_real_ids() {
    let mut ids = Renumber::new(Settings {
        traces: 1,
        ..Settings::default()
    });
    let first = import_with(
        request(vec![span("root", 1, None, T, T + 9 * MS)]),
        &mut ids,
    );
    assert_eq!(int(rows(&first)[0], K_INDEX), Some(0));

    // A second trace, which is one more than the table holds.
    let mut other = span("other", 5, None, T, T + MS);
    other.trace_id = vec![0xaa; 16];
    import_with(request(vec![other]), &mut ids);

    // Now a late span of the first trace.
    let late = import_with(
        request(vec![span("late", 2, Some(1), T + MS, T + 3 * MS)]),
        &mut ids,
    );
    let ev = rows(&late)[0];
    assert_eq!(
        int(ev, K_INDEX),
        None,
        "a number here would collide with the root's"
    );
    assert_eq!(id_attr(ev, K_SPAN_ID), Some(span_id(2).to_vec()));
    assert_eq!(id_attr(ev, K_PARENT_SPAN_ID), Some(span_id(1).to_vec()));
    assert_eq!(ids.counters().fallbacks, 1);
    assert_eq!(ids.counters().renumbered, 2);
}

#[test]
fn a_trace_past_its_ttl_stops_being_numbered() {
    let mut ids = Renumber::new(Settings {
        ttl: Duration::from_millis(50),
        ..Settings::default()
    });
    import_with(
        request(vec![span("root", 1, None, T, T + 9 * MS)]),
        &mut ids,
    );
    // Time passes in the logs' clock, not the wall clock: eviction reads
    // the newest event's timestamp, not `Instant::now()`.
    let late = import_with(
        request(vec![span("late", 2, Some(1), T + 1000 * MS, T + 1003 * MS)]),
        &mut ids,
    );
    assert_eq!(int(rows(&late)[0], K_INDEX), None);
    assert_eq!(
        id_attr(rows(&late)[0], K_SPAN_ID),
        Some(span_id(2).to_vec())
    );
}

#[test]
fn the_original_ids_are_stored_when_the_operator_asks_for_them() {
    let mut ids = Renumber::new(Settings {
        keep_original_ids: true,
        ..Settings::default()
    });
    let e = import_with(request(vec![span("s", 1, Some(2), T, T + MS)]), &mut ids);
    let ev = rows(&e)[0];
    assert_eq!(int(ev, K_INDEX), Some(0));
    assert_eq!(id_attr(ev, K_SPAN_ID), Some(span_id(1).to_vec()));
    assert_eq!(id_attr(ev, K_PARENT_SPAN_ID), Some(span_id(2).to_vec()));
}

#[test]
fn an_error_status_raises_the_severity_and_is_stored() {
    let mut s = span("charge", 1, None, T, T + MS);
    s.status = Some(Status {
        code: 2,
        message: "card declined".into(),
    });
    let e = import(request(vec![s]));
    let ev = rows(&e)[0];
    assert_eq!(
        ev.severity_number, 17,
        "a failed span must answer --min-severity 17"
    );
    assert_eq!(int(ev, K_STATUS), Some(2));
    assert_eq!(
        text_attr(ev, K_STATUS_MESSAGE),
        Some("card declined".to_string())
    );
}

#[test]
fn an_unset_status_and_an_unspecified_kind_are_not_stored() {
    let e = import(request(vec![span("s", 1, None, T, T + MS)]));
    let ev = rows(&e)[0];
    assert_eq!(ev.severity_number, 9);
    assert_eq!(int(ev, K_KIND), None);
    assert_eq!(int(ev, K_STATUS), None);
    assert_eq!(
        ev.attributes.len(),
        1,
        "a root span with nothing to say is one number: {:?}",
        ev.attributes
    );
}

/// Some receivers drop span events on ingest; here they are point events
/// like any other.
#[test]
fn span_events_and_links_become_point_events_beside_their_span() {
    let mut s = span("upload", 1, None, T, T + 10 * MS);
    s.events = vec![trace_proto::span::Event {
        time_unix_nano: T + 4 * MS,
        name: "exception".into(),
        attributes: vec![kv("exception.type", "IOError")],
        ..Default::default()
    }];
    s.links = vec![trace_proto::span::Link {
        trace_id: vec![0xab; 16],
        span_id: span_id(9).to_vec(),
        ..Default::default()
    }];
    let e = import(request(vec![s]));
    assert_eq!(bodies(&e), vec!["upload", "upload:link", "exception"]);
    let by_body: BTreeMap<String, &Event> = bodies(&e).into_iter().zip(rows(&e)).collect();

    // The link has no time of its own, so it sits at the span's start.
    assert_eq!(by_body["upload:link"].time_unix_nano, T);
    assert_eq!(int(by_body["upload:link"], K_LINK_OF), Some(0));
    assert_eq!(
        id_attr(by_body["upload:link"], K_LINK_TRACE_ID),
        Some(vec![0xab; 16])
    );
    assert_eq!(
        id_attr(by_body["upload:link"], K_LINK_SPAN_ID),
        Some(span_id(9).to_vec())
    );

    assert_eq!(by_body["exception"].time_unix_nano, T + 4 * MS);
    assert_eq!(
        int(by_body["exception"], K_WITHIN),
        Some(0),
        "the key says which row this is, so no reader has to parse a body"
    );
    assert_eq!(int(by_body["exception"], K_LINK_OF), None);
    assert_eq!(
        text_attr(by_body["exception"], "exception.type"),
        Some("IOError".into())
    );
}

#[test]
fn every_span_field_is_kept() {
    let s = trace_proto::Span {
        trace_id: TRACE.to_vec(),
        span_id: span_id(1).to_vec(),
        parent_span_id: span_id(2).to_vec(),
        trace_state: "vendor=abc".into(),
        flags: 0x101,
        name: "GET /orders".into(),
        kind: 2,
        start_time_unix_nano: T,
        end_time_unix_nano: T + 7 * MS,
        attributes: vec![kv("http.route", "/orders")],
        dropped_attributes_count: 3,
        events: vec![],
        dropped_events_count: 4,
        links: vec![],
        dropped_links_count: 5,
        status: Some(Status {
            code: 1,
            message: "fine".into(),
        }),
    };
    let e = import(request(vec![s]));
    let ev = rows(&e)[0];

    assert_eq!(ev.trace_id, Some(TRACE));
    assert_eq!(int(ev, K_INDEX), Some(0));
    assert_eq!(
        int(ev, K_PARENT),
        Some(1),
        "the parent is numbered on first sight"
    );
    assert_eq!(text_attr(ev, K_TRACE_STATE), Some("vendor=abc".into()));
    assert_eq!(ev.flags, 0x101);
    assert_eq!(ev.body, Body::Text("GET /orders".into()));
    assert_eq!(int(ev, K_KIND), Some(2));
    assert_eq!(ev.time_unix_nano, T);
    assert_eq!(ev.observed_time_unix_nano, T + 7 * MS);
    assert_eq!(text_attr(ev, "http.route"), Some("/orders".into()));
    assert_eq!(ev.dropped_attributes_count, 3);
    assert_eq!(int(ev, K_DROPPED_EVENTS), Some(4));
    assert_eq!(int(ev, K_DROPPED_LINKS), Some(5));
    assert_eq!(int(ev, K_STATUS), Some(1));
    assert_eq!(text_attr(ev, K_STATUS_MESSAGE), Some("fine".into()));
}

#[test]
fn a_producer_cannot_overwrite_a_reserved_attribute() {
    let mut s = span("s", 1, None, T, T + MS);
    s.attributes = vec![kv(K_INDEX, "not a number")];
    let e = import(request(vec![s]));
    let ev = rows(&e)[0];
    assert_eq!(int(ev, K_INDEX), Some(0));
    assert_eq!(
        ev.attributes.iter().filter(|(k, _)| k == K_INDEX).count(),
        2,
        "the producer's value must still be stored, or ingest is lossy"
    );
}

#[test]
fn a_zero_timestamp_falls_back_rather_than_landing_on_the_epoch() {
    let e = import(request(vec![span("s", 1, None, 0, T)]));
    assert_eq!(rows(&e)[0].time_unix_nano, T);
    let e = import(request(vec![span("s", 1, None, T, 0)]));
    assert_eq!(rows(&e)[0].observed_time_unix_nano, T);
}

/// The hazard `otlp::Group` exists for, on the traces path too.
#[test]
fn two_resources_in_one_request_stay_apart() {
    let one = ResourceSpans {
        resource: Some(Resource {
            attributes: vec![kv("service.name", "api")],
            ..Default::default()
        }),
        scope_spans: vec![ScopeSpans {
            spans: vec![span("a", 1, None, T, T + MS)],
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut two = one.clone();
    two.resource = Some(Resource {
        attributes: vec![kv("service.name", "worker")],
        ..Default::default()
    });
    let e = import(ExportTraceServiceRequest {
        resource_spans: vec![one, two],
    });
    assert_eq!(e.groups.len(), 2);
    assert_eq!(e.groups[0].service, "api");
    assert_eq!(e.groups[1].service, "worker");
    assert_ne!(e.groups[0].resource, e.groups[1].resource);
}

/// Two traces overlapping in time must not interleave, or the run-length
/// encoded trace id column becomes a flat one.
#[test]
fn a_traces_rows_stay_together_even_when_two_traces_overlap() {
    let mut late = span("second", 9, None, T + MS, T + 3 * MS);
    late.trace_id = vec![0xaa; 16];
    let mut s = span("first", 1, None, T, T + 4 * MS);
    s.links = vec![trace_proto::span::Link {
        trace_id: vec![0xab; 16],
        span_id: span_id(4).to_vec(),
        ..Default::default()
    }];
    let e = import(request(vec![s, late]));
    assert_eq!(bodies(&e), vec!["first", "first:link", "second"]);
}

#[test]
fn a_body_that_is_not_a_valid_request_is_an_error_not_a_panic() {
    assert!(decode(b"\xff\xff\xff\xff not protobuf").is_err());
    assert!(decode(&vec![0u8; crate::MAX_BODY + 1]).is_err());
    assert!(decode(b"").expect("empty is valid").is_empty());
    assert!(decode_json(b"{not json").is_err());
    assert!(decode_json(b"{}")
        .expect("an empty object is a valid empty export")
        .is_empty());
}

/// The write-ahead log stores the converted rows, so replaying them must
/// give back exactly the export that was applied, or a crash quietly
/// changes what was stored.
#[test]
fn the_logged_form_replays_to_the_same_export() {
    let mut s = trace_proto::Span {
        trace_id: TRACE.to_vec(),
        span_id: span_id(1).to_vec(),
        parent_span_id: span_id(2).to_vec(),
        trace_state: "vendor=abc".into(),
        flags: 0x101,
        name: "GET /orders".into(),
        kind: 3,
        start_time_unix_nano: T,
        end_time_unix_nano: T + 7 * MS,
        dropped_attributes_count: 3,
        dropped_events_count: 4,
        dropped_links_count: 5,
        status: Some(Status {
            code: 2,
            message: "boom".into(),
        }),
        ..Default::default()
    };
    s.attributes = vec![
        kv("http.route", "/orders"),
        anykv("n", any_value::Value::IntValue(-3)),
        anykv("d", any_value::Value::DoubleValue(1.5)),
        anykv("b", any_value::Value::BoolValue(true)),
        anykv("y", any_value::Value::BytesValue(vec![0xde, 0xad])),
        anykv(
            "arr",
            any_value::Value::ArrayValue(ArrayValue {
                values: vec![AnyValue {
                    value: Some(any_value::Value::IntValue(7)),
                }],
            }),
        ),
    ];
    s.events = vec![trace_proto::span::Event {
        time_unix_nano: T + 4 * MS,
        name: "exception".into(),
        attributes: vec![kv("exception.type", "IOError")],
        dropped_attributes_count: 1,
    }];
    s.links = vec![trace_proto::span::Link {
        trace_id: vec![0xab; 16],
        span_id: span_id(9).to_vec(),
        trace_state: "x=y".into(),
        flags: 7,
        attributes: vec![kv("link.kind", "follows")],
        dropped_attributes_count: 2,
    }];

    let export = import(request(vec![s]));
    let replayed = crate::from_request(crate::to_logs_request(&export));
    assert_eq!(
        replayed, export,
        "a replay must reproduce the rows that were applied"
    );
    assert_eq!(replayed.groups[0].service, "checkout");
    assert_eq!(
        String::from_utf8(replayed.groups[0].scope.clone()).unwrap(),
        "otel.scope.name=test"
    );
}

fn line(trace: Option<[u8; 16]>, span: Option<[u8; 8]>, body: &str) -> Record {
    Record::new(Event {
        time_unix_nano: T,
        observed_time_unix_nano: T,
        severity_number: INFO,
        severity_text: String::new(),
        body: Body::Text(body.into()),
        attributes: Vec::new(),
        dropped_attributes_count: 0,
        flags: 0,
        trace_id: trace,
        span_id: span,
        resource: UNSET,
        scope: UNSET,
        context: None,
    })
}

fn log_export(records: Vec<Record>) -> Export {
    Export {
        groups: vec![Group {
            resource: b"service.name=checkout".to_vec(),
            service: "checkout".into(),
            scope: Vec::new(),
            events: records,
        }],
    }
}

/// What the row says about the span it was written inside.
fn within(ev: &Event) -> Option<&AttrValue> {
    find(ev, K_LOG_WITHIN)
}

/// The number a span row was stored under.
fn index_of(ev: &Event) -> Option<i64> {
    match find(ev, K_INDEX) {
        Some(AttrValue::Int(i)) => Some(*i),
        _ => None,
    }
}

/// One identity, reachable from both the span row and the log row.
#[test]
fn a_log_line_and_its_span_come_out_holding_the_same_number() {
    let mut ids = fresh();
    let spans = import_with(
        request(vec![span("GET /cart", 1, None, T, T + MS)]),
        &mut ids,
    );
    let mut logs = log_export(vec![line(Some(TRACE), Some(span_id(1)), "cart loaded")]);
    number_lines(&mut logs, &mut ids);

    let span_row = rows(&spans)[0];
    let log_row = &logs.groups[0].events[0].event;
    assert_eq!(
        within(log_row),
        Some(&AttrValue::Int(
            index_of(span_row).expect("the span was numbered")
        )),
    );
    assert_eq!(log_row.span_id, None, "the arriving id is not stored twice");
}

/// A batching exporter flushes a span when it ends, so the lines written
/// inside it routinely arrive first.
#[test]
fn a_log_line_arriving_before_any_span_of_its_trace_is_numbered() {
    let mut ids = fresh();
    let mut logs = log_export(vec![line(Some(TRACE), Some(span_id(1)), "charging card")]);
    number_lines(&mut logs, &mut ids);
    let spans = import_with(
        request(vec![span("POST /charge", 1, None, T, T + MS)]),
        &mut ids,
    );

    assert_eq!(
        within(&logs.groups[0].events[0].event),
        Some(&AttrValue::Int(
            index_of(rows(&spans)[0]).expect("numbered")
        )),
    );
}

/// A trace that never exports a span, as in a store that receives logs and
/// no traces. Still numbered, not left with eight random bytes on the row.
#[test]
fn a_trace_of_only_log_lines_is_still_numbered() {
    let mut ids = fresh();
    let mut logs = log_export(vec![
        line(Some(TRACE), Some(span_id(1)), "charging card"),
        line(Some(TRACE), Some(span_id(1)), "charge accepted"),
        line(Some(TRACE), Some(span_id(2)), "serialising"),
        line(Some(TRACE), None, "request finished"),
    ]);
    number_lines(&mut logs, &mut ids);

    let got: Vec<Option<&AttrValue>> = logs.groups[0]
        .events
        .iter()
        .map(|r| within(&r.event))
        .collect();
    assert_eq!(
        got,
        vec![
            Some(&AttrValue::Int(0)),
            Some(&AttrValue::Int(0)),
            Some(&AttrValue::Int(1)),
            None,
        ],
        "one number per span id, and none for a line that names no span"
    );
    assert_eq!(ids.counters().lines_renumbered, 3);
    assert_eq!(ids.counters().line_fallbacks, 0);
}

/// The fallback, on the same terms as a span's: bytes, never a number that
/// belongs to someone else.
#[test]
fn a_line_whose_trace_has_fallen_out_of_the_table_keeps_the_id_it_named() {
    let mut ids = Renumber::new(Settings {
        traces: 1,
        ttl: Duration::from_secs(30),
        keep_original_ids: false,
    });
    // One other trace is enough to push this one out: the table holds one.
    import_with(
        request(vec![span("GET /cart", 1, None, T, T + MS)]),
        &mut ids,
    );
    let other = ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            scope_spans: vec![ScopeSpans {
                spans: vec![trace_proto::Span {
                    trace_id: vec![0xab; 16],
                    span_id: span_id(7).to_vec(),
                    name: "other".into(),
                    start_time_unix_nano: T,
                    end_time_unix_nano: T + MS,
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }],
    };
    import_with(other, &mut ids);

    let mut logs = log_export(vec![line(Some(TRACE), Some(span_id(1)), "cart loaded")]);
    number_lines(&mut logs, &mut ids);

    let ev = &logs.groups[0].events[0].event;
    assert_eq!(within(ev), Some(&AttrValue::Bytes(span_id(1).to_vec())));
    assert_eq!(ids.counters().line_fallbacks, 1);
    assert_eq!(ids.counters().lines_renumbered, 0);
}

/// `ingest.span_ids_original` has to mean the same thing on a log line as it
/// does on a span: the arriving id is still there, exactly as it arrived.
#[test]
fn keeping_the_original_ids_keeps_a_log_lines_id_too() {
    let mut ids = Renumber::new(Settings {
        keep_original_ids: true,
        ..Settings::default()
    });
    let mut logs = log_export(vec![line(Some(TRACE), Some(span_id(1)), "cart loaded")]);
    number_lines(&mut logs, &mut ids);

    let ev = &logs.groups[0].events[0].event;
    assert_eq!(ev.span_id, Some(span_id(1)));
    assert_eq!(within(ev), Some(&AttrValue::Int(0)));
}

/// The write-ahead log replays a logs body through the decoder again, so
/// numbering a record that already carries a number must not number it
/// twice or hand it a second one.
#[test]
fn numbering_a_log_line_twice_changes_nothing() {
    for keep_original_ids in [false, true] {
        let mut ids = Renumber::new(Settings {
            keep_original_ids,
            ..Settings::default()
        });
        let mut once = log_export(vec![line(Some(TRACE), Some(span_id(1)), "cart loaded")]);
        number_lines(&mut once, &mut ids);
        let mut twice = once.clone();
        number_lines(&mut twice, &mut ids);
        assert_eq!(twice, once, "keep_original_ids = {keep_original_ids}");
    }
}

/// A producer may send keys under the reserved prefix; it may not decide
/// which span one of our rows belongs to.
#[test]
fn a_producer_cannot_name_a_log_lines_span_itself() {
    let mut ids = fresh();
    let mut record = line(Some(TRACE), Some(span_id(1)), "cart loaded");
    record
        .event
        .attributes
        .push((K_LOG_WITHIN.to_string(), AttrValue::Int(41)));
    let mut logs = log_export(vec![record]);
    number_lines(&mut logs, &mut ids);

    let ev = &logs.groups[0].events[0].event;
    assert_eq!(within(ev), Some(&AttrValue::Int(0)));
    assert_eq!(
        ev.attributes
            .iter()
            .filter(|(k, _)| k == K_LOG_WITHIN)
            .count(),
        1,
        "the producer's value is replaced, not stored behind ours"
    );
}

/// The bound the truncation rests on, checked here instead of assumed.
#[test]
fn synthesised_ids_do_not_collide_within_a_trace() {
    for trace in [TRACE, [0u8; 16], [0xff; 16]] {
        let mut seen = HashSet::new();
        for index in 0..8192u32 {
            let id = synth_span_id(&trace, index);
            assert_ne!(id, [0u8; 8], "OTLP calls an all-zero span id invalid");
            assert!(seen.insert(id), "collision at index {index}");
        }
    }
    // Stable across calls: a query can derive it instead of storing it.
    assert_eq!(synth_span_id(&TRACE, 3), synth_span_id(&TRACE, 3));
    assert_ne!(synth_span_id(&TRACE, 3), synth_span_id(&[0xaa; 16], 3));
}

/// Exporting derives ids from `(trace, index)`, so a consumer gets valid
/// ids and the parent links resolve, if a fresh import rebuilds the same
/// tree.
#[test]
fn an_exported_trace_reimports_to_the_same_tree() {
    let mut root = span("root", 1, None, T, T + 40 * MS);
    root.kind = 2;
    root.attributes = vec![kv("http.route", "/orders")];
    let e = import(request(vec![
        root,
        span("a", 2, Some(1), T + MS, T + 30 * MS),
        span("b", 3, Some(1), T + 2 * MS, T + 35 * MS),
        span("c", 4, Some(3), T + 3 * MS, T + 20 * MS),
    ]));

    let exported = to_trace_request(&e);
    // Valid ids, not the numbers.
    for s in &exported.resource_spans[0].scope_spans[0].spans {
        assert_eq!(s.span_id.len(), 8);
        assert!(s.span_id.iter().any(|&b| b != 0));
    }

    // A different table, because the numbering is an alias and a re-import
    // is entitled to choose its own.
    let back = convert(read_request(exported), &mut fresh());
    assert_eq!(tree(&back), tree(&e));
}

#[test]
fn an_exported_span_carries_every_field_it_arrived_with() {
    let mut s = span("GET /orders", 1, Some(2), T, T + 7 * MS);
    s.kind = 3;
    s.trace_state = "vendor=abc".into();
    s.flags = 0x101;
    s.attributes = vec![kv("http.route", "/orders")];
    s.dropped_attributes_count = 3;
    s.dropped_events_count = 4;
    s.dropped_links_count = 5;
    s.status = Some(Status {
        code: 2,
        message: "boom".into(),
    });
    s.events = vec![trace_proto::span::Event {
        time_unix_nano: T + 4 * MS,
        name: "exception".into(),
        attributes: vec![kv("exception.type", "IOError")],
        dropped_attributes_count: 1,
    }];
    s.links = vec![trace_proto::span::Link {
        trace_id: vec![0xab; 16],
        span_id: span_id(9).to_vec(),
        trace_state: "x=y".into(),
        flags: 7,
        attributes: vec![kv("link.kind", "follows")],
        dropped_attributes_count: 2,
    }];

    let e = import(request(vec![s.clone()]));
    let out = to_trace_request(&e).resource_spans[0].scope_spans[0].spans[0].clone();

    assert_eq!(out.trace_id, s.trace_id);
    assert_eq!(out.name, s.name);
    assert_eq!(out.kind, s.kind);
    assert_eq!(out.trace_state, s.trace_state);
    assert_eq!(out.flags, s.flags);
    assert_eq!(out.start_time_unix_nano, s.start_time_unix_nano);
    assert_eq!(out.end_time_unix_nano, s.end_time_unix_nano);
    assert_eq!(out.attributes, s.attributes);
    assert_eq!(out.dropped_attributes_count, 3);
    assert_eq!(out.dropped_events_count, 4);
    assert_eq!(out.dropped_links_count, 5);
    assert_eq!(out.status, s.status);
    assert_eq!(out.events, s.events);
    assert_eq!(out.links, s.links);
    // The ids are derived, not the ones that arrived.
    assert_eq!(out.span_id, synth_span_id(&TRACE, 0).to_vec());
    assert_eq!(out.parent_span_id, synth_span_id(&TRACE, 1).to_vec());
}

/// With the originals kept, an export hands back the arriving ids, not
/// derived ones, so a consumer holding one still recognises it.
#[test]
fn an_export_prefers_a_stored_original_id_when_there_is_one() {
    let mut ids = Renumber::new(Settings {
        keep_original_ids: true,
        ..Settings::default()
    });
    let e = import_with(request(vec![span("s", 1, Some(2), T, T + MS)]), &mut ids);
    let out = to_trace_request(&e).resource_spans[0].scope_spans[0].spans[0].clone();
    assert_eq!(out.span_id, span_id(1).to_vec());
    assert_eq!(out.parent_span_id, span_id(2).to_vec());
}

/// Twenty traces of eight spans, interleaved over eight batches: what a
/// fleet exporting concurrently looks like. An undersized table falls back
/// instead of handing out a number twice.
#[test]
fn a_bound_that_is_too_small_costs_bytes_and_never_correctness() {
    /// Every `(trace, index)` handed out, and every span that kept its id.
    fn run(ids: &mut Renumber) -> (HashSet<(u8, i64)>, usize, usize) {
        let mut seen = HashSet::new();
        let (mut numbered, mut kept) = (0, 0);
        for round in 0..8u8 {
            for t in 0..20u8 {
                let mut s = span(
                    "op",
                    round * 20 + t + 1,
                    None,
                    T + u64::from(round) * MS,
                    T + u64::from(round) * MS + MS,
                );
                s.trace_id = vec![t; 16];
                let e = import_with(request(vec![s]), ids);
                match int(rows(&e)[0], K_INDEX) {
                    Some(i) => {
                        numbered += 1;
                        assert!(
                            seen.insert((t, i)),
                            "trace {t} handed out number {i} twice, which no reader \
                                 could tell apart from one span"
                        );
                    }
                    None => {
                        kept += 1;
                        assert!(id_attr(rows(&e)[0], K_SPAN_ID).is_some());
                    }
                }
            }
        }
        (seen, numbered, kept)
    }

    let mut roomy = Renumber::new(Settings {
        traces: 20,
        ..Settings::default()
    });
    let (_, numbered, kept) = run(&mut roomy);
    assert_eq!(
        (numbered, kept),
        (160, 0),
        "20 live traces fit a table of 20"
    );
    assert_eq!(roomy.counters().fallbacks, 0);

    // A table a tenth of the size. `run`'s assertion inside it is what
    // matters: numbers are never reused.
    let mut cramped = Renumber::new(Settings {
        traces: 2,
        ..Settings::default()
    });
    let (_, numbered, kept) = run(&mut cramped);
    assert_eq!(numbered + kept, 160);
    assert!(
        kept > 0,
        "a table of 2 against 20 live traces must degrade visibly"
    );
    assert_eq!(cramped.counters().fallbacks as usize, kept);
}

fn import_json(body: &[u8]) -> Export {
    let v: J = serde_json::from_slice(body).expect("valid json");
    convert(read_json(&v), &mut fresh())
}

#[test]
fn json_and_protobuf_produce_the_same_thing() {
    let body = br#"{"resourceSpans":[{"resource":{"attributes":[
            {"key":"service.name","value":{"stringValue":"checkout"}}]},
            "scopeSpans":[{"scope":{"name":"test"},"spans":[
              {"traceId":"5b8efff798038103d269b633813fc60c",
               "spanId":"0100000000000001",
               "parentSpanId":"0200000000000002",
               "name":"GET /orders","kind":2,
               "startTimeUnixNano":"1700000000000000000",
               "endTimeUnixNano":"1700000000007000000",
               "attributes":[{"key":"http.route","value":{"stringValue":"/orders"}}],
               "status":{"code":2,"message":"boom"}}]}]}]}"#;
    let from_json = import_json(body);

    let mut s = span("GET /orders", 1, Some(2), T, T + 7 * MS);
    s.kind = 2;
    s.attributes = vec![kv("http.route", "/orders")];
    s.status = Some(Status {
        code: 2,
        message: "boom".into(),
    });
    assert_eq!(
        from_json,
        import(request(vec![s])),
        "a fleet running both exporters must not get two shapes of the same span"
    );
}

/// The one place OTLP/JSON departs from proto3's JSON mapping.
#[test]
fn ids_are_hex_in_json_not_base64() {
    let body = br#"{"resourceSpans":[{"scopeSpans":[{"spans":[
            {"traceId":"5b8efff798038103d269b633813fc60c","spanId":"eee19b7ec3c1b174",
             "name":"s","startTimeUnixNano":"1","endTimeUnixNano":"2"}]}]}]}"#;
    let e = import_json(body);
    assert_eq!(rows(&e)[0].trace_id.unwrap()[0], 0x5b);
    assert_eq!(rows(&e)[0].trace_id.unwrap()[15], 0x0c);

    // A wrong length is absent, not padded into something valid-looking,
    // and a span with no id gets no number either.
    let body = br#"{"resourceSpans":[{"scopeSpans":[{"spans":[
            {"traceId":"5b8e","name":"s","startTimeUnixNano":"1","endTimeUnixNano":"2"}]}]}]}"#;
    let e = import_json(body);
    assert_eq!(rows(&e)[0].trace_id, None);
    assert_eq!(int(rows(&e)[0], K_INDEX), None);
}

#[test]
fn a_64_bit_field_is_accepted_as_a_number_as_well_as_a_string() {
    let body = br#"{"resourceSpans":[{"scopeSpans":[{"spans":[
            {"name":"s","startTimeUnixNano":1700000000000000000,
             "endTimeUnixNano":"1700000000007000000"}]}]}]}"#;
    let e = import_json(body);
    assert_eq!(rows(&e)[0].time_unix_nano, T);
    assert_eq!(rows(&e)[0].observed_time_unix_nano, T + 7 * MS);
}

/// `kind` and `status.code` are enums; proto3's JSON mapping permits the
/// name as well as the number.
#[test]
fn an_enum_is_accepted_as_a_name_as_well_as_a_number() {
    let body = br#"{"resourceSpans":[{"scopeSpans":[{"spans":[
            {"name":"s","kind":"SPAN_KIND_SERVER","startTimeUnixNano":"1","endTimeUnixNano":"2",
             "status":{"code":"STATUS_CODE_ERROR"}}]}]}]}"#;
    let e = import_json(body);
    assert_eq!(int(rows(&e)[0], K_KIND), Some(2));
    assert_eq!(int(rows(&e)[0], K_STATUS), Some(2));
    assert_eq!(rows(&e)[0].severity_number, 17);

    // A name from a newer OTLP than this build knows is the zero value,
    // same as the field being absent.
    let body = br#"{"resourceSpans":[{"scopeSpans":[{"spans":[
            {"name":"s","kind":"SPAN_KIND_FUTURE","startTimeUnixNano":"1","endTimeUnixNano":"2"}]}]}]}"#;
    assert_eq!(int(rows(&import_json(body))[0], K_KIND), None);
}

#[test]
fn snake_case_field_names_are_accepted_too() {
    let body = br#"{"resource_spans":[{"resource":{"attributes":[
            {"key":"service.name","value":{"string_value":"n"}}]},
            "scope_spans":[{"spans":[
              {"name":"s","start_time_unix_nano":"1700000000000000000",
               "end_time_unix_nano":"1700000000001000000",
               "span_id":"0100000000000001",
               "parent_span_id":"0200000000000002",
               "dropped_links_count":2}]}]}]}"#;
    let e = import_json(body);
    assert_eq!(e.groups[0].service, "n");
    let ev = rows(&e)[0];
    assert_eq!(ev.time_unix_nano, T);
    assert_eq!(int(ev, K_INDEX), Some(0));
    assert_eq!(int(ev, K_PARENT), Some(1));
    assert_eq!(int(ev, K_DROPPED_LINKS), Some(2));
}
