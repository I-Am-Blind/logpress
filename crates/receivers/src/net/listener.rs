//! Connection serving. One task per connection, all feeding the single writer.
//!
//! A connection that misbehaves (bad frame, oversized length, unsupported
//! version) loses only itself. Nothing a client sends can take down the
//! process or affect another connection's data.
//!
//! There is a bound on how many of them there may be, set by
//! `logpress_config::INGEST_MAX_CONNECTIONS`. There is also a bound on how
//! long one may hold a slot without having introduced itself, the other half
//! of the same problem: see `HELLO_TIMEOUT`, and read it for what is not
//! bounded after that, and why.
//!
//! Nothing here knows what a socket is. `serve_conn` is generic over
//! `AsyncRead + AsyncWrite`, and the concrete transport comes from
//! [`logpress_wire::transport`], which is what lets a collector accept TCP
//! and lets tests run the whole path over an in-process pipe. The one thing
//! it is told about the transport is a [`transport::Source`], both the name
//! every refusal here puts in the log and the switch that closes the SDK
//! door on a network endpoint.

use anyhow::Result;
use logpress_ingest::Msg;
use logpress_wire::proto::{self, FrameDecoder};
use logpress_wire::transport;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, Semaphore};

/// How long an accepted connection has to introduce itself.
///
/// `HELLO` is this protocol's request head: `docs/WIRE.md` requires it
/// first, and the frame loop below refuses everything else until it
/// arrives, so an un-introduced connection holds a slot and the
/// `logpress_config::INGEST_CONN_FIXED_BYTES` read buffer against nothing.
/// Ten seconds matches what `logpress_wire::http1` gives an HTTP request
/// head, for the same reason: every real sender writes it in the same
/// breath as the connect, so the number only needs to clear a round trip.
///
/// This bounds the introduction, not the connection: there is no deadline
/// after `HELLO`. `docs/WIRE.md` records that keepalives are not
/// implemented, so nothing a healthy client sends distinguishes "quiet"
/// from "gone", and a service that logs once an hour is quiet for an hour.
/// Closing on silence would drop live SDK clients to bound an attacker who
/// need only send one frame to be exempt; the real fix is the keepalive
/// the wire format already reserves a frame for, a protocol change.
const HELLO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Accept loop over a bound transport.
#[derive(Debug)]
pub struct Listener {
    inner: transport::Listener,
}

impl Listener {
    pub async fn bind(ep: &transport::Endpoint) -> Result<Self> {
        Ok(Listener {
            inner: transport::Listener::bind(ep).await?,
        })
    }

    pub fn describe(&self) -> String {
        self.inner.describe()
    }

    /// Accept until something goes wrong, holding at most `max_conns` open.
    ///
    /// The cap is refused, not queued. Not accepting at all would leave the
    /// connection in the kernel's backlog, where a client sits waiting on a
    /// socket it believes is connected and learns nothing until it gives up,
    /// and where, once the backlog is full too, the kernel drops the SYN
    /// silently. Accepting and closing is a `FIN` the client gets at once,
    /// so an SDK reconnects with its backoff instead of stalling, and there
    /// is a line in the log naming the setting.
    ///
    /// The wire has no frame for "busy": `docs/WIRE.md` defines
    /// `BLOCK_REJECT` for a block and nothing general, and inventing one
    /// would be a protocol change no existing SDK would read, so the
    /// refusal is the close and the visibility is the log line.
    pub async fn serve(
        mut self,
        tx: mpsc::Sender<Msg>,
        budget: Arc<Semaphore>,
        max_conns: usize,
    ) -> Result<()> {
        let next_id = Arc::new(AtomicU64::new(1));
        // `max(1)`: a cap of zero would accept nothing, a configuration
        // nobody means and that `Config::validate` refuses. A listener
        // serving no one silently is worse than one serving one at a time.
        let slots = Arc::new(Semaphore::new(max_conns.max(1)));
        // Whether the log already says this listener is full. A refusal
        // storm is one line per episode, not one per connection, since the
        // case this fires in is the one where a line per connection becomes
        // a second denial of service aimed at the disk.
        let full = Arc::new(AtomicBool::new(false));
        loop {
            let stream = match self.inner.accept().await {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!("accept failed: {e}");
                    continue;
                }
            };
            let Ok(slot) = slots.clone().try_acquire_owned() else {
                if !full.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        "refusing connections: {max_conns} are already open, which is \
                         ingest.max_connections. Each one holds a {} KiB read buffer; \
                         raise the setting if this host has the memory, or find what \
                         is opening them.",
                        logpress_config::INGEST_CONN_FIXED_BYTES / 1024
                    );
                }
                // Dropped, which closes it. Nothing was read, so nothing this
                // caller sent has cost anything but the accept.
                drop(stream);
                continue;
            };
            full.store(false, Ordering::Relaxed);
            let id = next_id.fetch_add(1, Ordering::Relaxed);
            let tx = tx.clone();
            let budget = budget.clone();
            // Taken here, not inside `serve_conn`, which is generic over the
            // stream and so cannot ask a bare `AsyncRead` where it came from.
            let source = stream.source().clone();
            tokio::spawn(async move {
                if let Err(e) = serve_conn(id, source.clone(), stream, tx.clone(), budget).await {
                    tracing::debug!("connection {id} from {source} ended: {e}");
                }
                let _ = tx.send(Msg::Disconnected { id }).await;
                // Held until here, not dropped at the end of `serve_conn`,
                // so the slot frees only once the writer has been told the
                // connection is gone. Releasing earlier would let the map
                // outgrow the cap.
                drop(slot);
            });
        }
    }
}

/// Splits a stream, tells the writer about the new connection over `tx`, and
/// spawns the task that drains its outbound channel onto the write half.
/// Returns the read half, which the caller keeps reading from.
async fn spawn_outbound<S>(
    id: u64,
    source: &transport::Source,
    stream: S,
    tx: &mpsc::Sender<Msg>,
) -> Result<tokio::io::ReadHalf<std::pin::Pin<Box<S>>>>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    // `tokio::io::split`, not `UnixStream::into_split`: the latter is an
    // inherent method, unreachable through a trait bound, and would tie
    // this function to a Unix socket.
    let (rd, mut wr) = tokio::io::split(Box::pin(stream));
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    tx.send(Msg::Connected {
        id,
        source: source.clone(),
        out: out_tx,
    })
    .await?;

    // Outbound (ACKs, later control frames) rides its own task so a slow reader
    // on our side can never stall ingest.
    tokio::spawn(async move {
        while let Some(bytes) = out_rx.recv().await {
            if wr.write_all(&bytes).await.is_err() {
                break;
            }
        }
    });
    Ok(rd)
}

async fn serve_conn<S>(
    id: u64,
    source: transport::Source,
    stream: S,
    tx: mpsc::Sender<Msg>,
    budget: Arc<Semaphore>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let mut rd = spawn_outbound(id, &source, stream, &tx).await?;

    let mut dec = FrameDecoder::new();
    let mut buf = vec![0u8; logpress_config::INGEST_CONN_FIXED_BYTES];
    let mut said_hello = false;
    loop {
        // Bounded only until the introduction. See `HELLO_TIMEOUT` for why
        // the reads after it are not, and what would have to change for them
        // to be.
        let n = if said_hello {
            rd.read(&mut buf).await?
        } else {
            match tokio::time::timeout(HELLO_TIMEOUT, rd.read(&mut buf)).await {
                Ok(r) => r?,
                Err(_) => {
                    tracing::warn!(
                        held_secs = HELLO_TIMEOUT.as_secs(),
                        "closing connection {id} from {source}: it sent no HELLO within {}s and \
                         was holding one of ingest.max_connections and a {} KiB read buffer \
                         without having introduced itself",
                        HELLO_TIMEOUT.as_secs(),
                        logpress_config::INGEST_CONN_FIXED_BYTES / 1024,
                    );
                    return Ok(());
                }
            }
        };
        if n == 0 {
            return Ok(());
        }
        dec.feed(&buf[..n]);
        loop {
            let frame = match dec.next_frame() {
                Ok(Some(f)) => f,
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!("connection {id} from {source} sent a bad frame, closing: {e}");
                    return Ok(());
                }
            };

            if !handle_frame(id, &source, frame, &budget, &tx, &mut said_hello).await? {
                return Ok(());
            }
        }
    }
}

/// Handles one decoded frame: checks its direction bit, reserves its byte
/// weight from `budget`, and dispatches it by frame type. Returns `Ok(true)`
/// to keep the connection's read loop going and `Ok(false)` where the
/// connection must close; a real I/O or protocol error is still propagated
/// with `?`.
async fn handle_frame(
    id: u64,
    source: &transport::Source,
    frame: proto::Frame,
    budget: &Arc<Semaphore>,
    tx: &mpsc::Sender<Msg>,
    said_hello: &mut bool,
) -> Result<bool> {
    // Reserve the frame's own weight before handing it on, and give the
    // reservation to the writer so it is released when the frame is applied,
    // not when it is queued. Awaiting here is the backpressure: this task
    // stops reading, the socket buffer fills, and the client feels it.
    //
    // Bytes, not a message count: frames run to MAX_FRAME_LEN, so a count is
    // not a memory bound.
    //
    // A frame carrying the wrong direction bit is ignored, per docs/WIRE.md.
    // This end only ever receives frames flagged DIR_TO_AGENT; one flowing
    // the other way means the peer is confused about which side it is, and
    // acting on it would let a reply be mistaken for a request. Checked
    // before the byte budget so a stream of them cannot reserve anything.
    if frame.flags & 1 != proto::DIR_TO_AGENT {
        tracing::debug!(
            "connection {id} from {source} sent a frame with the wrong direction \
             bit, ignoring"
        );
        return Ok(true);
    }

    let weight = frame_weight(frame.payload.len());
    let permit = match budget.clone().acquire_many_owned(weight).await {
        Ok(p) => p,
        // Only when the semaphore is closed, which is shutdown.
        Err(_) => return Ok(false),
    };
    match frame.ftype {
        proto::T_HELLO => match proto::parse_hello(&frame.payload) {
            Ok(h) => {
                *said_hello = true;
                tx.send(Msg::Hello {
                    id,
                    raw: frame.payload,
                    hello: h,
                    permit,
                })
                .await?;
            }
            Err(e) => {
                tracing::warn!("connection {id} from {source} bad HELLO: {e}");
                return Ok(false);
            }
        },
        _ if !*said_hello => {
            tracing::warn!(
                "connection {id} from {source} sent {:#04x} before HELLO",
                frame.ftype
            );
            return Ok(false);
        }
        // The SDK write path, refused on a network endpoint.
        //
        // A credential gates `T_BLOCK` and the sync frames that cite it, but
        // nothing else on this port gates these three: without this refusal,
        // a listener on `tcp:` would accept records from anything that
        // could reach the port, under any service name it chose (CWE-306,
        // the shape of CVE-2025-12969 and CVE-2024-45043).
        //
        // All three, because all three are the SDK and only the SDK. A
        // forwarder never sends a REG or a BATCH, so refusing them cannot
        // touch the authenticated path; refusing only `T_LOG_BATCH` would
        // still let an unauthenticated peer append to the write-ahead log
        // via the two registrations.
        //
        // The Unix socket keeps all three: the trusted-host assumption the
        // SDK path relies on does not survive being moved to TCP. An SDK on
        // another machine writes to its own host's instance, which forwards
        // from there (`docs/TOPOLOGY.md`), the one shape where a record's
        // origin is something better than a claim.
        //
        // Closed, not ignored: `docs/WIRE.md` gives this protocol no general
        // refusal frame (`BLOCK_REJECT` is a block's), so the close is the
        // only refusal available, same reasoning as the connection cap above.
        proto::T_LOG_BATCH | proto::T_TEMPLATE_REG | proto::T_KEY_REG if source.is_network() => {
            tracing::warn!(
                "refusing {:#04x} from {source} on connection {id}: this is a network \
                 endpoint and an SDK record write cannot authenticate, so any peer \
                 that reached this port could store records under any service name \
                 it chose. Run an agent on the sending host, point the SDK at its \
                 unix socket, and forward from there — a forwarder proves which \
                 credential it holds. See SECURITY.md.",
                frame.ftype
            );
            return Ok(false);
        }
        proto::T_TEMPLATE_REG => match proto::parse_template_reg(&frame.payload) {
            Ok(r) => {
                tx.send(Msg::Template {
                    id,
                    raw: frame.payload,
                    reg: r,
                    permit,
                })
                .await?
            }
            Err(e) => {
                tracing::warn!("connection {id} from {source} bad TEMPLATE_REG: {e}");
                return Ok(false);
            }
        },
        // The third frame of the forwarding handshake. Verified by the
        // writer, not here: the challenge it answers was minted there
        // and lives with the connection's other per-peer state.
        proto::T_AUTH => match proto::parse_auth(&frame.payload) {
            Ok(proof) => tx.send(Msg::Auth { id, proof, permit }).await?,
            Err(e) => {
                tracing::warn!("connection {id} from {source} bad AUTH: {e}");
                return Ok(false);
            }
        },
        proto::T_KEY_REG => match proto::parse_key_reg(&frame.payload) {
            Ok(r) => {
                tx.send(Msg::Key {
                    id,
                    raw: frame.payload,
                    reg: r,
                    permit,
                })
                .await?
            }
            Err(e) => {
                tracing::warn!("connection {id} from {source} bad KEY_REG: {e}");
                return Ok(false);
            }
        },
        // `send` here awaits when the writer is behind. That pause is the
        // backpressure: this task stops reading, the socket buffer fills,
        // and the client feels it, the only place it can be handled, since
        // the SDK drops oldest by design.
        proto::T_LOG_BATCH => match proto::parse_log_batch(&frame.payload) {
            Ok(b) => {
                tx.send(Msg::Batch {
                    id,
                    raw: frame.payload,
                    batch: b,
                    permit,
                })
                .await?
            }
            Err(e) => {
                tracing::warn!("connection {id} from {source} bad LOG_BATCH: {e}");
                return Ok(false);
            }
        },
        // Forwarding frames. Parsed by the writer, not here: admitting a
        // block needs the per-connection id tables it owns.
        proto::T_BLOCK | proto::T_TEMPLATE_SYNC | proto::T_KEY_SYNC | proto::T_GDICT_SYNC => {
            tx.send(Msg::Block {
                id,
                raw: frame.payload,
                ftype: frame.ftype,
                permit,
            })
            .await?;
        }
        proto::T_PING => { /* keepalive; nothing to do */ }
        other => {
            // Ignored, not fatal. docs/WIRE.md requires this so the
            // frame-type space can grow: a newer SDK sending a frame this
            // build has never heard of must degrade to "that signal is
            // missing," not get hung up on. Closing here would mean an old
            // build silently drops all of a new client's logs over one
            // unknown frame.
            tracing::debug!(
                "connection {id} from {source} sent unknown frame {other:#04x}, ignoring"
            );
        }
    }
    Ok(true)
}

/// Permits a frame reserves. One permit per KiB, rounded up, because tokio's
/// semaphore counts in u32 and a byte-per-permit budget would cap at 4 GiB
/// while making every acquire needlessly large.
pub fn frame_weight(payload_len: usize) -> u32 {
    ((payload_len / 1024) + 1).min(u32::MAX as usize) as u32
}

/// Permits the whole budget holds.
pub fn budget_permits(max_queued_bytes: usize) -> u32 {
    ((max_queued_bytes / 1024).max(1)).min(u32::MAX as usize) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_weight_never_rounds_to_zero() {
        // A zero-permit acquire reserves nothing, so a flood of tiny frames
        // would pass the budget untouched.
        assert_eq!(frame_weight(0), 1);
        assert_eq!(frame_weight(1), 1);
        assert_eq!(frame_weight(1024), 2);
        assert_eq!(frame_weight(1_048_576), 1025);
    }

    /// The slot it was refused must come back when a connection ends: a cap
    /// that never releases is a lockout.
    #[tokio::test]
    async fn a_connection_past_the_cap_is_closed_at_once_and_the_slot_comes_back() {
        let ep = transport::Endpoint::Memory(format!("listener-cap-{}", std::process::id()));
        let l = Listener::bind(&ep).await.expect("bind memory:");
        let (tx, mut rx) = mpsc::channel(64);
        let budget = Arc::new(Semaphore::new(1024));
        tokio::spawn(l.serve(tx, budget, 1));

        let first = transport::connect(&ep).await.expect("connect");
        // Waiting for this is what makes the test deterministic: the slot is
        // taken before the task that sends it is spawned, so a `Connected`
        // here proves the cap is full.
        match rx.recv().await {
            Some(Msg::Connected { .. }) => {}
            other => panic!("expected Connected, got {:?}", other.is_some()),
        }

        let mut second = transport::connect(&ep).await.expect("connect again");
        let mut byte = [0u8; 1];
        let n = second.read(&mut byte).await.expect("read the refusal");
        assert_eq!(n, 0, "a refused connection must be closed, not held open");
        assert!(
            rx.try_recv().is_err(),
            "a refused connection must never reach the writer"
        );

        drop(first);
        drop(second);
        // The refused connection sends nothing, so the only message left is
        // the first one ending.
        match rx.recv().await {
            Some(Msg::Disconnected { .. }) => {}
            other => panic!("expected Disconnected, got {:?}", other.is_some()),
        }
        // The slot is released just after that message is sent, so the
        // retry is for the ordering between two tasks, not for a slow
        // machine. Admission is read off the writer's channel, not the
        // socket: an accepted connection is silent until it has said HELLO,
        // so waiting for a byte on it would wait forever.
        let mut admitted = false;
        for _ in 0..200 {
            let again = transport::connect(&ep).await.expect("connect a third time");
            match tokio::time::timeout(std::time::Duration::from_millis(20), rx.recv()).await {
                Ok(Some(Msg::Connected { .. })) => {
                    admitted = true;
                    break;
                }
                _ => drop(again),
            }
        }
        assert!(
            admitted,
            "the slot never came back after a connection ended"
        );
    }

    /// A version-3 SDK introduction: no capability tail, so no roles and
    /// nothing to authenticate with. This is what every shipped SDK sends.
    fn sdk_hello() -> Vec<u8> {
        proto::encode_frame(
            proto::DIR_TO_AGENT,
            proto::T_HELLO,
            &proto::encode_hello(&proto::Hello {
                version: 3,
                service: "checkout".into(),
                instance_id: "inst-1".into(),
                pid: 1,
                start_unix_nanos: 0,
                caps: None,
            }),
        )
    }

    /// A well-formed `LOG_BATCH` carrying no records.
    ///
    /// The network refusal happens before the payload is parsed, so its
    /// contents do not matter there. They matter in the control below, where
    /// the same bytes have to reach the writer.
    fn empty_batch() -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&1u64.to_le_bytes()); // batch_seq
        p.extend_from_slice(&0u64.to_le_bytes()); // base timestamp
        p.push(0); // uvarint: no records
        proto::encode_frame(proto::DIR_TO_AGENT, proto::T_LOG_BATCH, &p)
    }

    /// A collector's TCP port authenticates forwarders; an SDK record write
    /// must never pass through unauthenticated, or anything that can reach
    /// the port could store records under any service name it chooses. The
    /// batch must never reach the writer.
    ///
    /// Read off the writer's inbox, not the socket: the close only completes
    /// once the `Connected` message is dropped, since it carries the
    /// outbound sender and the task holding the write half lives until that
    /// sender goes. A real writer drops it when it removes the connection;
    /// this test does it by draining. See
    /// `forward.rs::an_sdk_record_write_is_refused_on_a_network_endpoint` for
    /// the close held against a real writer.
    #[tokio::test]
    async fn an_sdk_write_is_refused_on_a_network_endpoint() {
        let l = Listener::bind(&transport::Endpoint::Tcp("127.0.0.1:0".into()))
            .await
            .expect("bind tcp:");
        let addr = l.describe().trim_start_matches("tcp:").to_string();
        let (tx, mut rx) = mpsc::channel(64);
        tokio::spawn(l.serve(tx, Arc::new(Semaphore::new(1024)), 8));

        let mut c = transport::connect(&transport::Endpoint::Tcp(addr))
            .await
            .expect("connect");
        c.write_all(&sdk_hello()).await.unwrap();
        c.write_all(&empty_batch()).await.unwrap();

        // `Disconnected` is the barrier: the connection task sends it only
        // after `serve_conn` has returned, so everything the connection was
        // ever going to produce has arrived by then.
        let (mut saw_hello, mut saw_batch) = (false, false);
        loop {
            match rx.recv().await {
                Some(Msg::Hello { .. }) => saw_hello = true,
                Some(Msg::Batch { .. }) => saw_batch = true,
                Some(Msg::Disconnected { .. }) | None => break,
                Some(_) => {}
            }
        }
        assert!(
            saw_hello,
            "the introduction itself is still accepted; only the write is not"
        );
        assert!(
            !saw_batch,
            "an unauthenticated peer's batch reached the writer"
        );

        // The socket closes once the outbound sender the drain above dropped
        // has released the write half.
        let mut byte = [0u8; 1];
        assert_eq!(
            c.read(&mut byte).await.expect("read the refusal"),
            0,
            "a refused SDK write must close the connection, not hold it open"
        );
    }

    /// The other half, and the reason the refusal is scoped to the endpoint,
    /// not the frame: a local socket keeps the SDK path, since the trusted
    /// host stands in for a credential there.
    ///
    /// Without this the refusal above would pass just as well if SDK writes
    /// had stopped working everywhere, the failure easiest to ship by
    /// accident.
    #[tokio::test]
    async fn the_same_sdk_write_reaches_the_writer_on_a_local_endpoint() {
        let ep = transport::Endpoint::Memory(format!("listener-sdk-{}", std::process::id()));
        let l = Listener::bind(&ep).await.expect("bind memory:");
        let (tx, mut rx) = mpsc::channel(64);
        tokio::spawn(l.serve(tx, Arc::new(Semaphore::new(1024)), 8));

        let mut c = transport::connect(&ep).await.expect("connect");
        c.write_all(&sdk_hello()).await.unwrap();
        c.write_all(&empty_batch()).await.unwrap();

        let mut saw_batch = false;
        for _ in 0..3 {
            match rx.recv().await {
                Some(Msg::Batch { .. }) => {
                    saw_batch = true;
                    break;
                }
                Some(_) => {}
                None => break,
            }
        }
        assert!(saw_batch, "a local SDK write must still reach the writer");
    }

    /// This port's idle timeout, matching `net/http1.rs`, which closes an
    /// HTTP connection that sends no request. Here the cost of not closing
    /// is worse, because the 64 KiB read buffer is allocated before the
    /// first read, not grown by it.
    ///
    /// On a paused clock, so the ten-second bound is asserted in microseconds.
    #[tokio::test(start_paused = true)]
    async fn a_connection_that_never_introduces_itself_is_closed_and_its_slot_returned() {
        let ep = transport::Endpoint::Memory(format!("listener-hello-{}", std::process::id()));
        let l = Listener::bind(&ep).await.expect("bind memory:");
        let (tx, mut rx) = mpsc::channel(64);
        tokio::spawn(l.serve(tx, Arc::new(Semaphore::new(1024)), 1));

        let mut silent = transport::connect(&ep).await.expect("connect");
        match rx.recv().await {
            Some(Msg::Connected { .. }) => {}
            other => panic!("expected Connected, got {:?}", other.is_some()),
        }

        // The close is what the caller sees, and `Disconnected` is what the
        // writer sees. Both, because a connection that is closed without the
        // writer being told would leave its `Conn` entry behind and the cap
        // counting it forever.
        let mut byte = [0u8; 1];
        assert_eq!(
            silent.read(&mut byte).await.expect("read the close"),
            0,
            "a connection that never said HELLO was held open"
        );
        match rx.recv().await {
            Some(Msg::Disconnected { .. }) => {}
            other => panic!("expected Disconnected, got {:?}", other.is_some()),
        }
    }

    /// The bound is on the introduction, not the connection: `docs/WIRE.md`
    /// records that keepalives are not implemented, so a client with
    /// nothing to log sends nothing at all, and closing on silence would
    /// drop live SDK clients to bound an attacker who need only send one
    /// frame to be exempt.
    #[tokio::test(start_paused = true)]
    async fn a_client_that_said_hello_and_then_went_quiet_is_left_alone() {
        let ep = transport::Endpoint::Memory(format!("listener-quiet-{}", std::process::id()));
        let l = Listener::bind(&ep).await.expect("bind memory:");
        let (tx, mut rx) = mpsc::channel(64);
        tokio::spawn(l.serve(tx, Arc::new(Semaphore::new(1024)), 1));

        let mut c = transport::connect(&ep).await.expect("connect");
        c.write_all(&sdk_hello()).await.expect("introduce");
        loop {
            match rx.recv().await {
                Some(Msg::Hello { .. }) => break,
                Some(_) => {}
                None => panic!("the introduction never reached the writer"),
            }
        }

        // Far past `HELLO_TIMEOUT`, on a clock that reaches it instantly.
        tokio::time::sleep(HELLO_TIMEOUT * 60).await;
        assert!(
            rx.try_recv().is_err(),
            "a quiet client that had introduced itself was disconnected"
        );
        let mut byte = [0u8; 1];
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), c.read(&mut byte))
                .await
                .is_err(),
            "the connection was closed rather than left open"
        );
    }

    /// The budget must hold at least as many permits as the largest single
    /// frame needs, or that frame can never be admitted.
    #[test]
    fn the_default_budget_admits_the_largest_frame() {
        let permits = budget_permits(64 << 20);
        assert!(
            permits >= frame_weight(logpress_wire::proto::MAX_FRAME_LEN),
            "{permits}"
        );
    }
}
