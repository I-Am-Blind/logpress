//! Is the writer still turning? The one question nothing outside `logpress
//! run` could ask.
//!
//! `/healthz`, `/readyz` and `/metrics` also exist on `logpress query-server`,
//! a different process that opens the store read-only and takes no writer
//! lock. That probe is the liveness of something that reads the store; this
//! one is the liveness of the writer itself.
//!
//! The probe puts a message through the writer's own inbox and waits for the
//! answer. A completed round trip means the writer has drained everything
//! queued ahead of it, which is what ingest actually depends on: every
//! record arrives through that one `mpsc` channel. A timestamp the writer
//! touched each tick would only prove it reached that line, not that it
//! drains. The round trip's latency is also the writer's real queue latency,
//! so the signal degrades before it fails ([`RunHealth::readiness`]).
//!
//! The marker is an empty OTLP export ([`Msg::Otlp`] with no groups):
//! `Writer::handle_otlp` answers it before the write-ahead log and before the
//! store, so the probe touches no file and cannot fail because the disk is
//! full. The write path holds the same constraint from the other side: it
//! must not fail-stop when the disk fills, so this module's own counters live
//! in atomics in this process's memory, not in `meta.db`.
//!
//! Liveness and readiness ask different questions. `/healthz` fails only when
//! no round trip has completed for [`LIVENESS_STALE`]: a writer that is
//! deadlocked or wedged is what a restart fixes. A full disk is not: the
//! writer keeps turning, `write_block` fails fast, and the round trip comes
//! back on time, so `/healthz` stays green. `/readyz` fails sooner, at
//! [`READINESS_STALE`], or when [`StoreStall`] says the store is refusing
//! writes; both mean "don't send records here" and both recover on their
//! own. [`logpress_query::health::LIVE_BODY`] makes the same argument for the
//! split.
//!
//! This listener is separate from [`crate::otlp_receiver::http`]: it is off
//! whenever OTLP/HTTP is unconfigured, it needs its own bind address
//! (loopback, not the exporter fleet's), and it must not share ingest's
//! accept loop or connection budget, or a flood that exhausts those would get
//! the probe refused and read as a dead process.
//!
//! The round trip runs on a timer, not on request, so a wedged writer can't
//! make the endpoint hang: the handler only ever reads three atomics.
//!
//! [`StoreStall`] is a separate signal from the round trip, on its own
//! handle, not a field on [`RunHealth`], because it exists before `RunHealth`
//! does (the writer is constructed before `run` knows whether a probe was
//! asked for) and starts answering before `RunHealth`'s clock does. It
//! reports what `logpress_data_dir_free_bytes` cannot: that gauge only says
//! the disk is filling, while a quota or a read-only remount can stall writes
//! without moving it at all.
//!
//! No authentication: there is none in `run` to inherit, and this only serves
//! the build version, uptime, two counters, whether the store is accepting
//! writes, and the free space on one directory. Bind it to loopback or the
//! supervisor's interface; see `SECURITY.md`.

use anyhow::Result;
use logpress_ingest::Msg;
use logpress_ingest::StoreStall;
use logpress_query::health;
use logpress_wire::http1 as http;
use logpress_wire::transport;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot, Semaphore};
// `tokio`'s clock, not the standard library's, for the reason
// `logpress_wire::http1` gives at its own import of it: the two agree in a
// running agent and differ under `tokio::time::pause`, which lets the tests
// below assert on a thirty-second staleness window without waiting for it.
use tokio::time::Instant;

/// How often a marker goes through the writer's queue.
///
/// One second: the writer already wakes ten times a second for the group
/// commit, and this carries an empty export answered before any file is
/// touched. Thirty samples inside [`LIVENESS_STALE`], so one slow round trip
/// isn't the whole verdict.
pub(crate) const PROBE_INTERVAL: Duration = Duration::from_secs(1);

/// How long without a completed round trip before the writer is called wedged.
///
/// Shares [`crate::otlp_receiver::admit::DURABILITY_WAIT`] instead of a
/// second constant for the same judgement, so the two can't drift apart.
/// Also long enough to sit above a supervisor's own retry multiplier:
/// Kubernetes' default `failureThreshold` of 3 turns it into ninety seconds
/// before a kill.
const LIVENESS_STALE: Duration = crate::otlp_receiver::admit::DURABILITY_WAIT;

/// How far behind its queue the writer may be and still be worth sending
/// records to.
///
/// Shares [`crate::otlp_receiver::admit::QUEUE_WAIT`]: that's how long an
/// OTLP export waits for queue space before being told to retry. Past that,
/// exporters are already being refused, so a load balancer taking this
/// instance out of rotation just matches what ingest is already doing.
const READINESS_STALE: Duration = crate::otlp_receiver::admit::QUEUE_WAIT;

/// What `/healthz` and `/readyz` say when the answer is yes: two different
/// claims (a process worth keeping, and one worth sending records to), so two
/// words, not one shared constant.
const ALIVE_BODY: &str = "alive";
const READY_BODY: &str = "ready";

/// Why this agent is not worth sending records to.
///
/// Two conditions, not one flag: they call for different actions, and an
/// operator reading a 503 body shouldn't have to guess which one applies.
/// One is a queue to wait out, the other a disk to go fix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NotReady {
    /// The writer is this far behind its queue.
    Behind(Duration),
    /// The store is refusing writes. A full disk, a quota, or a read-only
    /// remount; the writer is still turning and `/healthz` is still green.
    StoreStalled,
}

/// Everything the probe knows, in memory, published by the task in
/// [`watch_writer`] and read by the endpoint.
///
/// Nothing here is derived from the store; see the module doc. Times are
/// milliseconds since [`started`], so the whole thing is three `AtomicU64`s
/// and no lock: a probe that has to take a lock to answer has a way to stop
/// answering.
///
/// [`started`]: RunHealth::started
#[derive(Debug)]
pub(crate) struct RunHealth {
    /// When this process began probing. Every other time here is relative to
    /// it.
    started: Instant,
    /// Round trips completed. Only ever increases, so a scraper may `rate()`
    /// it, and a flat rate is the alert.
    progress: AtomicU64,
    /// Milliseconds after [`RunHealth::started`] at which the last round trip
    /// completed. Zero before the first one, so `since_progress` measures
    /// from process start instead of reporting "never".
    progress_at_ms: AtomicU64,
    /// How long the last completed round trip took: the writer's queue
    /// latency.
    rtt_ms: AtomicU64,
    /// The writer's own verdict on whether the store is accepting writes.
    ///
    /// Held, not owned: the writer created it and is the only thing that
    /// writes to it. See [`StoreStall`].
    store_stall: StoreStall,
    liveness_stale: Duration,
    readiness_stale: Duration,
}

impl RunHealth {
    /// The shipped thresholds, reporting the store through `store_stall`.
    pub(crate) fn new(store_stall: StoreStall) -> RunHealth {
        RunHealth::with_thresholds(store_stall, LIVENESS_STALE, READINESS_STALE)
    }

    /// The same thing with the two windows given directly, for tests that
    /// cannot wait thirty seconds to watch a verdict change. The same escape
    /// hatch `Metrics::with_window` in [`logpress_query::health`] exists for.
    fn with_thresholds(
        store_stall: StoreStall,
        liveness_stale: Duration,
        readiness_stale: Duration,
    ) -> RunHealth {
        RunHealth {
            started: Instant::now(),
            progress: AtomicU64::new(0),
            progress_at_ms: AtomicU64::new(0),
            rtt_ms: AtomicU64::new(0),
            store_stall,
            liveness_stale,
            readiness_stale,
        }
    }

    /// Record one completed round trip. Called from the one probing task, so
    /// the three stores cannot interleave with each other.
    fn note_progress(&self, rtt: Duration) {
        self.rtt_ms.store(rtt.as_millis() as u64, Ordering::Relaxed);
        self.progress_at_ms
            .store(self.started.elapsed().as_millis() as u64, Ordering::Relaxed);
        self.progress.fetch_add(1, Ordering::Relaxed);
    }

    /// Round trips completed so far.
    fn progress(&self) -> u64 {
        self.progress.load(Ordering::Relaxed)
    }

    /// How long since the writer last answered.
    ///
    /// Measured from process start until the first round trip completes, so an
    /// agent whose writer never turned at all goes stale on the same clock as
    /// one whose writer stopped later. Reporting "never" as a healthy zero is
    /// the failure this module exists to prevent.
    fn since_progress(&self) -> Duration {
        let now = self.started.elapsed();
        let at = Duration::from_millis(self.progress_at_ms.load(Ordering::Relaxed));
        now.saturating_sub(at)
    }

    /// The last round trip's duration, or zero before there has been one.
    fn round_trip(&self) -> Duration {
        Duration::from_millis(self.rtt_ms.load(Ordering::Relaxed))
    }

    fn uptime(&self) -> Duration {
        self.started.elapsed()
    }

    /// `None` when the writer is turning; `Some(age)` when it has not answered
    /// for [`LIVENESS_STALE`], with how long it has been.
    fn liveness(&self) -> Option<Duration> {
        let age = self.since_progress();
        (age >= self.liveness_stale).then_some(age)
    }

    /// Whether the store was refusing writes as of the writer's last tick.
    fn store_stalled(&self) -> bool {
        self.store_stall.stalled()
    }

    /// `None` when this agent is worth sending records to; otherwise why not.
    ///
    /// The queue is judged first: a writer that hasn't answered for
    /// [`READINESS_STALE`] also hasn't refreshed [`StoreStall`] for that
    /// long, so reporting the queue reports the fresher fact, and it names
    /// the condition a full disk cannot produce.
    fn readiness(&self) -> Option<NotReady> {
        let age = self.since_progress();
        if age >= self.readiness_stale {
            return Some(NotReady::Behind(age));
        }
        self.store_stalled().then_some(NotReady::StoreStalled)
    }
}

/// Why a round trip did not complete.
enum Outcome {
    /// The writer answered.
    Answered,
    /// The queue is closed or the writer dropped the responder, which happens
    /// only on shutdown. There is nothing further to probe.
    Gone,
    /// The deadline passed with no answer. This is the interesting one and it
    /// is recorded by *not* moving [`RunHealth::progress_at_ms`].
    NoAnswer,
}

/// Send markers through the writer's queue for as long as the process lives.
///
/// Returns when the queue closes, which is shutdown. Every failure short of
/// that leaves the state alone: the verdict is the *age* of the last success,
/// so a probe that never returns and a probe that could not be sent are the
/// same fact and neither needs its own flag.
pub(crate) async fn watch_writer(
    tx: mpsc::Sender<Msg>,
    budget: Arc<Semaphore>,
    state: Arc<RunHealth>,
    interval: Duration,
) {
    // The same backoff the writer's own disk-full reporting uses: a wedged
    // writer prints nothing itself, so these are the only lines anyone gets,
    // and one line per attempt would be a second problem on its own.
    let mut stall = logpress_util::stall::Stall::new();
    let mut iv = tokio::time::interval(interval);
    // Delay, not Burst: missed ticks after a stall aren't worth catching up
    // on, and firing a dozen markers at a writer that just started answering
    // would measure the queue this just built.
    iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        iv.tick().await;
        let began = Instant::now();
        // One deadline over the whole exchange, not one per step: the
        // acquire, the send and the wait all fail the same way from outside
        // (no answer), and the writer is the only thing that frees a permit
        // or a queue slot.
        let outcome =
            match tokio::time::timeout(state.liveness_stale, round_trip(&tx, &budget)).await {
                Ok(o) => o,
                Err(_) => Outcome::NoAnswer,
            };
        match outcome {
            Outcome::Answered => {
                state.note_progress(began.elapsed());
                if let Some(r) = stall.recovered() {
                    tracing::info!(
                        failures = r.failures,
                        stalled_secs = r.elapsed.as_secs(),
                        "the writer is answering again after {} and {} unanswered probe(s)",
                        logpress_util::time::format_duration(r.elapsed.as_nanos() as u64),
                        r.failures,
                    );
                }
            }
            Outcome::Gone => return,
            Outcome::NoAnswer => {
                if let Some(f) = stall.failed() {
                    tracing::error!(
                        consecutive = f.consecutive,
                        stalled_secs = f.elapsed.as_secs(),
                        "the writer thread has not answered for {}; nothing this agent \
                         accepts is being stored. This is not a full disk — that failure \
                         answers on time and is reported separately — it is the writer \
                         thread itself not draining its queue.",
                        logpress_util::time::format_duration(f.elapsed.as_nanos() as u64),
                    );
                }
            }
        }
    }
}

/// One marker through the writer's inbox, and the answer back.
///
/// The permit comes from the ingest byte budget: permits are released when
/// the writer drops the message it was holding, so a budget that never frees
/// a permit is a writer that isn't draining. Taking one costs
/// [`crate::net::listener::frame_weight`] of an empty payload, one permit out
/// of a budget whose default is sixty-four megabytes.
async fn round_trip(tx: &mpsc::Sender<Msg>, budget: &Arc<Semaphore>) -> Outcome {
    let permit = match budget.clone().acquire_owned().await {
        Ok(p) => p,
        // Closed. Nothing acquires from this again.
        Err(_) => return Outcome::Gone,
    };
    let (done, wait) = oneshot::channel();
    let msg = Msg::Otlp {
        // Empty, and never read: `handle_otlp` answers an empty export before
        // it reaches the write-ahead log. `a_round_trip_stores_nothing` holds
        // that true.
        raw: Vec::new(),
        export: logpress_otlp::Export::default(),
        done,
        permit,
    };
    if tx.send(msg).await.is_err() {
        return Outcome::Gone;
    }
    match wait.await {
        Ok(_) => Outcome::Answered,
        // The writer dropped the responder without answering, which it does
        // only on the way down.
        Err(_) => Outcome::Gone,
    }
}

/// What the endpoint needs to answer, beyond the health itself.
pub(crate) struct State {
    pub health: Arc<RunHealth>,
    /// The data directory, for the one number that is a syscall, not an
    /// atomic.
    pub dir: PathBuf,
    /// This build, for `logpress_build_info`.
    pub version: &'static str,
}

/// The probe listener. A sibling of [`crate::otlp_receiver::http::Server`] and
/// [`logpress_query::api::Server`], over the same endpoint machinery, which is
/// what lets it be tested over `memory:` with no port and no socket file.
pub(crate) struct Server {
    inner: transport::Listener,
}

impl Server {
    pub(crate) async fn bind(ep: &transport::Endpoint) -> Result<Self> {
        Ok(Server {
            inner: transport::Listener::bind(ep).await?,
        })
    }

    pub(crate) fn describe(&self) -> String {
        self.inner.describe()
    }

    /// Accept forever. There is no connection cap here, unlike
    /// [`crate::net::listener`]: what bounds a caller is
    /// [`http::IDLE_TIMEOUT`] and [`http::HEAD_TIMEOUT`] inside `read_head`.
    /// A cap on this port has a failure mode the others don't: a supervisor
    /// whose probes leak connections would be refused, read that as a dead
    /// agent, and kill a healthy process.
    pub(crate) async fn serve(mut self, state: Arc<State>) -> Result<()> {
        loop {
            let stream = match self.inner.accept().await {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!("probe accept failed: {e}");
                    continue;
                }
            };
            let state = state.clone();
            tokio::spawn(async move {
                if let Err(e) = serve_conn(stream, state).await {
                    tracing::debug!("probe connection ended: {e}");
                }
            });
        }
    }
}

async fn serve_conn<S>(stream: S, state: Arc<State>) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (mut rd, mut wr) = tokio::io::split(Box::pin(stream));
    // Whatever of the next request arrived alongside this one, so keep-alive
    // does not drop a pipelined request on the floor. The same buffer
    // `crate::otlp_receiver::http::serve_conn` keeps, for the same reason.
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    loop {
        let head_len = match http::read_head(&mut rd, &mut buf).await? {
            Some(n) => n,
            None => return Ok(()),
        };
        let head = match http::parse_head(&buf[..head_len]) {
            Ok(h) => h,
            Err((code, msg)) => {
                http::respond_status(&mut wr, code, msg, false).await?;
                return Ok(());
            }
        };
        buf.drain(..head_len);
        // Nothing here has a body, so nothing has to be drained before the
        // connection can be reused. A request that arrives with one is
        // refused, not read: this port must answer even while other things
        // are failing.
        if head.content_length.unwrap_or(0) > 0 || head.chunked {
            http::respond_status(&mut wr, 400, "these endpoints take no body", false).await?;
            return Ok(());
        }
        answer(&mut wr, &head, &state).await?;
        if !head.keep_alive {
            return Ok(());
        }
    }
}

/// Route one request. Every answer is read out of memory except
/// `logpress_data_dir_free_bytes`, which is one `statvfs`.
async fn answer<W>(wr: &mut W, head: &http::Head, state: &State) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    if head.method != "GET" {
        return http::respond_status(wr, 405, "GET only", head.keep_alive).await;
    }
    match head.path.as_str() {
        "/healthz" => match state.health.liveness() {
            None => http::respond_status(wr, 200, ALIVE_BODY, head.keep_alive).await,
            Some(age) => {
                // 503 and not 500: the request was fine and this instance is
                // the thing that is not. It is also what every supervisor in
                // `docs/TOPOLOGY.md` treats as a failed probe.
                let msg = format!(
                    "the writer thread has not answered for {}; nothing is being stored",
                    logpress_util::time::format_duration(age.as_nanos() as u64)
                );
                http::respond_status(wr, 503, &msg, head.keep_alive).await
            }
        },
        "/readyz" => match state.health.readiness() {
            None => http::respond_status(wr, 200, READY_BODY, head.keep_alive).await,
            Some(NotReady::Behind(age)) => {
                let msg = format!(
                    "the writer is {} behind its queue; not accepting records",
                    logpress_util::time::format_duration(age.as_nanos() as u64)
                );
                http::respond_status(wr, 503, &msg, head.keep_alive).await
            }
            // Named as the disk, not the queue: the two want opposite
            // responses (one is waited out, the other needs someone to free
            // space), and `/healthz` stays green throughout, so this is the
            // only place the condition is named.
            Some(NotReady::StoreStalled) => {
                let msg = "the store is refusing writes -- a full disk, a quota or a read-only                            mount; the writer is turning but nothing is being made durable";
                http::respond_status(wr, 503, msg, head.keep_alive).await
            }
        },
        "/metrics" => {
            let body = render(state);
            http::write_response(
                wr,
                200,
                health::METRICS_CONTENT_TYPE,
                body.as_bytes(),
                head.keep_alive,
                &[],
            )
            .await
        }
        _ => {
            let msg = "no such endpoint; GET /healthz, /readyz or /metrics";
            http::respond_status(wr, 404, msg, head.keep_alive).await
        }
    }
}

/// The exposition for this port.
///
/// Not the store's figures: those are on the query server's `/metrics`, out
/// of `meta.db`. Re-serving them here would put the same numbers on two
/// targets at two freshnesses, and put a store read on the one surface that
/// must keep answering when the store won't. Everything below is this
/// process's own memory plus one `statvfs`.
///
/// Uses [`logpress_query::health`]'s exposition helpers instead of writing
/// them again: a second escaper that forgets a backslash produces a target a
/// scraper silently drops.
fn render(state: &State) -> String {
    let h = &state.health;
    let mut out = String::with_capacity(1024);
    health::family(
        &mut out,
        "logpress_build_info",
        "gauge",
        "The version of the agent answering this scrape, as a label.",
    );
    health::sample_str(
        &mut out,
        "logpress_build_info",
        &format!("version=\"{}\"", health::escape(state.version)),
        1,
    );

    health::family(
        &mut out,
        "logpress_agent_uptime_seconds",
        "gauge",
        "How long this ingest agent has been running.",
    );
    health::sample_secs(&mut out, "logpress_agent_uptime_seconds", h.uptime());

    health::family(
        &mut out,
        "logpress_writer_progress_total",
        "counter",
        "Round trips completed through the writer's queue. This not advancing is the agent \
         storing nothing, whatever else on this target is green -- alert on the rate, not on \
         the value.",
    );
    health::sample(&mut out, "logpress_writer_progress_total", h.progress());

    health::family(
        &mut out,
        "logpress_writer_progress_age_seconds",
        "gauge",
        "Since the writer last answered. Measured from agent start until the first answer, \
         so a writer that never turned is not reported as a fresh one.",
    );
    health::sample_secs(
        &mut out,
        "logpress_writer_progress_age_seconds",
        h.since_progress(),
    );

    health::family(
        &mut out,
        "logpress_writer_roundtrip_seconds",
        "gauge",
        "How long the last round trip took: the writer's queue latency. Rises before the \
         agent stops accepting.",
    );
    health::sample_secs(
        &mut out,
        "logpress_writer_roundtrip_seconds",
        h.round_trip(),
    );

    health::family(
        &mut out,
        "logpress_writer_store_stalled",
        "gauge",
        "Set while the store is refusing writes and nothing this agent accepts is being made \
         durable. Unlike the free-space gauge below, this is the store's own verdict, so a \
         quota or a read-only mount moves it and a merely filling disk does not. /healthz \
         stays green throughout, deliberately: a restart does not add disk. Worded to avoid \
         opening with a bare numeral -- `# HELP <name> 1 when ...` reads as a sample of that \
         name to anything matching on a substring, which is a trap this module's own test \
         fell into.",
    );
    health::sample(
        &mut out,
        "logpress_writer_store_stalled",
        u64::from(h.store_stalled()),
    );

    // Absent, not zero, when the syscall fails (the same rule
    // `free_disk_bytes` states for itself): zero would be indistinguishable
    // from a genuinely full disk, and that's the one answer that must not be
    // invented. A scraper can alert on an absent series; it can't un-see a
    // wrong one.
    if let Some(free) = logpress_util::limits::free_disk_bytes(&state.dir) {
        health::family(
            &mut out,
            "logpress_data_dir_free_bytes",
            "gauge",
            "Space left on the filesystem holding server.data_dir, as statvfs reports it to \
             this user. A leading indicator of the stall that stops blocks being stored; it \
             is not the store's own verdict, and a quota or a read-only remount produces \
             that stall without moving this.",
        );
        health::sample(&mut out, "logpress_data_dir_free_bytes", free);
    }
    out
}

/// Where the marker is sent and how long the endpoint has to answer, for a
/// test that drives this the way a supervisor does.
#[cfg(test)]
mod tests {
    use super::*;
    use logpress_config::Config;
    use std::path::Path;
    use std::sync::atomic::AtomicUsize;

    /// A `memory:` endpoint name nothing else in the process is using.
    fn endpoint(what: &str) -> transport::Endpoint {
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        transport::Endpoint::parse(&format!("memory:probe-{what}-{n}")).expect("endpoint")
    }

    fn state(health: Arc<RunHealth>, dir: &Path) -> Arc<State> {
        Arc::new(State {
            health,
            dir: dir.to_path_buf(),
            version: "0.0.0-test",
        })
    }

    /// One request over the endpoint, as `(status, body)`.
    async fn get(ep: &transport::Endpoint, path: &str) -> (u16, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = transport::connect(ep).await.expect("connect to the probe");
        let req = format!("GET {path} HTTP/1.1\r\nHost: probe\r\nConnection: close\r\n\r\n");
        s.write_all(req.as_bytes()).await.expect("write");
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).await.expect("read");
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").expect("a complete response");
        let status = head
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .expect("a status code");
        (status, body.to_string())
    }

    /// One unlabelled sample out of an exposition body, by name.
    ///
    /// Line-anchored: a `contains("<name> 1")` over the whole body also
    /// matches the `# HELP <name> ...` line whenever the help text happens to
    /// start with that number, which passes a wait loop at once and fails
    /// the assertion after it.
    fn gauge(body: &str, name: &str) -> Option<u64> {
        body.lines().find_map(|l| {
            let rest = l.strip_prefix(name)?.strip_prefix(' ')?;
            rest.trim().parse().ok()
        })
    }

    /// The probe wired up the way `main::run` wires it, over `memory:`.
    ///
    /// Returns the endpoint, the queue the caller must decide whether to
    /// drain, and the state the endpoint answers from.
    async fn wire(
        health: Arc<RunHealth>,
        dir: &Path,
        interval: Duration,
    ) -> (transport::Endpoint, mpsc::Receiver<Msg>, mpsc::Sender<Msg>) {
        let (tx, rx) = mpsc::channel(64);
        let budget = Arc::new(Semaphore::new(1024));
        let ep = endpoint("wire");
        let health2 = health.clone();
        let probe_tx = tx.clone();
        tokio::spawn(async move { watch_writer(probe_tx, budget, health2, interval).await });
        serve_on(&ep, state(health, dir)).await;
        (ep, rx, tx)
    }

    /// Bind, *then* spawn the accept loop. Binding inside the spawned task is a
    /// race the first request loses.
    async fn serve_on(ep: &transport::Endpoint, st: Arc<State>) {
        let server = Server::bind(ep).await.expect("bind the probe");
        tokio::spawn(async move {
            let _ = server.serve(st).await;
        });
    }

    /// A writer that is *stuck* is not a writer that is *gone*: the thread is
    /// alive, the process is up, the listeners are accepting, and nothing is
    /// being stored. `tests/writer_death.rs` covers a writer that ends; this
    /// is the failure nothing outside the process could see otherwise.
    ///
    /// The stand-in for a wedge is a real `Writer` with no thread yet, so its
    /// queue exists and nothing drains it: a receiver nobody is draining
    /// reaches this code the same way a writer blocked inside `Writer::run`
    /// would.
    ///
    /// Then the writer gets its thread, and the probe has to recover on its
    /// own.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stuck_writer_is_reported_unhealthy_and_the_endpoint_still_answers() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg = Config::default();
        // A real writer, so what is held back below is the real thing.
        let writer = logpress_ingest::Writer::new(tmp.path(), &cfg).expect("writer");

        // Short windows, so a verdict can be watched changing without
        // waiting out the shipped thirty seconds (the real numbers are
        // covered by `the_shipped_windows_are_the_ones_ingest_already_uses`).
        // The writer's own handle, so what /readyz reports is the store's
        // verdict travelling the shipped path, not a flag this test set.
        let health = Arc::new(RunHealth::with_thresholds(
            writer.store_stall(),
            Duration::from_millis(600),
            Duration::from_millis(200),
        ));
        let (ep, rx, tx) = wire(health.clone(), tmp.path(), Duration::from_millis(20)).await;

        // Nothing is draining `rx`, so the writer is stuck by construction.
        tokio::time::sleep(Duration::from_millis(900)).await;

        // Timed: answering is half the claim. A probe that hangs while the
        // writer is wedged is read by a supervisor as a dead process, which
        // is exactly what reading atomics instead of the queue avoids.
        let began = std::time::Instant::now();
        let (code, body) = get(&ep, "/healthz").await;
        let took = began.elapsed();
        assert!(
            took < Duration::from_secs(1),
            "/healthz took {took:?} to answer while the writer was stuck; a probe that \
             waits on the writer cannot report on the writer"
        );
        assert_eq!(
            code, 503,
            "a stuck writer answered {code} on /healthz: {body}"
        );
        assert!(
            body.contains("not answering") || body.contains("has not answered"),
            "the body has to say what is wrong: {body:?}"
        );
        let (code, body) = get(&ep, "/readyz").await;
        assert_eq!(
            code, 503,
            "a stuck writer answered {code} on /readyz: {body}"
        );

        // It said so instead of failing to answer: both requests above
        // returned, and the counter correctly shows it never saw the writer
        // turn.
        let (code, body) = get(&ep, "/metrics").await;
        assert_eq!(code, 200, "the probe stopped answering: {body}");
        assert!(
            body.contains("logpress_writer_progress_total 0"),
            "a writer that never turned reported progress: {body}"
        );

        // Give the writer its thread: the real `Writer::run` draining the
        // real queue is what recovers the probe, not the test.
        let handle = std::thread::Builder::new()
            .name("test-writer".into())
            .spawn(move || writer.run(rx))
            .expect("spawn the writer");

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let (code, _) = get(&ep, "/healthz").await;
            if code == 200 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the probe never recovered after the writer started draining"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let (code, body) = get(&ep, "/readyz").await;
        assert_eq!(code, 200, "/readyz did not recover: {body}");
        assert!(
            health.progress() > 0,
            "healthy without a single completed round trip"
        );

        // Shut the writer down instead of letting its thread outlive the
        // test. `join` blocks, so it goes to a blocking thread: this is a
        // runtime worker.
        tx.send(Msg::Shutdown).await.expect("shut the writer down");
        tokio::task::spawn_blocking(move || handle.join())
            .await
            .expect("join the writer")
            .expect("the writer thread")
            .expect("the writer ran");
    }

    /// A full disk is invisible to a monitor unless something publishes it.
    ///
    /// `/healthz` does not fire on this: the writer keeps turning,
    /// `write_block` fails fast, and killing the process would restart it
    /// onto the same full disk. If it doesn't reach `/readyz` and
    /// `/metrics`, it reaches nobody.
    ///
    /// Driven through the real `Writer::run` loop, not by setting the flag
    /// directly, because the claim is about the chain: a store that refuses
    /// a block, a writer that notices, and a gauge that moves. Setting
    /// `StoreStall` directly would test only the last link.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_store_that_refuses_writes_moves_the_gauge_and_fails_readyz() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default();
        // One tick seals what has arrived, instead of the shipped five seconds.
        cfg.storage.block_max_age_ms = 1;
        let writer = logpress_ingest::Writer::new(tmp.path(), &cfg).expect("writer");

        // Both windows far wider than this test can run, so the age check
        // cannot fire and a 503 on /readyz can only be the store. The queue
        // half of readiness is `a_stuck_writer_...`'s.
        let health = Arc::new(RunHealth::with_thresholds(
            writer.store_stall(),
            Duration::from_secs(3600),
            Duration::from_secs(3600),
        ));
        let ep = endpoint("stalled");
        serve_on(&ep, state(health.clone(), tmp.path())).await;

        let (tx, rx) = mpsc::channel(64);
        let budget = Arc::new(Semaphore::new(4096));
        let handle = std::thread::Builder::new()
            .name("test-writer".into())
            .spawn(move || writer.run(rx))
            .expect("spawn the writer");

        // Nothing wrong yet, and the gauge has to say 0, not be absent: a
        // scraper can't alert on the rise of a series that only appears once
        // the incident has started.
        let (code, body) = get(&ep, "/readyz").await;
        assert_eq!((code, body.as_str()), (200, READY_BODY));
        let (_, body) = get(&ep, "/metrics").await;
        assert_eq!(
            gauge(&body, "logpress_writer_store_stalled"),
            Some(0),
            "a healthy store is not reported as healthy:\n{body}"
        );

        // Records in first, so there is a block to seal, then take the store
        // away. No tick has been sent, so nothing has tried to store anything.
        let permit = budget
            .clone()
            .acquire_owned()
            .await
            .expect("a permit for the export");
        let (done, _ack) = oneshot::channel();
        tx.send(Msg::Otlp {
            raw: vec![7u8; 4096],
            export: logpress_ingest::writer::small_export(500),
            done,
            permit,
        })
        .await
        .expect("send the export");
        logpress_ingest::writer::break_store_writes(tmp.path()).expect("break the store's writes");

        // Ticks are only what this test sends, so the seal happens here and
        // not before the store was broken.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            tx.send(Msg::Tick).await.expect("tick");
            let (code, body) = get(&ep, "/metrics").await;
            assert_eq!(code, 200, "the probe stopped answering: {body}");
            if gauge(&body, "logpress_writer_store_stalled") == Some(1) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the store refused every write for 10s and the gauge never moved:\n{body}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // A supervisor must take this instance out of rotation and must NOT
        // kill it: a restart does not add disk, and
        // `logpress_query::health::LIVE_BODY` argues a restart loop is worse
        // than the outage it watched for.
        let (code, body) = get(&ep, "/readyz").await;
        assert_eq!(code, 503, "a store refusing writes advertised as ready");
        assert!(
            body.contains("refusing writes"),
            "the body has to name the disk, not the queue: {body:?}"
        );
        let (code, body) = get(&ep, "/healthz").await;
        assert_eq!(
            (code, body.as_str()),
            (200, ALIVE_BODY),
            "a full disk killed the process, which is the restart loop this split exists \
             to prevent"
        );

        // And it clears on its own, because a gauge that latches turns one
        // incident into a permanent alert nobody trusts.
        logpress_ingest::writer::heal_store_writes(tmp.path()).expect("heal the store's writes");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            tx.send(Msg::Tick).await.expect("tick");
            let (_, body) = get(&ep, "/metrics").await;
            if gauge(&body, "logpress_writer_store_stalled") == Some(0) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the store took writes again and the gauge stayed stuck:\n{body}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let (code, body) = get(&ep, "/readyz").await;
        assert_eq!((code, body.as_str()), (200, READY_BODY));

        tx.send(Msg::Shutdown).await.expect("shut the writer down");
        tokio::task::spawn_blocking(move || handle.join())
            .await
            .expect("join the writer")
            .expect("the writer thread")
            .expect("the writer ran");
    }

    /// Liveness and readiness are two questions and must not answer together.
    ///
    /// A writer a few seconds behind is one to stop sending records to and
    /// exactly not one to kill: `logpress_query::health::LIVE_BODY` argues that a
    /// liveness check which fires for something a restart does not fix is
    /// worse than the outage it was watching for.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn readiness_goes_first_and_liveness_waits() {
        let h = RunHealth::new(StoreStall::new());
        h.note_progress(Duration::from_millis(1));
        assert!(h.readiness().is_none() && h.liveness().is_none());

        tokio::time::sleep(READINESS_STALE + Duration::from_secs(1)).await;
        assert!(
            h.readiness().is_some(),
            "still advertising as ready {READINESS_STALE:?} behind"
        );
        assert!(
            h.liveness().is_none(),
            "a writer a few seconds behind was called dead, which is a restart loop"
        );

        tokio::time::sleep(LIVENESS_STALE).await;
        assert!(h.liveness().is_some(), "a wedged writer read as alive");
    }

    /// The two windows are the ingest path's own numbers. Two constants
    /// meaning "the writer is wedged" would drift, and the one that drifted
    /// would be the one nobody was reading.
    #[test]
    fn the_shipped_windows_are_the_ones_ingest_already_uses() {
        assert_eq!(LIVENESS_STALE, crate::otlp_receiver::admit::DURABILITY_WAIT);
        assert_eq!(READINESS_STALE, crate::otlp_receiver::admit::QUEUE_WAIT);
        assert!(
            READINESS_STALE < LIVENESS_STALE,
            "shedding traffic must happen before killing the process"
        );
        assert!(
            PROBE_INTERVAL * 4 <= READINESS_STALE,
            "one slow round trip must not be the whole readiness verdict"
        );
    }

    /// The marker must cost the store nothing.
    ///
    /// This is what makes the probe survive the condition it most needs to
    /// report. `Writer::handle_otlp` answers an empty export before the
    /// write-ahead log and before the store; if that order ever changes, every
    /// probe becomes a write to a disk that may be full, and this fails.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_round_trip_stores_nothing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg = Config::default();
        let writer = logpress_ingest::Writer::new(tmp.path(), &cfg).expect("writer");
        // Measured before a marker is sent, not assumed to be zero:
        // `Wal::open` writes a header, and asserting an empty file would
        // assert the log format, not what the probe costs.
        let wal = tmp.path().join("wal.log");
        let wal_len = |p: &std::path::Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        let before = wal_len(&wal);
        let (tx, rx) = mpsc::channel(64);
        let budget = Arc::new(Semaphore::new(1024));
        let handle = std::thread::Builder::new()
            .name("test-writer".into())
            .spawn(move || writer.run(rx))
            .expect("spawn the writer");

        for _ in 0..25 {
            assert!(
                matches!(round_trip(&tx, &budget).await, Outcome::Answered),
                "the writer did not answer a marker"
            );
        }
        tx.send(Msg::Shutdown).await.expect("shut the writer down");
        drop(tx);
        tokio::task::spawn_blocking(move || handle.join())
            .await
            .expect("join the writer")
            .expect("the writer thread")
            .expect("the writer ran");

        let after = wal_len(&wal);
        assert_eq!(
            after,
            before,
            "25 markers wrote {} bytes to the write-ahead log; the probe would fail on \
             exactly the full disk it exists to survive",
            after.saturating_sub(before)
        );
        let stats = logpress_store::Store::open_readonly(tmp.path(), &cfg.storage)
            .expect("open the store")
            .stats()
            .expect("stats");
        assert_eq!(stats.events, 0, "a marker was stored as an event");
        assert_eq!(stats.blocks, 0, "a marker sealed a block");
    }

    /// A probe is pointed at by tooling configured by hand, so the wrong
    /// path and the wrong method have to say what the right ones are,
    /// instead of answering something that looks like success.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_routes_are_the_three_and_nothing_else() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let tmp = tempfile::tempdir().expect("tempdir");
        let health = Arc::new(RunHealth::new(StoreStall::new()));
        health.note_progress(Duration::from_millis(1));
        let ep = endpoint("routes");
        serve_on(&ep, state(health, tmp.path())).await;

        let (code, body) = get(&ep, "/healthz").await;
        assert_eq!((code, body.as_str()), (200, ALIVE_BODY));
        let (code, body) = get(&ep, "/readyz").await;
        assert_eq!((code, body.as_str()), (200, READY_BODY));

        let (code, body) = get(&ep, "/v1/query").await;
        assert_eq!(code, 404, "{body}");
        assert!(body.contains("/healthz"), "a 404 that helps nobody: {body}");

        // The query API lives on another port and another process; asking this
        // one to store something must not look like it worked.
        let mut s = transport::connect(&ep).await.expect("connect");
        s.write_all(b"POST /healthz HTTP/1.1\r\nHost: p\r\nConnection: close\r\n\r\n")
            .await
            .expect("write");
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).await.expect("read");
        assert!(
            String::from_utf8_lossy(&raw).starts_with("HTTP/1.1 405"),
            "{:?}",
            String::from_utf8_lossy(&raw)
        );
    }

    /// Every line a scraper reads has to parse, or the target goes silently
    /// empty instead of erroring where anyone sees it. The same claim
    /// `logpress_query::health` makes about its own exposition, made again
    /// here because this is a second renderer, not the same one.
    #[test]
    fn every_sample_line_is_a_name_and_a_number() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let health = Arc::new(RunHealth::new(StoreStall::new()));
        health.note_progress(Duration::from_millis(1500));
        let text = render(&State {
            health,
            dir: tmp.path().to_path_buf(),
            version: r#"0.1.0 ("odd")"#,
        });
        let mut declared: Vec<&str> = Vec::new();
        let mut samples = 0;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("# TYPE ") {
                let name = rest.split(' ').next().unwrap();
                assert!(!declared.contains(&name), "{name} declared twice");
                declared.push(name);
                continue;
            }
            if line.starts_with('#') {
                continue;
            }
            let (name, value) = line.rsplit_once(' ').unwrap_or_else(|| {
                panic!("no value on {line:?}");
            });
            value
                .parse::<f64>()
                .unwrap_or_else(|e| panic!("{line:?} does not end in a number: {e}"));
            let name = name.split(['{', ' ']).next().unwrap();
            assert!(
                declared.contains(&name),
                "{name} has a sample before its # TYPE"
            );
            samples += 1;
        }
        assert!(samples >= 5, "only {samples} samples: {text}");
        assert!(
            text.contains(r#"logpress_build_info{version="0.1.0 (\"odd\")"} 1"#),
            "the version was not escaped: {text}"
        );
        assert!(
            text.contains("logpress_writer_roundtrip_seconds 1.500"),
            "the round trip is not reported in seconds: {text}"
        );
    }

    /// The store's own numbers belong to the query server's `/metrics`, which
    /// reads them out of `meta.db`. Serving them here would put a store read
    /// on the one surface that has to keep answering when the store will not.
    #[test]
    fn the_probe_does_not_report_the_store() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let text = render(&State {
            health: Arc::new(RunHealth::new(StoreStall::new())),
            dir: tmp.path().to_path_buf(),
            version: "0.0.0-test",
        });
        for name in [
            "logpress_store_events",
            "logpress_store_blocks",
            "logpress_ingested_lines_total",
        ] {
            assert!(!text.contains(name), "{name} is on the probe port: {text}");
        }
    }
}
