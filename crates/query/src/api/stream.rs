//! Writing an answer while it is still being found: admission, the
//! row queue, and the chunked NDJSON body.

use super::*;
use std::ops::ControlFlow;
use tokio::sync::SemaphorePermit;
use tokio::task::JoinHandle;

/// One JSON object per line, which is what the CLI prints.
const CONTENT_TYPE: &str = "application/x-ndjson";

/// How long a request waits for a slot before being told to retry.
///
/// A client that gets a 503 with `Retry-After` backs off; one held past its own
/// timeout is retried anyway, wasting the hold.
const ADMISSION_WAIT: Duration = Duration::from_secs(5);

/// Rows the scan may run ahead of the socket before it has to wait.
///
/// Also the cancellation point: the scan stops at the first send that fails, so a
/// hung-up client is noticed within one queue's worth of rows.
pub(super) const ROW_QUEUE: usize = 256;

/// Rows are coalesced up to this much before a chunk is written.
///
/// Only takes rows already waiting, so coalescing never delays the first row.
pub(super) const CHUNK_BYTES: usize = 64 * 1024;

/// [`http::begin_chunked`], plus the headers that function has no parameter for.
///
/// A browser drops a response whose head lacks `Access-Control-Allow-Origin`
/// even after a successful preflight, so the streaming path needs it too.
pub(super) async fn begin_stream<W>(wr: &mut W, state: &State, keep_alive: bool) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    http::begin_chunked(wr, 200, CONTENT_TYPE, keep_alive, &state.cors()).await?;
    Ok(())
}

/// Run the query and write it out as it arrives.
///
/// Admission and the block bound are checked first; either can refuse with a status.
/// What follows the last row depends on how the scan ended: failure or a vanished
/// cursor block is reported, a hung-up client is owed nothing, a whole answer gets
/// its closing lines.
pub(super) async fn stream_query<W>(
    wr: &mut W,
    opts: query::QueryOpts,
    paging: Paging,
    state: &State,
    keep_alive: bool,
) -> Result<Served>
where
    W: AsyncWrite + Unpin,
{
    // Echoed back in the two refusals that name it, so a client reading a 400
    // or a 410 sees the token it sent rather than a description of one.
    let sent = opts.after.map(|at| cursor_text(paging.fingerprint, at));
    let limit = opts.limit;
    let permit = match admit(wr, state, keep_alive).await? {
        ControlFlow::Continue(permit) => permit,
        ControlFlow::Break(refused) => return Ok(refused),
    };
    if let ControlFlow::Break(refused) = enforce_block_bound(wr, &opts, state, keep_alive).await? {
        return Ok(refused);
    }

    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(ROW_QUEUE);
    let scan = spawn_scan(state, opts, tx);
    let pumped = pump_rows(wr, &mut rx, state, keep_alive).await;
    // Releases the scan if it is waiting on a full queue, turning a hung-up client
    // into a stopped scan.
    drop(rx);
    let scanned = scan.await?;
    drop(permit);

    let (st, last) = match scanned {
        Ok(v) => v,
        Err(e) => {
            let msg = format!("{e:#}");
            let reusable = end_with_error(wr, state, keep_alive, pumped.started, 500, &msg).await?;
            return Ok(Served {
                stats: None,
                reusable,
            });
        }
    };

    if pumped.client_gone {
        return Ok(Served {
            stats: Some(st),
            reusable: false,
        });
    }

    // A cursor whose block is no longer in range. `410 Gone`, not `404`: the block was
    // here and is not, telling the client to start over rather than retry.
    if st.cursor_block_gone {
        let msg = cursor_gone(sent.as_deref().unwrap_or("?"));
        let reusable = end_with_error(wr, state, keep_alive, pumped.started, 410, &msg).await?;
        return Ok(Served {
            stats: Some(st),
            reusable,
        });
    }

    if !pumped.started {
        begin_stream(wr, state, keep_alive).await?;
    }
    finish_stream(wr, &st, paging, limit, last).await?;
    Ok(Served {
        stats: Some(st),
        reusable: true,
    })
}

/// Wait for a query slot.
///
/// Breaks with the refusal it already wrote: 503 with `Retry-After` if every slot
/// stayed busy for [`ADMISSION_WAIT`], or 503 with no retry if the server is
/// shutting down.
async fn admit<'s, W>(
    wr: &mut W,
    state: &'s State,
    keep_alive: bool,
) -> Result<ControlFlow<Served, SemaphorePermit<'s>>>
where
    W: AsyncWrite + Unpin,
{
    match tokio::time::timeout(ADMISSION_WAIT, state.admission.acquire()).await {
        Ok(Ok(permit)) => Ok(ControlFlow::Continue(permit)),
        Ok(Err(_)) => {
            status_with(wr, state, 503, "shutting down", false, &[]).await?;
            Ok(ControlFlow::Break(Served {
                stats: None,
                reusable: false,
            }))
        }
        Err(_) => {
            let msg = "query.max_concurrent queries are already running";
            status_with(wr, state, 503, msg, keep_alive, &[("Retry-After", "1")]).await?;
            Ok(ControlFlow::Break(Served {
                stats: None,
                reusable: true,
            }))
        }
    }
}

/// Refuse a query over `query.max_blocks_scanned` with a 422, and one whose
/// blocks could not be counted with a 500.
///
/// Breaks with the refusal it wrote.
async fn enforce_block_bound<W>(
    wr: &mut W,
    opts: &query::QueryOpts,
    state: &State,
    keep_alive: bool,
) -> Result<ControlFlow<Served>>
where
    W: AsyncWrite + Unpin,
{
    let (code, msg) = match check_block_bound(opts, state).await {
        Ok(None) => return Ok(ControlFlow::Continue(())),
        Ok(Some(msg)) => (422, msg),
        Err(e) => (500, format!("{e:#}")),
    };
    status_with(wr, state, code, &msg, keep_alive, &[]).await?;
    Ok(ControlFlow::Break(Served {
        stats: None,
        reusable: true,
    }))
}

/// What the scan hands back: its statistics, and where the last row it sent
/// sits, for the `_cursor` line.
type Scanned = (query::QueryStats, Option<query::scan::Position>);

/// Start the scan, sending each row down `tx` as one NDJSON line.
///
/// `query::run` is synchronous, CPU-bound, and holds a `thread::scope` while
/// it decodes, so it belongs on a blocking thread and not on the runtime.
fn spawn_scan(
    state: &State,
    opts: query::QueryOpts,
    tx: mpsc::Sender<Vec<u8>>,
) -> JoinHandle<Result<Scanned>> {
    let dir = state.dir.clone();
    let cfg = state.cfg.clone();
    tokio::task::spawn_blocking(move || {
        // Where the last row handed over sits, for the `_cursor` line. Kept out of the
        // channel: only the final position is read, so carrying it on every row would
        // cost every query for one read.
        let mut last: Option<query::scan::Position> = None;
        let st = query::run(&dir, &cfg, &opts, |ev, at| {
            let mut line = Vec::with_capacity(256);
            write_row(&mut line, ev)?;
            // A failed send means the client hung up; returning false stops the scan
            // instead of decoding the rest of the store for nobody.
            if tx.blocking_send(line).is_err() {
                return Ok(false);
            }
            last = at;
            Ok(true)
        })?;
        Ok((st, last))
    })
}

/// How the row pump ended.
struct Pumped {
    /// The head went out with the first row, so anything said after it has
    /// to be said in the stream.
    started: bool,
    /// A write to the client failed: it hung up before the last row.
    client_gone: bool,
}

/// Write the scan's rows to the client as they arrive, until the scan stops
/// sending or the client stops reading.
///
/// The head goes out with the first chunk, so a scan that sends no row leaves
/// it unwritten.
async fn pump_rows<W>(
    wr: &mut W,
    rx: &mut mpsc::Receiver<Vec<u8>>,
    state: &State,
    keep_alive: bool,
) -> Pumped
where
    W: AsyncWrite + Unpin,
{
    let mut started = false;
    let mut pending: Vec<u8> = Vec::with_capacity(CHUNK_BYTES);
    while let Some(line) = rx.recv().await {
        pending.extend_from_slice(&line);
        // Only rows that are already waiting, so this never delays the first.
        while pending.len() < CHUNK_BYTES {
            match rx.try_recv() {
                Ok(more) => pending.extend_from_slice(&more),
                Err(_) => break,
            }
        }
        if !started {
            if begin_stream(wr, state, keep_alive).await.is_err() {
                return Pumped {
                    started,
                    client_gone: true,
                };
            }
            started = true;
        }
        if http::write_chunk(wr, &pending).await.is_err() {
            return Pumped {
                started,
                client_gone: true,
            };
        }
        pending.clear();
    }
    Pumped {
        started,
        client_gone: false,
    }
}

/// Tell the client its answer failed: a status if nothing has been written yet, or a
/// final `_error` line once the head has gone out.
///
/// Returns whether the connection can carry another request; it cannot after an
/// `_error` line.
async fn end_with_error<W>(
    wr: &mut W,
    state: &State,
    keep_alive: bool,
    started: bool,
    code: u16,
    msg: &str,
) -> Result<bool>
where
    W: AsyncWrite + Unpin,
{
    if !started {
        status_with(wr, state, code, msg, keep_alive, &[]).await?;
        return Ok(true);
    }
    let line = error_line(msg);
    let _ = http::write_chunk(wr, line.as_bytes()).await;
    let _ = http::end_chunked(wr).await;
    Ok(false)
}

/// The lines a whole answer ends with, then the end of the body.
async fn finish_stream<W>(
    wr: &mut W,
    st: &query::QueryStats,
    paging: Paging,
    limit: usize,
    last: Option<query::scan::Position>,
) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    // Before the summary: it says the summary's counts are short. See [`write_partial`].
    if st.blocks_skipped_corrupt > 0 {
        let mut line = Vec::new();
        write_partial(&mut line, st)?;
        http::write_chunk(wr, &line).await?;
    }
    if has_summary(st) {
        let mut line = Vec::new();
        write_summary(&mut line, st)?;
        http::write_chunk(wr, &line).await?;
    }
    // Only on a full page: a short page is the end of the answer, and a cursor on it
    // would send the client back for nothing.
    if paging.on && limit > 0 && st.events_emitted >= limit as u64 {
        if let Some(at) = last {
            let mut line = Vec::new();
            write_cursor(&mut line, paging.fingerprint, at)?;
            http::write_chunk(wr, &line).await?;
        }
    }
    http::end_chunked(wr).await?;
    Ok(())
}

/// `None` when the query is within `query.max_blocks_scanned`, otherwise the
/// sentence explaining why it is not.
pub(super) async fn check_block_bound(
    opts: &query::QueryOpts,
    state: &State,
) -> Result<Option<String>> {
    let limit = state.max_blocks_scanned;
    if limit == 0 {
        return Ok(None);
    }
    let dir = state.dir.clone();
    let storage = state.cfg.storage.clone();
    let since = opts.since.unwrap_or(0);
    let until = opts.until.unwrap_or(u64::MAX);
    let counted = tokio::task::spawn_blocking(move || -> Result<u64> {
        let store = Store::open_readonly(&dir, &storage)?;
        store.count_blocks_in_range(since, until)
    })
    .await??;
    if counted <= limit {
        return Ok(None);
    }
    Ok(Some(format!(
        "this query covers {counted} blocks and query.max_blocks_scanned is {limit}; \
         narrow the range with since and until, or raise query.max_blocks_scanned"
    )))
}

pub(super) fn error_line(msg: &str) -> String {
    format!(
        "{{\"_error\":{}}}\n",
        serde_json::to_string(msg).unwrap_or_else(|_| "\"the query failed\"".into())
    )
}
