//! The metrics receiver's own tests.

// Fixtures use `..Default::default()`: the proto keeps growing fields, and
// naming every one breaks on an unrelated dependency bump.
use super::*;
use opentelemetry_proto::tonic::common::v1::InstrumentationScope;

const T: u64 = 1_700_000_000_000_000_000;
const S: u64 = 1_000_000_000;
const TRACE: [u8; 16] = [
    0x5b, 0x8e, 0xff, 0xf7, 0x98, 0x03, 0x81, 0x03, 0xd2, 0x69, 0xb6, 0x33, 0x81, 0x3f, 0xc6, 0x0c,
];
const SPAN: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];

fn kv(k: &str, v: &str) -> KeyValue {
    KeyValue {
        key: k.into(),
        value: Some(AnyValue {
            value: Some(any_value::Value::StringValue(v.into())),
        }),
        ..Default::default()
    }
}

fn request(metrics: Vec<metrics_proto::Metric>) -> ExportMetricsServiceRequest {
    ExportMetricsServiceRequest {
        resource_metrics: vec![metrics_proto::ResourceMetrics {
            resource: Some(Resource {
                attributes: vec![kv("service.name", "checkout")],
                ..Default::default()
            }),
            scope_metrics: vec![metrics_proto::ScopeMetrics {
                scope: Some(InstrumentationScope {
                    name: "test".into(),
                    ..Default::default()
                }),
                metrics,
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
}

fn point(labels: &[(&str, &str)], at: u64, value: f64) -> metrics_proto::NumberDataPoint {
    metrics_proto::NumberDataPoint {
        attributes: labels.iter().map(|(k, v)| kv(k, v)).collect(),
        start_time_unix_nano: T,
        time_unix_nano: at,
        value: Some(metrics_proto::number_data_point::Value::AsDouble(value)),
        ..Default::default()
    }
}

fn int_point(at: u64, value: i64) -> metrics_proto::NumberDataPoint {
    metrics_proto::NumberDataPoint {
        start_time_unix_nano: T,
        time_unix_nano: at,
        value: Some(metrics_proto::number_data_point::Value::AsInt(value)),
        ..Default::default()
    }
}

fn counter(name: &str, points: Vec<metrics_proto::NumberDataPoint>) -> metrics_proto::Metric {
    metrics_proto::Metric {
        name: name.into(),
        unit: "1".into(),
        description: "how many".into(),
        data: Some(metrics_proto::metric::Data::Sum(metrics_proto::Sum {
            data_points: points,
            aggregation_temporality: 2,
            is_monotonic: true,
        })),
        ..Default::default()
    }
}

fn rows(e: &Export) -> &[Record] {
    &e.groups[0].events
}

fn body_of(r: &Record) -> &str {
    match &r.event.body {
        Body::Text(t) => t,
        Body::Other(_) => panic!("a metric row's body is always text"),
    }
}

/// Asserted over all five instruments at once, so a field added to one
/// cannot be forgotten in the export path only.
#[test]
fn every_instrument_round_trips() {
    let req = request(vec![
        metrics_proto::Metric {
            name: "queue.depth".into(),
            unit: "{item}".into(),
            data: Some(metrics_proto::metric::Data::Gauge(metrics_proto::Gauge {
                data_points: vec![point(&[("queue", "in")], T, 12.5)],
            })),
            ..Default::default()
        },
        counter("http.requests", vec![int_point(T, 900)]),
        metrics_proto::Metric {
            name: "http.duration".into(),
            unit: "s".into(),
            data: Some(metrics_proto::metric::Data::Histogram(
                metrics_proto::Histogram {
                    data_points: vec![metrics_proto::HistogramDataPoint {
                        attributes: vec![kv("route", "/pay")],
                        start_time_unix_nano: T,
                        time_unix_nano: T + S,
                        count: 7,
                        sum: Some(1.25),
                        bucket_counts: vec![1, 2, 4],
                        explicit_bounds: vec![0.005, 0.01],
                        min: Some(0.001),
                        max: Some(0.9),
                        flags: 1,
                        exemplars: vec![metrics_proto::Exemplar {
                            filtered_attributes: vec![kv("pod", "a")],
                            time_unix_nano: T,
                            span_id: SPAN.to_vec(),
                            trace_id: TRACE.to_vec(),
                            value: Some(metrics_proto::exemplar::Value::AsDouble(0.4)),
                        }],
                    }],
                    aggregation_temporality: 2,
                },
            )),
            ..Default::default()
        },
        metrics_proto::Metric {
            name: "http.size".into(),
            data: Some(metrics_proto::metric::Data::ExponentialHistogram(
                metrics_proto::ExponentialHistogram {
                    data_points: vec![metrics_proto::ExponentialHistogramDataPoint {
                        start_time_unix_nano: T,
                        time_unix_nano: T + S,
                        count: 9,
                        sum: Some(4096.0),
                        scale: -2,
                        zero_count: 3,
                        zero_threshold: 1e-9,
                        positive: Some(metrics_proto::exponential_histogram_data_point::Buckets {
                            offset: -5,
                            bucket_counts: vec![1, 0, 2],
                        }),
                        negative: Some(metrics_proto::exponential_histogram_data_point::Buckets {
                            offset: 0,
                            bucket_counts: vec![],
                        }),
                        min: Some(1.0),
                        max: Some(8192.0),
                        ..Default::default()
                    }],
                    aggregation_temporality: 1,
                },
            )),
            ..Default::default()
        },
        metrics_proto::Metric {
            name: "gc.pause".into(),
            metadata: vec![kv("prometheus.type", "summary")],
            data: Some(metrics_proto::metric::Data::Summary(
                metrics_proto::Summary {
                    data_points: vec![metrics_proto::SummaryDataPoint {
                        start_time_unix_nano: T,
                        time_unix_nano: T + S,
                        count: 17,
                        sum: 0.000_711_879,
                        quantile_values: vec![
                            metrics_proto::summary_data_point::ValueAtQuantile {
                                quantile: 0.5,
                                value: 3.3917e-05,
                            },
                            metrics_proto::summary_data_point::ValueAtQuantile {
                                quantile: 1.0,
                                value: 8.3459e-05,
                            },
                        ],
                        ..Default::default()
                    }],
                },
            )),
            ..Default::default()
        },
    ]);

    let export = from_request(req.clone());
    assert_eq!(export.records(), 5, "one row per data point");
    let back = to_metrics_request(&export);
    assert_eq!(
        from_request(back.clone()),
        export,
        "the export path must be the inverse of the decode"
    );

    // And the OTLP itself, field by field, so "it round trips" is not just
    // "our own decode agrees with our own encode".
    let sent = &req.resource_metrics[0].scope_metrics[0].metrics;
    let got = &back.resource_metrics[0].scope_metrics[0].metrics;
    assert_eq!(sent.len(), got.len());
    for (a, b) in sent.iter().zip(got) {
        assert_eq!(a, b, "{} did not survive", a.name);
    }
}

/// This is what puts one metric's numbers in a column of their own.
#[test]
fn the_metric_name_is_the_template_and_the_value_is_its_variable() {
    let e = from_request(request(vec![counter(
        "http.requests",
        vec![int_point(T, 900)],
    )]));
    let r = &rows(&e)[0];
    assert_eq!(body_of(r), "http.requests 900");
    let t = r.template.as_ref().expect("a metric row must be templated");
    assert_eq!(t.codec_text, "http.requests <*>");
    assert_eq!(t.vars, vec!["900".to_string()]);
}

/// The write-ahead log replays a metric export as the logs export
/// `to_logs_request` made of it, so the template must be re-derivable
/// from the stored row alone.
#[test]
fn a_replayed_row_recovers_the_same_template() {
    let e = from_request(request(vec![counter(
        "http.requests",
        vec![int_point(T, 900)],
    )]));
    let replayed = super::super::decode(&{
        use prost::Message;
        super::super::to_logs_request(&e).encode_to_vec()
    })
    .expect("the write-ahead log body must decode");
    assert_eq!(
        replayed.groups[0].events[0].template,
        e.groups[0].events[0].template
    );
}

/// Points of one series must land together, or the delta encoder's
/// neighbours are a different series. The request here is time-major, the
/// order a batching exporter produces.
#[test]
fn points_of_one_series_are_emitted_together() {
    let e = from_request(request(vec![counter(
        "http.requests",
        vec![
            point(&[("code", "200")], T, 1.0),
            point(&[("code", "500")], T, 9.0),
            point(&[("code", "200")], T + S, 2.0),
            point(&[("code", "500")], T + S, 10.0),
            point(&[("code", "200")], T + 2 * S, 3.0),
            point(&[("code", "500")], T + 2 * S, 11.0),
        ],
    )]));
    let bodies: Vec<&str> = rows(&e).iter().map(body_of).collect();
    assert_eq!(
        bodies,
        vec![
            "http.requests 1",
            "http.requests 2",
            "http.requests 3",
            "http.requests 9",
            "http.requests 10",
            "http.requests 11",
        ],
        "series-major, and in arrival order within each series"
    );
}

/// Bit-exact: NaN payloads, signed zeros and subnormals all survive.
#[test]
fn every_f64_survives_the_text_form() {
    let staleness = f64::from_bits(0x7ff0_0000_0000_0002);
    for v in [
        0.0,
        -0.0,
        1.0,
        -1.5,
        0.1,
        7.292e-06,
        f64::MIN_POSITIVE,
        f64::from_bits(1),
        f64::MAX,
        f64::MIN,
        1e300,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
        staleness,
    ] {
        let text = double_text(v);
        let back = parse_double(&text);
        assert_eq!(
            back.to_bits(),
            v.to_bits(),
            "{v} came back as {back} through {text:?}"
        );
        assert!(
            text.len() <= PLAIN_DECIMAL_MAX + 2,
            "{text:?} is {} characters",
            text.len()
        );
    }
}

/// An integer point and an integral double are different messages on the
/// wire; what keeps them apart is a reserved field, never the spelling of
/// the number. Spelling an integral double as `41231.0` would put the
/// whole column on the decimal encoding, which has no delta form.
#[test]
fn an_int_point_and_an_integral_double_point_stay_apart() {
    let ints = from_request(request(vec![counter("c", vec![int_point(T, 41231)])]));
    let doubles = from_request(request(vec![counter("c", vec![point(&[], T, 41231.0)])]));
    assert_eq!(body_of(&rows(&ints)[0]), "c 41231");
    assert_eq!(
        body_of(&rows(&doubles)[0]),
        "c 41231",
        "an integral double must reach the column as an integer"
    );
    let marked = |e: &Export| {
        rows(e)[0]
            .event
            .attributes
            .iter()
            .any(|(k, _)| k == K_DOUBLE)
    };
    assert!(!marked(&ints));
    assert!(marked(&doubles));

    for e in [&ints, &doubles] {
        assert_eq!(
            from_request(to_metrics_request(e)),
            *e,
            "the value field has to survive the export"
        );
    }
    let out = &to_metrics_request(&doubles).resource_metrics[0].scope_metrics[0].metrics[0];
    assert!(
        format!("{out:?}").contains("AsDouble"),
        "the double point came back as an integer: {out:?}"
    );
}

/// The OTLP/JSON quirks the logs and traces readers already handle, plus
/// the one metrics adds: proto3 spells a non-finite double as a string.
#[test]
fn json_matches_protobuf_including_its_quirks() {
    let json = br#"{
          "resourceMetrics": [{
            "resource": {"attributes": [{"key": "service.name",
                                         "value": {"stringValue": "checkout"}}]},
            "scopeMetrics": [{
              "scope": {"name": "test"},
              "metrics": [{
                "name": "http.requests",
                "unit": "1",
                "description": "how many",
                "sum": {
                  "aggregationTemporality": "AGGREGATION_TEMPORALITY_CUMULATIVE",
                  "isMonotonic": true,
                  "dataPoints": [{
                    "startTimeUnixNano": "1700000000000000000",
                    "timeUnixNano": 1700000000000000000,
                    "asInt": "900"
                  }]
                }
              }]
            }]
          }]
        }"#;
    let from_json = decode_json(json).expect("valid OTLP/JSON");
    let from_proto = from_request(request(vec![counter(
        "http.requests",
        vec![int_point(T, 900)],
    )]));
    assert_eq!(
        from_json, from_proto,
        "the two transports must store the same point the same way"
    );
}

#[test]
fn json_reads_the_three_double_spellings_a_number_cannot_hold() {
    let json = br#"{"resourceMetrics":[{"scopeMetrics":[{"metrics":[
          {"name":"g","gauge":{"dataPoints":[
            {"timeUnixNano":"1","asDouble":"NaN"},
            {"timeUnixNano":"2","asDouble":"Infinity"},
            {"timeUnixNano":"3","asDouble":"-Infinity"}]}}]}]}]}"#;
    let e = decode_json(json).unwrap();
    let bodies: Vec<&str> = rows(&e).iter().map(body_of).collect();
    assert_eq!(bodies, vec!["g NaN", "g inf", "g -inf"]);
}

/// An exemplar's trace id is lifted into the record's own trace field, so
/// it sits beside the log lines and spans of the same request.
#[test]
fn an_exemplar_puts_the_metric_point_on_the_trace_pivot() {
    let e = from_request(request(vec![metrics_proto::Metric {
        name: "http.duration".into(),
        data: Some(metrics_proto::metric::Data::Gauge(metrics_proto::Gauge {
            data_points: vec![metrics_proto::NumberDataPoint {
                time_unix_nano: T,
                value: Some(metrics_proto::number_data_point::Value::AsDouble(0.4)),
                exemplars: vec![metrics_proto::Exemplar {
                    time_unix_nano: T,
                    span_id: SPAN.to_vec(),
                    trace_id: TRACE.to_vec(),
                    value: Some(metrics_proto::exemplar::Value::AsDouble(0.4)),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        })),
        ..Default::default()
    }]));
    let ev = &rows(&e)[0].event;
    assert_eq!(ev.trace_id, Some(TRACE));
    assert_eq!(ev.span_id, Some(SPAN));
}

/// A metric point has one observation, not two. The start time is a
/// separate field so the block's `obs - ts` column stays a run of zeros.
#[test]
fn the_start_time_is_a_field_and_not_a_second_observation() {
    let e = from_request(request(vec![counter(
        "http.requests",
        vec![int_point(T + S, 5)],
    )]));
    let ev = &rows(&e)[0].event;
    assert_eq!(ev.time_unix_nano, T + S);
    assert_eq!(ev.observed_time_unix_nano, T + S);
    assert_eq!(
        ev.attributes
            .iter()
            .find(|(k, _)| k == K_START)
            .map(|(_, v)| v),
        Some(&AttrValue::Str(T.to_string()))
    );
}

/// Every row this module writes is marked, so nothing has to parse a body
/// to tell a metric point from a log line. A log line is not marked, so
/// template derivation cannot reach one by accident.
#[test]
fn a_metric_row_is_marked_and_a_log_row_is_not() {
    let e = from_request(request(vec![counter(
        "http.requests",
        vec![int_point(T, 1)],
    )]));
    assert!(is_metric(&rows(&e)[0].event));

    let mut log = Event {
        body: Body::Text("user 4 logged in".into()),
        ..Default::default()
    };
    assert!(!is_metric(&log));
    assert!(templated(&log, "user 4 logged in").is_none());
    log.attributes
        .push((K_KIND.into(), AttrValue::Int(KIND_GAUGE)));
    assert!(templated(&log, "user 4 logged in").is_some());
}
