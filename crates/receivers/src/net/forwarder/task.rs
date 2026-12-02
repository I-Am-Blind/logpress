//! The forwarder task: started once, reconnecting until the writer is gone.

use super::*;

/// Start the forwarder. Returns a queue the writer can hand blocks to.
pub fn spawn(
    upstream: Endpoint,
    cfg: logpress_config::Forward,
    credential: Credential,
    forwarder_id: [u8; 16],
    service: String,
) -> SendQueue {
    let (tx, rx) = mpsc::unbounded_channel();
    let (back_tx, back_rx) = mpsc::unbounded_channel();
    let state = Arc::new(ForwardState::default());
    let st = state.clone();
    tokio::spawn(async move {
        if let Err(e) = run(
            upstream,
            cfg,
            credential,
            forwarder_id,
            service,
            rx,
            st,
            back_tx,
        )
        .await
        {
            tracing::warn!("forwarder stopped: {e:#}");
        }
    });
    SendQueue::new(tx, state, back_rx)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run(
    upstream: Endpoint,
    cfg: logpress_config::Forward,
    credential: Credential,
    forwarder_id: [u8; 16],
    service: String,
    mut rx: mpsc::UnboundedReceiver<Outbound>,
    state: Arc<ForwardState>,
    writer: mpsc::UnboundedSender<Msg>,
) -> Result<()> {
    let mut pending: VecDeque<Outbound> = VecDeque::new();
    let mut queued_bytes = 0usize;
    let mut backoff = Duration::from_millis(cfg.reconnect_initial_ms);
    // Reported once per connection, not per attempt: a collector that is
    // down for an hour should not produce an hour of identical warnings.
    let mut warned = false;

    loop {
        // Drain whatever the writer has produced while we were disconnected.
        while let Ok(item) = rx.try_recv() {
            enqueue(
                &mut pending,
                &mut queued_bytes,
                item,
                cfg.max_queued_bytes,
                &state,
            );
        }

        match session(
            &upstream,
            &cfg,
            &credential,
            forwarder_id,
            &service,
            &mut pending,
            &mut queued_bytes,
            &mut rx,
            &state,
            &writer,
        )
        .await
        {
            // The task ends only when the writer is gone. Every other clean
            // end (a transient rejection asking to back off, for instance)
            // is the end of a connection; returning here would retire the
            // forwarder for the life of the process while claiming in the
            // log that it would retry.
            Ok(Ended::WriterGone) => return Ok(()),
            Ok(Ended::Connection) => {
                warned = false;
                backoff = Duration::from_millis(cfg.reconnect_initial_ms);
                tokio::time::sleep(backoff).await;
            }
            Err(e) => {
                if !warned {
                    tracing::warn!("cannot forward to {}: {e:#}", upstream.describe());
                    warned = true;
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_millis(cfg.reconnect_max_ms));
            }
        }
    }
}
