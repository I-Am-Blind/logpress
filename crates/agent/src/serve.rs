//! The agent running: the writer on its thread, the receivers and the query
//! API on the runtime, and the shutdown that joins them.

use super::*;

/// Why the writer thread is gone, as the error that ends the process.
///
/// All three cases mean the same thing: nothing is storing records any more.
/// They are told apart only so the operator reads the right cause.
pub(super) fn writer_gone(
    outcome: std::result::Result<Result<()>, tokio::sync::oneshot::error::RecvError>,
) -> anyhow::Error {
    match outcome {
        Ok(Err(e)) => e.context("the writer stopped; nothing can be stored"),
        // The queue closed under it, which only happens once every sender is
        // gone, and one is held right here until shutdown.
        Ok(Ok(())) => anyhow::anyhow!("the writer stopped before shutdown was asked for"),
        // The sender went with the thread's stack, so the thread unwound.
        Err(_) => anyhow::anyhow!("the writer thread panicked; nothing can be stored"),
    }
}

/// How long to run before the writer reports a failure, for the test that the
/// process really does follow it down.
///
/// A dead writer is otherwise unreachable on demand: every error inside the
/// drain loop is logged and the loop continues, so nothing a client can send
/// makes `Writer::run` return. Unset in every normal run.
pub(super) fn writer_fault() -> Option<std::time::Duration> {
    let ms: u64 = std::env::var("LOGPRESS_WRITER_FAULT_MS")
        .ok()?
        .parse()
        .ok()?;
    tracing::warn!("LOGPRESS_WRITER_FAULT_MS is set; the writer will fail after {ms} ms");
    Some(std::time::Duration::from_millis(ms))
}

/// Attach a forwarder to `writer` when `cfg.forward.upstream` names one,
/// loading its credential and logging where sealed blocks will be sent.
fn attach_forwarder(
    cfg: &Config,
    writer: &mut ingest::Writer,
    rt: &tokio::runtime::Runtime,
) -> Result<()> {
    if let Some(upstream) = &cfg.forward.upstream {
        let ep = logpress_wire::transport::Endpoint::parse(upstream)
            .map_err(|e| anyhow::anyhow!("forward.upstream: {e}"))?;
        // Read before the first connection, not on each one, so an unreadable
        // secret file stops the agent here instead of turning into a
        // reconnect loop nobody is watching.
        let credential = net::forwarder::Credential::load(&cfg.forward)?;
        tracing::info!(
            "forwarding sealed blocks to {} as {}",
            ep.describe(),
            credential.sender_id
        );
        let _guard = rt.enter();
        writer.attach_forwarder(net::forwarder::spawn(
            ep,
            cfg.forward.clone(),
            credential,
            writer.forwarder_id(),
            // The forwarder's own service name, distinct from the services in
            // the blocks it carries: those travel inside the block.
            "logpress-agent".to_string(),
        ));
    }
    Ok(())
}

/// Spawn the writer on its own thread and return a handle to join it, along
/// with the receiver for the outcome it reports when it stops.
fn spawn_writer_thread(
    writer: ingest::Writer,
    rx: tokio::sync::mpsc::Receiver<ingest::Msg>,
) -> Result<(
    std::thread::JoinHandle<()>,
    tokio::sync::oneshot::Receiver<Result<()>>,
)> {
    // The writer owns SQLite and fsync, both blocking, so it gets a real
    // thread, not a task on the async runtime.
    //
    // Its outcome comes back over a channel instead of staying on the
    // thread: a writer that stops is the end of the process (the listeners
    // would keep accepting, the queue would keep draining into nothing), and
    // `run` reports that instead of outliving it.
    let fault = writer_fault();
    let (writer_done_tx, writer_done_rx) = tokio::sync::oneshot::channel();
    let handle = std::thread::Builder::new()
        .name("logpress-writer".into())
        .spawn(move || {
            let outcome = match fault {
                Some(d) => {
                    std::thread::sleep(d);
                    drop(writer);
                    Err(anyhow::anyhow!("injected writer fault"))
                }
                None => writer.run(rx),
            };
            if let Err(e) = &outcome {
                tracing::error!("writer stopped: {e}");
            }
            let _ = writer_done_tx.send(outcome);
        })?;
    Ok((handle, writer_done_rx))
}

/// The refusal for a TCP ingest endpoint while no sender credential exists.
///
/// The command it suggests names `dir`, the data directory this agent serves.
/// `logpress auth add` resolves a data directory of its own, and the
/// collector's default is one only the `collector` command applies, so a
/// command without `--data` can write the credential into another store.
fn no_credential_refusal(ep: &logpress_wire::transport::Endpoint, dir: &Path) -> anyhow::Error {
    anyhow::anyhow!(
        "refusing to bind the ingest endpoint on {}: no sender credential exists, so every \
         forwarder that connected would be refused, and a TCP endpoint refuses SDK record \
         writes. Run `logpress auth add --data {} --label \"<what it is for>\"`, or leave \
         the endpoint on a unix socket.",
        ep.describe(),
        dir.display()
    )
}

/// Bind every configured listener and run them together until shutdown,
/// SIGINT, SIGTERM, or the writer thread reports it has stopped.
///
/// Each listener is set up by a function of its own: ingest, then OTLP/HTTP,
/// OTLP/gRPC and the probe, which is the order their log lines appear in. The
/// serving futures are all created inside the one `tokio::select!` that races
/// them, and a listener that is not configured serves a future that never
/// finishes.
async fn serve_until_shutdown(
    cfg: &Config,
    tx: tokio::sync::mpsc::Sender<ingest::Msg>,
    budget: std::sync::Arc<tokio::sync::Semaphore>,
    store_stall: ingest::StoreStall,
    writer_done_rx: tokio::sync::oneshot::Receiver<Result<()>>,
) -> Result<()> {
    // First, so a start that fails a moment later still says which build
    // failed.
    tracing::info!("logpress {}", logpress_version::VERSION);
    let l = bind_ingest(cfg).await?;
    tracing::info!("data dir {}", cfg.server.data_dir.display());
    spawn_fsync_ticker(tx.clone(), cfg.fsync_interval());

    // Arriving span ids are replaced by a counter within their trace, and
    // the table that does it is bounded from `[ingest]`. Set before any
    // listener accepts, because it is process-wide.
    logpress_otlp::spans::configure(&cfg.ingest);

    let otlp = bind_otlp_http(cfg).await?;
    let grpc = otlp_grpc_endpoint(cfg)?;
    let probe = bind_probe(cfg, &tx, &budget, &store_stall).await?;

    // SIGTERM matters as much as SIGINT: `kill`, `docker stop` and systemd
    // all send it, and without it the open block would be lost on every
    // ordinary restart.
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        r = l.serve(tx.clone(), budget.clone(), cfg.ingest.max_connections) => r?,
        r = serve_otlp_http(otlp, tx.clone(), budget.clone()) => r?,
        r = serve_otlp_grpc(grpc, tx.clone(), budget.clone()) => r?,
        r = serve_probe(probe) => r?,
        outcome = writer_done_rx => return Err(writer_gone(outcome)),
        _ = tokio::signal::ctrl_c() => tracing::info!("SIGINT, shutting down"),
        _ = sigterm.recv() => tracing::info!("SIGTERM, shutting down"),
    }
    anyhow::Ok(())
}

/// Bind the ingest endpoint `server.socket` names.
///
/// The configured socket is parsed through the endpoint grammar, so `unix:`,
/// `tcp:` and `memory:` all work without a second config key, and a bare path
/// is a Unix socket.
async fn bind_ingest(cfg: &Config) -> Result<net::listener::Listener> {
    let dir = cfg.server.data_dir.as_path();
    let ep = logpress_wire::transport::Endpoint::parse(&cfg.server.socket.to_string_lossy())?;
    // Refused at bind time and fatally, the same shape as
    // `logpress_query::api::Server::bind` refusing a network address with no
    // `query.auth_token_file`; this is what makes `logpress auth list`'s
    // claim true that ingest refuses to bind until a credential exists.
    //
    // Zero credentials is not a degraded mode: with none registered, every
    // forwarder is turned away, so the port would be open, look healthy, and
    // accept nothing.
    //
    // Loopback included: a TCP endpoint refuses SDK record writes anyway, so
    // a loopback port with no credential accepts nothing either, and a proxy
    // on this host can put other machines behind it.
    if ep.is_network() {
        let senders = store::active_senders(dir)?;
        if senders == 0 {
            return Err(no_credential_refusal(&ep, dir));
        }
        if ep.is_off_machine() {
            tracing::warn!(
                "listening on {} — this accepts connections from other machines. \
                 A forwarder must authenticate ({senders} credential(s) registered) \
                 and an SDK record write is refused here, but nothing is encrypted \
                 in transit. See SECURITY.md and docs/TOPOLOGY.md",
                ep.describe()
            );
        }
    }
    let l = net::listener::Listener::bind(&ep).await?;
    tracing::info!("listening on {}", l.describe());
    Ok(l)
}

/// Send the writer a `Tick` every `fsync_interval`, until its queue closes.
///
/// Group commit: every tick is one fsync and one round of ACKs, so this
/// is both the floor on ACK latency and the size of the batch each fsync
/// amortises. `ingest.fsync_interval_ms`.
fn spawn_fsync_ticker(
    tick_tx: tokio::sync::mpsc::Sender<ingest::Msg>,
    fsync_interval: std::time::Duration,
) {
    tokio::spawn(async move {
        let mut iv = tokio::time::interval(fsync_interval);
        loop {
            iv.tick().await;
            // try_send, not send: a tick that has to wait for a full queue
            // is a tick that arrives late and fsyncs late. Dropping it is
            // correct: the next one does the same work, and the writer is
            // evidently busy anyway.
            if matches!(
                tick_tx.try_send(ingest::Msg::Tick),
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_))
            ) {
                break;
            }
        }
    });
}

/// Bind the OTLP/HTTP receiver `server.otlp_listen` names, when it names one.
///
/// A second server on the same queue and the same byte budget: two
/// protocols, one writer, one backpressure bound, so an OTLP flood slows SDK
/// clients instead of getting its own private allowance.
async fn bind_otlp_http(cfg: &Config) -> Result<Option<crate::otlp_receiver::http::Server>> {
    let Some(spec) = &cfg.server.otlp_listen else {
        return Ok(None);
    };
    let ep = logpress_wire::transport::Endpoint::parse(spec)
        .map_err(|e| anyhow::anyhow!("server.otlp_listen: {e}"))?;
    let s = crate::otlp_receiver::http::Server::bind(&ep).await?;
    tracing::info!("OTLP/HTTP on {} — POST /v1/logs", s.describe());
    if ep.is_off_machine() {
        tracing::warn!(
            "OTLP endpoint {} accepts connections from other machines and \
             logpress has no authentication; see SECURITY.md",
            ep.describe()
        );
    }
    Ok(Some(s))
}

/// The endpoint `server.otlp_grpc_listen` names, when it names one. It is
/// bound when it is served.
///
/// gRPC is HTTP/2 and the OTLP/HTTP receiver is HTTP/1.1, so it gets its own
/// endpoint, matching OTLP's own 4317/4318 convention. Same queue, same
/// budget, same writer.
fn otlp_grpc_endpoint(cfg: &Config) -> Result<Option<logpress_wire::transport::Endpoint>> {
    let Some(spec) = &cfg.server.otlp_grpc_listen else {
        return Ok(None);
    };
    let ep = logpress_wire::transport::Endpoint::parse(spec)
        .map_err(|e| anyhow::anyhow!("server.otlp_grpc_listen: {e}"))?;
    tracing::info!("OTLP/gRPC on {}", ep.describe());
    if ep.is_off_machine() {
        tracing::warn!(
            "OTLP/gRPC endpoint {} accepts connections from other machines and \
             logpress has no authentication; see SECURITY.md",
            ep.describe()
        );
    }
    Ok(Some(ep))
}

/// Bind the probe `server.probe_listen` names, when it names one, and start
/// watching the writer for it.
///
/// The only thing outside this process that can tell whether the writer
/// thread is still turning: `logpress_query::health`'s three routes are on
/// `logpress query-server`, a separate process that only reads. See
/// `crate::probe` for what it observes and why it is a listener of its own,
/// not a route on the OTLP server.
///
/// Off unless asked for, like `otlp_listen`: opening a port by default is a
/// collision an upgrade discovers on somebody's host, and this one would
/// take down the agent it watches.
async fn bind_probe(
    cfg: &Config,
    tx: &tokio::sync::mpsc::Sender<ingest::Msg>,
    budget: &std::sync::Arc<tokio::sync::Semaphore>,
    store_stall: &ingest::StoreStall,
) -> Result<Option<(probe::Server, std::sync::Arc<probe::State>)>> {
    let Some(spec) = &cfg.server.probe_listen else {
        return Ok(None);
    };
    let dir = cfg.server.data_dir.as_path();
    let ep = logpress_wire::transport::Endpoint::parse(spec)
        .map_err(|e| anyhow::anyhow!("server.probe_listen: {e}"))?;
    let s = probe::Server::bind(&ep).await?;
    tracing::info!(
        "probe on {} — GET /healthz, /readyz, /metrics",
        s.describe()
    );
    if ep.is_off_machine() {
        tracing::warn!(
            "probe endpoint {} accepts connections from other machines and has \
             no authentication; it reports this build's version, its uptime and \
             the free space on {}. See SECURITY.md",
            ep.describe(),
            dir.display()
        );
    }
    // Built here, not at the top of `run`, because it reads
    // `tokio::time::Instant`, and the age it reports is measured from this
    // point: the writer thread is already draining by now (`Writer::new` did
    // the write-ahead log replay above, on this thread), so nothing is
    // counted against the writer that happened before it could answer.
    let health = std::sync::Arc::new(probe::RunHealth::new(store_stall.clone()));
    tokio::spawn(probe::watch_writer(
        tx.clone(),
        budget.clone(),
        health.clone(),
        probe::PROBE_INTERVAL,
    ));
    Ok(Some((
        s,
        std::sync::Arc::new(probe::State {
            health,
            dir: dir.to_path_buf(),
            version: logpress_version::VERSION,
        }),
    )))
}

/// Serve the OTLP/HTTP receiver when one is bound, and otherwise never finish.
///
/// `serve` never returns on its own, so with no endpoint configured this is a
/// future that simply never completes, instead of a second `select!` shape
/// or an arm that resolves immediately and takes the whole server down with
/// it.
async fn serve_otlp_http(
    server: Option<crate::otlp_receiver::http::Server>,
    tx: tokio::sync::mpsc::Sender<ingest::Msg>,
    budget: std::sync::Arc<tokio::sync::Semaphore>,
) -> Result<()> {
    match server {
        Some(s) => s.serve(tx, budget).await,
        None => std::future::pending().await,
    }
}

/// Serve OTLP/gRPC when an endpoint is configured, and otherwise never finish,
/// as [`serve_otlp_http`] does and for the same reason.
async fn serve_otlp_grpc(
    ep: Option<logpress_wire::transport::Endpoint>,
    tx: tokio::sync::mpsc::Sender<ingest::Msg>,
    budget: std::sync::Arc<tokio::sync::Semaphore>,
) -> Result<()> {
    match ep {
        Some(ep) => crate::otlp_receiver::grpc::serve(ep, tx, budget).await,
        None => std::future::pending().await,
    }
}

/// Serve the probe when one is bound, and otherwise never finish, as
/// [`serve_otlp_http`] does and for the same reason.
async fn serve_probe(bound: Option<(probe::Server, std::sync::Arc<probe::State>)>) -> Result<()> {
    match bound {
        Some((s, st)) => s.serve(st).await,
        None => std::future::pending().await,
    }
}

pub(super) fn run(cfg: &Config) -> Result<()> {
    let dir = cfg.server.data_dir.as_path();
    let mut writer = ingest::Writer::new(dir, cfg)?;
    // Taken before the writer is moved onto its thread, the only moment it
    // can be: the probe below is built inside the runtime, long after. It
    // costs nothing when no probe is configured: the writer publishes into
    // its own end regardless, and nobody reads it.
    let store_stall = writer.store_stall();

    // Built here, not inside `block_on`: the writer thread must hold its
    // queue before it seals its first block, and the runtime has to exist
    // before a task can be spawned onto it.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    attach_forwarder(cfg, &mut writer, &rt)?;
    // Two bounds, doing different jobs. The byte budget is the memory bound and
    // the real backpressure; this slot count only stops an unbounded number of
    // tiny frames queueing, which the byte budget alone would permit.
    const QUEUE_SLOTS: usize = 4096;
    let (tx, rx) = tokio::sync::mpsc::channel(QUEUE_SLOTS);
    let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(net::listener::budget_permits(
        cfg.ingest.max_queued_bytes,
    ) as usize));

    let (handle, writer_done_rx) = spawn_writer_thread(writer, rx)?;

    rt.block_on(serve_until_shutdown(
        cfg,
        tx.clone(),
        budget,
        store_stall,
        writer_done_rx,
    ))?;

    // Let the writer seal and flush what is still in memory before exiting.
    let _ = tx.blocking_send(ingest::Msg::Shutdown);
    drop(tx);
    let _ = handle.join();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The command the refusal suggests, pasted as it stands, adds the
    /// credential to the store this agent serves. The collector's data
    /// directory is the case that matters: no other command applies it.
    #[test]
    fn the_no_credential_refusal_suggests_a_command_for_this_data_directory() {
        let mut cfg = Config::default();
        cfg.use_collector_defaults();
        let dir = cfg.server.data_dir.as_path();
        let ep = logpress_wire::transport::Endpoint::parse("tcp:127.0.0.1:4317").unwrap();
        let refusal = no_credential_refusal(&ep, dir).to_string();

        let command = refusal.split('`').nth(1).expect("a command in backticks");
        let command = command.replace("\"<what it is for>\"", "web-tier");
        let cli = Cli::try_parse_from(command.split_whitespace())
            .unwrap_or_else(|e| panic!("the suggested command does not parse: {e}\n{refusal}"));
        assert_eq!(cli.data.as_deref(), Some(dir), "{refusal}");
        assert!(
            matches!(
                cli.cmd,
                Some(Cmd::Auth {
                    what: AuthCmd::Add { .. }
                })
            ),
            "{refusal}"
        );
    }
}
