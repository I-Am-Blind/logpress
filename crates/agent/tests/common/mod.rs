//! Shared harness for the integration tests.
//!
//! Every file in `tests/` drives the shipped binary. No child process may
//! inherit a `LOGPRESS_*` variable, since `logpress` reads those from the
//! environment and a contributor with one exported would get failures the
//! code under test can't explain. Build every command with [`logpress()`]
//! and that holds by construction, even for variables added later.
//!
//! Not here: the hand-written frame encoders in `e2e.rs`. They're a second
//! implementation of `docs/WIRE.md`, kept separate so they can disagree
//! with the real one when it drifts.

// Each test binary compiles this module and uses a different slice of it.
#![allow(dead_code)]

use std::io::Read;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

/// A socket path short enough for `sun_path`, unique to this process and call.
///
/// Uses `/tmp`, not the test's temporary directory: a tempdir path plus a
/// filename routinely exceeds the 104-byte `sun_path` limit on macOS, and
/// the failure is an opaque `bind` error that names nothing.
pub fn short_socket_path() -> PathBuf {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    PathBuf::from(format!(
        "/tmp/lp-t{}-{}.sock",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ))
}

/// ACK frame type, needed to recognise one in [`wait_for_ack`].
const T_ACK: u8 = 0x81;

/// The binary this test run built.
pub fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_logpress")
}

/// A `Command` for the shipped binary with the environment scrubbed.
///
/// Use this instead of `Command::new(bin())` everywhere. Any `LOGPRESS_*`
/// setting a test needs is then set explicitly on top, and outranks nothing
/// but the defaults.
pub fn logpress() -> Command {
    let mut c = Command::new(bin());
    scrub(&mut c);
    c
}

/// Remove every inherited `LOGPRESS_*` variable from a command.
///
/// By prefix, not by list: a fixed list of names silently stops covering a
/// setting added later. A prefix cannot fall behind.
pub fn scrub(cmd: &mut Command) {
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("LOGPRESS_") {
            cmd.env_remove(&key);
        }
    }
}

/// How long [`stats`] waits out a store that is still being created.
///
/// Generous: the window it covers is under a millisecond on an idle
/// machine, but this is sized for a machine running the whole suite. A
/// genuinely broken store pays it once before the test fails.
const HALF_CREATED_STORE_BUDGET: Duration = Duration::from_secs(5);

/// `logpress stats --json` against a data directory.
///
/// Read-only, so it's safe to call while an agent holds the directory, which
/// is how the convergence helpers below watch a live agent.
///
/// Retries one specific failure: a day file is created by opening
/// `logs-YYYYMMDD.db` and only then applying its schema, so for a moment it
/// is a valid SQLite database with no `blocks` table. A reader hitting that
/// window gets `no such table: blocks` from a healthy agent still storing
/// events. Anything else fails at once.
///
/// Not retried: a successful reading of zero events, which is itself an
/// answer that tests reading a killed agent's survivors depend on getting.
pub fn stats(dir: &Path) -> serde_json::Value {
    stats_within(dir, HALF_CREATED_STORE_BUDGET)
}

/// [`stats`] with the patience named, for the tests that pin how it runs out.
pub fn stats_within(dir: &Path, budget: Duration) -> serde_json::Value {
    let deadline = Instant::now() + budget;
    loop {
        let out = logpress()
            .arg("--data")
            .arg(dir)
            .arg("stats")
            .arg("--json")
            .output()
            .expect("run stats");
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        if out.status.success() {
            return serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
                panic!(
                    "stats was not JSON: {e}\nstdout: {}\nstderr: {stderr}",
                    String::from_utf8_lossy(&out.stdout),
                )
            });
        }
        if !stderr.contains("no such table") {
            panic!(
                "stats failed on {}: {stderr}\nstdout: {}",
                dir.display(),
                String::from_utf8_lossy(&out.stdout)
            );
        }
        if Instant::now() >= deadline {
            panic!(
                "{} still holds a store with a table missing after {:?}: {stderr}\n\
                 A day file without its tables is what a store looks like for the moment \
                 the writer is creating one, and that moment does not last seconds -- so \
                 this file is not being created, it is broken. The directory holds:\n{}",
                dir.display(),
                budget,
                listing(dir),
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Every file in a data directory with its size, for a failure message.
fn listing(dir: &Path) -> String {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return format!("  {} could not be listed", dir.display());
    };
    let mut lines: Vec<String> = entries
        .filter_map(|e| e.ok())
        .map(|e| {
            let size = e.metadata().map(|m| m.len().to_string());
            format!(
                "  {} ({} bytes)",
                e.file_name().to_string_lossy(),
                size.as_deref().unwrap_or("unreadable")
            )
        })
        .collect();
    lines.sort();
    lines.join("\n")
}

/// Every counter the store holds, by name.
///
/// Read straight out of the store, not through `stats --json`: these tests
/// are about what the writer recorded, not how a command prints it.
/// Read-only, so it's safe against a directory a live agent owns.
pub fn counters(dir: &Path) -> std::collections::HashMap<String, u64> {
    let db = dir.join("meta.db");
    let conn = rusqlite::Connection::open_with_flags(
        &db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )
    .unwrap_or_else(|e| panic!("open {} read-only: {e}", db.display()));
    let mut q = conn
        .prepare("SELECT name, value FROM counters")
        .expect("counters table");
    let rows = q
        .query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64))
        })
        .expect("read counters");
    rows.map(|r| r.expect("counter row")).collect()
}

/// One counter, or zero when it has never been written.
pub fn counter(dir: &Path, name: &str) -> u64 {
    counters(dir).get(name).copied().unwrap_or(0)
}

/// What the harness allows one test before it terminates it: `slow-timeout`
/// `period = "30s"` times `terminate-after = 4`, from `.config/nextest.toml`.
pub const HARNESS_KILL: Duration = Duration::from_secs(120);

/// All the waiting one test may do: [`HARNESS_KILL`] minus room for setup.
///
/// Covers a whole test's waiting, not one wait's, since the harness kills
/// the test, not a wait. A test that waits more than once (some do, up to
/// three times) takes the deadline once at its first wait, and every later
/// wait shares what's left.
///
/// Far above what healthy code needs: the slowest healthy test here is 6s
/// and nothing else clears 2s. Crossing it means failing with "reached only
/// 300 of 1000" instead of nextest's bare `TIMEOUT`.
pub const WAIT_CEILING: Duration = Duration::from_secs(90);

/// The largest no-progress budget a caller of [`wait_for_events`] may ask for.
///
/// Strictly under [`WAIT_CEILING`], so a wait that never moves fails with
/// the stall message, not the ceiling one: a stall means the writer is
/// broken, the ceiling means the machine is slow, and mixing the two up
/// loses that distinction.
pub const NO_PROGRESS_MAX: Duration = Duration::from_secs(60);

/// When this test process first started waiting for anything.
///
/// See [`WAIT_CEILING`] for why the deadline is shared, not restarted per
/// wait. Measured from the first wait, not process start (not portably
/// available), so setup time is charged against the harness's kill instead
/// of the ceiling, erring toward letting a slow machine finish.
pub fn waiting_since() -> Instant {
    use std::sync::OnceLock;
    static T: OnceLock<Instant> = OnceLock::new();
    *T.get_or_init(Instant::now)
}

/// Poll `stats` until the store holds `want` events, and return the reading
/// that satisfied it. Panics with `what` and the last reading on timeout.
///
/// Blocks seal on a timer, so "the agent ACKed it" and "the store reports
/// it" are separated by an interval no test should hard-code a sleep for.
/// Takes a directory, not an [`Agent`], so it works against a store some
/// other process owns.
pub fn wait_for_events(dir: &Path, want: u64, timeout: Duration, what: &str) -> serde_json::Value {
    // `timeout` bounds time WITHOUT PROGRESS; [`WAIT_CEILING`] bounds the
    // whole wait. The two differ: "the writer is broken" against "the
    // machine is busy", which a single fixed deadline can't tell apart.
    //
    // Scaling the budget by a measured probe doesn't work either: a
    // `logpress stats` call costs about the same idle or during a full
    // `cargo build`, since process spawn and opening SQLite aren't what a
    // compile starves. The probe can't see the condition a busy machine
    // creates.
    //
    // Refused, not clamped: a caller asking for more than the harness will
    // sit through wants a budget that can never fire, and silently
    // shrinking it would make the call site look more patient than it is.
    assert!(
        timeout <= NO_PROGRESS_MAX,
        "{what}: a {timeout:?} no-progress budget is above NO_PROGRESS_MAX ({NO_PROGRESS_MAX:?}), \
         so the harness would kill this test before the wait could say what it reached"
    );
    let ceiling = waiting_since() + WAIT_CEILING;
    let mut best = 0u64;
    let mut moved = Instant::now();
    loop {
        let s = stats(dir);
        let have = s["events"].as_u64().unwrap_or(0);
        if have >= want {
            return s;
        }
        if have > best {
            best = have;
            moved = Instant::now();
        }
        assert!(
            moved.elapsed() < timeout,
            "{what}: stalled at {best} of {want} for {timeout:?}: {s}"
        );
        assert!(
            Instant::now() < ceiling,
            "{what}: reached only {best} of {want} before this test's {WAIT_CEILING:?} of \
             waiting ran out: {s}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Connect, retrying until the agent is actually accepting.
///
/// Waiting for the socket *file* is not enough: `bind(2)` creates the
/// filesystem entry but connections are refused until `listen(2)` runs, so a
/// file-existence check races. Real clients retry with backoff for the same
/// reason; the harness has to as well.
pub fn connect(socket: &Path) -> UnixStream {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match UnixStream::connect(socket) {
            Ok(s) => return s,
            Err(e) => {
                assert!(
                    Instant::now() < deadline,
                    "agent never accepted a connection: {e}"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

/// Read frames until an ACK arrives or the deadline passes.
pub fn wait_for_ack(sock: &mut UnixStream, want_seq: u64) -> bool {
    // Thirty seconds, not five: an ACK waits for a real `fsync`, and `cargo
    // test` runs this file's tests alongside every other file spawning its
    // own `logpress` processes, which leaves little room to spare.
    //
    // The read timeout is shorter than the deadline, so a stalled socket is
    // retried instead of ending the wait early.
    //
    // A budget of TOTAL time, not time without progress: an ACK either
    // arrives or doesn't, so there's no partial reading to watch move.
    // Comfortably inside [`WAIT_CEILING`], since a test that uses up this
    // budget still has to be alive afterward to say so.
    const BUDGET: Duration = Duration::from_secs(30);
    sock.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let deadline = Instant::now() + BUDGET;
    while Instant::now() < deadline {
        match sock.read(&mut chunk) {
            Ok(0) => return false,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            // A timeout is not a failure; anything else is.
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue
            }
            Err(_) => return false,
        }
        let mut pos = 0;
        while buf.len() >= pos + 4 {
            let len = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
            if buf.len() < pos + 4 + len {
                break;
            }
            let ftype = buf[pos + 5];
            if ftype == T_ACK {
                let seq = u64::from_le_bytes(buf[pos + 6..pos + 14].try_into().unwrap());
                if seq >= want_seq {
                    return true;
                }
            }
            pos += 4 + len;
        }
        buf.drain(..pos);
    }
    false
}

/// A running `logpress run`, killed when it goes out of scope.
///
/// The data directory is a parameter, not always a fresh temporary one,
/// since durability is only testable across two sequential agents over the
/// same directory. Two live agents can't share one: the store takes an
/// exclusive `flock`, and the second would refuse to start.
pub struct Agent {
    child: Option<Child>,
    dir: PathBuf,
    socket: PathBuf,
    /// Kept alive for the agent's lifetime when the directory is owned here.
    _tmp: Option<tempfile::TempDir>,
    /// Where the child's stderr is redirected, so a test can quote it.
    stderr_path: PathBuf,
}

impl Agent {
    /// Start against a fresh temporary directory that dies with the agent.
    pub fn start() -> Agent {
        let tmp = tempfile::tempdir().unwrap();
        let mut agent = Agent::spawn(tmp.path());
        agent._tmp = Some(tmp);
        agent
    }

    /// Start against a directory the caller owns and outlives the agent, so a
    /// later agent can be pointed at the same store.
    pub fn start_in(dir: &Path) -> Agent {
        Agent::spawn(dir)
    }

    /// Start against a caller-owned directory, with a hook to add flags or
    /// environment before the process is spawned.
    ///
    /// Runs after the standard setup, so it can override any of it.
    pub fn start_with(dir: &Path, customise: impl FnOnce(&mut Command)) -> Agent {
        Agent::spawn_with(dir, customise)
    }

    fn spawn(dir: &Path) -> Agent {
        Agent::spawn_with(dir, |_| {})
    }

    fn spawn_with(dir: &Path, customise: impl FnOnce(&mut Command)) -> Agent {
        // Short by construction: a socket path over SUN_LEN (104 on macOS)
        // fails to bind, and a temporary directory is already most of it.
        let socket = short_socket_path();
        let mut cmd = logpress();
        cmd.arg("--data")
            .arg(dir)
            .arg("run")
            .arg("--socket")
            .arg(&socket)
            // Seal quickly so the test does not wait on the 5s default.
            .env("LOGPRESS_BLOCK_MAX_AGE_MS", "200")
            // Keep what the test wrote, whatever date it carries.
            //
            // Fixtures often stamp events from a fixed past base, so the same
            // corpus ingests to the same bytes every run. That base is years
            // older than the 30-day default, so retention's first pass would
            // otherwise delete the whole day file right after it's written.
            //
            // A test that is about retention overrides this back to a real
            // limit; see `query_cache::a_day_that_was_expired_and_written_again`.
            .env("LOGPRESS_RETENTION_MAX_AGE_DAYS", "0")
            .env("LOGPRESS_LOG", "warn");
        // Captured to a file, not a pipe: an undrained pipe fills and blocks
        // the agent, and these tests run it for many seconds.
        let stderr_path = socket.with_extension("stderr");
        let log = std::fs::File::create(&stderr_path).expect("create the stderr log");
        cmd.stderr(std::process::Stdio::from(log));
        customise(&mut cmd);
        let child = cmd.spawn().expect("spawn logpress");
        let agent = Agent {
            child: Some(child),
            dir: dir.to_path_buf(),
            socket,
            _tmp: None,
            stderr_path,
        };
        // Prove it is accepting, not merely that the file exists. Built first
        // so a probe that never succeeds still reaps the child.
        drop(agent.connect());
        agent
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Open a connection to this agent, retrying until it accepts.
    pub fn connect(&self) -> UnixStream {
        connect(&self.socket)
    }

    /// Whatever the agent has written to stderr so far, for a failure message.
    ///
    /// Only available when the caller piped stderr; otherwise empty. Some
    /// failures are reported by the agent and nowhere else, so a test that
    /// can't see this can only say "nothing happened".
    pub fn stderr_so_far(&self) -> String {
        std::fs::read_to_string(&self.stderr_path).unwrap_or_default()
    }

    /// SIGTERM and reap, the way an operator stops an agent.
    ///
    /// The shutdown path seals the open block and writes the ingest counters
    /// out, so this is what makes "what did it store" and "what did it drop"
    /// answerable without waiting on a timer. [`Agent::kill`] is the opposite
    /// case, for tests about crashing. Idempotent, so `Drop` stays safe.
    pub fn stop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        // SAFETY: `child` is a process this harness spawned and has not yet
        // reaped, so the pid cannot have been reused.
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
        child.wait().expect("reap the agent");
    }

    /// SIGKILL and reap, with no chance to seal or shut down cleanly. Idempotent,
    /// so `Drop` is still safe afterwards.
    pub fn kill(&mut self) {
        if let Some(mut child) = self.child.take() {
            child.kill().expect("kill the agent");
            child.wait().expect("reap the agent");
        }
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        // The socket lives outside the temporary directory, so nothing else
        // would remove it.
        let _ = std::fs::remove_file(&self.socket);
        let _ = std::fs::remove_file(&self.stderr_path);
    }
}

/// A store whose blocks each carry several hosts, the way a collector's do.
///
/// `--host` selects on the `host.name` of an event's resource. A forwarding
/// agent stamps that attribute on everything it sends, but the query path
/// never asks where a resource came from, and an OTLP export carries the
/// attribute directly: one process writes the shape several would, and the
/// fixture stays deterministic.
///
/// Hosts are written one after another, not interleaved: that's the
/// arrangement a page taken from one end of a block gets wrong, with the
/// first rows one host's and the last another's. Two blocks, since a page
/// filled from the wrong end of one block and a page filled across two are
/// different mistakes.
///
/// Every event is stamped a minute into the past, so any `--since` older
/// than that holds the whole store and no `--until` is needed.
pub fn multi_host_store(dir: &Path, hosts: &[&str], per_host: usize) {
    // Exports, and therefore blocks: `LOGPRESS_BLOCK_EVENTS` is set to exactly
    // one export, so where the blocks divide does not depend on the seal timer.
    const BLOCKS: usize = 2;
    const MINUTE_NS: u64 = 60_000_000_000;

    let otlp = short_socket_path().with_extension("otlp");
    let _ = std::fs::remove_file(&otlp);
    let per_block = hosts.len() * per_host;
    let mut agent = Agent::start_with(dir, |c| {
        c.arg("--otlp-listen")
            .arg(format!("unix:{}", otlp.display()));
        c.env("LOGPRESS_BLOCK_EVENTS", per_block.to_string());
    });

    let base = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is after 1970")
        .as_nanos() as u64
        - MINUTE_NS;
    for block in 0..BLOCKS {
        let resources: Vec<serde_json::Value> = hosts
            .iter()
            .enumerate()
            .map(|(h, host)| {
                let records: Vec<serde_json::Value> = (0..per_host)
                    .map(|i| {
                        let n = block * per_block + h * per_host + i;
                        let ts = (base + n as u64 * 1_000_000).to_string();
                        serde_json::json!({
                            "timeUnixNano": ts,
                            "observedTimeUnixNano": ts,
                            "severityNumber": if i % 4 == 0 { 17 } else { 9 },
                            "body": {"stringValue":
                                format!("{host} handled request {n} for tenant {i} cleanly")},
                        })
                    })
                    .collect();
                serde_json::json!({
                    "resource": {"attributes": [
                        {"key": "service.name", "value": {"stringValue": "checkout"}},
                        {"key": "host.name", "value": {"stringValue": host}}
                    ]},
                    "scopeLogs": [{"scope": {"name": "app"}, "logRecords": records}],
                })
            })
            .collect();
        post_otlp_logs(
            &otlp,
            &serde_json::json!({"resourceLogs": resources}).to_string(),
        );
    }

    wait_for_events(
        dir,
        (BLOCKS * per_block) as u64,
        Duration::from_secs(30),
        "the multi-host corpus never reached the store",
    );
    // SIGTERM, not SIGKILL: the queries that follow read a store no process
    // owns, the state an operator queries.
    agent.stop();
    let _ = std::fs::remove_file(&otlp);
}

/// Post one OTLP/JSON export and insist on the 200 that means it is durable.
pub fn post_otlp_logs(sock: &Path, body: &str) {
    use std::io::Write;
    let mut s = connect(sock);
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let head = format!(
        "POST /v1/logs HTTP/1.1\r\nHost: t\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).unwrap();
    s.write_all(body.as_bytes()).unwrap();
    s.flush().unwrap();
    let mut reply = Vec::new();
    let mut byte = [0u8; 1];
    while !reply.ends_with(b"\r\n\r\n") {
        assert!(
            s.read(&mut byte).expect("read the response") > 0,
            "the agent closed before answering the export"
        );
        reply.push(byte[0]);
    }
    let reply = String::from_utf8_lossy(&reply);
    assert!(
        reply.starts_with("HTTP/1.1 200"),
        "OTLP export was refused: {reply}"
    );
}
