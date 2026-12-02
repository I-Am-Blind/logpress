//! The logs path's own tests.

// Fixtures use `..Default::default()`: the proto keeps growing fields, and
// naming every one breaks on an unrelated dependency bump.
use super::*;
use opentelemetry_proto::tonic::common::v1::{
    AnyValue, ArrayValue, InstrumentationScope, KeyValue, KeyValueList,
};
use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use opentelemetry_proto::tonic::resource::v1::Resource;
use serde_json::Value as J;

const T: u64 = 1_700_000_000_000_000_000;

fn s(v: &str) -> Option<AnyValue> {
    Some(AnyValue {
        value: Some(any_value::Value::StringValue(v.into())),
    })
}

fn kv(k: &str, v: &str) -> KeyValue {
    KeyValue {
        key: k.into(),
        value: s(v),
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

fn req(rls: Vec<ResourceLogs>) -> ExportLogsServiceRequest {
    ExportLogsServiceRequest { resource_logs: rls }
}

fn rl(attrs: Vec<KeyValue>, recs: Vec<LogRecord>) -> ResourceLogs {
    ResourceLogs {
        resource: Some(Resource {
            attributes: attrs,
            ..Default::default()
        }),
        scope_logs: vec![ScopeLogs {
            scope: Some(InstrumentationScope {
                name: "test".into(),
                ..Default::default()
            }),
            log_records: recs,
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn rec(body: &str) -> LogRecord {
    LogRecord {
        time_unix_nano: T,
        observed_time_unix_nano: T,
        severity_number: 9,
        body: s(body),
        ..Default::default()
    }
}

fn one(attrs: Vec<KeyValue>, r: LogRecord) -> Export {
    from_request(req(vec![rl(attrs, vec![r])]))
}

fn svc(r: LogRecord) -> Export {
    one(vec![kv("service.name", "a")], r)
}

#[test]
fn two_resources_in_one_request_stay_apart() {
    let e = from_request(req(vec![
        rl(vec![kv("service.name", "api")], vec![rec("a")]),
        rl(vec![kv("service.name", "worker")], vec![rec("b")]),
    ]));
    assert_eq!(e.groups.len(), 2);
    assert_eq!(e.groups[0].service, "api");
    assert_eq!(e.groups[1].service, "worker");
    assert_ne!(e.groups[0].resource, e.groups[1].resource);
}

#[test]
fn events_arrive_unset_rather_than_zero() {
    let e = svc(rec("a"));
    let ev = &e.groups[0].events[0].event;
    assert_eq!(ev.resource, UNSET);
    assert_eq!(ev.scope, UNSET);
    assert_ne!(UNSET, 0, "a zero sentinel would be a valid table index");
}

/// Checked against `logpress_codec::resource::service`, the reader this
/// blob must agree with.
#[test]
fn a_producer_that_declares_nothing_gets_one_bucket() {
    let (blob, service) = resource_blob(&[]);
    assert_eq!(service, logpress_codec::resource::UNKNOWN_SERVICE);
    assert_eq!(logpress_codec::resource::service(&blob), service);
    assert_eq!(
        json_resource_blob(&[]),
        (blob, service),
        "the JSON door has to name the same bucket as the protobuf one"
    );
}

/// A divergence here mints two resource entries for one producer, and
/// nothing else reports it.
#[test]
fn both_doors_build_one_blob_for_one_resource() {
    for (case, attrs) in [
        ("a producer that declares nothing", &[][..]),
        ("one attribute", &[("service.name", "api")][..]),
        (
            "three, unsorted, with the lead key last",
            &[
                ("k8s.pod", "p"),
                ("host.name", "h1"),
                ("service.name", "api"),
            ][..],
        ),
        (
            "a duplicate service.name -- one has to win, and the same one",
            &[("service.name", "first"), ("service.name", "second")][..],
        ),
        (
            "`=` in a value, the character that separates a key from its value",
            &[("service.name", "api"), ("url", "http://x/?a=b")][..],
        ),
        (
            "U+0001 in a value, the character that separates one pair from the next",
            &[("service.name", "api"), ("note", "a\u{1}b")][..],
        ),
        ("U+0001 in a key", &[("a\u{1}b", "v")][..]),
        (
            "U+0001 in the service name itself",
            &[("service.name", "a\u{1}b")][..],
        ),
        (
            "a declared but empty service.name",
            &[("service.name", ""), ("host.name", "h1")][..],
        ),
    ] {
        let pb: Vec<KeyValue> = attrs.iter().map(|(k, v)| kv(k, v)).collect();
        let js: Vec<J> = attrs
            .iter()
            .map(|(k, v)| serde_json::json!({"key": k, "value": {"stringValue": v}}))
            .collect();
        let (blob, service) = resource_blob(&pb);
        assert_eq!(
            (blob.clone(), service.clone()),
            json_resource_blob(&js),
            "the two doors disagree on: {case}"
        );
        // The returned service name must match what reading the blob back
        // gives, since `intern_resource` stores them in different places.
        assert_eq!(
            logpress_codec::resource::service(&blob),
            service,
            "the stored name and the blob disagree on: {case}"
        );
    }
}

#[test]
fn resource_blob_is_stable_under_attribute_reordering() {
    let a = one(
        vec![
            kv("service.name", "api"),
            kv("host.name", "h1"),
            kv("k8s.pod", "p"),
        ],
        rec("x"),
    );
    let b = one(
        vec![
            kv("k8s.pod", "p"),
            kv("service.name", "api"),
            kv("host.name", "h1"),
        ],
        rec("x"),
    );
    assert_eq!(
        a.groups[0].resource, b.groups[0].resource,
        "intern_resource dedups on the blob, so reordering would mint a new entry per request"
    );
    let blob = String::from_utf8(a.groups[0].resource.clone()).unwrap();
    assert_eq!(blob, "service.name=api\u{1}host.name=h1\u{1}k8s.pod=p");

    // The same resource over JSON, in a third attribute order, must decode
    // to the same bytes.
    let body = br#"{"resourceLogs":[{"resource":{"attributes":[
            {"key":"host.name","value":{"stringValue":"h1"}},
            {"key":"k8s.pod","value":{"stringValue":"p"}},
            {"key":"service.name","value":{"stringValue":"api"}}]},
            "scopeLogs":[{"logRecords":[
              {"timeUnixNano":"1","severityNumber":9,"body":{"stringValue":"x"}}]}]}]}"#;
    assert_eq!(
        decode_json(body).unwrap().groups[0].resource,
        a.groups[0].resource
    );

    // A producer that omits `service.name` takes the same bucket on both
    // transports.
    let no_service = br#"{"resourceLogs":[{"resource":{"attributes":[]},
            "scopeLogs":[{"logRecords":[
              {"timeUnixNano":"1","severityNumber":9,"body":{"stringValue":"x"}}]}]}]}"#;
    assert_eq!(
        decode_json(no_service).unwrap().groups[0].resource,
        one(vec![], rec("x")).groups[0].resource
    );
}

#[test]
fn scope_is_carried_in_the_same_encoding() {
    assert_eq!(scope_blob(None), Vec::<u8>::new());
    assert_eq!(
        scope_blob(Some(("a.b", ""))),
        b"otel.scope.name=a.b".to_vec()
    );
    assert_eq!(
        scope_blob(Some(("a.b", "1.2"))),
        "otel.scope.name=a.b\u{1}otel.scope.version=1.2"
            .as_bytes()
            .to_vec()
    );
}

#[test]
fn severity_text_is_dropped_only_when_the_number_derives_it() {
    let mut r = rec("x");
    r.severity_text = "INFO".into(); // severity_number 9 derives INFO
    assert_eq!(
        svc(r).groups[0].events[0].event.severity_text,
        "",
        "derivable text is 5.5% of stored bytes and must not be stored"
    );

    let mut r = rec("x");
    r.severity_text = "Information".into(); // a vendor's own spelling
    assert_eq!(
        svc(r).groups[0].events[0].event.severity_text,
        "Information",
        "a text the number cannot derive must survive, or ingest is lossy"
    );
}

#[test]
fn a_zero_timestamp_falls_back_rather_than_landing_on_the_epoch() {
    let mut r = rec("x");
    r.time_unix_nano = 0;
    assert_eq!(svc(r).groups[0].events[0].event.time_unix_nano, T);

    let mut r = rec("x");
    r.observed_time_unix_nano = 0;
    assert_eq!(svc(r).groups[0].events[0].event.observed_time_unix_nano, T);
}

#[test]
fn unset_and_all_zero_ids_are_both_none() {
    let mut r = rec("x");
    r.trace_id = vec![0u8; 16];
    let e = svc(r);
    assert_eq!(e.groups[0].events[0].event.trace_id, None);
    assert_eq!(e.groups[0].events[0].event.span_id, None);

    let mut r = rec("x");
    r.trace_id = (0..16).collect();
    r.span_id = (0..8).collect();
    let e = svc(r);
    assert_eq!(
        e.groups[0].events[0].event.trace_id,
        Some([0u8, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15])
    );
    assert_eq!(
        e.groups[0].events[0].event.span_id,
        Some([0u8, 1, 2, 3, 4, 5, 6, 7])
    );

    // A wrong-length id is not silently padded into a valid-looking one.
    let mut r = rec("x");
    r.trace_id = vec![1, 2, 3];
    assert_eq!(svc(r).groups[0].events[0].event.trace_id, None);
}

#[test]
fn non_string_bodies_and_container_attributes_become_other() {
    let mut r = rec("x");
    r.body = Some(AnyValue {
        value: Some(any_value::Value::KvlistValue(KeyValueList {
            values: vec![kv("k", "v")],
        })),
    });
    r.attributes = vec![
        anykv(
            "arr",
            any_value::Value::ArrayValue(ArrayValue {
                values: vec![AnyValue {
                    value: Some(any_value::Value::IntValue(7)),
                }],
            }),
        ),
        anykv("n", any_value::Value::IntValue(-3)),
    ];
    let e = svc(r);
    let ev = &e.groups[0].events[0].event;

    let Body::Other(bytes) = &ev.body else {
        panic!("kvlist body must be Other, got {:?}", ev.body)
    };
    let back = AnyValue::decode(&bytes[..]).expect("Other must hold a decodable AnyValue");
    assert!(matches!(back.value, Some(any_value::Value::KvlistValue(_))));

    assert_eq!(ev.attributes[1], ("n".to_string(), AttrValue::Int(-3)));
    let (k, AttrValue::Other(bytes)) = &ev.attributes[0] else {
        panic!("array attribute must be Other, got {:?}", ev.attributes[0])
    };
    assert_eq!(k, "arr");
    let back = AnyValue::decode(&bytes[..]).expect("Other must hold a decodable AnyValue");
    assert!(matches!(back.value, Some(any_value::Value::ArrayValue(_))));
}

#[test]
fn every_modelled_attribute_kind_survives() {
    let mut r = rec("x");
    r.attributes = vec![
        anykv("s", any_value::Value::StringValue("v".into())),
        anykv("i", any_value::Value::IntValue(i64::MIN)),
        anykv("d", any_value::Value::DoubleValue(1.5)),
        anykv("b", any_value::Value::BoolValue(true)),
        anykv("y", any_value::Value::BytesValue(vec![0xde, 0xad])),
    ];
    let e = svc(r);
    let a = &e.groups[0].events[0].event.attributes;
    assert_eq!(a[0].1, AttrValue::Str("v".into()));
    assert_eq!(a[1].1, AttrValue::Int(i64::MIN));
    assert_eq!(a[2].1, AttrValue::Double(1.5));
    assert_eq!(a[3].1, AttrValue::Bool(true));
    assert_eq!(a[4].1, AttrValue::Bytes(vec![0xde, 0xad]));
}

#[test]
fn a_separator_inside_a_value_cannot_forge_an_attribute() {
    let e = one(
        vec![
            kv("service.name", "api"),
            kv("weird", "a\u{1}host.name=evil"),
        ],
        rec("x"),
    );
    let blob = String::from_utf8(e.groups[0].resource.clone()).unwrap();
    assert_eq!(blob, "service.name=api\u{1}weird=a host.name=evil");
    assert!(
        !blob.contains("\u{1}host.name="),
        "a value must not become an attribute"
    );
}

#[test]
fn a_missing_service_name_does_not_merge_into_another_service() {
    let e = one(vec![kv("host.name", "h1")], rec("x"));
    assert_eq!(e.groups[0].service, "unknown");
    let blob = String::from_utf8(e.groups[0].resource.clone()).unwrap();
    assert!(blob.starts_with("service.name=unknown\u{1}"), "{blob}");
}

#[test]
fn a_body_that_is_not_a_valid_request_is_an_error_not_a_panic() {
    assert!(decode(b"\xff\xff\xff\xff not protobuf").is_err());
    assert!(decode(&vec![0u8; MAX_BODY + 1]).is_err());
    // An empty body is a valid, empty request; the Collector sends these.
    assert!(decode(b"").expect("empty is valid").is_empty());
}

/// Reads the refused request's type name off `T`, which flows into
/// `Writer::recover`'s replay warning.
#[test]
fn the_shared_decoder_names_the_request_type_it_refused() {
    let junk = b"\xff\xff\xff\xff not protobuf";
    for (err, want) in [
        (decode(junk).unwrap_err(), "ExportLogsServiceRequest"),
        (
            spans::decode(junk).unwrap_err(),
            "ExportTraceServiceRequest",
        ),
        (
            metrics::decode(junk).unwrap_err(),
            "ExportMetricsServiceRequest",
        ),
    ] {
        let msg = format!("{err:#}");
        assert!(msg.starts_with(&format!("not a valid {want}:")), "{msg}");
    }
}

fn with_template(body: &str, tmpl: &str, args: Vec<KeyValue>) -> Option<Templated> {
    let mut r = rec(body);
    r.attributes = args;
    r.attributes.push(kv(ORIGINAL_FORMAT, tmpl));
    svc(r).groups[0].events[0].template.clone()
}

/// OTel .NET with `IncludeFormattedMessage` true: both the rendered message
/// and the template are on the wire.
#[test]
fn a_rendered_body_takes_the_fast_path_when_it_verifies() {
    let t = with_template(
        "User 42 logged in from 10.0.0.1",
        "User {UserId} logged in from {Ip}",
        vec![kv("UserId", "42"), kv("Ip", "10.0.0.1")],
    )
    .expect("a verifying template must take the fast path");
    assert_eq!(t.vars, vec!["42".to_string(), "10.0.0.1".to_string()]);
    assert_eq!(
        t.body_bytes,
        "User 42 logged in from 10.0.0.1".len(),
        "the length of the line the block will store"
    );
    assert_eq!(
        t.codec_text
            .matches(logpress_codec::mask::MASK_MARKER)
            .count(),
        2
    );
}

/// OTel .NET's default: `IncludeFormattedMessage` is false, so the body is
/// the template and the rendered string was never transmitted.
#[test]
fn an_unrendered_body_is_the_template_and_still_takes_the_fast_path() {
    let t = with_template(
        "User {UserId} logged in",
        "User {UserId} logged in",
        vec![kv("UserId", "42")],
    )
    .expect("a body that is the template must take the fast path");
    assert_eq!(t.vars, vec!["42".to_string()]);
}

/// If re-rendering does not reproduce the body, mining it as plain text is
/// the safe fallback.
#[test]
fn a_template_that_does_not_reproduce_the_body_is_refused() {
    assert_eq!(
        with_template(
            "User 42 logged in from 10.0.0.1",
            "User {UserId} logged in from {Ip}",
            // Ip disagrees with the body.
            vec![kv("UserId", "42"), kv("Ip", "192.168.0.9")],
        ),
        None
    );
}

/// A real log line with braces, next to an attribute of the same name,
/// must not be reinterpreted as a template; doing so would decode back as
/// `config 30 invalid` without complaint.
#[test]
fn a_body_with_braces_is_not_a_template_without_the_producer_saying_so() {
    let mut r = rec("config {timeout} invalid");
    r.attributes = vec![kv("timeout", "30")];
    assert_eq!(
        svc(r).groups[0].events[0].template,
        None,
        "only {{OriginalFormat}} may declare a template"
    );
}

#[test]
fn a_hole_with_no_matching_attribute_falls_back() {
    assert_eq!(
        with_template(
            "User 42 in",
            "User {UserId} in {Region}",
            vec![kv("UserId", "42")]
        ),
        None
    );
}

/// Serilog's `{@User}` and .NET's `{Count:N0}` keep their decoration, so
/// they won't match a plain attribute name and fall back to mining.
#[test]
fn a_decorated_hole_falls_back_rather_than_guessing() {
    assert_eq!(
        with_template("x", "{@User} did", vec![kv("User", "u")]),
        None
    );
    assert_eq!(
        with_template("x", "{Count:N0} items", vec![kv("Count", "5")]),
        None
    );
}

#[test]
fn a_constant_template_is_left_to_the_ordinary_path() {
    // No holes: interning a template buys nothing that `push` does not.
    assert_eq!(
        with_template("service started", "service started", vec![]),
        None
    );
}

#[test]
fn non_string_arguments_render_the_way_the_body_shows_them() {
    let t = with_template(
        "took 15 ms, ok=true",
        "took {Ms} ms, ok={Ok}",
        vec![
            anykv("Ms", any_value::Value::IntValue(15)),
            anykv("Ok", any_value::Value::BoolValue(true)),
        ],
    )
    .expect("int and bool arguments must verify");
    assert_eq!(t.vars, vec!["15".to_string(), "true".to_string()]);
}

/// The arguments stay in `attributes` as well as becoming template vars,
/// since the template column stores `<*>` markers instead of the
/// argument names.
#[test]
fn the_fast_path_does_not_remove_the_attributes_it_read() {
    let mut r = rec("User 42 in");
    r.attributes = vec![kv("UserId", "42"), kv(ORIGINAL_FORMAT, "User {UserId} in")];
    let e = svc(r);
    assert!(e.groups[0].events[0].template.is_some());
    let attrs = &e.groups[0].events[0].event.attributes;
    assert!(attrs.iter().any(|(k, _)| k == "UserId"), "{attrs:?}");
    assert!(attrs.iter().any(|(k, _)| k == ORIGINAL_FORMAT), "{attrs:?}");
}

#[test]
fn a_record_with_no_original_format_has_no_template() {
    assert_eq!(svc(rec("plain line")).groups[0].events[0].template, None);
}

/// A byte-for-byte capture of a real OTel JavaScript SDK export, not
/// written by hand.
// Shared with `tests/otlp.rs`, which posts the same file at a running
// receiver.
const OTEL_JS: &str = include_str!("../../agent/tests/fixtures/otel-js-logs.json");

#[test]
fn the_real_otel_javascript_sdk_payload_decodes() {
    let e = decode_json(OTEL_JS.as_bytes()).expect("the JS SDK's own bytes must decode");
    assert_eq!(e.groups.len(), 1);
    let g = &e.groups[0];
    assert_eq!(g.service, "checkout");
    assert_eq!(
        String::from_utf8(g.resource.clone()).unwrap(),
        "service.name=checkout\u{1}host.name=node-a"
    );
    assert_eq!(
        String::from_utf8(g.scope.clone()).unwrap(),
        "otel.scope.name=my.app\u{1}otel.scope.version=2.1.0"
    );

    assert_eq!(g.events.len(), 1);
    let ev = &g.events[0].event;
    assert_eq!(
        ev.body,
        Body::Text("user 4172 logged in from 10.0.0.9".into())
    );
    assert_eq!(ev.severity_number, 9);
    // "INFO" is what severity 9 derives, so it must not be stored.
    assert_eq!(ev.severity_text, "");
    // The JS SDK sends nanosecond timestamps as decimal strings; a derive
    // expecting u64 would drop them to zero.
    assert_eq!(ev.time_unix_nano, 1_787_167_759_005_000_000);
    assert_eq!(ev.observed_time_unix_nano, 1_787_167_759_005_000_000);
    assert_eq!(ev.resource, UNSET);

    let a: std::collections::HashMap<_, _> =
        ev.attributes.iter().map(|(k, v)| (k.as_str(), v)).collect();
    assert_eq!(a["app.user_id"], &AttrValue::Int(4172));
    assert_eq!(a["http.route"], &AttrValue::Str("/login".into()));
    assert_eq!(a["app.ok"], &AttrValue::Bool(true));
    assert_eq!(a["app.latency"], &AttrValue::Double(12.5));
    let AttrValue::Other(bytes) = a["app.tags"] else {
        panic!("an array attribute must be Other, got {:?}", a["app.tags"])
    };
    let back = AnyValue::decode(&bytes[..]).expect("Other must hold a decodable AnyValue");
    assert!(matches!(back.value, Some(any_value::Value::ArrayValue(_))));
}

/// A divergence here means a fleet running both exporters gets two copies
/// of one resource and one template.
#[test]
fn json_and_protobuf_produce_the_same_thing() {
    let json = decode_json(OTEL_JS.as_bytes()).unwrap();

    // The same record, built as protobuf.
    let mut r = LogRecord {
        time_unix_nano: 1_787_167_759_005_000_000,
        observed_time_unix_nano: 1_787_167_759_005_000_000,
        severity_number: 9,
        severity_text: "INFO".into(),
        body: s("user 4172 logged in from 10.0.0.9"),
        ..Default::default()
    };
    r.attributes = vec![
        anykv("app.user_id", any_value::Value::IntValue(4172)),
        kv("http.route", "/login"),
        anykv("app.ok", any_value::Value::BoolValue(true)),
        anykv("app.latency", any_value::Value::DoubleValue(12.5)),
        anykv(
            "app.tags",
            any_value::Value::ArrayValue(ArrayValue {
                values: vec![
                    AnyValue {
                        value: Some(any_value::Value::StringValue("a".into())),
                    },
                    AnyValue {
                        value: Some(any_value::Value::StringValue("b".into())),
                    },
                ],
            }),
        ),
    ];
    let pb = from_request(req(vec![ResourceLogs {
        resource: Some(Resource {
            attributes: vec![kv("service.name", "checkout"), kv("host.name", "node-a")],
            ..Default::default()
        }),
        scope_logs: vec![ScopeLogs {
            scope: Some(InstrumentationScope {
                name: "my.app".into(),
                version: "2.1.0".into(),
                ..Default::default()
            }),
            log_records: vec![r],
            ..Default::default()
        }],
        ..Default::default()
    }]));

    assert_eq!(json.groups[0].resource, pb.groups[0].resource);
    assert_eq!(json.groups[0].scope, pb.groups[0].scope);
    assert_eq!(json.groups[0].service, pb.groups[0].service);
    assert_eq!(json.groups[0].events[0], pb.groups[0].events[0]);
}

/// The severity-text and timestamp rules `event_from` and `json_record`
/// share, checked on the JSON door.
#[test]
fn the_json_door_reads_a_record_the_same_way_the_protobuf_door_does() {
    let rec = |extra: &str| {
        let body = format!(
            r#"{{"resourceLogs":[{{"scopeLogs":[{{"logRecords":[
                    {{"severityNumber":9,"body":{{"stringValue":"x"}},{extra}}}]}}]}}]}}"#
        );
        decode_json(body.as_bytes()).unwrap().groups[0].events[0]
            .event
            .clone()
    };

    // Severity 9 derives INFO, so the text says nothing the number did not.
    let ev = rec(r#""timeUnixNano":"1","severityText":"INFO""#);
    assert_eq!(ev.severity_text, "");
    // A vendor's own spelling is not derivable and must survive.
    let ev = rec(r#""timeUnixNano":"1","severityText":"Information""#);
    assert_eq!(ev.severity_text, "Information");

    // Either timestamp absent falls back to the other instead of to zero,
    // which would sort the record to the epoch.
    let ev = rec(r#""observedTimeUnixNano":"7""#);
    assert_eq!((ev.time_unix_nano, ev.observed_time_unix_nano), (7, 7));
    let ev = rec(r#""timeUnixNano":"7""#);
    assert_eq!((ev.time_unix_nano, ev.observed_time_unix_nano), (7, 7));
}

#[test]
fn a_64_bit_field_is_accepted_as_a_number_as_well_as_a_string() {
    let body = br#"{"resourceLogs":[{"resource":{"attributes":[
            {"key":"service.name","value":{"stringValue":"n"}}]},
            "scopeLogs":[{"logRecords":[
              {"timeUnixNano":1700000000000000000,"severityNumber":9,
               "body":{"stringValue":"x"}}]}]}]}"#;
    let e = decode_json(body).unwrap();
    assert_eq!(
        e.groups[0].events[0].event.time_unix_nano,
        1_700_000_000_000_000_000
    );
}

/// The one place OTLP/JSON departs from proto3's JSON mapping: ids are
/// hex, not base64, unlike every other bytes field.
#[test]
fn ids_are_hex_in_json_not_base64() {
    let body = br#"{"resourceLogs":[{"scopeLogs":[{"logRecords":[
            {"timeUnixNano":"1","severityNumber":9,"body":{"stringValue":"x"},
             "traceId":"5b8efff798038103d269b633813fc60c",
             "spanId":"eee19b7ec3c1b174"}]}]}]}"#;
    let ev = &decode_json(body).unwrap().groups[0].events[0].event;
    assert_eq!(ev.trace_id.unwrap()[0], 0x5b);
    assert_eq!(ev.trace_id.unwrap()[15], 0x0c);
    assert_eq!(ev.span_id.unwrap()[0], 0xee);

    // A wrong length is absent, not padded into something valid-looking.
    let body = br#"{"resourceLogs":[{"scopeLogs":[{"logRecords":[
            {"timeUnixNano":"1","severityNumber":9,"body":{"stringValue":"x"},
             "traceId":"5b8e"}]}]}]}"#;
    assert_eq!(
        decode_json(body).unwrap().groups[0].events[0]
            .event
            .trace_id,
        None
    );
}

#[test]
fn json_bytes_values_are_base64() {
    let body = br#"{"resourceLogs":[{"scopeLogs":[{"logRecords":[
            {"timeUnixNano":"1","severityNumber":9,"body":{"stringValue":"x"},
             "attributes":[{"key":"b","value":{"bytesValue":"3q2+7w=="}}]}]}]}]}"#;
    let ev = &decode_json(body).unwrap().groups[0].events[0].event;
    assert_eq!(
        ev.attributes[0].1,
        AttrValue::Bytes(vec![0xde, 0xad, 0xbe, 0xef])
    );
}

/// Proto3's JSON mapping permits an enum as its name; OTLP's own examples
/// use one. Read as a number this lands on zero (`UNSPECIFIED`).
#[test]
fn a_severity_number_is_accepted_as_a_name_as_well_as_a_number() {
    let body = br#"{"resourceLogs":[{"scopeLogs":[{"logRecords":[
            {"timeUnixNano":"1","severityNumber":"SEVERITY_NUMBER_ERROR",
             "body":{"stringValue":"x"}}]}]}]}"#;
    assert_eq!(
        decode_json(body).unwrap().groups[0].events[0]
            .event
            .severity_number,
        17
    );

    // A name from a newer OTLP than this build knows is the zero value,
    // which is the same answer as the field being absent.
    let body = br#"{"resourceLogs":[{"scopeLogs":[{"logRecords":[
            {"timeUnixNano":"1","severityNumber":"SEVERITY_NUMBER_COSMIC",
             "body":{"stringValue":"x"}}]}]}]}"#;
    assert_eq!(
        decode_json(body).unwrap().groups[0].events[0]
            .event
            .severity_number,
        0
    );
}

#[test]
fn snake_case_field_names_are_accepted_too() {
    let body = br#"{"resource_logs":[{"resource":{"attributes":[
            {"key":"service.name","value":{"string_value":"n"}}]},
            "scope_logs":[{"log_records":[
              {"time_unix_nano":"1700000000000000000","severity_number":9,
               "body":{"string_value":"x"}}]}]}]}"#;
    let e = decode_json(body).unwrap();
    assert_eq!(e.groups[0].service, "n");
    assert_eq!(e.groups[0].events[0].event.body, Body::Text("x".into()));
}

#[test]
fn malformed_json_is_an_error_not_a_panic() {
    assert!(decode_json(b"{not json").is_err());
    assert!(decode_json(b"[]")
        .expect("an array is valid json")
        .is_empty());
    assert!(decode_json(b"{}")
        .expect("an empty object is a valid empty export")
        .is_empty());
}

#[test]
fn a_round_trip_through_the_wire_matches_the_direct_decode() {
    let r = req(vec![rl(
        vec![kv("service.name", "api")],
        vec![rec("hello")],
    )]);
    let bytes = r.encode_to_vec();
    assert_eq!(decode(&bytes).unwrap(), from_request(r));
    assert_eq!(decode(&bytes).unwrap().records(), 1);
}
