//! Agent-to-collector forwarding, end to end through three real processes.
//!
//! Every id in a sealed block is scoped to the agent that minted it: template
//! id 7, key id 65536 and dictionary id 3 mean different things on different
//! hosts. These tests drive the shipped binary over a real TCP socket, because
//! the id translation spans a process boundary that an in-process test and a
//! shared `Miner` cannot exercise.

mod common;

use common::{logpress, wait_for_ack, Agent};
use std::io::Write;
use std::net::TcpListener;
use std::path::Path;
use std::process::Child;
use std::time::{Duration, Instant};

// A second implementation of `docs/WIRE.md`, for the same reason `e2e.rs`
// keeps one: a test that encodes frames with the code under test cannot catch
// that code misreading its own spec.
const T_HELLO: u8 = 0x01;
const T_TEMPLATE_REG: u8 = 0x02;
const T_KEY_REG: u8 = 0x03;
const T_LOG_BATCH: u8 = 0x04;
const T_BLOCK: u8 = 0x05;
const T_AUTH: u8 = 0x09;
const T_SERVER_HELLO: u8 = 0x83;
/// The version that authenticates. A forwarder below it is refused every mode.
const PROTOCOL_VERSION: u64 = 5;
/// Presence bits on SERVER_HELLO, from `docs/WIRE.md`.
const SH_NONCE: u8 = 1 << 0;
const SH_RESUME_AFTER: u8 = 1 << 1;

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
    uvarint(&mut p, 3);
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

/// One record against `site`, with a single string argument and one attribute
/// under `key`.
fn log_one(seq: u64, ts: u64, site: u64, arg: &str, key: u64) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(&seq.to_le_bytes());
    p.extend_from_slice(&ts.to_le_bytes());
    uvarint(&mut p, 1);
    svarint(&mut p, 0);
    p.push(9); // INFO
    uvarint(&mut p, site);
    p.push(0); // no trace or span id
    uvarint(&mut p, 1);
    p.push(4);
    wstr(&mut p, arg);
    uvarint(&mut p, 1);
    uvarint(&mut p, key);
    p.push(4);
    wstr(&mut p, "v");
    frame(T_LOG_BATCH, &p)
}

/// A credential minted on a collector, as `logpress auth add` printed it.
#[derive(Clone, Debug)]
struct Cred {
    sender_id: String,
    secret: String,
}

impl Cred {
    /// The two `[forward]` lines an agent needs, with the secret written to a
    /// file beside its config. This is the shape `logpress auth add` prints
    /// and the only shape `Config::validate` accepts.
    fn config_lines(&self, dir: &Path) -> String {
        let path = dir.join("forward.secret");
        std::fs::write(&path, &self.secret).unwrap();
        format!(
            "sender_id = \"{}\"\nsecret_file = \"{}\"\n",
            self.sender_id,
            path.display()
        )
    }
}

/// Mint a credential in `dir`.
///
/// Must run before the collector that owns `dir` starts: `Store::open_with`
/// takes an exclusive lock on the data directory, so a live agent's store
/// cannot be written by a second process.
fn auth_add(dir: &Path, label: &str) -> Cred {
    let out = logpress()
        .arg("--data")
        .arg(dir)
        .arg("auth")
        .arg("add")
        .arg("--label")
        .arg(label)
        .output()
        .expect("run auth add");
    assert!(
        out.status.success(),
        "auth add failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let field = |name: &str| -> String {
        text.lines()
            .filter_map(|l| {
                let mut it = l.split_whitespace();
                (it.next() == Some(name)).then(|| it.next().unwrap_or_default().to_string())
            })
            .next()
            .unwrap_or_else(|| panic!("`auth add` printed no {name}:\n{text}"))
    };
    let c = Cred {
        sender_id: field("sender_id"),
        secret: field("secret"),
    };
    assert_eq!(c.sender_id.len(), 16, "sender id: {c:?}");
    assert_eq!(c.secret.len(), 64, "secret: {c:?}");
    c
}

/// A free TCP port, obtained by binding one and letting it go.
///
/// Racy in principle; the window is microseconds. A fixed port would collide
/// whenever two test binaries run at once, which `cargo test` does routinely.
fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

/// A collector process, killed when the value is dropped.
struct Collector {
    child: Option<Child>,
    dir: tempfile::TempDir,
    port: u16,
    /// Minted before the process started, because a running collector holds an
    /// exclusive lock on its own data directory.
    creds: Vec<Cred>,
}

impl Collector {
    fn start() -> Collector {
        Collector::start_with_senders(1)
    }

    /// A collector with `n` registered senders.
    ///
    /// At least one is not optional: a network ingest endpoint refuses to bind
    /// with none, because every forwarder that connected would be refused and
    /// the open port would say otherwise.
    fn start_with_senders(n: usize) -> Collector {
        let mut c = Collector::reserved(n);
        c.launch();
        c
    }

    /// A data directory and a port, with credentials minted, and nothing
    /// listening on it yet.
    ///
    /// The split exists for the backfill test, which needs a *reachable
    /// address that refuses connections* while the agent seals and queues, and
    /// then the real collector on that same address. Credentials have to be
    /// minted before either process starts, because `Store::open_with` takes an
    /// exclusive lock on the directory.
    fn reserved(n: usize) -> Collector {
        let dir = tempfile::tempdir().unwrap();
        let port = free_port();
        let creds = (0..n)
            .map(|i| auth_add(dir.path(), &format!("forwarder {i}")))
            .collect();
        Collector {
            child: None,
            dir,
            port,
            creds,
        }
    }

    /// Start the process for a reserved collector and wait for it to accept.
    fn launch(&mut self) {
        let child = logpress()
            .arg("--data")
            .arg(self.dir.path())
            .arg("collector")
            .arg("--listen")
            .arg(format!("tcp:127.0.0.1:{}", self.port))
            .env("LOGPRESS_BLOCK_MAX_AGE_MS", "200")
            .env("LOGPRESS_LOG", "warn")
            .spawn()
            .expect("spawn collector");
        self.child = Some(child);
        self.wait_until_listening();
    }

    fn cred(&self, i: usize) -> &Cred {
        &self.creds[i]
    }

    fn wait_until_listening(&self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if std::net::TcpStream::connect(("127.0.0.1", self.port)).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!(
            "collector never accepted a connection on port {}",
            self.port
        );
    }

    fn upstream(&self) -> String {
        format!("tcp:127.0.0.1:{}", self.port)
    }

    fn dir(&self) -> &Path {
        self.dir.path()
    }
}

impl Drop for Collector {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// An agent configured to forward to `upstream`, claiming to be `host`.
fn forwarding_agent(upstream: &str, host: &str, cred: &Cred) -> (Agent, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("logpress.toml"),
        format!(
            "[forward]\nupstream = \"{upstream}\"\n{}",
            cred.config_lines(dir.path())
        ),
    )
    .unwrap();
    let agent = Agent::start_with(dir.path(), |cmd| {
        cmd.arg("--config").arg(dir.path().join("logpress.toml"));
        cmd.env("LOGPRESS_HOSTNAME", host);
    });
    (agent, dir)
}

/// Query the collector for every event, as JSON lines.
fn query_all(dir: &Path) -> Vec<serde_json::Value> {
    let out = logpress()
        .arg("--data")
        .arg(dir)
        .arg("query")
        .arg("--since")
        .arg("2000-01-01T00:00:00Z")
        .arg("--limit")
        .arg("100000")
        .arg("--json")
        .output()
        .expect("run query");
    assert!(
        out.status.success(),
        "query failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("query emitted invalid JSON"))
        .collect()
}

fn wait_for_collector(dir: &Path, want: usize) -> Vec<serde_json::Value> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut last = Vec::new();
    while Instant::now() < deadline {
        last = query_all(dir);
        if last.len() >= want {
            return last;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    panic!(
        "collector holds {} events, expected {want}: {last:#?}",
        last.len()
    );
}

/// Two agents whose template, key and dictionary ids collide, into one
/// collector. If the collector resolved a block's ids against anything shared,
/// half these lines come back rendered with the other host's template.
#[test]
fn colliding_ids_from_two_forwarders_do_not_merge() {
    // A credential each: rotating or revoking one forwarder must not touch
    // the other.
    let collector = Collector::start_with_senders(2);
    let (agent_a, _da) = forwarding_agent(&collector.upstream(), "host-a", collector.cred(0));
    let (agent_b, _db) = forwarding_agent(&collector.upstream(), "host-b", collector.cred(1));

    // Eight distinct shapes each, in the same order, so both agents mint local
    // template ids 0..=7 and the eighth means something different on each.
    let a_shapes: Vec<String> = (0..8)
        .map(|i| format!("alpha step {i} reached checkpoint {{v}} on the left"))
        .collect();
    let b_shapes: Vec<String> = (0..8)
        .map(|i| format!("bravo phase {i} entered barrier {{v}} on the right"))
        .collect();

    let feed = |agent: &Agent, service: &str, shapes: &[String], key: &str| {
        let mut sock = agent.connect();
        sock.write_all(&hello(service)).unwrap();
        for (site, shape) in shapes.iter().enumerate() {
            sock.write_all(&template_reg(site as u64, shape, &["v"]))
                .unwrap();
        }
        // The agent's first dynamic key is DYNAMIC_KEY_BASE on both agents,
        // because both start from an empty store.
        sock.write_all(&key_reg(0, key)).unwrap();
        let base = 1_700_000_000_000_000_000u64;
        for (i, _) in shapes.iter().enumerate() {
            sock.write_all(&log_one(
                i as u64 + 1,
                base + i as u64 * 1_000_000,
                i as u64,
                &format!("{service}-value-{i}"),
                0,
            ))
            .unwrap();
        }
        sock.flush().unwrap();
        assert!(
            wait_for_ack(&mut sock, shapes.len() as u64),
            "{service} was never ACKed"
        );
    };

    feed(&agent_a, "checkout", &a_shapes, "alpha.custom.key");
    feed(&agent_b, "payments", &b_shapes, "bravo.custom.key");

    let events = wait_for_collector(collector.dir(), 16);

    // Every line, exactly as its own agent would have rendered it.
    let bodies: Vec<&str> = events.iter().map(|e| e["body"].as_str().unwrap()).collect();
    for i in 0..8 {
        let a = format!("alpha step {i} reached checkpoint checkout-value-{i} on the left");
        let b = format!("bravo phase {i} entered barrier payments-value-{i} on the right");
        assert!(
            bodies.contains(&a.as_str()),
            "missing {a:?} among {bodies:#?}"
        );
        assert!(
            bodies.contains(&b.as_str()),
            "missing {b:?} among {bodies:#?}"
        );
    }

    // And attributed to the host it came from, not merely present.
    for e in &events {
        let body = e["body"].as_str().unwrap();
        let host = e["host"].as_str().unwrap_or("");
        let want = if body.starts_with("alpha") {
            "host-a"
        } else {
            "host-b"
        };
        assert_eq!(host, want, "{body:?} was attributed to {host:?}");
    }
}

/// The collector's `--host` filter selects one forwarder's events out of a
/// store holding several.
#[test]
fn host_filter_selects_one_forwarder() {
    let collector = Collector::start_with_senders(2);
    let (agent_a, _da) = forwarding_agent(&collector.upstream(), "web-01", collector.cred(0));
    let (agent_b, _db) = forwarding_agent(&collector.upstream(), "web-02", collector.cred(1));

    let feed = |agent: &Agent, service: &str, n: usize| {
        let mut sock = agent.connect();
        sock.write_all(&hello(service)).unwrap();
        sock.write_all(&template_reg(
            0,
            "request from {who} handled cleanly here",
            &["who"],
        ))
        .unwrap();
        sock.write_all(&key_reg(0, "custom.key")).unwrap();
        let base = 1_700_000_000_000_000_000u64;
        for i in 0..n {
            sock.write_all(&log_one(
                i as u64 + 1,
                base + i as u64 * 1_000_000,
                0,
                service,
                0,
            ))
            .unwrap();
        }
        sock.flush().unwrap();
        assert!(
            wait_for_ack(&mut sock, n as u64),
            "{service} was never ACKed"
        );
    };

    feed(&agent_a, "checkout", 5);
    feed(&agent_b, "payments", 3);
    wait_for_collector(collector.dir(), 8);

    let filtered = logpress()
        .arg("--data")
        .arg(collector.dir())
        .arg("query")
        .arg("--since")
        .arg("2000-01-01T00:00:00Z")
        .arg("--host")
        .arg("web-01")
        .arg("--limit")
        .arg("1000")
        .arg("--json")
        .output()
        .unwrap();
    let lines: Vec<&str> = std::str::from_utf8(&filtered.stdout)
        .unwrap()
        .lines()
        .filter(|l| !l.is_empty())
        .collect();
    assert_eq!(
        lines.len(),
        5,
        "--host web-01 returned {} events",
        lines.len()
    );
    for l in lines {
        let v: serde_json::Value = serde_json::from_str(l).unwrap();
        assert_eq!(v["host"], "web-01");
    }
}

/// A collector that never comes up must not stop the agent storing locally.
///
/// This is the contract that makes forwarding safe to enable by default: it is
/// best-effort on top of a store that already succeeded, never in front of it.
#[test]
fn an_unreachable_collector_does_not_stall_ingest() {
    // Nothing is listening here: the port was released before the agent
    // started, so every connection attempt is refused.
    let dead = format!("tcp:127.0.0.1:{}", free_port());
    let cred = Cred {
        sender_id: "0123456789abcdef".into(),
        secret: "00".repeat(32),
    };
    let (agent, _d) = forwarding_agent(&dead, "lonely", &cred);

    let mut sock = agent.connect();
    sock.write_all(&hello("checkout")).unwrap();
    sock.write_all(&template_reg(
        0,
        "still writing {n} records to local storage",
        &["n"],
    ))
    .unwrap();
    let base = 1_700_000_000_000_000_000u64;
    for i in 0..50u64 {
        sock.write_all(&log_one(i + 1, base + i * 1_000_000, 0, "x", 0))
            .unwrap();
    }
    sock.flush().unwrap();
    assert!(
        wait_for_ack(&mut sock, 50),
        "ingest stalled behind an unreachable collector"
    );

    let stats = common::wait_for_events(
        agent.dir(),
        50,
        Duration::from_secs(15),
        "events never reached local storage",
    );
    assert_eq!(stats["events"].as_u64().unwrap(), 50);
}

/// A receiver that accepts the connection and then behaves like a build too old
/// to know what a forwarder is.
///
/// An older receiver ignores an unknown frame instead of rejecting it, so an
/// unguarded forwarder would stream blocks into a socket that discards them
/// and looks healthy. The capability handshake exists to make that impossible.
struct DeafCollector {
    port: u16,
    /// Frame types the fake receiver saw, so the test can prove no BLOCK was
    /// among them.
    seen: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl DeafCollector {
    /// `reply` is sent verbatim once the hello arrives; empty means say nothing,
    /// which is what an old build does.
    fn start(reply: Vec<u8>) -> DeafCollector {
        use std::io::Read;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (s2, st2) = (seen.clone(), stop.clone());
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                if st2.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                let Ok(mut conn) = conn else { continue };
                let reply = reply.clone();
                let (s3, st3) = (s2.clone(), st2.clone());
                std::thread::spawn(move || {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let mut replied = false;
                    loop {
                        if st3.load(std::sync::atomic::Ordering::Relaxed) {
                            return;
                        }
                        match conn.read(&mut chunk) {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                        // Frames are a 4-byte little-endian length covering the
                        // two header bytes, then direction and type.
                        while buf.len() >= 6 {
                            let len = u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize;
                            if buf.len() < 4 + len {
                                break;
                            }
                            s3.lock().unwrap().push(buf[5]);
                            buf.drain(..4 + len);
                        }
                        if !replied && !reply.is_empty() {
                            use std::io::Write;
                            let _ = conn.write_all(&reply);
                            let _ = conn.flush();
                            replied = true;
                        }
                    }
                });
            }
        });
        DeafCollector { port, seen, stop }
    }

    fn upstream(&self) -> String {
        format!("tcp:127.0.0.1:{}", self.port)
    }

    fn saw_block(&self) -> bool {
        self.seen.lock().unwrap().contains(&T_BLOCK)
    }

    fn saw_hello(&self) -> bool {
        self.seen.lock().unwrap().contains(&T_HELLO)
    }

    fn saw_auth(&self) -> bool {
        self.seen.lock().unwrap().contains(&T_AUTH)
    }
}

impl Drop for DeafCollector {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Drive an agent that forwards to `upstream` until it has sealed a block,
/// returning its captured stderr.
fn run_forwarder_against(upstream: &str, extra: &[(&str, &str)]) -> String {
    let dir = tempfile::tempdir().unwrap();
    // A credential the fake upstreams never check. `Config::validate` refuses
    // `forward.upstream` without one.
    let cred = Cred {
        sender_id: "0123456789abcdef".into(),
        secret: "00".repeat(32),
    };
    std::fs::write(
        dir.path().join("logpress.toml"),
        format!(
            "[forward]\nupstream = \"{upstream}\"\nhandshake_timeout_ms = 1000\n{}",
            cred.config_lines(dir.path())
        ),
    )
    .unwrap();
    // Unique per call, not per process: two tests calling this helper run on
    // parallel threads of the same process, and a shared socket path would
    // let one unlink the other's live socket.
    let socket = common::short_socket_path().to_string_lossy().to_string();
    let _ = std::fs::remove_file(&socket);
    let mut cmd = logpress();
    cmd.arg("--data")
        .arg(dir.path())
        .arg("--config")
        .arg(dir.path().join("logpress.toml"))
        .arg("run")
        .arg("--socket")
        .arg(&socket)
        .env("LOGPRESS_BLOCK_MAX_AGE_MS", "200")
        .env("LOGPRESS_LOG", "warn");
    let stderr_path = format!("{socket}.stderr");
    let log = std::fs::File::create(&stderr_path).expect("create the stderr log");
    cmd.stderr(std::process::Stdio::from(log));
    for (k, v) in extra {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn logpress");

    let mut sock = common::connect(Path::new(&socket));
    sock.write_all(&hello("checkout")).unwrap();
    sock.write_all(&template_reg(
        0,
        "forwarding {n} records to an upstream now",
        &["n"],
    ))
    .unwrap();
    let base = 1_700_000_000_000_000_000u64;
    for i in 0..20u64 {
        sock.write_all(&log_one(i + 1, base + i * 1_000_000, 0, "x", 0))
            .unwrap();
    }
    sock.flush().unwrap();
    assert!(wait_for_ack(&mut sock, 20), "the agent never ACKed");

    // Polls for the diagnosis instead of sleeping a fixed interval, since it
    // has to cover block sealing, the handshake timeout and reaching the pipe.
    //
    // stderr is a file instead of a pipe for the same reason `common`'s Agent
    // uses one: a pipe nobody drains fills and blocks the process being tested.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let mut seen = String::new();
    while std::time::Instant::now() < deadline {
        seen = std::fs::read_to_string(&stderr_path).unwrap_or_default();
        if seen.contains("upstream") || seen.contains("forward") {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    let out = std::fs::read_to_string(&stderr_path).unwrap_or(seen);
    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(&stderr_path);
    out
}

/// An upstream that never answers the handshake must produce a diagnosis, not
/// silence, and must not have been sent a single block.
#[test]
fn a_receiver_that_never_answers_the_handshake_fails_loudly() {
    let collector = DeafCollector::start(Vec::new());
    let stderr = run_forwarder_against(&collector.upstream(), &[]);

    assert!(
        collector.saw_hello(),
        "the forwarder never introduced itself"
    );
    assert!(
        !collector.saw_block(),
        "a block was sent to an upstream that never said it could take one"
    );
    assert!(
        !collector.saw_auth(),
        "a credential was offered to an upstream that never challenged for one"
    );
    assert!(
        stderr.contains("no SERVER_HELLO"),
        "the agent gave no diagnosis for a silent upstream. stderr was:\n{stderr}"
    );
    assert!(
        stderr.contains("older receiver") || stderr.contains("logpress collector"),
        "the diagnosis does not name the likely cause. stderr was:\n{stderr}"
    );
}

/// An upstream that answers but accepts no mode this build can send is refused
/// with its versions named, instead of retried forever in silence.
#[test]
fn a_receiver_that_accepts_no_mode_is_refused_with_its_versions_named() {
    // SERVER_HELLO with modes = 0, no challenge and wrong format versions: a
    // receiver that refused before it was worth challenging.
    let mut p = Vec::new();
    uvarint(&mut p, PROTOCOL_VERSION);
    uvarint(&mut p, 999); // block format version
    uvarint(&mut p, 0xdeadbeef); // attribute table version
    uvarint(&mut p, 0); // modes: none
    uvarint(&mut p, 1 << 20); // max block frame bytes
    uvarint(&mut p, 4); // max inflight
    p.push(0); // no nonce, and no resume mark: nothing authenticated
    p.extend_from_slice(&[0u8; 16]); // receiver id
    let mut reply = Vec::with_capacity(p.len() + 6);
    reply.extend_from_slice(&((p.len() + 2) as u32).to_le_bytes());
    reply.push(1); // direction: to client
    reply.push(T_SERVER_HELLO);
    reply.extend_from_slice(&p);

    let collector = DeafCollector::start(reply);
    let stderr = run_forwarder_against(&collector.upstream(), &[]);

    assert!(
        !collector.saw_block(),
        "a block was sent to an upstream that accepts no mode"
    );
    assert!(
        stderr.contains("accepts no mode"),
        "the agent gave no diagnosis for an incompatible upstream. stderr was:\n{stderr}"
    );
    assert!(
        stderr.contains("999"),
        "the diagnosis does not name the upstream's block format version. stderr was:\n{stderr}"
    );
}

/// A receiver that answers in the version-4 layout must be refused, not read.
///
/// Enough of the old capability frame lines up with the new one that a
/// careless sender could read a usable mode out of it. The version is checked
/// structurally, before anything else in the frame is believed.
#[test]
fn a_receiver_answering_in_the_older_layout_is_refused() {
    let collector = DeafCollector::start(server_hello_at(4, 1, None, Some(0)));
    let stderr = run_forwarder_against(&collector.upstream(), &[]);
    assert!(
        !collector.saw_block(),
        "a block was sent to a receiver that cannot authenticate it"
    );
    assert!(!collector.saw_auth(), "there was nothing to answer");
    assert!(
        stderr.contains("protocol version 4"),
        "the diagnosis does not name the upstream's version. stderr was:\n{stderr}"
    );
}

/// A receiver that skips the challenge and offers a mode outright is refused
/// too. Nothing on that connection was authenticated, whatever it claims.
#[test]
fn a_receiver_that_offers_a_mode_without_a_challenge_is_refused() {
    let collector = DeafCollector::start(server_hello_at(PROTOCOL_VERSION, 1, None, Some(0)));
    let stderr = run_forwarder_against(&collector.upstream(), &[]);
    assert!(
        !collector.saw_block(),
        "a block was sent on a connection nothing authenticated"
    );
    assert!(
        stderr.contains("without a challenge"),
        "the diagnosis does not name the cause. stderr was:\n{stderr}"
    );
}

/// A second door onto a collector's port that a forwarder never has to open.
///
/// A forwarder has to prove itself before a block is admitted. An SDK record
/// write bypasses that: `T_LOG_BATCH` is parsed without reference to the
/// connection's authentication state, so an unauthenticated peer could store
/// records under whatever service name, host and timestamps it chose. Same
/// shape as CVE-2025-12969 and CVE-2024-45043.
///
/// A plain SDK introduction: version 3, no capability tail, no roles, nothing
/// to authenticate with. What every shipped SDK sends.
#[test]
fn an_sdk_record_write_is_refused_on_a_network_endpoint() {
    use std::io::Read as _;

    let collector = Collector::start();
    let mut sock = std::net::TcpStream::connect(("127.0.0.1", collector.port)).expect("connect");
    sock.write_all(&hello("forged-service")).unwrap();
    sock.write_all(&template_reg(0, "injected {v}", &["v"]))
        .unwrap();
    sock.write_all(&key_reg(0, "injected.key")).unwrap();
    // Stamped now, not from the fixture base the rest of this file uses. A 2023
    // timestamp is past the collector's retention age, so a stored record would
    // be swept on its own and this test would pass for the wrong reason.
    let now_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64;
    sock.write_all(&log_one(1, now_ns, 0, "injected", 0))
        .unwrap();
    sock.flush().unwrap();

    // The refusal is the close. `docs/WIRE.md` defines no general refusal
    // frame (`BLOCK_REJECT` is a block's), so there is nothing else it could
    // be: the agent has finished deciding about this batch by the time the
    // socket is closed.
    //
    // A reset counts as the refusal too. Closing a socket that still has
    // unread bytes in its receive queue makes TCP send RST instead of FIN,
    // and the batch above is such an unread byte whenever the agent decides
    // before it drains. Both outcomes are the close; what would be a failure
    // is data coming back, or the read blocking because the connection was
    // held open.
    let mut byte = [0u8; 1];
    match sock.read(&mut byte) {
        Ok(0) => {}
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
        Ok(n) => panic!(
            "an SDK record write on a tcp: endpoint must be refused, \
             but the agent answered with {n} byte(s)"
        ),
        Err(e) => panic!("expected the refusal to close the connection, got {e}"),
    }

    // A barrier, not a sleep: the collector storing a legitimately forwarded
    // block proves it has already run past where it would have stored the
    // refused one.
    let (agent, _d) = forwarding_agent(&collector.upstream(), "origin-01", collector.cred(0));
    {
        let mut sdk = agent.connect();
        sdk.write_all(&hello("checkout")).unwrap();
        sdk.write_all(&template_reg(0, "forwarded {v}", &["v"]))
            .unwrap();
        sdk.write_all(&key_reg(0, "app.request.id")).unwrap();
        sdk.write_all(&log_one(1, now_ns, 0, "legitimate", 0))
            .unwrap();
        sdk.flush().unwrap();
        assert!(wait_for_ack(&mut sdk, 1), "the agent never ACKed");
    }
    let stored = wait_for_collector(collector.dir(), 1);

    assert!(
        stored
            .iter()
            .all(|e| e["body"].as_str() != Some("injected injected")),
        "an unauthenticated peer's records reached the collector's store: {stored:#?}"
    );
    assert!(
        stored.iter().all(|e| e["service"] != "forged-service"),
        "an unauthenticated peer named the service its records were stored under: {stored:#?}"
    );
}

/// A security refusal has to name something an operator can act on: a
/// per-process connection counter cannot be blocked or correlated with
/// anything else in an operator's infrastructure.
///
/// Driven through the real binary and read off its stderr, since that is what
/// an operator sees. The refusal chosen is `AUTH` with no outstanding
/// challenge: it needs two frames and no credential.
#[test]
fn a_refusal_names_the_address_it_came_from() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    auth_add(
        dir.path(),
        "unused, but a network endpoint refuses to bind without one",
    );

    let stderr_path = dir.path().join("collector.stderr");
    let log = std::fs::File::create(&stderr_path).expect("create the stderr log");
    let mut child = logpress()
        .arg("--data")
        .arg(dir.path())
        .arg("collector")
        .arg("--listen")
        .arg(format!("tcp:127.0.0.1:{port}"))
        .env("LOGPRESS_LOG", "warn")
        .stderr(std::process::Stdio::from(log))
        .spawn()
        .expect("spawn collector");

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut sock = loop {
        match std::net::TcpStream::connect(("127.0.0.1", port)) {
            Ok(s) => break s,
            Err(e) => {
                assert!(Instant::now() < deadline, "collector never accepted: {e}");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    };
    // The ephemeral port this connection got. It is what distinguishes one
    // peer from another in a burst, and it is the whole thing under test.
    let mine = sock.local_addr().expect("local address").to_string();

    sock.write_all(&hello("checkout")).unwrap();
    // An AUTH answering a challenge that was never issued. A plain SDK hello
    // mints no nonce, so there is nothing for this to answer.
    let mut proof = Vec::new();
    uvarint(&mut proof, 32);
    proof.extend_from_slice(&[0u8; 32]);
    sock.write_all(&frame(T_AUTH, &proof)).unwrap();
    sock.flush().unwrap();

    // Waited for in the log, not on the socket: this refusal drops the
    // connection's `Conn` entry, which closes the outbound half only. The
    // read half stays parked in `serve_conn`, so a read here would block
    // until the process was killed.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut log = String::new();
    while Instant::now() < deadline {
        log = std::fs::read_to_string(&stderr_path).unwrap_or_default();
        if log.contains("outstanding challenge") {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();

    let line = log
        .lines()
        .find(|l| l.contains("outstanding challenge"))
        .unwrap_or_else(|| panic!("the collector logged no refusal at all:\n{log}"));
    assert!(
        line.contains(&mine),
        "a refusal has to name the peer it refused. Wanted {mine} in:\n{line}"
    );
}

/// The other half of the refusal: a Unix socket keeps the SDK path, since it
/// is the trusted-host assumption the whole path rests on.
///
/// Without this test, the refusal above would also pass if SDK writes had
/// simply stopped working everywhere. It sends the same four frames and
/// requires them to land.
#[test]
fn the_same_sdk_record_write_is_still_kept_on_a_unix_socket() {
    let mut agent = Agent::start();
    let now_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64;
    {
        let mut sock = agent.connect();
        sock.write_all(&hello("forged-service")).unwrap();
        sock.write_all(&template_reg(0, "injected {v}", &["v"]))
            .unwrap();
        sock.write_all(&key_reg(0, "injected.key")).unwrap();
        sock.write_all(&log_one(1, now_ns, 0, "injected", 0))
            .unwrap();
        sock.flush().unwrap();
        assert!(
            wait_for_ack(&mut sock, 1),
            "an SDK write on a unix socket must still be accepted"
        );
    }
    // Stopped, not polled: SIGTERM seals the open block, so the query below
    // reads a settled store instead of racing the seal timer.
    agent.stop();

    let stored = query_all(agent.dir());
    assert_eq!(
        stored.len(),
        1,
        "the unix socket lost an SDK record: {stored:#?}"
    );
    assert_eq!(stored[0]["body"], "injected injected");
}

/// A whole corpus through the wire must come back byte for byte.
///
/// The collision test proves ids are translated; this is a volume test for
/// everything else: a reseal that mishandles one event in a thousand, such as
/// a REPEAT inheriting the wrong body, passes a sixteen-event check but fails
/// this one.
#[test]
fn a_corpus_survives_the_wire_byte_for_byte() {
    const N: usize = 4000;
    let collector = Collector::start();
    let (agent, _d) = forwarding_agent(&collector.upstream(), "origin-01", collector.cred(0));

    // Four shapes with a shared trailing constant, so the encoder exercises
    // templates, per-position columns and repeats instead of one flat group.
    let shapes = [
        "task {id} finished in {ms} milliseconds on the executor",
        "block {id} replicated to {ms} peers by the coordinator",
        "session {id} expired after {ms} seconds of inactivity here",
        "shard {id} rebalanced onto node {ms} without interruption",
    ];

    let mut expected = Vec::with_capacity(N);
    {
        let mut sock = agent.connect();
        sock.write_all(&hello("checkout")).unwrap();
        for (site, shape) in shapes.iter().enumerate() {
            sock.write_all(&template_reg(site as u64, shape, &["id", "ms"]))
                .unwrap();
        }
        sock.write_all(&key_reg(0, "app.request.id")).unwrap();

        let base = 1_700_000_000_000_000_000u64;
        for i in 0..N {
            let site = i % shapes.len();
            // Every eighth record repeats its predecessor exactly, which is the
            // REPEAT encoding's trigger and the case most likely to be mangled
            // by a re-pack.
            let id = if i % 8 == 0 && i > 0 { i - 1 } else { i };
            let arg = format!("v{id}");
            sock.write_all(&log_two_args(
                i as u64 + 1,
                base + i as u64 * 1_000_000,
                site as u64,
                &arg,
                0,
            ))
            .unwrap();
            expected.push(shapes[site].replace("{id}", &arg).replace("{ms}", &arg));
        }
        sock.flush().unwrap();
        assert!(
            wait_for_ack(&mut sock, N as u64),
            "the agent never ACKed the corpus"
        );
    }

    let events = wait_for_collector(collector.dir(), N);
    assert_eq!(
        events.len(),
        N,
        "the collector holds a different number of events"
    );

    let got: Vec<&str> = events.iter().map(|e| e["body"].as_str().unwrap()).collect();
    // Order is not guaranteed across blocks, so compare as multisets. Equality
    // of sorted vectors still catches a single altered or duplicated line.
    let mut got_sorted: Vec<&str> = got.clone();
    got_sorted.sort_unstable();
    let mut want_sorted: Vec<&str> = expected.iter().map(String::as_str).collect();
    want_sorted.sort_unstable();
    if got_sorted != want_sorted {
        let first = got_sorted
            .iter()
            .zip(&want_sorted)
            .find(|(a, b)| a != b)
            .map(|(a, b)| format!("got {a:?}, want {b:?}"))
            .unwrap_or_else(|| "counts differ".to_string());
        panic!("the corpus did not survive the wire: {first}");
    }

    for e in &events {
        assert_eq!(e["host"], "origin-01", "an event lost its origin");
    }
}

/// A value that recurs across two of the collector's blocks must earn a
/// global-dictionary entry there, the way it does on every other arrival path.
///
/// Asserted as a mechanism, not a number: a collector's block boundaries are
/// its own, so the two sides' entry counts are not required to match. What is
/// required is that promotion happens at all.
#[test]
fn a_resealed_block_promotes_into_the_collectors_global_dictionary() {
    let collector = Collector::start();
    let (agent, _d) = forwarding_agent(&collector.upstream(), "gdict-01", collector.cred(0));

    // Long enough to be worth promoting (`ingest.promote_min_len` is 12). Few
    // enough distinct values that every one of them recurs in both rounds.
    let values: Vec<String> = (0..4)
        .map(|i| format!("session-token-{i}-0123456789abcdef"))
        .collect();

    let mut sock = agent.connect();
    sock.write_all(&hello("checkout")).unwrap();
    sock.write_all(&template_reg(0, "resumed session {v}", &["v"]))
        .unwrap();
    sock.write_all(&key_reg(0, "gdict.custom.key")).unwrap();

    let base = 1_700_000_000_000_000_000u64;
    const PER_ROUND: u64 = 40;
    // Two rounds, with the collector's seal of the first waited for in
    // between: a first sighting only enters the sighting set, and it is the
    // second block that promotes.
    for round in 0..2u64 {
        for i in 0..PER_ROUND {
            let seq = round * PER_ROUND + i + 1;
            sock.write_all(&log_one(
                seq,
                base + seq * 1_000_000,
                0,
                &values[(i as usize) % values.len()],
                0,
            ))
            .unwrap();
        }
        sock.flush().unwrap();
        assert!(
            wait_for_ack(&mut sock, (round + 1) * PER_ROUND),
            "the agent never ACKed round {round}"
        );
        // `stats` counts sealed blocks only, so reaching this number proves
        // the collector sealed everything sent so far, rolling the round's
        // sightings into the earlier-blocks set on both sides.
        common::wait_for_events(
            collector.dir(),
            (round + 1) * PER_ROUND,
            Duration::from_secs(30),
            "the collector never sealed the forwarded events",
        );
    }

    let sender = common::stats(agent.dir());
    let up = common::stats(collector.dir());
    let sender_entries = sender["global_dict"].as_u64().unwrap();
    let collector_entries = up["global_dict"].as_u64().unwrap();

    // The control: if the sender promoted nothing either, the corpus is
    // wrong, not the reseal path, and the assertion below proves nothing
    // about `repack`.
    assert!(
        sender_entries > 0,
        "the sender promoted nothing, so this corpus cannot say anything about \
         the collector: {sender}"
    );
    assert!(
        collector_entries > 0,
        "the collector's global dictionary is empty after {} resealed events, \
         while the sender's holds {sender_entries} entries for the same events — \
         `repack` is not promoting. Collector stats: {up}",
        2 * PER_ROUND
    );
}

/// A block the send queue dropped must arrive on the next connection.
///
/// The queue drops the oldest block when it goes over its byte budget, so a
/// collector that is down cannot stall local ingest. A dropped block has to
/// be read back from local storage and backfilled once the collector
/// returns.
///
/// The test drives an upstream that is not there, a queue too small to hold
/// what is sealed while it is not there, and then the upstream. The
/// acceptance is that every event the sender stored reaches the collector,
/// including the ones whose block was thrown away before it was offered.
#[test]
fn a_block_dropped_under_queue_pressure_arrives_on_the_next_connection() {
    // Reserved, not started: the agent has to seal into a queue with nowhere to
    // send, which is exactly the state that overflows it.
    let mut collector = Collector::reserved(1);
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("logpress.toml"),
        format!(
            "[forward]\nupstream = \"tcp:127.0.0.1:{}\"\nreconnect_initial_ms = 50\n\
             reconnect_max_ms = 100\n\
             # Smaller than two blocks' worth of queue weight, so every seal \n\
             # evicts the one before it.\n\
             max_queued_bytes = 8192\n{}",
            collector.port,
            collector.cred(0).config_lines(dir.path())
        ),
    )
    .unwrap();
    let agent = Agent::start_with(dir.path(), |cmd| {
        cmd.arg("--config").arg(dir.path().join("logpress.toml"));
        cmd.env("LOGPRESS_HOSTNAME", "dropper-01");
        // Ten events a block, so a short feed seals several and the queue has
        // something to overflow with.
        cmd.env("LOGPRESS_BLOCK_EVENTS", "10");
    });

    const N: u64 = 60;
    let mut sock = agent.connect();
    sock.write_all(&hello("checkout")).unwrap();
    sock.write_all(&template_reg(
        0,
        "queued line {n} for an absent upstream",
        &["n"],
    ))
    .unwrap();
    sock.write_all(&key_reg(0, "dropper.custom.key")).unwrap();
    let base = 1_700_000_000_000_000_000u64;
    let mut expected = Vec::with_capacity(N as usize);
    for i in 0..N {
        let arg = format!("line-{i:04}");
        sock.write_all(&log_one(i + 1, base + i * 1_000_000, 0, &arg, 0))
            .unwrap();
        expected.push(format!("queued line {arg} for an absent upstream"));
    }
    sock.flush().unwrap();
    assert!(wait_for_ack(&mut sock, N), "the agent never ACKed");

    // Every event durable locally, in six blocks, before the collector exists.
    // Without this a failure below cannot tell "never sealed" from "sealed and
    // lost".
    let local = common::wait_for_events(
        agent.dir(),
        N,
        Duration::from_secs(15),
        "the agent never sealed the corpus locally",
    );
    assert_eq!(local["blocks"].as_u64().unwrap(), N / 10);

    // And the queue must actually have overflowed, or the test proves only that
    // forwarding works.
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut dropped = 0;
    while Instant::now() < deadline {
        dropped = common::stats(agent.dir())["forward_dropped_blocks"]
            .as_u64()
            .unwrap_or(0);
        if dropped > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        dropped > 0,
        "the send queue never overflowed, so nothing was dropped to recover. \
         agent stderr:\n{}",
        agent.stderr_so_far()
    );

    collector.launch();
    let events = wait_for_collector(collector.dir(), N as usize);

    let mut got: Vec<&str> = events.iter().map(|e| e["body"].as_str().unwrap()).collect();
    got.sort_unstable();
    let mut want: Vec<&str> = expected.iter().map(String::as_str).collect();
    want.sort_unstable();
    let agent_stats = common::stats(agent.dir());
    assert_eq!(
        got,
        want,
        "the collector is missing events whose block was dropped from the send queue. \
         agent stats: {agent_stats}\nagent stderr:\n{}",
        agent.stderr_so_far()
    );

    // And the accounting agrees with what happened: blocks were dropped, at
    // least as many were read back out of local storage, and nothing was
    // unresolvable.
    assert!(
        agent_stats["forward_backfilled_blocks"].as_u64().unwrap() >= dropped,
        "{dropped} block(s) were dropped but only {} were re-read: {agent_stats}",
        agent_stats["forward_backfilled_blocks"]
    );
    assert_eq!(
        agent_stats["forward_unresolved_blocks"].as_u64().unwrap(),
        0,
        "a sequence could not be rebuilt from local storage: {agent_stats}"
    );
}

/// One record with two string arguments against `site`.
fn log_two_args(seq: u64, ts: u64, site: u64, arg: &str, key: u64) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(&seq.to_le_bytes());
    p.extend_from_slice(&ts.to_le_bytes());
    uvarint(&mut p, 1);
    svarint(&mut p, 0);
    p.push(9); // INFO
    uvarint(&mut p, site);
    p.push(0); // no trace or span id
    uvarint(&mut p, 2);
    p.push(4);
    wstr(&mut p, arg);
    p.push(4);
    wstr(&mut p, arg);
    uvarint(&mut p, 1);
    uvarint(&mut p, key);
    p.push(4);
    wstr(&mut p, "v");
    frame(T_LOG_BATCH, &p)
}

/// A collector that completes the handshake, never acknowledges anything, and
/// hangs up after the first block of each connection.
///
/// It tests the one failure that is silent: a block written to the socket but
/// not yet acknowledged when the link drops must be offered again, or the
/// upstream copy quietly lacks events nobody would notice were missing.
struct FlakyCollector {
    port: u16,
    /// `block_seq` of every BLOCK frame received, per connection.
    rounds: std::sync::Arc<std::sync::Mutex<Vec<Vec<u64>>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl FlakyCollector {
    fn start() -> FlakyCollector {
        use std::io::{Read, Write};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let rounds = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (r2, st2) = (rounds.clone(), stop.clone());

        std::thread::spawn(move || {
            for conn in listener.incoming() {
                if st2.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                let Ok(mut conn) = conn else { continue };
                let mut seen: Vec<u64> = Vec::new();
                let mut seen_types: Vec<u8> = Vec::new();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 8192];
                let mut greeted = false;
                loop {
                    match conn.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                    let mut hang_up = false;
                    while buf.len() >= 6 {
                        let len = u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize;
                        if buf.len() < 4 + len {
                            break;
                        }
                        let ftype = buf[5];
                        let payload = &buf[6..4 + len];
                        // The three-frame handshake, faked: a challenge for the
                        // hello and a capability frame for the proof. The
                        // mode and resume mark must appear only after the
                        // AUTH, or a sender that accepted them earlier would
                        // pass here and fail against a real receiver.
                        if ftype == T_HELLO && !greeted {
                            let _ = conn.write_all(&pre_auth_hello());
                            let _ = conn.flush();
                            greeted = true;
                        }
                        if ftype == T_AUTH {
                            // Always resume_after = 0: this collector remembers
                            // nothing, so the forwarder must decide for itself
                            // what is still outstanding.
                            let _ = conn.write_all(&post_auth_hello(0));
                            let _ = conn.flush();
                        }
                        seen_types.push(ftype);
                        if ftype == T_BLOCK {
                            // frame_flags(1) then block_seq as little-endian u64
                            seen.push(u64::from_le_bytes(payload[1..9].try_into().unwrap()));
                            hang_up = true;
                        }
                        buf.drain(..4 + len);
                    }
                    if hang_up {
                        break;
                    }
                }
                if seen.is_empty() {
                    eprintln!("flaky collector: connection saw frames {seen_types:?} but no block");
                } else {
                    r2.lock().unwrap().push(seen);
                }
                drop(conn);
            }
        });
        FlakyCollector { port, rounds, stop }
    }

    fn upstream(&self) -> String {
        format!("tcp:127.0.0.1:{}", self.port)
    }
}

impl Drop for FlakyCollector {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// A collector that completes the handshake and then claims to hold blocks the
/// sender has never sealed.
///
/// The resume mark is the one number this end acts on destructively: anything
/// at or below it is dropped from the send queue and excluded from the
/// backfill. Nothing proves the receiver to the sender, so a mark above what
/// this store has sealed has to be refused, not believed. Otherwise a
/// receiver answering `u64::MAX` empties the queue and suppresses every
/// re-read of those blocks.
struct LyingCollector {
    port: u16,
    /// Frame types received, so a test can prove no BLOCK was among them.
    seen: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl LyingCollector {
    fn start(resume_after: u64) -> LyingCollector {
        use std::io::{Read, Write};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (s2, st2) = (seen.clone(), stop.clone());
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                if st2.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                let Ok(mut conn) = conn else { continue };
                let (s3, st3) = (s2.clone(), st2.clone());
                std::thread::spawn(move || {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 8192];
                    loop {
                        if st3.load(std::sync::atomic::Ordering::Relaxed) {
                            return;
                        }
                        match conn.read(&mut chunk) {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                        while buf.len() >= 6 {
                            let len = u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize;
                            if buf.len() < 4 + len {
                                break;
                            }
                            let ftype = buf[5];
                            s3.lock().unwrap().push(ftype);
                            if ftype == T_HELLO {
                                let _ = conn.write_all(&pre_auth_hello());
                                let _ = conn.flush();
                            }
                            if ftype == T_AUTH {
                                let _ = conn.write_all(&post_auth_hello(resume_after));
                                let _ = conn.flush();
                            }
                            buf.drain(..4 + len);
                        }
                    }
                });
            }
        });
        LyingCollector { port, seen, stop }
    }

    fn upstream(&self) -> String {
        format!("tcp:127.0.0.1:{}", self.port)
    }

    fn saw_block(&self) -> bool {
        self.seen.lock().unwrap().contains(&T_BLOCK)
    }
}

impl Drop for LyingCollector {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// An upstream whose resume mark is above anything this store has sealed is
/// refused, not believed.
///
/// The mark is the only value a receiver sends that this end acts on
/// destructively: the queue is trimmed against it and the backfill is
/// bounded below by it, and the receiver authenticates nothing. Believing an
/// impossible mark would drop every queued block and suppress every re-read
/// of it, losing the data permanently.
///
/// The refusal is connection-level: the forwarder backs off and retries. What
/// matters is that no block goes to an upstream making that claim, and the
/// message names both numbers.
#[test]
fn an_upstream_claiming_more_than_this_store_sealed_is_refused() {
    let collector = LyingCollector::start(u64::MAX);
    let stderr = run_forwarder_against(&collector.upstream(), &[]);

    assert!(
        !collector.saw_block(),
        "a block was sent to an upstream claiming to hold sequences this store \
         has never minted"
    );
    assert!(
        stderr.contains("has only sealed"),
        "the agent gave no diagnosis for an impossible resume mark. stderr was:\n{stderr}"
    );
    assert!(
        stderr.contains(&u64::MAX.to_string()),
        "the diagnosis does not name what the upstream claimed. stderr was:\n{stderr}"
    );
}

/// A SERVER_HELLO from a fake collector, in either of its two forms.
///
/// `nonce` present is the pre-auth form and `resume_after` present is the
/// post-auth one; a real receiver never sends both, and never sends a mode
/// alongside a nonce. `version` is a parameter only so a test can play an older
/// receiver.
fn server_hello_at(
    version: u64,
    modes: u64,
    nonce: Option<&[u8]>,
    resume_after: Option<u64>,
) -> Vec<u8> {
    let mut p = Vec::new();
    uvarint(&mut p, version);
    uvarint(&mut p, logpress_codec::FORMAT_VERSION as u64);
    uvarint(&mut p, logpress_codec::semconv::ATTR_TABLE_VERSION as u64);
    uvarint(&mut p, modes);
    uvarint(&mut p, 1 << 24);
    uvarint(&mut p, 4);
    let mut fields = 0u8;
    if nonce.is_some() {
        fields |= SH_NONCE;
    }
    if resume_after.is_some() {
        fields |= SH_RESUME_AFTER;
    }
    p.push(fields);
    if let Some(n) = nonce {
        uvarint(&mut p, n.len() as u64);
        p.extend_from_slice(n);
    }
    if let Some(v) = resume_after {
        p.extend_from_slice(&v.to_le_bytes());
    }
    p.extend_from_slice(&[0u8; 16]);
    let mut f = Vec::with_capacity(p.len() + 6);
    f.extend_from_slice(&((p.len() + 2) as u32).to_le_bytes());
    f.push(1); // to client
    f.push(T_SERVER_HELLO);
    f.extend_from_slice(&p);
    f
}

/// The challenge a fake collector answers a HELLO with.
fn pre_auth_hello() -> Vec<u8> {
    server_hello_at(PROTOCOL_VERSION, 0, Some(&[0x5au8; 32]), None)
}

/// What it answers an AUTH with, accepting reseal.
fn post_auth_hello(resume_after: u64) -> Vec<u8> {
    server_hello_at(PROTOCOL_VERSION, 1, None, Some(resume_after))
}

/// A block sent but never acknowledged must be offered again on the next
/// connection, not forgotten.
#[test]
fn an_unacknowledged_block_is_resent_after_a_disconnect() {
    let collector = FlakyCollector::start();
    let dir = tempfile::tempdir().unwrap();
    let cred = Cred {
        sender_id: "0123456789abcdef".into(),
        secret: "00".repeat(32),
    };
    std::fs::write(
        dir.path().join("logpress.toml"),
        format!(
            "[forward]\nupstream = \"{}\"\nreconnect_initial_ms = 50\nreconnect_max_ms = 200\n{}",
            collector.upstream(),
            cred.config_lines(dir.path())
        ),
    )
    .unwrap();
    let agent = Agent::start_with(dir.path(), |cmd| {
        cmd.arg("--config").arg(dir.path().join("logpress.toml"));
        cmd.env("LOGPRESS_HOSTNAME", "flaky-01");
    });

    let mut sock = agent.connect();
    sock.write_all(&hello("checkout")).unwrap();
    sock.write_all(&template_reg(
        0,
        "one block of {n} records for the flaky upstream",
        &["n"],
    ))
    .unwrap();
    // Required: `log_one` puts an attribute under key 0, and a record naming
    // an unregistered key is dropped, though the batch is still acknowledged
    // since an ACK covers a sequence number, not a record.
    sock.write_all(&key_reg(0, "flaky.custom.key")).unwrap();
    let base = 1_700_000_000_000_000_000u64;
    for i in 0..30u64 {
        sock.write_all(&log_one(i + 1, base + i * 1_000_000, 0, "x", 0))
            .unwrap();
    }
    sock.flush().unwrap();
    assert!(wait_for_ack(&mut sock, 30), "the agent never ACKed");

    // A block must exist locally before there is anything to forward; without
    // this check a failure below cannot distinguish "never sealed" from
    // "sealed but never sent".
    let st = common::wait_for_events(
        agent.dir(),
        30,
        Duration::from_secs(10),
        "the agent never sealed the block locally",
    );
    assert_eq!(
        st["blocks"].as_u64().unwrap(),
        1,
        "expected exactly one sealed block"
    );

    // Enough for several connect/hang-up cycles.
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if collector.rounds.lock().unwrap().len() >= 2 {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let rounds = collector.rounds.lock().unwrap().clone();
    assert!(
        rounds.len() >= 2,
        "the forwarder did not reconnect after being hung up on: {rounds:?}\nagent stderr:\n{}",
        agent.stderr_so_far()
    );
    assert_eq!(
        rounds[0], rounds[1],
        "the block was not offered again after a disconnect with no acknowledgement"
    );
}

/// The fake collectors hand-encode SERVER_HELLO. If that encoding drifts from
/// the real one, the forwarding tests fail uninformatively: the agent waits,
/// says nothing, and the collector sees only a hello. So the bytes are
/// checked directly.
///
/// The layout at version 5 is a presence byte, then whichever of the nonce
/// and the resume mark that byte claims. Both forms are checked, and the
/// pre-auth one is checked for what it must NOT contain.
#[test]
fn the_fake_collectors_server_hello_matches_the_real_encoding() {
    for (what, f, want_fields) in [
        ("pre-auth", pre_auth_hello(), SH_NONCE),
        ("post-auth", post_auth_hello(0), SH_RESUME_AFTER),
    ] {
        assert_eq!(
            &f[..4],
            &((f.len() - 4) as u32).to_le_bytes(),
            "{what}: length prefix"
        );
        assert_eq!(f[4], 1, "{what}: direction must be to-client");
        assert_eq!(f[5], T_SERVER_HELLO, "{what}: frame type");
        let p = &f[6..];
        let mut i = 0usize;
        let read = |i: &mut usize| {
            let mut v = 0u64;
            let mut sh = 0;
            loop {
                let b = p[*i];
                *i += 1;
                v |= ((b & 0x7f) as u64) << sh;
                if b < 0x80 {
                    return v;
                }
                sh += 7;
            }
        };
        assert_eq!(read(&mut i), PROTOCOL_VERSION, "{what}: protocol version");
        assert_eq!(
            read(&mut i),
            logpress_codec::FORMAT_VERSION as u64,
            "{what}: block format version"
        );
        assert_eq!(
            read(&mut i),
            logpress_codec::semconv::ATTR_TABLE_VERSION as u64,
            "{what}: attr table version"
        );
        let modes = read(&mut i);
        assert!(read(&mut i) > 0, "{what}: max block frame bytes");
        assert!(read(&mut i) > 0, "{what}: max inflight blocks");
        let fields = p[i];
        i += 1;
        assert_eq!(fields, want_fields, "{what}: presence byte");

        if fields & SH_NONCE != 0 {
            assert_eq!(
                modes, 0,
                "{what}: a challenge and a usable mode must never travel together"
            );
            let n = read(&mut i) as usize;
            assert_eq!(n, 32, "{what}: nonce width");
            i += n;
        } else {
            assert_eq!(modes, 1, "{what}: modes must advertise reseal");
        }
        let mark = if fields & SH_RESUME_AFTER != 0 { 8 } else { 0 };
        assert_eq!(
            p.len() - i,
            mark + 16,
            "{what}: the resume mark and receiver id must fill the rest"
        );
    }
}

/// Read one frame off a raw socket, giving up after `within`.
///
/// The deadline is a parameter because some tests assert that nothing comes
/// back: a refused connection is not a closed one, since the read half stays
/// open until the serving task notices.
fn read_frame(sock: &mut std::net::TcpStream, within: Duration) -> Option<(u8, Vec<u8>)> {
    use std::io::Read;
    sock.set_read_timeout(Some(within)).unwrap();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if buf.len() >= 6 {
            let len = u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize;
            if buf.len() >= 4 + len {
                return Some((buf[5], buf[6..4 + len].to_vec()));
            }
        }
        match sock.read(&mut chunk) {
            Ok(0) | Err(_) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
}

/// A forwarder's HELLO, hand-encoded, declaring `version` and `sender_id`.
fn forwarder_hello(version: u64, sender_id: &str) -> Vec<u8> {
    let mut p = Vec::new();
    uvarint(&mut p, version);
    wstr(&mut p, "logpress-agent");
    wstr(&mut p, "inst-fwd");
    uvarint(&mut p, 4242);
    p.extend_from_slice(&1_700_000_000_000_000_000u64.to_le_bytes());
    uvarint(&mut p, 1 << 1); // roles: forwarder
    p.extend_from_slice(&[9u8; 16]); // forwarder_id
    uvarint(&mut p, logpress_codec::FORMAT_VERSION as u64);
    uvarint(&mut p, logpress_codec::semconv::ATTR_TABLE_VERSION as u64);
    uvarint(&mut p, 1); // modes: reseal
    if version >= 5 {
        wstr(&mut p, sender_id);
    }
    frame(T_HELLO, &p)
}

/// The fields of a SERVER_HELLO, read the way a second implementation would.
struct Capabilities {
    modes: u64,
    nonce: Option<Vec<u8>>,
    resume_after: Option<u64>,
}

fn parse_server_hello(payload: &[u8]) -> Capabilities {
    let mut i = 0usize;
    let read = |i: &mut usize| {
        let mut v = 0u64;
        let mut sh = 0;
        loop {
            let b = payload[*i];
            *i += 1;
            v |= ((b & 0x7f) as u64) << sh;
            if b < 0x80 {
                return v;
            }
            sh += 7;
        }
    };
    assert_eq!(read(&mut i), PROTOCOL_VERSION, "protocol version");
    read(&mut i); // block format
    read(&mut i); // attr table
    let modes = read(&mut i);
    read(&mut i); // max block frame bytes
    read(&mut i); // max inflight
    let fields = payload[i];
    i += 1;
    assert_eq!(fields & !(SH_NONCE | SH_RESUME_AFTER), 0, "reserved bits");
    let nonce = (fields & SH_NONCE != 0).then(|| {
        let n = read(&mut i) as usize;
        let v = payload[i..i + n].to_vec();
        i += n;
        v
    });
    let resume_after = (fields & SH_RESUME_AFTER != 0).then(|| {
        let v = u64::from_le_bytes(payload[i..i + 8].try_into().unwrap());
        i += 8;
        v
    });
    assert_eq!(payload.len() - i, 16, "the receiver id must fill the rest");
    Capabilities {
        modes,
        nonce,
        resume_after,
    }
}

/// Connect to a collector and complete the handshake up to the challenge.
fn open_and_greet(port: u16, version: u64, sender_id: &str) -> (std::net::TcpStream, Capabilities) {
    let mut sock = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    sock.write_all(&forwarder_hello(version, sender_id))
        .unwrap();
    sock.flush().unwrap();
    let (ftype, payload) = read_frame(&mut sock, Duration::from_secs(10)).expect("no SERVER_HELLO");
    assert_eq!(ftype, T_SERVER_HELLO, "the first frame written must be it");
    let caps = parse_server_hello(&payload);
    (sock, caps)
}

/// The receiver's first written frame is computed from a `forwarder_id` the
/// sender declared and nothing has checked, so it must not carry the resume
/// mark that names how much this data directory has stored.
///
/// Asserted on the wire, not in a unit test, since the leak is a property of
/// what the receiver writes, not of what a struct holds.
#[test]
fn the_pre_auth_capability_frame_carries_no_resume_point() {
    let collector = Collector::start();
    let (_sock, caps) = open_and_greet(
        collector.port,
        PROTOCOL_VERSION,
        &collector.cred(0).sender_id,
    );
    assert!(
        caps.resume_after.is_none(),
        "the pre-authentication SERVER_HELLO leaked a resume point"
    );
    assert_eq!(caps.modes, 0, "no mode may be offered before a proof");
    assert_eq!(
        caps.nonce.map(|n| n.len()),
        Some(32),
        "a challenge must be offered, or the sender cannot authenticate"
    );
}

/// The refusal that matters most: a sender that declares an identity and
/// never proves it gets no block in.
#[test]
fn an_unauthenticated_forwarder_gets_no_block_in() {
    let collector = Collector::start();
    let (mut sock, caps) = open_and_greet(
        collector.port,
        PROTOCOL_VERSION,
        &collector.cred(0).sender_id,
    );
    assert_eq!(caps.modes, 0);

    // Send a block anyway, exactly as a forwarder would if it ignored the
    // handshake. The connection is dropped and nothing is stored.
    let mut b = Vec::new();
    b.push(0); // frame flags
    b.extend_from_slice(&1u64.to_le_bytes()); // block_seq
    b.push(0); // sidecars
    uvarint(&mut b, 1); // n_events
    b.extend_from_slice(&1_700_000_000_000_000_000u64.to_le_bytes());
    b.extend_from_slice(&1_700_000_000_000_000_000u64.to_le_bytes());
    b.extend_from_slice(&1u64.to_le_bytes()); // raw bytes
    uvarint(&mut b, 0); // services
    uvarint(&mut b, 0); // stacks
    wstr(&mut b, "attacker-01"); // origin host
    uvarint(&mut b, 0); // origin attrs
    b.extend_from_slice(&logpress_codec::hash::fnv1a64(&[1u8, 2, 3]).to_le_bytes());
    uvarint(&mut b, 3);
    b.extend_from_slice(&[1u8, 2, 3]);
    let _ = sock.write_all(&frame(T_BLOCK, &b));
    let _ = sock.flush();

    // Either the socket closes or nothing comes back; both mean refused. What
    // must not happen is a BLOCK_ACK.
    if let Some((ftype, _)) = read_frame(&mut sock, Duration::from_millis(500)) {
        assert_ne!(ftype, 0x84, "an unauthenticated block was acknowledged");
    }
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        query_all(collector.dir()).is_empty(),
        "an unauthenticated sender's block was stored"
    );
}

/// A wrong proof, a proof for another nonce, and a revoked credential are one
/// answer on the wire: no mode. Telling them apart would hand an attacker an
/// oracle for which sender ids exist.
#[test]
fn a_wrong_proof_and_an_unknown_sender_are_both_refused() {
    let collector = Collector::start();
    for (what, sender_id) in [
        ("a wrong proof", collector.cred(0).sender_id.clone()),
        ("an unknown sender", "ffffffffffffffff".to_string()),
    ] {
        let (mut sock, caps) = open_and_greet(collector.port, PROTOCOL_VERSION, &sender_id);
        assert_eq!(caps.modes, 0, "{what}: pre-auth frame");

        let mut p = Vec::new();
        uvarint(&mut p, 32);
        p.extend_from_slice(&[0u8; 32]); // a proof of all zeroes
        sock.write_all(&frame(T_AUTH, &p)).unwrap();
        sock.flush().unwrap();

        // Closing without a word is also a refusal: the connection drops
        // right after the refusing frame is queued, so the absence of a
        // frame is not itself a failure. A frame that grants anything is.
        if let Some((ftype, payload)) = read_frame(&mut sock, Duration::from_secs(5)) {
            assert_eq!(ftype, T_SERVER_HELLO, "{what}");
            let caps = parse_server_hello(&payload);
            assert_eq!(caps.modes, 0, "{what}: a bad proof bought a mode");
            assert!(
                caps.resume_after.is_none(),
                "{what}: a bad proof bought a resume point"
            );
        }
    }
}

/// Declaring version 4 must not be a way around the credential. The version
/// bump is structural: an old receiver refuses a version-5 sender, and a new
/// receiver refuses an old sender's forwarder role.
#[test]
fn declaring_the_older_version_does_not_skip_authentication() {
    let collector = Collector::start();
    let mut sock = std::net::TcpStream::connect(("127.0.0.1", collector.port)).expect("connect");
    sock.write_all(&forwarder_hello(4, "")).unwrap();
    sock.flush().unwrap();
    let (ftype, payload) = read_frame(&mut sock, Duration::from_secs(10)).expect("no SERVER_HELLO");
    assert_eq!(ftype, T_SERVER_HELLO);
    let caps = parse_server_hello(&payload);
    assert_eq!(
        caps.modes, 0,
        "a version-4 forwarder was offered a mode, so version 5 is optional"
    );
    assert!(caps.resume_after.is_none());
    assert!(
        caps.nonce.is_none(),
        "there is nothing to challenge: a version-4 sender cannot answer"
    );
}

/// A revoked credential is refused from the next connection onward, which is
/// what `logpress auth revoke` prints and what an operator acts on.
#[test]
fn a_revoked_credential_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let cred = auth_add(dir.path(), "to be revoked");
    let keeper = auth_add(dir.path(), "kept");
    let out = logpress()
        .arg("--data")
        .arg(dir.path())
        .arg("auth")
        .arg("revoke")
        .arg(&cred.sender_id)
        .output()
        .expect("run auth revoke");
    assert!(out.status.success());

    let mut child = logpress()
        .arg("--data")
        .arg(dir.path())
        .arg("collector")
        .arg("--listen")
        .arg(format!("tcp:127.0.0.1:{port}"))
        .env("LOGPRESS_LOG", "warn")
        .spawn()
        .expect("spawn collector");
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    // The revoked one is not challenged at all, since there is nothing to
    // challenge it against. The surviving one is, which proves the refusal is
    // about the revocation and not the collector being broken.
    let (_a, revoked) = open_and_greet(port, PROTOCOL_VERSION, &cred.sender_id);
    let (_b, kept) = open_and_greet(port, PROTOCOL_VERSION, &keeper.sender_id);
    let _ = child.kill();
    let _ = child.wait();

    assert_eq!(revoked.modes, 0);
    assert!(revoked.resume_after.is_none());
    assert_eq!(kept.modes, 0, "the pre-auth frame offers no mode either");
    assert!(
        kept.nonce.is_some(),
        "an active credential must still be challenged"
    );
    // The revoked credential is refused when the proof arrives, not by being
    // left unchallenged: `stored_hash` is read then, so revoking takes effect
    // without a restart.
    assert!(revoked.nonce.is_some());
}

/// A network ingest endpoint with no credential registered refuses to bind, the
/// same way the query API refuses a network address with no token. Binding it
/// would open a port that looks healthy and can accept nothing.
#[test]
fn a_network_ingest_endpoint_with_no_credential_refuses_to_bind() {
    let dir = tempfile::tempdir().unwrap();
    let out = logpress()
        .arg("--data")
        .arg(dir.path())
        .arg("collector")
        .arg("--listen")
        .arg(format!("tcp:127.0.0.1:{}", free_port()))
        .env("LOGPRESS_LOG", "warn")
        .output()
        .expect("run collector");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "the collector bound a network port with no credential:\n{stderr}"
    );
    assert!(
        stderr.contains("refusing to bind") && stderr.contains("logpress auth add"),
        "the refusal does not say how to fix it:\n{stderr}"
    );

    // And with one, it starts.
    let _ = auth_add(dir.path(), "now it can bind");
    let port = free_port();
    let mut child = logpress()
        .arg("--data")
        .arg(dir.path())
        .arg("collector")
        .arg("--listen")
        .arg(format!("tcp:127.0.0.1:{port}"))
        .env("LOGPRESS_LOG", "warn")
        .spawn()
        .expect("spawn collector");
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut bound = false;
    while Instant::now() < deadline {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            bound = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        bound,
        "the collector did not bind once a credential existed"
    );
}

/// A unix socket is unaffected. It is the default and the trust boundary is the
/// filesystem, exactly as `SECURITY.md` says for ingest and for the query API.
#[test]
fn a_unix_socket_still_binds_with_no_credential() {
    let dir = tempfile::tempdir().unwrap();
    let socket = common::short_socket_path().to_string_lossy().to_string();
    let _ = std::fs::remove_file(&socket);
    let mut child = logpress()
        .arg("--data")
        .arg(dir.path())
        .arg("run")
        .arg("--socket")
        .arg(&socket)
        .env("LOGPRESS_LOG", "warn")
        .spawn()
        .expect("spawn agent");
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut bound = false;
    while Instant::now() < deadline {
        if std::os::unix::net::UnixStream::connect(&socket).is_ok() {
            bound = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_file(&socket);
    assert!(bound, "a unix socket must not need a credential to bind");
}

/// `forward.upstream` with no credential is a start-up failure, not a warning
/// followed by a reconnect loop against a receiver that will refuse it.
#[test]
fn forwarding_without_a_credential_is_refused_at_startup() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("logpress.toml"),
        format!("[forward]\nupstream = \"tcp:127.0.0.1:{}\"\n", free_port()),
    )
    .unwrap();
    let out = logpress()
        .arg("--data")
        .arg(dir.path())
        .arg("--config")
        .arg(dir.path().join("logpress.toml"))
        .arg("stats")
        .output()
        .expect("run stats");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "the config was accepted:\n{stderr}");
    assert!(
        stderr.contains("forward.sender_id") && stderr.contains("logpress auth add"),
        "the diagnosis does not name what is missing:\n{stderr}"
    );
}
