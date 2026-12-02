//! `/healthz`, `/readyz` and `/metrics`.

use super::*;

/// `GET /healthz`: liveness, and nothing else.
///
/// Touches no file and takes no lock, so the only way it fails is that
/// this process is gone or its runtime has stopped, both conditions a
/// restart fixes. A liveness probe that read the store would turn a full
/// disk into a restart loop, worse than the outage it watched for. That
/// question is [`readyz`].
pub(super) async fn healthz<W>(wr: &mut W, state: &State, keep: bool) -> Result<Served>
where
    W: AsyncWrite + Unpin,
{
    plain(wr, state, 200, health::LIVE_BODY, keep).await
}

/// `GET /readyz`: whether a query sent here now would be answered.
///
/// 200 or 503; the 503 carries the reason as a sentence, since the usual
/// cause is a `server.data_dir` naming somewhere that is not a store, and
/// a probe that does not say which directory leaves an operator guessing.
pub(super) async fn readyz<W>(wr: &mut W, state: &State, keep: bool) -> Result<Served>
where
    W: AsyncWrite + Unpin,
{
    let dir = state.dir.clone();
    let storage = state.cfg.storage.clone();
    // Opening SQLite is blocking, so it goes where the scan goes.
    let outcome = tokio::task::spawn_blocking(move || health::readiness(&dir, &storage)).await?;
    match outcome {
        Ok(()) => plain(wr, state, 200, "ready", keep).await,
        Err(e) => {
            tracing::warn!("readiness failed: {e:#}");
            let msg = format!("not ready: {e:#}");
            status_with(wr, state, 503, &msg, keep, &[("Retry-After", "5")]).await?;
            Ok(Served {
                stats: None,
                reusable: true,
            })
        }
    }
}

/// `GET /metrics`: the store's own numbers, in the Prometheus text format.
///
/// The same figures as `Store::stats`, reachable with no shell on the box.
/// See [`health`] for what a scrape can and cannot tell you about the
/// ingest agent, a different process from this one.
pub(super) async fn metrics<W>(wr: &mut W, state: &State, keep: bool) -> Result<Served>
where
    W: AsyncWrite + Unpin,
{
    let dir = state.dir.clone();
    let storage = state.cfg.storage.clone();
    let cache = state.metrics.clone();
    let rendered =
        tokio::task::spawn_blocking(move || cache.text(&dir, &storage, logpress_version::VERSION))
            .await?;
    match rendered {
        Ok(text) => {
            let mut headers = Vec::new();
            headers.extend(state.cors());
            http::write_response(
                wr,
                200,
                health::METRICS_CONTENT_TYPE,
                text.as_bytes(),
                keep,
                &headers,
            )
            .await?;
            Ok(Served {
                stats: None,
                reusable: true,
            })
        }
        // A store that is present and unreadable is a real failure; the
        // scrape must show it rather than report an empty target.
        Err(e) => {
            tracing::warn!("metrics failed: {e:#}");
            refuse(wr, state, 500, &format!("{e:#}"), keep).await
        }
    }
}

/// A plain-text status carrying `extra` and whatever CORS headers the
/// policy adds: [`http::respond_status`] plus the CORS half.
///
/// Every status goes through here, not `respond_status` directly, because
/// a browser cannot read the body of a cross-origin response with no
/// `Access-Control-Allow-Origin`, not even to show the status.
pub(super) async fn status_with<W>(
    wr: &mut W,
    state: &State,
    code: u16,
    msg: &str,
    keep_alive: bool,
    extra: &[(&str, &str)],
) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    let mut headers = extra.to_vec();
    headers.extend(state.cors());
    http::write_response(
        wr,
        code,
        "text/plain; charset=utf-8",
        msg.as_bytes(),
        keep_alive,
        &headers,
    )
    .await
}
