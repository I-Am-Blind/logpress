//! The fixture, the in-process transport, and the shipped binary
//! the other files here compare against.

use super::*;

/// A store to query, built once for the whole module.
pub(super) struct Fixture {
    pub(super) tmp: tempfile::TempDir,
    pub(super) dir: PathBuf,
    /// Blocks in the store, which the block-bound test needs to exceed.
    pub(super) blocks: u64,
}

impl Fixture {
    /// A directory with no `logpress.toml` in it, for a child process's cwd.
    fn neutral_cwd(&self) -> &Path {
        self.tmp.path()
    }
}

pub(super) fn fixture() -> &'static Fixture {
    static F: OnceLock<Fixture> = OnceLock::new();
    F.get_or_init(|| {
        // The child processes below run with `LOGPRESS_*` scrubbed; anything set here
        // would change one side of the comparison and look like a bug in the code under test.
        for (k, _) in std::env::vars() {
            assert!(
                !k.starts_with("LOGPRESS_") || k == REPORT_DIR_VAR,
                "unset {k} before running these tests: it changes the in-process side \
                 of every CLI comparison and not the child's"
            );
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("data");
        let cfg = Config::default();
        // Small blocks so the store has many of them: the block bound, the
        // early-stop and the mid-stream error all need more than one.
        let per_block = Some(500);
        for service in ["payments", "checkout"] {
            let log = tmp.path().join(format!("{service}.log"));
            std::fs::write(&log, sample_log(service)).expect("write the sample log");
            ingest::ingest_file(&dir, &log, service, per_block, &cfg).expect("ingest");
        }
        let blocks = logpress_store::Store::open_readonly(&dir, &cfg.storage)
            .expect("open the fixture")
            .stats()
            .expect("fixture stats")
            .blocks;
        assert!(blocks >= 40, "the fixture needs many blocks, got {blocks}");
        Fixture { tmp, dir, blocks }
    })
}

/// Lines with a mix of severities and a substring that appears on a known
/// number of them, so every filter has something to select.
pub(super) fn sample_log(service: &str) -> String {
    let mut lines = Vec::with_capacity(12_000);
    for i in 0..12_000u32 {
        let sev = match i % 10 {
            0 => "ERROR",
            1 | 2 => "WARN",
            _ => "INFO",
        };
        lines.push(format!(
            "{sev} {service}.worker [req-{:08x}] handled task {} in {}.{:03}ms",
            i / 4,
            i,
            i % 97,
            i % 1000
        ));
    }
    format!("{}\n", lines.join("\n"))
}

/// A connected pair over an in-process endpoint: no port, no socket file.
pub(super) async fn pipe() -> (transport::Stream, transport::Stream) {
    static N: AtomicU32 = AtomicU32::new(0);
    let name = format!(
        "query-api-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    );
    let ep = transport::Endpoint::Memory(name);
    let mut listener = transport::Listener::bind(&ep).await.expect("bind memory:");
    let client = transport::connect(&ep).await.expect("connect memory:");
    let server = listener.accept().await.expect("accept memory:");
    (client, server)
}

pub(super) fn state_for(dir: &Path, tune: impl FnOnce(&mut Config)) -> Arc<State> {
    let mut cfg = Config::default();
    tune(&mut cfg);
    Arc::new(State::new(dir.to_path_buf(), cfg).expect("build the server state"))
}

/// A config with a token file, and the file, which the caller must keep alive.
pub(super) fn config_with_token(token: &str) -> (Config, tempfile::NamedTempFile) {
    use std::io::Write;
    let mut f = tempfile::NamedTempFile::new().expect("token file");
    // With a trailing newline, because that is what `echo > token` writes and
    // it must not become part of the token.
    writeln!(f, "{token}").expect("write the token");
    f.flush().expect("flush the token");
    let mut cfg = Config::default();
    cfg.query.auth_token_file = Some(f.path().to_path_buf());
    (cfg, f)
}

pub(super) fn get(qs: &str) -> String {
    format!("GET /v1/query?{qs} HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
}

pub(super) fn post(path: &str, body: &str) -> String {
    format!(
        "POST {path} HTTP/1.1\r\nHost: t\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

pub(super) struct Response {
    pub(super) status: u16,
    pub(super) headers: Vec<(String, String)>,
    pub(super) body: Vec<u8>,
}

impl Response {
    pub(super) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    pub(super) fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// Read exactly one response, leaving anything after it in `buf`.
pub(super) async fn read_response<R>(rd: &mut R, buf: &mut Vec<u8>) -> Response
where
    R: AsyncRead + Unpin,
{
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        let mut c = [0u8; 4096];
        let n = rd.read(&mut c).await.expect("read the response head");
        assert!(
            n > 0,
            "the connection closed before a response head arrived"
        );
        buf.extend_from_slice(&c[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    buf.drain(..head_end);

    let mut lines = head.lines();
    let status: u16 = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("no status line in {head:?}"));
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(n, v)| (n.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let chunked = headers
        .iter()
        .any(|(n, v)| n == "transfer-encoding" && v == "chunked");
    let length: Option<usize> = headers
        .iter()
        .find(|(n, _)| n == "content-length")
        .and_then(|(_, v)| v.parse().ok());

    let mut body = Vec::new();
    if chunked {
        loop {
            let line_end = loop {
                if let Some(i) = buf.windows(2).position(|w| w == b"\r\n") {
                    break i;
                }
                let want = buf.len() + 1;
                fill(rd, buf, want).await;
            };
            let size = usize::from_str_radix(String::from_utf8_lossy(&buf[..line_end]).trim(), 16)
                .expect("chunk size");
            buf.drain(..line_end + 2);
            fill(rd, buf, size + 2).await;
            if size == 0 {
                buf.drain(..2);
                break;
            }
            body.extend_from_slice(&buf[..size]);
            buf.drain(..size + 2);
        }
    } else if let Some(n) = length {
        fill(rd, buf, n).await;
        body.extend(buf.drain(..n));
    }
    Response {
        status,
        headers,
        body,
    }
}

/// Read until `buf` holds at least `want` bytes.
pub(super) async fn fill<R>(rd: &mut R, buf: &mut Vec<u8>, want: usize)
where
    R: AsyncRead + Unpin,
{
    while buf.len() < want {
        let mut c = [0u8; 8192];
        let n = rd.read(&mut c).await.expect("read the response body");
        assert!(n > 0, "the connection closed mid-body");
        buf.extend_from_slice(&c[..n]);
    }
}

/// Send one request, read the answer, and report what the scan behind it did.
pub(super) async fn roundtrip(
    state: Arc<State>,
    request: &str,
) -> (Response, Vec<query::QueryStats>) {
    roundtrip_from(state, request, None).await
}

/// [`roundtrip`], with the address the throttle counts failures against.
///
/// Named instead of taken from the connection: every request here runs over `memory:`,
/// where `throttle::key_for` always returns `None`. Covers the request path given an
/// address, the half a `memory:` pipe cannot otherwise reach.
pub(super) async fn roundtrip_from(
    state: Arc<State>,
    request: &str,
    peer: Option<&str>,
) -> (Response, Vec<query::QueryStats>) {
    let peer = peer.map(str::to_string);
    let (mut client, server) = pipe().await;
    let served = tokio::spawn(serve_conn(server, state, peer));
    client
        .write_all(request.as_bytes())
        .await
        .expect("send the request");
    let mut buf = Vec::new();
    let resp = read_response(&mut client, &mut buf).await;
    drop(client);
    let stats = served
        .await
        .expect("the connection task panicked")
        .expect("serve_conn");
    (resp, stats)
}

/// The two numbers in `_summary` that measure time instead of results.
///
/// `elapsed_ms` and `first_result_ms` are how long one particular run took, so two
/// processes cannot agree on them. Every other byte of the line, and every row, is
/// compared exactly.
pub(super) fn mask_timings(s: &str) -> String {
    const KEYS: [&str; 2] = ["\"elapsed_ms\":", "\"first_result_ms\":"];
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    loop {
        let next = KEYS
            .iter()
            .filter_map(|k| rest.find(k).map(|i| (i, k.len())))
            .min();
        let Some((at, klen)) = next else {
            out.push_str(rest);
            return out;
        };
        let start = at + klen;
        let end = rest[start..]
            .find([',', '}'])
            .map(|i| start + i)
            .unwrap_or(rest.len());
        out.push_str(&rest[..start]);
        out.push('*');
        rest = &rest[end..];
    }
}

/// The shipped binary this test run built.
///
/// `CARGO_BIN_EXE_*` names binaries of the package the test belongs to, and this package
/// has none: the binary is built by another one. The path is derived instead, from the
/// parent of the test harness's own directory, which assumes the binary was already built
/// (checked below).
pub(super) fn shipped_binary() -> PathBuf {
    let exe = std::env::current_exe().expect("current_exe");
    let bin = exe
        .parent()
        .and_then(Path::parent)
        .expect("the test harness lives in target/<profile>/deps")
        .join("logpress");
    assert!(
        bin.is_file(),
        "{} has not been built; these tests compare against the shipped binary",
        bin.display()
    );
    bin
}

/// `logpress query` against the fixture, with the environment scrubbed and a
/// working directory holding no `logpress.toml`, so the child runs on exactly
/// the defaults this process is using.
pub(super) fn cli(extra: &[&str]) -> Command {
    let f = fixture();
    let mut c = Command::new(shipped_binary());
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("LOGPRESS_") {
            c.env_remove(&key);
        }
    }
    c.current_dir(f.neutral_cwd());
    c.arg("--data")
        .arg(&f.dir)
        .arg("query")
        .arg("--json")
        .args(extra);
    c
}

/// The CLI's answer with the result cache off on both sides of a comparison.
///
/// `fixture()` is a process-wide `OnceLock`: under plain `cargo test` every test shares one
/// store and its `query-cache/`, so a comparison could catch one side warm and the other
/// cold. Both sides turn the cache off instead of racing to warm it in the same order.
pub(super) fn cli_json_cold(extra: &[&str]) -> String {
    let out = cli(extra)
        .env("LOGPRESS_QUERY_CACHE", "0")
        .output()
        .expect("run logpress query");
    assert!(
        out.status.success(),
        "logpress query {extra:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("the CLI's stdout is utf-8")
}

pub(super) fn cli_json(extra: &[&str]) -> String {
    let out = cli(extra).output().expect("run logpress query");
    assert!(
        out.status.success(),
        "logpress query {extra:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("the CLI's stdout is utf-8")
}

/// The CLI's own `first_result_ms` for a query, from the machine-readable
/// counters it already emits for `bench/query/measure.py`.
pub(super) fn cli_first_result_ms(extra: &[&str]) -> f64 {
    let out = cli(extra)
        .env("LOGPRESS_QUERY_STATS_JSON", "1")
        .output()
        .expect("run logpress query");
    let err = String::from_utf8_lossy(&out.stderr);
    let line = err
        .lines()
        .find_map(|l| l.strip_prefix("QUERYSTATS "))
        .unwrap_or_else(|| panic!("no QUERYSTATS line in {err}"));
    let v: serde_json::Value = serde_json::from_str(line).expect("QUERYSTATS is JSON");
    v["first_result_ms"]
        .as_f64()
        .expect("first_result_ms was null; nothing matched")
}
