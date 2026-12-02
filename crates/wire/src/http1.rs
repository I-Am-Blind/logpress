//! HTTP/1.1, reduced to a small server's needs.
//!
//! Generic over `AsyncRead + AsyncWrite`, so a server built on it runs over
//! any [`crate::transport`] endpoint, including `memory:`, with no port and
//! no socket file to test against.
//!
//! Request heads go through `httparse`, not a hand-rolled parser: that is
//! where hand-rolling earns CVEs. Everything else is minimal: one request
//! per turn, two body framings, two response framings, no proxying, ranges,
//! or content negotiation.
//!
//! [`write_response`] sends a `Content-Length` body, for an answer whose
//! length is known up front. [`begin_chunked`] starts one whose length is
//! not known and must not be waited for, since the first bytes may need to
//! go out before the rest exists.
//!
//! [`MAX_HEAD`] bounds how much a connection may send before its request is
//! refused, but not how long that may take. [`IDLE_TIMEOUT`] bounds the wait
//! for a request to start; [`HEAD_TIMEOUT`] bounds the wait for one already
//! begun to finish. They differ because an idle keep-alive connection and
//! one stuck mid-head are different states and need different budgets.

use anyhow::Result;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
// tokio's clock, not the standard library's: it is what `tokio::time::timeout`
// waits on, and under `tokio::time::pause` it is what lets tests assert a
// sixty-second timeout without waiting a minute for it.
use tokio::time::Instant;

/// Largest request head accepted. Generous for the handful of headers a client
/// sends, and small enough that nobody can buy memory with headers.
pub const MAX_HEAD: usize = 16 * 1024;

/// How long a connection may hold its slot without beginning a request.
///
/// The keep-alive idle timeout: it applies equally to a connection just
/// accepted and to the gap between two requests on one being reused, since
/// the two are the same state and cannot be told apart from inside a read.
///
/// Sixty seconds, chosen to sit below the idle timeouts of the things
/// `docs/TOPOLOGY.md` puts in front of this server, not above them: nginx
/// defaults to 75s and Envoy to an hour. Closing first turns an idle
/// connection into a `FIN` the proxy handles routinely; closing last would
/// leave this end holding a slot for a socket nobody uses. Every client in
/// the documented deployments retries an idempotent request over a new
/// connection, so closing an idle one is ordinary HTTP.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a request head has to finish arriving, once one has begun.
///
/// Ten seconds for at most [`MAX_HEAD`] bytes, 1.6 KiB a second: two orders
/// of magnitude below the slowest link anything here is deployed over, and
/// generous enough that a paused sender is not mistaken for a stuck one. The
/// clock starts at the first byte and is never restarted by later ones; a
/// byte-a-second sender would otherwise reset the timer forever.
pub const HEAD_TIMEOUT: Duration = Duration::from_secs(10);

/// Header slots httparse is given.
const MAX_HEADERS: usize = 64;

/// A refusal: the status to send and the sentence to send with it.
pub type Refusal = (u16, &'static str);

/// What a request asked for, once its head has been read.
///
/// `Debug` is written by hand, not derived, so `authorization` prints as
/// `<set>` or `<none>`; a derived impl would put a bearer token in any log
/// line that formatted a request.
pub struct Head {
    pub method: String,
    /// The path with any query string removed.
    pub path: String,
    /// The raw query string, still percent-encoded and without the `?`.
    pub query: String,
    pub content_length: Option<usize>,
    pub chunked: bool,
    pub gzip: bool,
    /// The media type alone, lowercased, with any parameters dropped.
    pub content_type: String,
    /// The `Authorization` header verbatim, if there was one.
    pub authorization: Option<String>,
    pub keep_alive: bool,
    /// Set when a header was present but unusable, so the error can name it
    /// instead of surfacing as a generic 400 later.
    pub reject: Option<Refusal>,
}

impl std::fmt::Debug for Head {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Head")
            .field("method", &self.method)
            .field("path", &self.path)
            .field("query", &self.query)
            .field("content_length", &self.content_length)
            .field("chunked", &self.chunked)
            .field("gzip", &self.gzip)
            .field("content_type", &self.content_type)
            .field(
                "authorization",
                if self.authorization.is_some() {
                    &"<set>"
                } else {
                    &"<none>"
                },
            )
            .field("keep_alive", &self.keep_alive)
            .field("reject", &self.reject)
            .finish()
    }
}

/// Read until the end of the request head, returning its length including the
/// blank line. `None` on a clean close before any bytes.
///
/// `buf` carries whatever arrived past the head, which is how a keep-alive
/// connection does not drop a pipelined request on the floor.
///
/// Both deadlines are enforced here, so every server loop built on this call
/// has them. See [`IDLE_TIMEOUT`] and [`HEAD_TIMEOUT`] for the two numbers.
pub async fn read_head<R>(rd: &mut R, buf: &mut Vec<u8>) -> Result<Option<usize>>
where
    R: AsyncRead + Unpin,
{
    // `Some` once this request has begun, holding the instant it must finish
    // by. A non-empty `buf` on entry means it began on the previous turn (a
    // pipelined request in the same read as the last body), so it is already
    // past the idle question.
    let mut due = (!buf.is_empty()).then(|| Instant::now() + HEAD_TIMEOUT);
    loop {
        if let Some(i) = find_head_end(buf) {
            return Ok(Some(i));
        }
        if buf.len() > MAX_HEAD {
            anyhow::bail!("request head over {MAX_HEAD} bytes");
        }
        let mut chunk = [0u8; 4096];
        // The remaining time, not the whole budget: a head that arrived in
        // three reads must not get ten seconds for each of them.
        let (limit, budget, what) = match due {
            Some(at) => (
                at.saturating_duration_since(Instant::now()),
                HEAD_TIMEOUT,
                "half-sent",
            ),
            None => (IDLE_TIMEOUT, IDLE_TIMEOUT, "idle"),
        };
        let n = match tokio::time::timeout(limit, rd.read(&mut chunk)).await {
            Ok(r) => r?,
            // Closed by the caller returning: on the idle path nothing has
            // been read, so there is no request to answer with a status and
            // no reason to think the peer would read one.
            Err(_) => anyhow::bail!(
                "a {what} connection did not finish a request head within {}s",
                budget.as_secs()
            ),
        };
        if n == 0 {
            return if buf.is_empty() {
                Ok(None)
            } else {
                anyhow::bail!("connection closed mid-head")
            };
        }
        buf.extend_from_slice(&chunk[..n]);
        // Started on the first byte and never restarted: a sender trickling
        // one byte at a time would otherwise reset the timer forever.
        due.get_or_insert_with(|| Instant::now() + HEAD_TIMEOUT);
    }
}

fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

pub fn parse_head(bytes: &[u8]) -> std::result::Result<Head, Refusal> {
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut req = httparse::Request::new(&mut headers);
    match req.parse(bytes) {
        Ok(httparse::Status::Complete(_)) => {}
        _ => return Err((400, "malformed request")),
    }

    let mut h = Head {
        method: req.method.unwrap_or("").to_ascii_uppercase(),
        path: req.path.unwrap_or("").to_string(),
        query: String::new(),
        content_length: None,
        chunked: false,
        gzip: false,
        content_type: String::new(),
        authorization: None,
        // HTTP/1.1 keeps the connection alive unless told otherwise; HTTP/1.0
        // is the reverse. `req.version` is 0 for 1.0 and 1 for 1.1.
        keep_alive: req.version.unwrap_or(1) == 1,
        reject: None,
    };
    if let Some(q) = h.path.find('?') {
        h.query = h.path[q + 1..].to_string();
        h.path.truncate(q);
    }

    for hd in req.headers.iter() {
        let name = hd.name.to_ascii_lowercase();
        let value = String::from_utf8_lossy(hd.value);
        let value = value.trim();
        match name.as_str() {
            "content-length" => match value.parse::<usize>() {
                Ok(n) => h.content_length = Some(n),
                Err(_) => return Err((400, "unreadable Content-Length")),
            },
            "transfer-encoding"
                if value
                    .to_ascii_lowercase()
                    .split(',')
                    .any(|t| t.trim() == "chunked") =>
            {
                h.chunked = true;
            }
            "content-encoding" => {
                let v = value.to_ascii_lowercase();
                match v.as_str() {
                    "gzip" => h.gzip = true,
                    "" | "identity" => {}
                    _ => h.reject = Some((415, "only gzip and identity Content-Encoding")),
                }
            }
            "content-type" => {
                h.content_type = value
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
            }
            "authorization" => h.authorization = Some(value.to_string()),
            "connection" => {
                let v = value.to_ascii_lowercase();
                if v.split(',').any(|t| t.trim() == "close") {
                    h.keep_alive = false;
                } else if v.split(',').any(|t| t.trim() == "keep-alive") {
                    h.keep_alive = true;
                }
            }
            _ => {}
        }
    }
    Ok(h)
}

/// Read the request body, decompressing it if it arrived gzipped.
///
/// `max_body` bounds both the compressed and the decompressed size, so no
/// framing lets a small request claim arbitrary memory.
pub async fn read_body<R>(
    rd: &mut R,
    buf: &mut Vec<u8>,
    head: &Head,
    max_body: usize,
) -> std::result::Result<Vec<u8>, Refusal>
where
    R: AsyncRead + Unpin,
{
    let raw = if head.chunked {
        read_chunked(rd, buf, max_body).await?
    } else {
        let n = head.content_length.unwrap_or(0);
        if n > max_body {
            return Err((413, "body over the limit"));
        }
        while buf.len() < n {
            let mut chunk = vec![0u8; (n - buf.len()).min(64 * 1024)];
            let got = rd
                .read(&mut chunk)
                .await
                .map_err(|_| (400, "read failed"))?;
            if got == 0 {
                return Err((400, "connection closed mid-body"));
            }
            buf.extend_from_slice(&chunk[..got]);
        }
        buf.drain(..n).collect()
    };

    if !head.gzip {
        return Ok(raw);
    }
    gunzip(&raw, max_body)
}

/// `Transfer-Encoding: chunked`, because a proxy in front of the server may
/// re-frame a Content-Length body as chunked. Without it, that deployment
/// fails with a confusing 400 instead of working.
async fn read_chunked<R>(
    rd: &mut R,
    buf: &mut Vec<u8>,
    max_body: usize,
) -> std::result::Result<Vec<u8>, Refusal>
where
    R: AsyncRead + Unpin,
{
    let mut out = Vec::new();
    loop {
        let line_end = loop {
            if let Some(i) = buf.windows(2).position(|w| w == b"\r\n") {
                break i;
            }
            if buf.len() > MAX_HEAD {
                return Err((400, "chunk header too long"));
            }
            let mut c = [0u8; 4096];
            let n = rd.read(&mut c).await.map_err(|_| (400, "read failed"))?;
            if n == 0 {
                return Err((400, "connection closed mid-chunk"));
            }
            buf.extend_from_slice(&c[..n]);
        };
        let line = String::from_utf8_lossy(&buf[..line_end]).to_string();
        buf.drain(..line_end + 2);
        // Chunk extensions after a `;` are legal and ignored.
        let size_hex = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16).map_err(|_| (400, "bad chunk size"))?;
        if out.len().saturating_add(size) > max_body {
            return Err((413, "body over the limit"));
        }
        // The terminating zero chunk, then trailers up to the final blank line.
        let want = if size == 0 { 2 } else { size + 2 };
        while buf.len() < want {
            let mut c = vec![0u8; want - buf.len()];
            let n = rd.read(&mut c).await.map_err(|_| (400, "read failed"))?;
            if n == 0 {
                return Err((400, "connection closed mid-chunk"));
            }
            buf.extend_from_slice(&c[..n]);
        }
        if size == 0 {
            buf.drain(..2);
            return Ok(out);
        }
        out.extend_from_slice(&buf[..size]);
        buf.drain(..size + 2);
    }
}

/// Decompress, refusing to expand past the body limit.
///
/// Gzip expands far more than it costs to send, so decompressing to a `Vec`
/// with no cap lets a small request claim arbitrary memory. Reading one byte
/// past the limit distinguishes "exactly at the limit" from "over it".
fn gunzip(raw: &[u8], max_body: usize) -> std::result::Result<Vec<u8>, Refusal> {
    use std::io::Read;
    let mut out = Vec::new();
    let mut dec = flate2::read::GzDecoder::new(raw).take(max_body as u64 + 1);
    dec.read_to_end(&mut out)
        .map_err(|_| (400, "body is not valid gzip"))?;
    if out.len() > max_body {
        return Err((413, "decompressed body over the limit"));
    }
    Ok(out)
}

// Responses

/// A whole response, with its length in the head.
pub async fn write_response<W>(
    wr: &mut W,
    code: u16,
    content_type: &str,
    body: &[u8],
    keep_alive: bool,
    extra: &[(&str, &str)],
) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    let mut head = format!(
        "HTTP/1.1 {code} {}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Connection: {}\r\n",
        reason(code),
        body.len(),
        if keep_alive { "keep-alive" } else { "close" }
    );
    for (name, value) in extra {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    wr.write_all(head.as_bytes()).await?;
    wr.write_all(body).await?;
    wr.flush().await?;
    Ok(())
}

/// A plain-text status response.
pub async fn respond_status<W>(wr: &mut W, code: u16, msg: &str, keep_alive: bool) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    write_response(
        wr,
        code,
        "text/plain; charset=utf-8",
        msg.as_bytes(),
        keep_alive,
        &[],
    )
    .await
}

/// A retryable status, with the `Retry-After` that tells a client to back
/// off instead of hammering.
pub async fn respond_retry<W>(wr: &mut W, code: u16, msg: &str, keep_alive: bool) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    let extra = [("Retry-After", "1")];
    write_response(
        wr,
        code,
        "text/plain; charset=utf-8",
        msg.as_bytes(),
        keep_alive,
        &extra,
    )
    .await
}

/// Open a chunked response. Every [`write_chunk`] after this is one flushed
/// write, and [`end_chunked`] closes the body.
pub async fn begin_chunked<W>(
    wr: &mut W,
    code: u16,
    content_type: &str,
    keep_alive: bool,
    extra: &[(&str, &str)],
) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    let mut head = format!(
        "HTTP/1.1 {code} {}\r\n\
         Content-Type: {content_type}\r\n\
         Transfer-Encoding: chunked\r\n\
         Connection: {}\r\n",
        reason(code),
        if keep_alive { "keep-alive" } else { "close" }
    );
    // Same shape as `write_response`'s, and for the same reason: the two
    // framings answer the same requests, so a header added to one and not the
    // other is a bug nobody sees until a browser refuses one of the two.
    for (name, value) in extra {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    wr.write_all(head.as_bytes()).await?;
    wr.flush().await?;
    Ok(())
}

/// One chunk, flushed.
///
/// Without the flush, the answer sits in a buffer until something else
/// forces it out: indistinguishable from a server that computed the whole
/// response before sending any of it.
///
/// An empty body writes nothing: a zero-length chunk is the terminator, and
/// sending one here would end the response early.
pub async fn write_chunk<W>(wr: &mut W, body: &[u8]) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    if body.is_empty() {
        return Ok(());
    }
    wr.write_all(format!("{:x}\r\n", body.len()).as_bytes())
        .await?;
    wr.write_all(body).await?;
    wr.write_all(b"\r\n").await?;
    wr.flush().await?;
    Ok(())
}

/// The terminating zero chunk and the empty trailer section.
pub async fn end_chunked<W>(wr: &mut W) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    wr.write_all(b"0\r\n\r\n").await?;
    wr.flush().await?;
    Ok(())
}

pub fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        410 => "Gone",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        422 => "Unprocessable Content",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

// Query strings

/// Split `a=1&b=2` into decoded pairs.
///
/// A repeated key is an error, not "last one wins": these keys carry a
/// query's meaning, and silently honouring one of two `contains` values
/// would answer a question nobody asked.
///
/// `+` is a literal plus, not a space, unlike form encoding: the values here
/// are substrings of log lines, where a plus is ordinary text, and turning
/// it into a space would return the wrong lines with nothing to show for it.
/// Write a space as `%20`.
pub fn parse_query(qs: &str) -> std::result::Result<Vec<(String, String)>, String> {
    let mut out: Vec<(String, String)> = Vec::new();
    for pair in qs.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode(k)?;
        let value = percent_decode(v)?;
        if out.iter().any(|(existing, _)| *existing == key) {
            return Err(format!("{key} was given twice"));
        }
        out.push((key, value));
    }
    Ok(out)
}

/// Percent-decoding, and nothing else. See [`parse_query`] on `+`.
fn percent_decode(s: &str) -> std::result::Result<String, String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'%' {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        let (hi, lo) = match (
            bytes.get(i + 1).and_then(hex_nibble),
            bytes.get(i + 2).and_then(hex_nibble),
        ) {
            (Some(hi), Some(lo)) => (hi, lo),
            _ => {
                return Err(format!(
                    "{s:?} has a % that is not followed by two hex digits"
                ))
            }
        };
        out.push(hi << 4 | lo);
        i += 3;
    }
    String::from_utf8(out).map_err(|_| format!("{s:?} decodes to bytes that are not UTF-8"))
}

fn hex_nibble(b: &u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_head_splits_into_a_path_and_a_query_string() {
        let raw = b"GET /v1/query?contains=boom&limit=3 HTTP/1.1\r\nHost: x\r\n\r\n";
        let h = parse_head(raw).unwrap();
        assert_eq!(h.method, "GET");
        assert_eq!(h.path, "/v1/query");
        assert_eq!(h.query, "contains=boom&limit=3");
        assert!(h.keep_alive);
    }

    #[test]
    fn the_authorization_header_is_carried_whatever_its_case() {
        let raw = b"GET / HTTP/1.1\r\nAUTHORIZATION:  Bearer sekrit \r\n\r\n";
        let h = parse_head(raw).unwrap();
        assert_eq!(h.authorization.as_deref(), Some("Bearer sekrit"));
    }

    #[test]
    fn percent_escapes_decode_and_a_plus_stays_a_plus() {
        assert_eq!(percent_decode("a%20b").unwrap(), "a b");
        assert_eq!(percent_decode("%E2%9C%93").unwrap(), "\u{2713}");
        // Form encoding would make this "a b". A substring of a log line is
        // not a form field, and a plus in one is a plus.
        assert_eq!(percent_decode("a+b").unwrap(), "a+b");
    }

    #[test]
    fn a_truncated_escape_is_an_error_rather_than_a_guess() {
        assert!(percent_decode("a%2").is_err());
        assert!(percent_decode("a%zz").is_err());
    }

    #[test]
    fn a_repeated_key_is_refused() {
        let e = parse_query("contains=a&contains=b").unwrap_err();
        assert!(e.contains("twice"), "{e}");
    }

    // The two deadlines

    // Every test below runs on a paused clock, so a sixty-second bound is
    // asserted in microseconds. `start_paused` advances the clock only when
    // the runtime has nothing else to do, exactly the state a connection
    // holding a slot and sending nothing puts it in: these tests are
    // deterministic, not merely fast.

    /// With only the byte cap in place, a connection that sends nothing
    /// could hold its slot forever: a way to exhaust connection slots
    /// instead of memory.
    #[tokio::test(start_paused = true)]
    async fn a_connection_that_sends_nothing_does_not_hold_its_slot_forever() {
        // Held, not dropped: a dropped end is a clean close, which is the
        // answer this test must not accidentally be given.
        let (_client, mut server) = tokio::io::duplex(64);
        let mut buf = Vec::new();
        let e = read_head(&mut server, &mut buf)
            .await
            .expect_err("an idle connection was held forever");
        let msg = format!("{e}");
        assert!(msg.contains("idle"), "{msg}");
        assert!(msg.contains("60"), "the message must name the bound: {msg}");
    }

    /// The slowloris shape: a sender that has begun is not idle, so giving
    /// it the idle budget would hand a slowloris the most generous number
    /// in the file.
    #[tokio::test(start_paused = true)]
    async fn a_half_sent_head_is_given_up_on_sooner_than_an_idle_connection() {
        let (mut client, mut server) = tokio::io::duplex(1024);
        client
            .write_all(b"GET /v1/query HTTP/1.1\r\nHost: x\r\n")
            .await
            .expect("send half a head");
        let mut buf = Vec::new();
        let e = read_head(&mut server, &mut buf)
            .await
            .expect_err("a half-sent head was waited on forever");
        let msg = format!("{e}");
        assert!(msg.contains("half-sent"), "{msg}");
        assert!(msg.contains("10"), "the message must name the bound: {msg}");
    }

    /// The deadline is on the head, not on each read of it: the difference
    /// between a bound and a timer an attacker can reset. Nine seconds
    /// between bytes is well past the head's budget but inside any per-read
    /// wait.
    #[tokio::test(start_paused = true)]
    async fn a_trickle_cannot_reset_the_deadline_by_sending_a_byte() {
        let (mut client, mut server) = tokio::io::duplex(1024);
        let feed = tokio::spawn(async move {
            for b in b"GET / HTTP/1.1\r\nHost: x\r\n\r\n" {
                if client.write_all(&[*b]).await.is_err() {
                    return;
                }
                tokio::time::sleep(Duration::from_secs(9)).await;
            }
        });
        let mut buf = Vec::new();
        let e = read_head(&mut server, &mut buf)
            .await
            .expect_err("a trickled head was accepted");
        assert!(format!("{e}").contains("half-sent"), "{e}");
        feed.abort();
    }

    /// The other half: a real request that arrives in pieces must still be
    /// read, and a keep-alive connection must get a gap between requests
    /// far longer than a head is allowed to take.
    #[tokio::test(start_paused = true)]
    async fn a_slow_but_honest_client_is_still_served() {
        let (mut client, mut server) = tokio::io::duplex(1024);
        let feed = tokio::spawn(async move {
            // Longer than the head's budget, shorter than the idle one: the
            // gap between two requests on a reused connection, behaving
            // correctly.
            tokio::time::sleep(Duration::from_secs(45)).await;
            client
                .write_all(b"GET /v1/query HTTP/1.1\r\n")
                .await
                .expect("first piece");
            // And once begun, a pause well inside the head's budget.
            tokio::time::sleep(Duration::from_secs(4)).await;
            client
                .write_all(b"Host: x\r\n\r\n")
                .await
                .expect("the rest");
            // Held open, so the read below never sees a close.
            std::future::pending::<()>().await;
        });
        let mut buf = Vec::new();
        let n = read_head(&mut server, &mut buf)
            .await
            .expect("a slow client was disconnected")
            .expect("a clean close, not a head");
        assert_eq!(n, buf.len(), "the whole head and nothing after it");
        assert_eq!(parse_head(&buf[..n]).expect("parses").path, "/v1/query");
        feed.abort();
    }
}
