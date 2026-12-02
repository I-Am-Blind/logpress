//! End-to-end: drives the real `logpress` binary over a real Unix socket.
//!
//! Spawns the shipped binary instead of calling the modules in-process,
//! since what's being proven is that a client and the agent agree on the
//! wire. The frame encoders below are hand-written, not reused from the
//! agent, so they can disagree with it when the wire format drifts.

mod common;

use common::{stats, wait_for_ack, wait_for_events, Agent};
use std::io::{Read, Write};
use std::time::Duration;

const T_HELLO: u8 = 0x01;
const T_TEMPLATE_REG: u8 = 0x02;
const T_KEY_REG: u8 = 0x03;
const T_LOG_BATCH: u8 = 0x04;

fn uvarint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn svarint(out: &mut Vec<u8>, v: i64) {
    uvarint(out, ((v << 1) ^ (v >> 63)) as u64);
}

fn wstr(out: &mut Vec<u8>, s: &str) {
    uvarint(out, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}

fn frame(ftype: u8, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(payload.len() + 6);
    v.extend_from_slice(&((payload.len() + 2) as u32).to_le_bytes());
    v.push(0); // direction: to agent
    v.push(ftype);
    v.extend_from_slice(payload);
    v
}

fn hello(service: &str) -> Vec<u8> {
    let mut p = Vec::new();
    uvarint(&mut p, 3); // protocol version
    wstr(&mut p, service);
    wstr(&mut p, "inst-1");
    uvarint(&mut p, 4242);
    p.extend_from_slice(&1_700_000_000_000_000_000u64.to_le_bytes());
    frame(T_HELLO, &p)
}

fn template_reg(site: u64, tmpl: &str, params: &[&str]) -> Vec<u8> {
    let mut p = Vec::new();
    uvarint(&mut p, site);
    wstr(&mut p, tmpl);
    uvarint(&mut p, params.len() as u64);
    for n in params {
        wstr(&mut p, n);
    }
    frame(T_TEMPLATE_REG, &p)
}

fn key_reg(id: u64, name: &str) -> Vec<u8> {
    let mut p = Vec::new();
    uvarint(&mut p, id);
    wstr(&mut p, name);
    frame(T_KEY_REG, &p)
}

/// One batch of `n` records against site 0, args (int, string).
fn log_batch(seq: u64, base_ts: u64, n: usize, start: usize) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(&seq.to_le_bytes());
    p.extend_from_slice(&base_ts.to_le_bytes());
    uvarint(&mut p, n as u64);
    for i in 0..n {
        svarint(&mut p, if i == 0 { 0 } else { 1_000_000 });
        p.push(9); // INFO
        uvarint(&mut p, 0); // site 0
        p.push(0); // no trace or span id
        uvarint(&mut p, 2); // args
        p.push(1);
        svarint(&mut p, (start + i) as i64);
        p.push(4);
        wstr(&mut p, "alice");
        uvarint(&mut p, 1); // attrs
        uvarint(&mut p, 0); // key 0
        p.push(1);
        svarint(&mut p, 200);
    }
    frame(T_LOG_BATCH, &p)
}

#[test]
fn ingest_stores_and_acks() {
    let agent = Agent::start();
    let mut sock = agent.connect();

    sock.write_all(&hello("checkout")).unwrap();
    sock.write_all(&template_reg(
        0,
        "user {userId} paid {name}",
        &["userId", "name"],
    ))
    .unwrap();
    sock.write_all(&key_reg(0, "http.response.status_code"))
        .unwrap();

    let base = 1_700_000_000_000_000_000u64;
    let mut sent = 0usize;
    for seq in 1..=5u64 {
        sock.write_all(&log_batch(seq, base + seq * 1_000_000_000, 1000, sent))
            .unwrap();
        sent += 1000;
    }
    sock.flush().unwrap();

    assert!(wait_for_ack(&mut sock, 5), "agent never ACKed the batches");

    // The block seals on the 200ms timer configured above.
    let stats = wait_for_events(
        agent.dir(),
        sent as u64,
        Duration::from_secs(10),
        "events never reached storage",
    );

    assert_eq!(stats["events"].as_u64().unwrap(), sent as u64);
    assert!(stats["blocks"].as_u64().unwrap() >= 1);
    assert_eq!(
        stats["templates"].as_u64().unwrap(),
        1,
        "one authored template"
    );
    assert!(
        stats["ratio"].as_f64().unwrap() > 2.0,
        "expected real compression, got {}",
        stats["ratio"]
    );
    assert!(agent.dir().join("meta.db").exists());
}

#[test]
fn bad_frame_closes_only_that_connection() {
    let agent = Agent::start();

    // A connection that lies about its frame length must be dropped.
    let mut bad = agent.connect();
    bad.write_all(&hello("bad")).unwrap();
    bad.write_all(&u32::MAX.to_le_bytes()).unwrap();
    bad.write_all(&[0, 0x04]).unwrap();
    bad.flush().unwrap();

    // A well-behaved connection opened afterwards must still work.
    let mut good = agent.connect();
    good.write_all(&hello("good")).unwrap();
    good.write_all(&template_reg(0, "ok {n} {s}", &["n", "s"]))
        .unwrap();
    good.write_all(&log_batch(1, 1_700_000_000_000_000_000, 10, 0))
        .unwrap();
    good.flush().unwrap();
    assert!(
        wait_for_ack(&mut good, 1),
        "healthy connection was affected by a bad one"
    );
}

/// Unknown frame types must be ignored, not fatal, so the type space can
/// grow without an older agent dropping every log a newer SDK sends.
#[test]
fn an_unknown_frame_type_is_ignored_not_fatal() {
    let agent = Agent::start();
    let mut sock = agent.connect();
    sock.write_all(&hello("forward-compatible")).unwrap();
    sock.write_all(&template_reg(0, "ok {n} {s}", &["n", "s"]))
        .unwrap();

    // A frame type from a future version, sandwiched between real traffic.
    sock.write_all(&frame(0x7e, b"a signal this build has never heard of"))
        .unwrap();

    sock.write_all(&log_batch(1, 1_700_000_000_000_000_000, 10, 0))
        .unwrap();
    sock.flush().unwrap();
    assert!(
        wait_for_ack(&mut sock, 1),
        "an unknown frame type killed the connection; a newer SDK would lose every log"
    );
}

/// A frame with the wrong direction bit means the peer is confused about
/// which side it is; acting on it would let a reply be mistaken for a
/// request.
#[test]
fn a_frame_with_the_wrong_direction_bit_is_ignored() {
    let agent = Agent::start();
    let mut sock = agent.connect();
    sock.write_all(&hello("wrong-direction")).unwrap();
    sock.write_all(&template_reg(0, "ok {n} {s}", &["n", "s"]))
        .unwrap();

    // A well-formed LOG_BATCH, but addressed as though the agent had sent it.
    let mut wrong = log_batch(99, 1_700_000_000_000_000_000, 5, 0);
    wrong[4] |= 1; // flags byte: set the direction bit
    sock.write_all(&wrong).unwrap();

    // The connection survives and real traffic still works.
    sock.write_all(&log_batch(1, 1_700_000_000_000_000_000, 10, 0))
        .unwrap();
    sock.flush().unwrap();
    assert!(
        wait_for_ack(&mut sock, 1),
        "a wrong-direction frame must be ignored, not close the connection"
    );

    // The block seals on the 200ms timer, so poll instead of assuming.
    let stats = wait_for_events(
        agent.dir(),
        10,
        Duration::from_secs(10),
        "the good batch never reached storage",
    );
    assert_eq!(
        stats["events"].as_u64().unwrap(),
        10,
        "the wrong-direction batch must not have been ingested as well"
    );
}

#[test]
fn traffic_before_hello_is_refused() {
    let agent = Agent::start();
    let mut sock = agent.connect();
    sock.write_all(&template_reg(0, "x {a}", &["a"])).unwrap();
    sock.flush().unwrap();
    // The agent closes the connection; a read returns EOF instead of hanging.
    sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut b = [0u8; 16];
    assert_eq!(
        sock.read(&mut b).unwrap_or(0),
        0,
        "expected the agent to close us"
    );
}

#[test]
fn acked_data_survives_a_crash() {
    // The one place two agents share a data directory; legal since they
    // never run at once (the store's exclusive flock would refuse the
    // second).
    let dir = tempfile::tempdir().unwrap();

    let mut agent = Agent::start_in(dir.path());
    {
        let mut sock = agent.connect();
        sock.write_all(&hello("crashy")).unwrap();
        sock.write_all(&template_reg(
            0,
            "user {userId} paid {name}",
            &["userId", "name"],
        ))
        .unwrap();
        sock.write_all(&key_reg(0, "http.response.status_code"))
            .unwrap();
        // Far fewer than a block holds, so nothing can have sealed.
        sock.write_all(&log_batch(1, 1_700_000_000_000_000_000, 500, 0))
            .unwrap();
        sock.flush().unwrap();
        assert!(
            wait_for_ack(&mut sock, 1),
            "never ACKed, so nothing was promised"
        );
    }

    // SIGKILL: no shutdown hook, no chance to seal.
    agent.kill();
    assert_eq!(
        stats(dir.path())["events"].as_u64().unwrap(),
        0,
        "test is void if it already sealed"
    );

    // Restart; replay must bring back everything ACKed, including the
    // registrations the records depend on.
    let _restarted = Agent::start_in(dir.path());
    let s = wait_for_events(
        dir.path(),
        500,
        Duration::from_secs(15),
        "ACKed data was lost across a crash",
    );
    assert_eq!(
        s["templates"].as_u64().unwrap(),
        1,
        "template must be recovered too"
    );
}

/// `seal_if_any` resets the WAL and clears the dirty flag, so a seal in the
/// same tick as a flush can leave the fsync reporting nothing flushed and no
/// ACK sent, even though the data reached SQLite.
#[test]
fn acks_keep_flowing_across_a_seal() {
    let agent = Agent::start(); // sealing every 200ms
    let mut sock = agent.connect();
    sock.write_all(&hello("acker")).unwrap();
    sock.write_all(&template_reg(
        0,
        "user {userId} paid {name}",
        &["userId", "name"],
    ))
    .unwrap();
    sock.write_all(&key_reg(0, "http.response.status_code"))
        .unwrap();

    // Send batches slowly enough that a seal happens between them.
    let base = 1_700_000_000_000_000_000u64;
    for seq in 1..=6u64 {
        sock.write_all(&log_batch(
            seq,
            base + seq * 1_000_000_000,
            200,
            (seq as usize) * 200,
        ))
        .unwrap();
        sock.flush().unwrap();
        assert!(
            wait_for_ack(&mut sock, seq),
            "batch {seq} was never ACKed; a seal in the same tick swallowed it"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// An ACK covers a sequence number, not a record, so a refused record's
/// batch is still acknowledged; the sender sees success while the record is
/// dropped.
#[test]
fn refused_records_are_counted_and_reported() {
    let agent = Agent::start();
    let mut sock = agent.connect();

    sock.write_all(&hello("checkout")).unwrap();
    // No placeholders, but the records below each carry two arguments.
    sock.write_all(&template_reg(0, "a template with no placeholders", &[]))
        .unwrap();
    sock.write_all(&key_reg(0, "http.response.status_code"))
        .unwrap();
    sock.write_all(&log_batch(1, 1_700_000_000_000_000_000, 5, 0))
        .unwrap();
    sock.flush().unwrap();
    assert!(wait_for_ack(&mut sock, 1), "the batch was not acknowledged");

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut stats = common::stats(agent.dir());
    while std::time::Instant::now() < deadline {
        stats = common::stats(agent.dir());
        if stats["dropped_records"].as_u64().unwrap_or(0) > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(
        stats["dropped_records"].as_u64().unwrap_or(0),
        5,
        "refused records were not reported: {stats}"
    );
    assert_eq!(
        stats["events"].as_u64().unwrap(),
        0,
        "a refused record was stored anyway"
    );
}
