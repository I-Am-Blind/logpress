//! OTLP/gRPC, driven by a real `tonic` client against the generated
//! `LogsService` stub: HTTP/2 framing, gRPC's length-prefixed messages, and
//! status mapping, none of which the HTTP tests touch.

mod common;

use common::{logpress, stats, wait_for_events, Agent};
use opentelemetry_proto::tonic::collector::logs::v1::logs_service_client::LogsServiceClient;
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::common::v1::{any_value, AnyValue, InstrumentationScope, KeyValue};
use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use opentelemetry_proto::tonic::resource::v1::Resource;
use std::path::{Path, PathBuf};
use std::time::Duration;

const T: u64 = 1_700_000_000_000_000_000;

/// A port nothing else holds right now.
///
/// Bound and released, not guessed: there's a race between releasing
/// and the agent binding, but a guessed constant races every other test on
/// the machine, which is worse.
fn free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
    l.local_addr().expect("local addr").port()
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

fn request(service: &str, bodies: &[&str]) -> ExportLogsServiceRequest {
    let records = bodies
        .iter()
        .enumerate()
        .map(|(i, b)| LogRecord {
            time_unix_nano: T + i as u64 * 1_000_000,
            observed_time_unix_nano: T + i as u64 * 1_000_000,
            severity_number: 9,
            body: Some(AnyValue {
                value: Some(any_value::Value::StringValue((*b).into())),
            }),
            ..Default::default()
        })
        .collect();
    ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            resource: Some(Resource {
                attributes: vec![kv("service.name", service), kv("host.name", "grpc-host")],
                ..Default::default()
            }),
            scope_logs: vec![ScopeLogs {
                scope: Some(InstrumentationScope {
                    name: "t".into(),
                    ..Default::default()
                }),
                log_records: records,
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
}

fn grpc_agent(dir: &Path) -> (Agent, u16) {
    let port = free_port();
    let agent = Agent::start_with(dir, |c| {
        c.arg("--otlp-grpc-listen")
            .arg(format!("tcp:127.0.0.1:{port}"));
        c.env("LOGPRESS_BLOCK_MAX_AGE_MS", "200");
    });
    (agent, port)
}

async fn connect(port: u16) -> LogsServiceClient<tonic::transport::Channel> {
    for i in 0..200 {
        match LogsServiceClient::connect(format!("http://127.0.0.1:{port}")).await {
            Ok(c) => return c,
            Err(e) if i == 199 => panic!("gRPC never accepted: {e}"),
            Err(_) => tokio::time::sleep(Duration::from_millis(25)).await,
        }
    }
    unreachable!()
}

fn query(dir: &Path, args: &[&str]) -> String {
    let out = logpress()
        .arg("--data")
        .arg(dir)
        .arg("query")
        .arg("--since")
        .arg("4000d")
        .args(args)
        .output()
        .expect("run query");
    String::from_utf8_lossy(&out.stdout).to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn records_arrive_over_grpc_and_render() {
    let tmp = tempfile::tempdir().unwrap();
    let (agent, port) = grpc_agent(tmp.path());
    let mut client = connect(port).await;

    let resp = client
        .export(request("api", &["grpc line one", "grpc line two"]))
        .await
        .expect("export must succeed");
    assert!(
        resp.into_inner().partial_success.is_none(),
        "nothing was rejected, so partial_success must be absent -- a conformant \
         exporter warns when it is present"
    );

    wait_for_events(agent.dir(), 2, Duration::from_secs(20), "grpc records");
    let out = query(agent.dir(), &[]);
    assert!(out.contains("grpc line one"), "{out}");
    assert!(out.contains("grpc line two"), "{out}");
    // The resource made it, so --host works over gRPC too.
    assert!(query(agent.dir(), &["--host", "grpc-host"]).contains("grpc line one"));
}

/// The same hazard the HTTP path has: one request, two services.
#[tokio::test(flavor = "multi_thread")]
async fn two_resources_over_grpc_do_not_cross_attribute() {
    let tmp = tempfile::tempdir().unwrap();
    let (agent, port) = grpc_agent(tmp.path());
    let mut client = connect(port).await;

    let mut req = request("api", &["from api"]);
    let mut other = request("worker", &["from worker"]);
    other.resource_logs[0].resource.as_mut().unwrap().attributes =
        vec![kv("service.name", "worker"), kv("host.name", "grpc-host-b")];
    req.resource_logs.push(other.resource_logs.pop().unwrap());

    client.export(req).await.expect("export");
    wait_for_events(
        agent.dir(),
        2,
        Duration::from_secs(20),
        "grpc two resources",
    );

    let a = query(agent.dir(), &["--host", "grpc-host"]);
    assert!(a.contains("from api"), "{a}");
    assert!(
        !a.contains("from worker"),
        "worker attributed to the wrong host:\n{a}"
    );
}

/// gRPC and HTTP carry a byte-identical payload, so they must land
/// identically.
#[tokio::test(flavor = "multi_thread")]
async fn grpc_and_http_store_the_same_thing() {
    let bodies = ["shared line a", "shared line b", "shared line c"];

    let grpc_dir = tempfile::tempdir().unwrap();
    {
        let (agent, port) = grpc_agent(grpc_dir.path());
        connect(port)
            .await
            .export(request("same", &bodies))
            .await
            .expect("export");
        wait_for_events(agent.dir(), 3, Duration::from_secs(20), "grpc arm");
    }

    let http_dir = tempfile::tempdir().unwrap();
    {
        let otlp = PathBuf::from(format!("/tmp/lp-grpccmp{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&otlp);
        let agent = Agent::start_with(http_dir.path(), |c| {
            c.arg("--otlp-listen")
                .arg(format!("unix:{}", otlp.display()));
            c.env("LOGPRESS_BLOCK_MAX_AGE_MS", "200");
        });
        for i in 0..200 {
            if std::os::unix::net::UnixStream::connect(&otlp).is_ok() {
                break;
            }
            assert!(
                i < 199,
                "http socket never accepted:\n{}",
                agent.stderr_so_far()
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        use prost::Message;
        let body = request("same", &bodies).encode_to_vec();
        let mut s = std::os::unix::net::UnixStream::connect(&otlp).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        use std::io::{Read, Write};
        write!(
            s,
            "POST /v1/logs HTTP/1.1\r\nHost: t\r\nContent-Type: application/x-protobuf\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .unwrap();
        s.write_all(&body).unwrap();
        s.flush().unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).unwrap();
        assert!(
            String::from_utf8_lossy(&resp).starts_with("HTTP/1.1 200"),
            "{}",
            String::from_utf8_lossy(&resp)
        );
        wait_for_events(agent.dir(), 3, Duration::from_secs(20), "http arm");
    }

    assert_eq!(
        query(grpc_dir.path(), &[]),
        query(http_dir.path(), &[]),
        "gRPC and HTTP rendered differently"
    );
    assert_eq!(
        stats(grpc_dir.path())["templates"],
        stats(http_dir.path())["templates"],
        "the two transports mined different template counts"
    );
}

/// The ceiling matters beyond rejecting big requests: `Writer::recover`
/// replays a logged body through `logpress_otlp::decode`, which also
/// enforces it, so a batch logged over the limit comes back after a crash
/// as a warning and no records.
///
/// The request here is ~200 KB on the wire, well under tonic's 4 MiB receive
/// limit. The re-encode is what makes it oversize:
/// `logpress_otlp::to_logs_request` gives each scope its own copy of the
/// resource, so one fat resource shared by 100 scopes becomes 100 copies.
#[tokio::test(flavor = "multi_thread")]
async fn an_oversize_logs_export_is_refused_over_grpc() {
    let tmp = tempfile::tempdir().unwrap();
    let (agent, port) = grpc_agent(tmp.path());
    let mut client = connect(port).await;

    const SCOPES: usize = 100;
    const FAT: usize = 200 * 1024;
    let scope_logs: Vec<ScopeLogs> = (0..SCOPES)
        .map(|i| ScopeLogs {
            scope: Some(InstrumentationScope {
                name: format!("scope-{i}"),
                ..Default::default()
            }),
            log_records: vec![LogRecord {
                time_unix_nano: T,
                observed_time_unix_nano: T,
                severity_number: 9,
                body: Some(AnyValue {
                    value: Some(any_value::Value::StringValue("oversize line".into())),
                }),
                ..Default::default()
            }],
            ..Default::default()
        })
        .collect();
    let oversize = ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            resource: Some(Resource {
                attributes: vec![
                    kv("service.name", "fat"),
                    kv("k8s.pod.annotation", &"x".repeat(FAT)),
                ],
                ..Default::default()
            }),
            scope_logs,
            ..Default::default()
        }],
    };

    let err = client
        .export(oversize)
        .await
        .expect_err("an export that re-encodes to over 16 MiB must be refused");
    assert_eq!(
        err.code(),
        tonic::Code::ResourceExhausted,
        "the two sibling services answer resource_exhausted: {err:?}"
    );
    assert_eq!(
        err.message(),
        "this request is over 16 MiB",
        "the sentence is `admit::IngestRefusal::BodyOversized`, which both \
         receivers share so an operator greps for one string"
    );

    // The refusal is about size alone: a normal export on the same
    // connection still succeeds.
    client
        .export(request("api", &["in-limit line"]))
        .await
        .expect("an in-limit export must still succeed");
    wait_for_events(agent.dir(), 1, Duration::from_secs(20), "after the refusal");
    let out = query(agent.dir(), &[]);
    assert!(out.contains("in-limit line"), "{out}");
    assert!(
        !out.contains("oversize line"),
        "the oversize export was stored anyway:\n{out}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_grpc_listener_is_off_unless_asked_for() {
    let tmp = tempfile::tempdir().unwrap();
    let agent = Agent::start_in(tmp.path());
    assert!(
        !agent.stderr_so_far().contains("OTLP/gRPC on"),
        "an unasked-for gRPC listener was opened:\n{}",
        agent.stderr_so_far()
    );
}
