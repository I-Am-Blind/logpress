//! Binding an endpoint, accepting a connection, and driving one
//! connection's requests until it closes.

use super::*;

/// Every method this server answers, in the spelling `Allow` and
/// `Access-Control-Allow-Methods` both want.
const ALLOWED_METHODS: &str = "GET, POST, OPTIONS";

/// How long a browser may cache one preflight, in seconds.
///
/// Ten minutes: long enough to cover a sitting of queries with one preflight
/// instead of one per request.
const PREFLIGHT_MAX_AGE: &str = "600";

#[derive(Debug)]
pub struct Server {
    pub(super) listener: transport::Listener,
    pub(super) state: Arc<State>,
}

/// Everything a connection needs, shared by all of them.
#[derive(Debug)]
pub(super) struct State {
    pub(super) dir: PathBuf,
    pub(super) cfg: Config,
    /// The token every request must present, or `None` when none was configured.
    /// [`Server::bind`] only allows `None` for a local endpoint.
    pub(super) token: Option<Vec<u8>>,
    pub(super) admission: Semaphore,
    pub(super) max_blocks_scanned: u64,
    /// `query.cors_allow_origin`, or `None` when no origin was named (the default): no
    /// response then carries a CORS header.
    ///
    /// Resolved once at bind time, not per request: the policy is one configured origin
    /// and never depends on the request's `Origin`.
    pub(super) allow_origin: Option<String>,
    /// The last `/metrics` body and how long it may be served again. See
    /// [`health::Metrics`] for why a scrape is cached at all.
    ///
    /// `Arc` because rendering one reads SQLite on a blocking thread that cannot borrow
    /// the state it was dispatched from.
    pub(super) metrics: Arc<health::Metrics>,
    /// Failed credential attempts, by peer address. See [`throttle`] for why a
    /// constant-time compare on its own defends only half.
    pub(super) throttle: throttle::Throttle,
}

impl State {
    pub(super) fn new(dir: PathBuf, cfg: Config) -> Result<State> {
        let token = load_token(&cfg)?;
        Ok(State {
            admission: Semaphore::new(cfg.query.max_concurrent),
            max_blocks_scanned: cfg.query.max_blocks_scanned,
            allow_origin: cfg.query.cors_allow_origin.clone(),
            metrics: Arc::new(health::Metrics::new(&cfg.storage)),
            throttle: throttle::Throttle::new(),
            dir,
            cfg,
            token,
        })
    }

    /// The CORS headers an ordinary response carries: the allowed origin and nothing else.
    ///
    /// Belongs on every response, 4xx included: a browser drops a cross-origin response
    /// missing this header even after a successful preflight.
    pub(super) fn cors(&self) -> Vec<(&str, &str)> {
        match &self.allow_origin {
            Some(origin) => vec![("Access-Control-Allow-Origin", origin.as_str())],
            None => Vec::new(),
        }
    }

    /// What a preflight is answered with. Empty of CORS headers when no origin
    /// is configured, which is what makes the browser refuse.
    fn preflight(&self) -> Vec<(&str, &str)> {
        // `Allow` regardless: it is the answer to `OPTIONS` in its own right,
        // and it costs nothing.
        let mut h = vec![("Allow", ALLOWED_METHODS)];
        h.extend(self.cors());
        if self.allow_origin.is_some() {
            h.push(("Access-Control-Allow-Methods", ALLOWED_METHODS));
            // The two a browser preflights for: the bearer credential and the JSON media
            // type on a POST. Named rather than echoed, so only these two are ever allowed.
            h.push((
                "Access-Control-Allow-Headers",
                "Authorization, Content-Type",
            ));
            h.push(("Access-Control-Max-Age", PREFLIGHT_MAX_AGE));
        }
        h
    }
}

impl Server {
    /// Bind the query API, refusing a network endpoint that has no credential.
    ///
    /// The refusal is at bind time and fatal: being told to fix the config is an
    /// inconvenience, and serving the whole corpus to the network with no key cannot be
    /// undone.
    pub async fn bind(ep: &transport::Endpoint, dir: PathBuf, cfg: Config) -> Result<Server> {
        let state = State::new(dir, cfg)?;
        if ep.is_network() && state.token.is_none() {
            anyhow::bail!(
                "refusing to serve the query API on {}: a query returns every stored log \
                 line, and this endpoint is reachable from other machines with no \
                 credential. Set query.auth_token_file to a file holding a bearer token, \
                 or leave query.listen on a unix socket.",
                ep.describe()
            );
        }
        let listener = transport::Listener::bind(ep).await?;
        Ok(Server {
            listener,
            state: Arc::new(state),
        })
    }

    pub fn describe(&self) -> String {
        self.listener.describe()
    }

    /// Accept until something goes wrong, holding at most `query.max_connections` open.
    ///
    /// A connection past the cap gets a `503` with `Retry-After`, written before anything
    /// is read: reading a request head first would do the work the refusal exists to
    /// avoid. HTTP/1.1 allows a response ahead of the request.
    ///
    /// A 503, not a silent close: `curl` prints it, a proxy logs it, a dashboard can show
    /// it, where a reset looks like the server being gone.
    pub async fn serve(mut self) -> Result<()> {
        let max_conns = self.state.cfg.query.max_connections.max(1);
        let slots = Arc::new(Semaphore::new(max_conns));
        // One line per episode of being full, not one per refusal: a line per connection
        // here would be a second denial of service pointed at the disk.
        let full = Arc::new(std::sync::atomic::AtomicBool::new(false));
        loop {
            let mut stream = match self.listener.accept().await {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!("query api accept failed: {e}");
                    continue;
                }
            };
            let Ok(slot) = slots.clone().try_acquire_owned() else {
                if !full.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    tracing::warn!(
                        "refusing query connections: {max_conns} are already open, which \
                         is query.max_connections"
                    );
                }
                tokio::spawn(async move {
                    let msg = "query.max_connections connections are already open";
                    let _ = http::respond_retry(&mut stream, 503, msg, false).await;
                });
                continue;
            };
            full.store(false, std::sync::atomic::Ordering::Relaxed);
            let state = self.state.clone();
            // Read before the stream moves into the task: the only point where the
            // connection and its source are both in hand. See [`throttle::key_for`].
            let peer = throttle::key_for(stream.source());
            tokio::spawn(async move {
                // Held for the whole connection, released when this task ends.
                let _slot = slot;
                match serve_conn(stream, state, peer).await {
                    Ok(scans) => {
                        for st in scans {
                            tracing::debug!(
                                "query decoded {} of {} blocks, matched {}, {:.0} ms",
                                st.blocks_decoded,
                                st.blocks_total,
                                st.events_matched,
                                st.elapsed_ms
                            );
                        }
                    }
                    Err(e) => tracing::debug!("query connection ended: {e}"),
                }
            });
        }
    }
}

/// What one request did.
pub(super) struct Served {
    /// Present when a scan actually ran, so a refusal is distinguishable from
    /// a query that found nothing.
    pub(super) stats: Option<query::QueryStats>,
    /// False once the connection can no longer carry another request.
    pub(super) reusable: bool,
}

/// Serve one connection to completion.
///
/// Returns what each query on it scanned, in order: a scan that stopped early is not
/// visible in the response body, only here.
///
/// `peer` is the address failed credentials are counted against, or `None` on a
/// connection [`throttle::key_for`] does not throttle. It is a resolved key, not a
/// `transport::Source`, because this function is generic over its stream and so cannot
/// ask it where it came from.
pub(super) async fn serve_conn<S>(
    stream: S,
    state: Arc<State>,
    peer: Option<String>,
) -> Result<Vec<query::QueryStats>>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (mut rd, mut wr) = tokio::io::split(Box::pin(stream));
    // Carries whatever of the next request arrived in the same read as the
    // last one's body. Without it, keep-alive drops a pipelined request.
    let mut buf: Vec<u8> = Vec::with_capacity(8 * 1024);
    let mut scanned = Vec::new();

    loop {
        let head_len = match http::read_head(&mut rd, &mut buf).await? {
            Some(n) => n,
            None => return Ok(scanned), // clean close
        };
        let head = match http::parse_head(&buf[..head_len]) {
            Ok(h) => h,
            Err((code, msg)) => {
                http::respond_status(&mut wr, code, msg, false).await?;
                return Ok(scanned);
            }
        };
        buf.drain(..head_len);

        if let Some((code, msg)) = head.reject {
            http::respond_status(&mut wr, code, msg, false).await?;
            return Ok(scanned);
        }

        // Answered above the auth check: a preflight never carries `Authorization`, so
        // below the check it would be a 401 that the browser reports as a failed preflight.
        if head.method == "OPTIONS" {
            let keep = head.keep_alive && !declares_a_body(&head);
            let extra = state.preflight();
            let body: &[u8] = if state.allow_origin.is_some() {
                b""
            } else {
                b"cross-origin requests are not enabled here; set query.cors_allow_origin \
                  to the origin this page is served from"
            };
            http::write_response(
                &mut wr,
                200,
                "text/plain; charset=utf-8",
                body,
                keep,
                &extra,
            )
            .await?;
            if !keep {
                // Either the caller asked to close, or sent a body nobody read that is
                // still in the socket and would be parsed as the next request head.
                return Ok(scanned);
            }
            continue;
        }

        // Checked before the body is read, so an unauthenticated caller cannot make the
        // server read one. The one exempt route is already within budget.
        if state.token.is_some() && !exempt_from_credential(&head) {
            // The wait comes before the comparison, not after: a penalty applied afterward
            // is one every parallel guess has already escaped. See [`throttle`].
            if let Some(key) = peer.as_deref() {
                match state.throttle.reserve(key) {
                    Reservation::Now => {}
                    Reservation::After(d) => tokio::time::sleep(d).await,
                    Reservation::TooMany => {
                        // Debug, not warn: the failure that started this was already logged
                        // at warn, and one line per packet of a flood is a DoS of its own.
                        tracing::debug!("query api refused {key}: too many failed attempts");
                        let msg = "too many failed authentication attempts from this address";
                        status_with(
                            &mut wr,
                            &state,
                            429,
                            msg,
                            false,
                            &[("Retry-After", throttle::RETRY_AFTER)],
                        )
                        .await?;
                        return Ok(scanned);
                    }
                }
            }

            // The connection ends here too: any body already sent is still in the socket
            // and would be parsed as the next request head.
            if !authorised(&head, &state) {
                // One line, not two: the count is what tells a fumbled paste apart from a
                // campaign.
                match peer.as_deref() {
                    Some(key) => {
                        let (n, delay) = state.throttle.failed(key);
                        tracing::warn!(
                            "query api refused {} {} from {key}: bad or missing token \
                             (failure {n} from this address; the next waits {} ms)",
                            head.method,
                            head.path,
                            delay.as_millis()
                        );
                    }
                    None => tracing::warn!(
                        "query api refused {} {}: bad or missing token",
                        head.method,
                        head.path
                    ),
                }
                let msg = "this endpoint needs an Authorization: Bearer header";
                status_with(
                    &mut wr,
                    &state,
                    401,
                    msg,
                    false,
                    &[("WWW-Authenticate", "Bearer")],
                )
                .await?;
                return Ok(scanned);
            }
            if let Some(key) = peer.as_deref() {
                state.throttle.succeeded(key);
            }
        }

        let body = match http::read_body(&mut rd, &mut buf, &head, logpress_config::QUERY_MAX_BODY)
            .await
        {
            Ok(b) => b,
            Err((code, msg)) => {
                // The body was not read to its end, so the connection can no
                // longer be reused.
                status_with(&mut wr, &state, code, msg, false, &[]).await?;
                return Ok(scanned);
            }
        };

        let keep = head.keep_alive;
        let served = handle_request(&mut wr, &head, body, &state).await?;
        if let Some(st) = served.stats {
            scanned.push(st);
        }
        if !keep || !served.reusable {
            return Ok(scanned);
        }
    }
}

/// Whether a request said it was sending a body, whether or not it was read.
///
/// A preflight never does; anything else calling itself `OPTIONS` might, leaving bytes in
/// the socket where the next request head is looked for. Decides whether the connection
/// survives the answer.
pub(super) fn declares_a_body(head: &http::Head) -> bool {
    head.chunked || head.content_length.unwrap_or(0) > 0
}
