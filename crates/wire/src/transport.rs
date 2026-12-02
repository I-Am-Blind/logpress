//! Transport: the port something listens and connects on, and its adapters.
//!
//! Everything the connection code needs is `AsyncRead + AsyncWrite + Unpin +
//! Send`, which tokio already defines, so `serve_conn` is generic over that
//! bound and knows nothing about sockets. The adapters here supply concrete
//! transports behind two enums, not a new trait.
//!
//! Enum dispatch, not `Box<dyn>`: an object-safe async trait needs the
//! `async-trait` crate and a boxed future per read, which costs more than the
//! enums' extra branch.
//!
//! Three adapters:
//!
//! * `unix`: the default. A socket file on a trusted host, with filesystem
//!   permissions as its access control.
//! * `tcp`: for anything that receives from other machines. A connection on
//!   it must authenticate to forward, and an SDK record write is refused
//!   outright; see `SECURITY.md`.
//! * `memory`: an in-process pipe, not a deployment option. It exists so
//!   tests of the forwarding path run without sockets, ports, or a
//!   filesystem, which makes them fast and immune to a port already being in
//!   use.
//!
//! Every accepted connection carries a [`Source`], both the name a refusal
//! puts in the log and the one bit of policy the frame loop reads: an SDK
//! record write is refused on a network source and kept on a local one.

use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Mutex, OnceLock};
use std::task::{Context as TaskContext, Poll};
use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf};
use tokio::net::{TcpListener, TcpStream, UnixListener, UnixStream};
use tokio::sync::mpsc;

/// Where to listen, or what to connect to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    Unix(PathBuf),
    Tcp(String),
    /// In-process, addressed by name. Tests only.
    Memory(String),
}

impl Endpoint {
    /// Parse `unix:/path/to.sock`, `tcp:host:port`, or `memory:name`.
    ///
    /// A bare path is accepted as a unix socket, because that is what every
    /// existing `--socket` argument and config value looks like and they must
    /// keep working.
    pub fn parse(s: &str) -> Result<Endpoint> {
        if let Some(rest) = s.strip_prefix("unix:") {
            if rest.is_empty() {
                bail!("unix: endpoint has no path");
            }
            return Ok(Endpoint::Unix(PathBuf::from(rest)));
        }
        if let Some(rest) = s.strip_prefix("tcp:") {
            // Must contain a port: "tcp:hostname" is far more likely to be a
            // mistake than a request for a default port nobody has defined.
            if !rest.contains(':') {
                bail!("tcp: endpoint {rest:?} has no port; expected tcp:host:port");
            }
            return Ok(Endpoint::Tcp(rest.to_string()));
        }
        if let Some(rest) = s.strip_prefix("memory:") {
            return Ok(Endpoint::Memory(rest.to_string()));
        }
        if s.contains(':') && !s.starts_with('/') && !s.starts_with('.') {
            bail!("{s:?} looks like an endpoint with an unknown scheme; expected unix:, tcp: or memory:");
        }
        Ok(Endpoint::Unix(PathBuf::from(s)))
    }

    pub fn describe(&self) -> String {
        match self {
            Endpoint::Unix(p) => format!("unix:{}", p.display()),
            Endpoint::Tcp(a) => format!("tcp:{a}"),
            Endpoint::Memory(n) => format!("memory:{n}"),
        }
    }

    /// True for a TCP endpoint, loopback included.
    ///
    /// Anything that can open a connection to the address reaches it: on
    /// loopback, every process on this machine, a proxy relaying for other
    /// machines among them. A refusal that protects what an endpoint serves
    /// keys on this. [`Endpoint::is_off_machine`] is the narrower question of
    /// whether another machine connects directly.
    pub fn is_network(&self) -> bool {
        matches!(self, Endpoint::Tcp(_))
    }

    /// True when another machine connects to this endpoint directly: a TCP
    /// endpoint whose host is not loopback.
    ///
    /// Loopback is `127.0.0.0/8`, `::1`, either one written as an IPv4-mapped
    /// IPv6 address, and the name `localhost`. The host is judged from its text
    /// and no name is resolved, so every other name counts as off the machine.
    pub fn is_off_machine(&self) -> bool {
        match self {
            Endpoint::Tcp(addr) => !is_loopback_host(addr),
            Endpoint::Unix(_) | Endpoint::Memory(_) => false,
        }
    }
}

/// True when the host in `host:port` is loopback.
///
/// The host is everything before the last colon, which is how the standard
/// library splits an address it resolves: `[::1]:80` and `::1:80` both name
/// `::1`.
fn is_loopback_host(addr: &str) -> bool {
    let host = addr.rsplit_once(':').map_or(addr, |(host, _port)| host);
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    match host.parse::<IpAddr>() {
        Ok(ip) => ip.to_canonical().is_loopback(),
        Err(_) => host
            .strip_suffix('.')
            .unwrap_or(host)
            .eq_ignore_ascii_case("localhost"),
    }
}

/// Where a connection came from, as a log line has to name it.
///
/// Not an `Option<SocketAddr>`: only one of the three transports has an
/// address at all, so an `Option` would push "there isn't one" out to a dozen
/// call sites, each spelling it differently or printing an empty string that
/// tells an operator as little as `connection 7` does. Rendering happens
/// once, here, in the same grammar `Endpoint::describe` uses, so a refusal
/// names its subject the way the startup line names the endpoint and one
/// grep finds both.
///
/// The `network` flag rides along because it is derived from the same
/// accept, and every caller that wants one wants the other: a refusal names
/// the source and decides on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    who: String,
    network: bool,
}

impl Source {
    /// A peer that reached us over the network, named by its address.
    fn network(addr: SocketAddr) -> Source {
        Source {
            who: format!("tcp:{addr}"),
            network: true,
        }
    }

    /// A peer on this machine, named by the socket it arrived on.
    ///
    /// A Unix socket peer has no address of its own: the connecting side is
    /// unbound, so `peer_addr` on an accepted stream is an empty path, and the
    /// socket it came in on is the most specific true thing there is to say
    /// about it.
    fn local(who: String) -> Source {
        Source {
            who,
            network: false,
        }
    }

    /// True when this connection came from another machine.
    ///
    /// The one policy bit on a connection: an SDK record write is refused when
    /// this is true, because nothing in the SDK protocol can authenticate and
    /// the trusted-host assumption that makes it safe does not survive being
    /// moved to TCP.
    pub fn is_network(&self) -> bool {
        self.network
    }
}

/// The source of a connection with no peer on the other end.
///
/// Replaying a write-ahead log rebuilds connection state from entries that
/// never had a peer, and re-applies work already accepted instead of
/// deciding again whether to accept it, so they never reach a refusal. They
/// still share this struct with connections that do, and naming the case
/// here is what keeps the field off `Option`.
impl Default for Source {
    fn default() -> Source {
        Source::local("wal".to_string())
    }
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.who)
    }
}

/// A connected stream, whatever it is underneath, and where it came from.
#[derive(Debug)]
pub struct Stream {
    io: Io,
    source: Source,
}

impl Stream {
    /// Where this connection came from. See [`Source`].
    pub fn source(&self) -> &Source {
        &self.source
    }
}

#[derive(Debug)]
enum Io {
    Unix(UnixStream),
    Tcp(TcpStream),
    Memory(DuplexStream),
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match &mut self.get_mut().io {
            Io::Unix(s) => Pin::new(s).poll_read(cx, buf),
            Io::Tcp(s) => Pin::new(s).poll_read(cx, buf),
            Io::Memory(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match &mut self.get_mut().io {
            Io::Unix(s) => Pin::new(s).poll_write(cx, buf),
            Io::Tcp(s) => Pin::new(s).poll_write(cx, buf),
            Io::Memory(s) => Pin::new(s).poll_write(cx, buf),
        }
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        match &mut self.get_mut().io {
            Io::Unix(s) => Pin::new(s).poll_flush(cx),
            Io::Tcp(s) => Pin::new(s).poll_flush(cx),
            Io::Memory(s) => Pin::new(s).poll_flush(cx),
        }
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        match &mut self.get_mut().io {
            Io::Unix(s) => Pin::new(s).poll_shutdown(cx),
            Io::Tcp(s) => Pin::new(s).poll_shutdown(cx),
            Io::Memory(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

/// A bound listener.
#[derive(Debug)]
pub enum Listener {
    Unix {
        path: PathBuf,
        inner: UnixListener,
    },
    Tcp {
        addr: String,
        inner: TcpListener,
    },
    Memory {
        name: String,
        rx: mpsc::Receiver<DuplexStream>,
    },
}

impl Listener {
    pub async fn bind(ep: &Endpoint) -> Result<Listener> {
        match ep {
            Endpoint::Unix(path) => {
                // A socket file left by a crashed process makes bind fail and
                // is safe to remove; a separate directory lock, not this,
                // stops two live writers.
                if path.exists() {
                    std::fs::remove_file(path)
                        .with_context(|| format!("removing stale socket {}", path.display()))?;
                }
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let inner = UnixListener::bind(path)
                    .with_context(|| format!("binding {}", path.display()))?;
                Ok(Listener::Unix {
                    path: path.clone(),
                    inner,
                })
            }
            Endpoint::Tcp(addr) => {
                let inner = TcpListener::bind(addr)
                    .await
                    .with_context(|| format!("binding tcp:{addr}"))?;
                // Report what was actually bound: port 0 means "any", and an
                // operator who asked for it needs to be told which.
                let bound = inner
                    .local_addr()
                    .map(|a| a.to_string())
                    .unwrap_or_else(|_| addr.clone());
                Ok(Listener::Tcp { addr: bound, inner })
            }
            Endpoint::Memory(name) => {
                let rx = memory_bind(name)?;
                Ok(Listener::Memory {
                    name: name.clone(),
                    rx,
                })
            }
        }
    }

    pub async fn accept(&mut self) -> Result<Stream> {
        match self {
            Listener::Unix { inner, path } => Ok(Stream {
                io: Io::Unix(inner.accept().await?.0),
                source: Source::local(format!("unix:{}", path.display())),
            }),
            Listener::Tcp { inner, .. } => {
                let (s, addr) = inner.accept().await?;
                // Frames are small and latency matters more than packet count
                // here.
                let _ = s.set_nodelay(true);
                Ok(Stream {
                    io: Io::Tcp(s),
                    source: Source::network(addr),
                })
            }
            Listener::Memory { rx, name } => match rx.recv().await {
                Some(s) => Ok(Stream {
                    io: Io::Memory(s),
                    source: Source::local(format!("memory:{name}")),
                }),
                None => bail!("memory endpoint {name} was closed"),
            },
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Listener::Unix { path, .. } => format!("unix:{}", path.display()),
            Listener::Tcp { addr, .. } => format!("tcp:{addr}"),
            Listener::Memory { name, .. } => format!("memory:{name}"),
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        // Only the unix adapter owns a filesystem entry; unlinking
        // unconditionally would do nothing for tcp and could delete an
        // unrelated path if one reused the same field.
        match self {
            Listener::Unix { path, .. } => {
                let _ = std::fs::remove_file(path);
            }
            Listener::Memory { name, .. } => memory_unbind(name),
            Listener::Tcp { .. } => {}
        }
    }
}

/// Connect, for the outbound (forwarding) side.
///
/// The `Source` on a dialled stream is the endpoint that was asked for, not
/// anything the kernel resolved: nothing on this side refuses a frame (the
/// policy is a listener's), and an operator reading a forwarding failure
/// wants the address they configured, not the one DNS happened to pick.
pub async fn connect(ep: &Endpoint) -> Result<Stream> {
    let source = Source {
        who: ep.describe(),
        network: ep.is_network(),
    };
    let io = match ep {
        Endpoint::Unix(path) => Io::Unix(
            UnixStream::connect(path)
                .await
                .with_context(|| format!("connecting to unix:{}", path.display()))?,
        ),
        Endpoint::Tcp(addr) => {
            let s = TcpStream::connect(addr)
                .await
                .with_context(|| format!("connecting to tcp:{addr}"))?;
            let _ = s.set_nodelay(true);
            Io::Tcp(s)
        }
        Endpoint::Memory(name) => Io::Memory(memory_connect(name)?),
    };
    Ok(Stream { io, source })
}

// Memory adapter

/// Named in-process endpoints. A test binds a name and connects to it; nothing
/// touches the filesystem or a port, so tests cannot collide with each other or
/// with anything already running on the machine.
type MemoryRegistry = Mutex<HashMap<String, mpsc::Sender<DuplexStream>>>;

fn registry() -> &'static MemoryRegistry {
    static R: OnceLock<MemoryRegistry> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

fn memory_bind(name: &str) -> Result<mpsc::Receiver<DuplexStream>> {
    let (tx, rx) = mpsc::channel(16);
    let mut reg = registry().lock().unwrap_or_else(|e| e.into_inner());
    if reg.contains_key(name) {
        bail!("memory endpoint {name} is already bound");
    }
    reg.insert(name.to_string(), tx);
    Ok(rx)
}

fn memory_unbind(name: &str) {
    if let Ok(mut reg) = registry().lock() {
        reg.remove(name);
    }
}

fn memory_connect(name: &str) -> Result<DuplexStream> {
    let tx = {
        let reg = registry().lock().unwrap_or_else(|e| e.into_inner());
        reg.get(name)
            .cloned()
            .with_context(|| format!("nothing is listening on memory:{name}"))?
    };
    // 1 MiB each way: large enough that a frame is never split by the pipe
    // itself, so a test exercises the framing instead of the buffer size.
    let (mine, theirs) = tokio::io::duplex(1 << 20);
    tx.try_send(theirs)
        .map_err(|_| anyhow::anyhow!("memory:{name} is not accepting"))?;
    Ok(mine)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn endpoints_parse() {
        assert_eq!(
            Endpoint::parse("unix:/tmp/a.sock").unwrap(),
            Endpoint::Unix("/tmp/a.sock".into())
        );
        assert_eq!(
            Endpoint::parse("tcp:127.0.0.1:9999").unwrap(),
            Endpoint::Tcp("127.0.0.1:9999".into())
        );
        assert_eq!(
            Endpoint::parse("memory:t1").unwrap(),
            Endpoint::Memory("t1".into())
        );
        // A bare path stays a unix socket: every existing --socket value and
        // config entry is one, and they must keep working.
        assert_eq!(
            Endpoint::parse("/tmp/logpress.sock").unwrap(),
            Endpoint::Unix("/tmp/logpress.sock".into())
        );
    }

    #[test]
    fn a_tcp_endpoint_without_a_port_is_an_error() {
        // Far likelier to be a mistake than a request for a default nobody has
        // defined, and silently choosing one would be worse than refusing.
        let e = Endpoint::parse("tcp:collector").unwrap_err();
        assert!(format!("{e:#}").contains("no port"), "{e:#}");
    }

    #[test]
    fn an_unknown_scheme_is_not_silently_a_path() {
        let e = Endpoint::parse("https://example.com").unwrap_err();
        assert!(format!("{e:#}").contains("unknown scheme"), "{e:#}");
    }

    #[test]
    fn only_tcp_is_a_network_endpoint() {
        assert!(Endpoint::parse("tcp:0.0.0.0:1").unwrap().is_network());
        assert!(Endpoint::parse("tcp:127.0.0.1:1").unwrap().is_network());
        assert!(!Endpoint::parse("unix:/tmp/x").unwrap().is_network());
        assert!(!Endpoint::parse("memory:x").unwrap().is_network());
    }

    /// Still TCP, so a refusal keyed on `is_network` covers it too.
    #[test]
    fn loopback_is_on_the_machine() {
        for on in [
            "tcp:127.0.0.1:4318",
            "tcp:127.8.9.10:4318",
            "tcp:[::1]:4318",
            "tcp:::1:4318",
            "tcp:[::ffff:127.0.0.1]:4318",
            "tcp:localhost:4318",
            "tcp:LocalHost:4318",
            "tcp:localhost.:4318",
        ] {
            let ep = Endpoint::parse(on).unwrap();
            assert!(!ep.is_off_machine(), "{on} is loopback");
            assert!(ep.is_network(), "{on} is still TCP");
        }
        for off in [
            "tcp:0.0.0.0:4318",
            "tcp:[::]:4318",
            "tcp:10.99.0.1:4318",
            "tcp:[2001:db8::1]:4318",
            "tcp:[::ffff:10.0.0.1]:4318",
            "tcp:collector.example.net:4318",
            "tcp:localhost.example.net:4318",
        ] {
            assert!(
                Endpoint::parse(off).unwrap().is_off_machine(),
                "{off} is reachable from other machines"
            );
        }
        assert!(!Endpoint::parse("unix:/tmp/x").unwrap().is_off_machine());
        assert!(!Endpoint::parse("memory:x").unwrap().is_off_machine());
    }

    #[tokio::test]
    async fn the_memory_adapter_carries_bytes_both_ways() {
        let ep = Endpoint::Memory("t-roundtrip".into());
        let mut l = Listener::bind(&ep).await.unwrap();
        let client = tokio::spawn(async move {
            let mut c = connect(&Endpoint::Memory("t-roundtrip".into()))
                .await
                .unwrap();
            c.write_all(b"ping").await.unwrap();
            let mut buf = [0u8; 4];
            c.read_exact(&mut buf).await.unwrap();
            buf
        });
        let mut s = l.accept().await.unwrap();
        let mut buf = [0u8; 4];
        s.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
        s.write_all(b"pong").await.unwrap();
        assert_eq!(&client.await.unwrap(), b"pong");
    }

    #[tokio::test]
    async fn connecting_to_nothing_says_so() {
        let m = match connect(&Endpoint::Memory("t-absent".into())).await {
            Ok(_) => panic!("connecting to an unbound name must fail"),
            Err(e) => format!("{e:#}"),
        };
        assert!(m.contains("nothing is listening"), "{m}");
    }

    #[tokio::test]
    async fn a_tcp_listener_reports_the_port_it_actually_bound() {
        // Port 0 means "any", and an operator who asks for it has to be told
        // which one they got or they cannot connect to it.
        let mut l = Listener::bind(&Endpoint::Tcp("127.0.0.1:0".into()))
            .await
            .unwrap();
        let d = l.describe();
        assert!(d.starts_with("tcp:127.0.0.1:"), "{d}");
        assert!(
            !d.ends_with(":0"),
            "the bound port must be reported, not the request: {d}"
        );
        let addr = d.trim_start_matches("tcp:").to_string();
        let client = tokio::spawn(async move { connect(&Endpoint::Tcp(addr)).await.map(|_| ()) });
        l.accept().await.unwrap();
        client.await.unwrap().unwrap();
    }

    /// A refusal that names `connection 7` tells an operator nothing they
    /// can block or correlate.
    #[tokio::test]
    async fn a_tcp_connection_is_named_by_the_address_it_came_from() {
        let mut l = Listener::bind(&Endpoint::Tcp("127.0.0.1:0".into()))
            .await
            .unwrap();
        let addr = l.describe().trim_start_matches("tcp:").to_string();
        let client = tokio::spawn(async move { connect(&Endpoint::Tcp(addr)).await.unwrap() });
        let server = l.accept().await.unwrap();
        let client = client.await.unwrap();

        let seen = server.source().to_string();
        assert!(
            seen.starts_with("tcp:127.0.0.1:"),
            "a refusal has to name the peer's address: {seen}"
        );
        // The ephemeral port the client actually got, which is what
        // distinguishes one connection from another in a burst of them.
        assert_ne!(
            seen,
            l.describe(),
            "naming the listening address instead of the peer's would identify \
             every connection identically"
        );
        assert!(server.source().is_network());
        drop(client);
    }

    /// A Unix peer has no address: the connecting side is unbound, so the
    /// socket it arrived on is the only thing a log line can say. It must
    /// not read as an empty string.
    #[tokio::test]
    async fn a_unix_connection_is_named_by_its_socket_rather_than_by_nothing() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("named.sock");
        let mut l = Listener::bind(&Endpoint::Unix(p.clone())).await.unwrap();
        let ep = Endpoint::Unix(p.clone());
        let client = tokio::spawn(async move { connect(&ep).await.unwrap() });
        let server = l.accept().await.unwrap();
        let client = client.await.unwrap();

        assert_eq!(server.source().to_string(), format!("unix:{}", p.display()));
        assert!(
            !server.source().is_network(),
            "a unix socket must not be refused the SDK path"
        );
        drop(client);
    }

    /// Recovery rebuilds connection state from the write-ahead log, where there
    /// is no peer at all. It must still render as something, or the field has
    /// to be an `Option` every call site unwraps differently.
    #[test]
    fn a_replayed_connection_still_names_something() {
        let s = Source::default();
        assert_eq!(s.to_string(), "wal");
        assert!(!s.is_network());
    }

    /// The unix adapter owns its socket file; the others own no filesystem
    /// entry and must not delete anything on drop.
    #[tokio::test]
    async fn dropping_a_unix_listener_removes_only_its_own_socket() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("s.sock");
        let l = Listener::bind(&Endpoint::Unix(p.clone())).await.unwrap();
        assert!(p.exists());
        drop(l);
        assert!(!p.exists(), "the socket file should go with the listener");
    }
}
