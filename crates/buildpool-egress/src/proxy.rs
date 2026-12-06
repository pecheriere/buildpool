//! The CONNECT-only egress proxy.
//!
//! Everything a client sends is untrusted: reads are bounded in size and time, a refusal says why
//! in a fixed string, and neither the token nor the key reaches a log or an error text.

use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::VerifyingKey;
use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::time::{sleep, timeout};

use crate::caps::{PeerCounts, RefusalLog, enable_keepalive, peer_key};
use crate::hello::read_client_hello;
use crate::{Claims, fingerprint, is_global, verify};

/// The largest request head the proxy reads.
const HEAD_LIMIT: usize = 8 * 1024;
const MAX_HEADERS: usize = 64;
/// Addresses tried per tunnel, in the resolver's order.
const MAX_ADDRESSES: usize = 4;
/// The only user name a `Proxy-Authorization` may carry; the password is the token.
const PROXY_USER: &str = "buildpool";
/// What the proxy answers once a tunnel is allowed.
pub const CONNECT_OK: &[u8] = b"HTTP/1.1 200 Connection Established\r\n\r\n";

/// Bounds on what one client and the whole proxy may use.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Time to read the request head, and separately the ClientHello.
    pub read_timeout: Duration,
    /// Time to resolve the host, and separately to connect to each address.
    pub upstream_timeout: Duration,
    /// Connections served at once; the next one is closed unanswered.
    pub max_connections: usize,
    /// Connections served at once for one peer address; the next one is closed unanswered.
    pub max_per_peer: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            read_timeout: Duration::from_secs(10),
            upstream_timeout: Duration::from_secs(10),
            max_connections: 256,
            max_per_peer: 64,
        }
    }
}

/// Reads the time since the Unix epoch, or `None` when it cannot be read. Injected so tests can
/// fix it.
pub type Clock = fn() -> Option<Duration>;

/// Turns a host name into addresses. A trait so tests need no DNS.
pub trait Resolve: Send + Sync + 'static {
    fn resolve(&self, host: &str) -> impl Future<Output = io::Result<Vec<IpAddr>>> + Send;
}

/// Opens the upstream connection to an address the proxy has already vetted.
pub trait Connect: Send + Sync + 'static {
    fn connect(&self, addr: SocketAddr) -> impl Future<Output = io::Result<TcpStream>> + Send;
}

/// The system resolver.
pub struct SystemResolver;

impl Resolve for SystemResolver {
    async fn resolve(&self, host: &str) -> io::Result<Vec<IpAddr>> {
        let found = tokio::net::lookup_host((host, 443)).await?;
        Ok(found.map(|addr| addr.ip()).collect())
    }
}

/// Plain TCP, with keepalive on the upstream socket.
pub struct TcpConnector;

impl Connect for TcpConnector {
    async fn connect(&self, addr: SocketAddr) -> io::Result<TcpStream> {
        let stream = TcpStream::connect(addr).await?;
        enable_keepalive(&stream);
        Ok(stream)
    }
}

/// A refusal answered with an HTTP status. The reason is a fixed string, never client input.
#[derive(Debug, Clone, Copy)]
struct Reject {
    status: u16,
    reason: &'static str,
}

const BAD_REQUEST: Reject = Reject {
    status: 400,
    reason: "Bad Request",
};
const PROXY_AUTH_REQUIRED: Reject = Reject {
    status: 407,
    reason: "Proxy Authentication Required",
};
const FORBIDDEN: Reject = Reject {
    status: 403,
    reason: "Forbidden",
};
const METHOD_NOT_ALLOWED: Reject = Reject {
    status: 405,
    reason: "Method Not Allowed",
};
const HEAD_TOO_LARGE: Reject = Reject {
    status: 431,
    reason: "Request Header Fields Too Large",
};
const BAD_GATEWAY: Reject = Reject {
    status: 502,
    reason: "Bad Gateway",
};

/// The parts of a request head the proxy looks at.
struct Head {
    len: usize,
    method: String,
    target: String,
    proxy_authorization: Vec<String>,
}

/// What the request head asked for, once the proxy has agreed to it.
enum Admitted {
    Attested,
    Tunnel {
        host: String,
        addrs: Vec<SocketAddr>,
        early: Vec<u8>,
        /// The token's `expires_at`: the tunnel ends then.
        expires_at: u64,
    },
}

/// The proxy: a verifying key, a resolver, a connector and a clock.
pub struct Proxy<R, C> {
    key: VerifyingKey,
    resolver: R,
    connector: C,
    limits: Limits,
    clock: Clock,
}

impl<R: Resolve, C: Connect> Proxy<R, C> {
    pub fn new(key: VerifyingKey, resolver: R, connector: C, limits: Limits, clock: Clock) -> Self {
        Self {
            key,
            resolver,
            connector,
            limits,
            clock,
        }
    }

    /// Accepts connections for good, each on its own task, at most `max_connections` at once and
    /// `max_per_peer` for one peer address. A connection over either cap is closed at once.
    pub async fn serve(self: Arc<Self>, listener: TcpListener) -> Infallible {
        let permits = Arc::new(Semaphore::new(self.limits.max_connections));
        let peers = Arc::new(PeerCounts::default());
        let peer_log = RefusalLog::new();
        let total_log = RefusalLog::new();
        loop {
            let (stream, peer) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(error) => {
                    // Usually out of file descriptors: back off instead of spinning.
                    eprintln!("buildpool-egress: accept failed: {}", error.kind());
                    sleep(Duration::from_millis(50)).await;
                    continue;
                }
            };
            let key = peer_key(peer.ip());
            let Some(peer_guard) = peers.enter(key, self.limits.max_per_peer) else {
                if peer_log.due() {
                    eprintln!(
                        "buildpool-egress: refused a connection: {key} has {} open",
                        self.limits.max_per_peer
                    );
                }
                continue;
            };
            let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
                if total_log.due() {
                    eprintln!(
                        "buildpool-egress: refused a connection: {} open in all",
                        self.limits.max_connections
                    );
                }
                continue;
            };
            enable_keepalive(&stream);
            let proxy = Arc::clone(&self);
            tokio::spawn(async move {
                proxy.handle(stream).await;
                drop(permit);
                drop(peer_guard);
            });
        }
    }

    /// The expiry of a token as a time left from now; `None` when the clock cannot be read.
    fn remaining(&self, expires_at: u64) -> Option<Duration> {
        let now = (self.clock)()?;
        Some(Duration::from_secs(expires_at).saturating_sub(now))
    }

    async fn handle(&self, mut client: TcpStream) {
        match self.admit(&mut client).await {
            Ok(Admitted::Attested) => {}
            Ok(Admitted::Tunnel {
                host,
                addrs,
                early,
                expires_at,
            }) => {
                if let Err(reason) = self.tunnel(client, &host, &addrs, early, expires_at).await {
                    eprintln!("buildpool-egress: tunnel closed: {reason}");
                }
            }
            Err(reject) => {
                eprintln!(
                    "buildpool-egress: refused {} {}",
                    reject.status, reject.reason
                );
                respond(&mut client, reject.status, reject.reason, "").await;
            }
        }
    }

    /// Reads the request head and decides: answer `/attest`, open a tunnel, or refuse.
    async fn admit(&self, client: &mut TcpStream) -> Result<Admitted, Reject> {
        let (buf, head) = timeout(self.limits.read_timeout, read_head(client))
            .await
            .map_err(|_| BAD_REQUEST)??;
        match (head.method.as_str(), head.target.as_str()) {
            ("GET", "/attest") => {
                let body = fingerprint(&self.key);
                respond(client, 200, "OK", &body).await;
                Ok(Admitted::Attested)
            }
            ("CONNECT", target) => {
                let claims = self.authenticate(&head)?;
                let (host, port) = target.rsplit_once(':').ok_or(BAD_REQUEST)?;
                if port != "443" || !claims.allows(host) {
                    return Err(FORBIDDEN);
                }
                let addrs = self.vet(host).await?;
                client
                    .write_all(CONNECT_OK)
                    .await
                    .map_err(|_| BAD_GATEWAY)?;
                let early = buf.get(head.len..).unwrap_or_default().to_vec();
                Ok(Admitted::Tunnel {
                    host: host.to_owned(),
                    addrs,
                    early,
                    expires_at: claims.expires_at,
                })
            }
            _ => Err(METHOD_NOT_ALLOWED),
        }
    }

    /// `Proxy-Authorization: Basic base64("buildpool:<token>")` with a token that verifies.
    fn authenticate(&self, head: &Head) -> Result<Claims, Reject> {
        let [value] = head.proxy_authorization.as_slice() else {
            return Err(PROXY_AUTH_REQUIRED);
        };
        let (scheme, encoded) = value.split_once(' ').ok_or(PROXY_AUTH_REQUIRED)?;
        if !scheme.eq_ignore_ascii_case("basic") {
            return Err(PROXY_AUTH_REQUIRED);
        }
        let decoded = STANDARD
            .decode(encoded.trim())
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .ok_or(PROXY_AUTH_REQUIRED)?;
        let (user, token) = decoded.split_once(':').ok_or(PROXY_AUTH_REQUIRED)?;
        if user != PROXY_USER {
            return Err(PROXY_AUTH_REQUIRED);
        }
        // An unreadable clock refuses every token: fail closed.
        let now = (self.clock)().ok_or(PROXY_AUTH_REQUIRED)?;
        verify(token, &self.key, now.as_secs()).map_err(|_| PROXY_AUTH_REQUIRED)
    }

    /// Resolves `host` and returns its addresses at port 443, or refuses if any is not global.
    async fn vet(&self, host: &str) -> Result<Vec<SocketAddr>, Reject> {
        let ips = timeout(self.limits.upstream_timeout, self.resolver.resolve(host))
            .await
            .map_err(|_| BAD_GATEWAY)?
            .map_err(|_| BAD_GATEWAY)?;
        if ips.is_empty() {
            return Err(BAD_GATEWAY);
        }
        if !ips.iter().all(|ip| is_global(*ip)) {
            return Err(FORBIDDEN);
        }
        Ok(ips
            .into_iter()
            .take(MAX_ADDRESSES)
            .map(|ip| SocketAddr::new(ip, 443))
            .collect())
    }

    /// After the 200: check the ClientHello names the host, connect to a vetted address and copy
    /// until either side closes or the token expires, whichever is first.
    async fn tunnel(
        &self,
        mut client: TcpStream,
        host: &str,
        addrs: &[SocketAddr],
        early: Vec<u8>,
        expires_at: u64,
    ) -> Result<(), &'static str> {
        let (hello, sni) = timeout(
            self.limits.read_timeout,
            read_client_hello(&mut client, early),
        )
        .await
        .map_err(|_| "no client hello in time")??;
        if sni.as_deref() != Some(host) {
            return Err("server name does not match the host");
        }
        let mut upstream = self.dial(addrs).await.ok_or("no address connected")?;
        upstream
            .write_all(&hello)
            .await
            .map_err(|_| "upstream write failed")?;
        let lifetime = self.remaining(expires_at).ok_or("clock unreadable")?;
        // The tunnel ends when either side closes or at the deadline, which drops both sockets.
        // How it ends is not an error worth a log line.
        timeout(lifetime, copy_bidirectional(&mut client, &mut upstream))
            .await
            .ok();
        Ok(())
    }

    async fn dial(&self, addrs: &[SocketAddr]) -> Option<TcpStream> {
        for addr in addrs {
            let attempt = timeout(self.limits.upstream_timeout, self.connector.connect(*addr));
            if let Ok(Ok(stream)) = attempt.await {
                return Some(stream);
            }
        }
        None
    }
}

/// Reads until the head is complete: at most [`HEAD_LIMIT`] bytes, never more.
async fn read_head(client: &mut TcpStream) -> Result<(Vec<u8>, Head), Reject> {
    let mut buf: Vec<u8> = Vec::with_capacity(HEAD_LIMIT);
    loop {
        if let Some(head) = parse_head(&buf)? {
            return Ok((buf, head));
        }
        let room = HEAD_LIMIT.saturating_sub(buf.len());
        if room == 0 {
            return Err(HEAD_TOO_LARGE);
        }
        let room = u64::try_from(room).unwrap_or(0);
        let read = (&mut *client).take(room).read_buf(&mut buf).await;
        if read.map_err(|_| BAD_REQUEST)? == 0 {
            return Err(BAD_REQUEST);
        }
    }
}

fn parse_head(buf: &[u8]) -> Result<Option<Head>, Reject> {
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut request = httparse::Request::new(&mut headers);
    match request.parse(buf) {
        Ok(httparse::Status::Complete(len)) => {
            let (Some(method), Some(target)) = (request.method, request.path) else {
                return Err(BAD_REQUEST);
            };
            let proxy_authorization = request
                .headers
                .iter()
                .filter(|header| header.name.eq_ignore_ascii_case("proxy-authorization"))
                .map(|header| std::str::from_utf8(header.value).map(str::to_owned))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| BAD_REQUEST)?;
            Ok(Some(Head {
                len,
                method: method.to_owned(),
                target: target.to_owned(),
                proxy_authorization,
            }))
        }
        Ok(httparse::Status::Partial) => Ok(None),
        Err(httparse::Error::TooManyHeaders) => Err(HEAD_TOO_LARGE),
        Err(_) => Err(BAD_REQUEST),
    }
}

/// Writes a complete response and closes. A failed write only means the client is gone.
async fn respond(client: &mut TcpStream, status: u16, reason: &str, body: &str) {
    let challenge = if status == 407 {
        "Proxy-Authenticate: Basic realm=\"buildpool\"\r\n"
    } else {
        ""
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nConnection: close\r\n{challenge}Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    client.write_all(response.as_bytes()).await.ok();
    client.shutdown().await.ok();
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::net::Ipv4Addr;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ed25519_dalek::SigningKey;
    use rustls::pki_types::ServerName;
    use rustls::{ClientConfig, ClientConnection, RootCertStore};
    use sha2::{Digest, Sha256};

    use super::*;
    use crate::{sign, unix_now};

    const GLOBAL: IpAddr = IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1));

    struct FakeResolver {
        answers: HashMap<&'static str, IpAddr>,
        lookups: Arc<AtomicUsize>,
    }

    impl Resolve for FakeResolver {
        async fn resolve(&self, host: &str) -> io::Result<Vec<IpAddr>> {
            self.lookups.fetch_add(1, Ordering::SeqCst);
            Ok(vec![self.answers.get(host).copied().unwrap_or(GLOBAL)])
        }
    }

    /// Records the address it is asked for and connects to the loopback echo server instead.
    struct FakeConnect {
        upstream: SocketAddr,
        dialed: Arc<Mutex<Vec<SocketAddr>>>,
    }

    impl Connect for FakeConnect {
        async fn connect(&self, addr: SocketAddr) -> io::Result<TcpStream> {
            self.dialed.lock().unwrap().push(addr);
            TcpStream::connect(self.upstream).await
        }
    }

    struct Harness {
        proxy: SocketAddr,
        key: SigningKey,
        lookups: Arc<AtomicUsize>,
        dialed: Arc<Mutex<Vec<SocketAddr>>>,
    }

    impl Harness {
        fn token(&self, hosts: &[&str]) -> String {
            self.token_expiring(hosts, unix_now().unwrap().as_secs() + 3600)
        }

        fn token_expiring(&self, hosts: &[&str], expires_at: u64) -> String {
            let claims = Claims {
                job: "job".into(),
                attempt: 1,
                hosts: hosts.iter().map(|host| (*host).to_owned()).collect(),
                expires_at,
            };
            sign(&claims, &self.key)
        }

        fn nothing_dialed(&self) -> bool {
            self.dialed.lock().unwrap().is_empty()
        }

        /// Sends `request` and returns the status of the answer, read to the close.
        async fn status_of(&self, request: &[u8]) -> u16 {
            let mut stream = TcpStream::connect(self.proxy).await.unwrap();
            stream.write_all(request).await.unwrap();
            let mut answer = Vec::new();
            stream.read_to_end(&mut answer).await.unwrap();
            let text = String::from_utf8(answer).unwrap();
            text.split(' ').nth(1).unwrap().parse().unwrap()
        }

        /// Opens a tunnel to `host` and returns the stream after the proxy's 200.
        async fn tunnel(&self, host: &str, token: &str) -> TcpStream {
            let mut stream = TcpStream::connect(self.proxy).await.unwrap();
            let head = connect_head(&format!("{host}:443"), Some(&basic(token)));
            stream.write_all(head.as_bytes()).await.unwrap();
            let mut answer = vec![0; CONNECT_OK.len()];
            stream.read_exact(&mut answer).await.unwrap();
            assert_eq!(answer, CONNECT_OK);
            stream
        }
    }

    async fn start(answers: &[(&'static str, IpAddr)]) -> Harness {
        start_with(answers, Limits::default(), unix_now).await
    }

    async fn start_with(
        answers: &[(&'static str, IpAddr)],
        limits: Limits,
        clock: Clock,
    ) -> Harness {
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = upstream.accept().await {
                tokio::spawn(async move {
                    let (mut read, mut write) = stream.into_split();
                    tokio::io::copy(&mut read, &mut write).await.ok();
                });
            }
        });
        let key = SigningKey::from_bytes(&[9; 32]);
        let lookups = Arc::new(AtomicUsize::new(0));
        let dialed = Arc::new(Mutex::new(Vec::new()));
        let resolver = FakeResolver {
            answers: answers.iter().copied().collect(),
            lookups: Arc::clone(&lookups),
        };
        let connector = FakeConnect {
            upstream: upstream_addr,
            dialed: Arc::clone(&dialed),
        };
        let proxy = Arc::new(Proxy::new(
            key.verifying_key(),
            resolver,
            connector,
            limits,
            clock,
        ));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            proxy.serve(listener).await;
        });
        Harness {
            proxy: address,
            key,
            lookups,
            dialed,
        }
    }

    fn basic(token: &str) -> String {
        format!("Basic {}", STANDARD.encode(format!("{PROXY_USER}:{token}")))
    }

    fn connect_head(target: &str, authorization: Option<&str>) -> String {
        let auth = authorization.map_or_else(String::new, |value| {
            format!("Proxy-Authorization: {value}\r\n")
        });
        format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n{auth}\r\n")
    }

    /// The bytes a real TLS client sends first, for server name `sni`.
    fn client_hello(sni: &str) -> Vec<u8> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(RootCertStore::empty())
            .with_no_client_auth();
        let name = ServerName::try_from(sni.to_owned()).unwrap();
        let mut connection = ClientConnection::new(Arc::new(config), name).unwrap();
        let mut bytes = Vec::new();
        connection.write_tls(&mut bytes).unwrap();
        bytes
    }

    #[tokio::test]
    async fn a_valid_token_reaches_its_host() {
        let harness = start(&[]).await;
        let token = harness.token(&["example.com"]);
        let mut stream = harness.tunnel("example.com", &token).await;
        let hello = client_hello("example.com");
        stream.write_all(&hello).await.unwrap();
        let mut echoed = vec![0; hello.len()];
        stream.read_exact(&mut echoed).await.unwrap();
        assert_eq!(echoed, hello, "the upstream saw the hello unchanged");
    }

    #[tokio::test]
    async fn the_proxy_connects_to_the_vetted_address_without_a_second_lookup() {
        let harness = start(&[]).await;
        let token = harness.token(&["example.com"]);
        let mut stream = harness.tunnel("example.com", &token).await;
        stream
            .write_all(&client_hello("example.com"))
            .await
            .unwrap();
        stream.read_u8().await.unwrap();
        assert_eq!(harness.lookups.load(Ordering::SeqCst), 1);
        assert_eq!(
            *harness.dialed.lock().unwrap(),
            vec![SocketAddr::new(GLOBAL, 443)]
        );
    }

    #[tokio::test]
    async fn a_host_not_in_the_token_is_refused() {
        let harness = start(&[]).await;
        let token = harness.token(&["example.com"]);
        let head = connect_head("other.example.com:443", Some(&basic(&token)));
        assert_eq!(harness.status_of(head.as_bytes()).await, 403);
        assert!(harness.nothing_dialed());
    }

    #[tokio::test]
    async fn an_expired_token_is_refused() {
        let harness = start(&[]).await;
        let token = harness.token_expiring(&["example.com"], 1);
        let head = connect_head("example.com:443", Some(&basic(&token)));
        assert_eq!(harness.status_of(head.as_bytes()).await, 407);
        assert!(harness.nothing_dialed());
    }

    #[tokio::test]
    async fn a_tampered_token_is_refused() {
        let harness = start(&[]).await;
        let allowed = harness.token(&["example.com"]);
        let wider = harness.token(&["example.com", "evil.example.com"]);
        // The claims of one token under the signature of another.
        let forged = format!(
            "{}.{}",
            wider.split_once('.').unwrap().0,
            allowed.split_once('.').unwrap().1
        );
        let head = connect_head("evil.example.com:443", Some(&basic(&forged)));
        assert_eq!(harness.status_of(head.as_bytes()).await, 407);
        assert!(harness.nothing_dialed());
    }

    #[tokio::test]
    async fn a_proxy_authorization_other_than_basic_buildpool_is_refused() {
        let harness = start(&[]).await;
        let token = harness.token(&["example.com"]);
        let other_user = format!("Basic {}", STANDARD.encode(format!("someone:{token}")));
        let cases = [
            connect_head("example.com:443", None),
            connect_head("example.com:443", Some(&format!("Bearer {token}"))),
            connect_head("example.com:443", Some(&other_user)),
            connect_head("example.com:443", Some("Basic !!not-base64!!")),
        ];
        for head in cases {
            assert_eq!(harness.status_of(head.as_bytes()).await, 407, "{head}");
        }
        assert!(harness.nothing_dialed());
    }

    #[tokio::test]
    async fn a_port_other_than_443_is_refused() {
        let harness = start(&[]).await;
        let token = harness.token(&["example.com"]);
        let head = connect_head("example.com:8443", Some(&basic(&token)));
        assert_eq!(harness.status_of(head.as_bytes()).await, 403);
        assert!(harness.nothing_dialed());
    }

    #[tokio::test]
    async fn a_host_resolving_to_a_private_or_metadata_address_is_refused() {
        let metadata = IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254));
        let private = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5));
        let harness = start(&[
            ("metadata.example", metadata),
            ("internal.example", private),
        ])
        .await;
        let token = harness.token(&["metadata.example", "internal.example"]);
        for host in ["metadata.example", "internal.example"] {
            let head = connect_head(&format!("{host}:443"), Some(&basic(&token)));
            assert_eq!(harness.status_of(head.as_bytes()).await, 403, "{host}");
        }
        assert!(harness.nothing_dialed());
    }

    #[tokio::test]
    async fn an_sni_other_than_the_host_is_refused() {
        let harness = start(&[]).await;
        let token = harness.token(&["example.com"]);
        let mut stream = harness.tunnel("example.com", &token).await;
        stream
            .write_all(&client_hello("other.example.com"))
            .await
            .unwrap();
        let mut rest = Vec::new();
        stream.read_to_end(&mut rest).await.unwrap();
        assert!(rest.is_empty(), "the proxy closes without forwarding");
        assert!(harness.nothing_dialed());
    }

    #[tokio::test]
    async fn a_request_other_than_connect_or_attest_is_refused() {
        let harness = start(&[]).await;
        for request in [
            "GET /other HTTP/1.1\r\n\r\n",
            "POST /attest HTTP/1.1\r\n\r\n",
            "GET http://example.com/ HTTP/1.1\r\n\r\n",
        ] {
            assert_eq!(
                harness.status_of(request.as_bytes()).await,
                405,
                "{request}"
            );
        }
        assert!(harness.nothing_dialed());
    }

    #[tokio::test]
    async fn an_oversized_request_head_is_refused() {
        let harness = start(&[]).await;
        let prefix = b"CONNECT example.com:443 HTTP/1.1\r\nX-Pad: ";
        let mut request = prefix.to_vec();
        request.resize(HEAD_LIMIT, b'a');
        assert_eq!(harness.status_of(&request).await, 431);
        assert!(harness.nothing_dialed());
    }

    #[tokio::test]
    async fn a_token_for_32_hosts_of_2_kib_fits_the_request_head() {
        let hosts: Vec<String> = (0..32)
            .map(|i| format!("{}{i:02}.example.com", "x".repeat(50)))
            .collect();
        assert_eq!(hosts.iter().map(String::len).sum::<usize>(), 2048);
        let harness = start(&[]).await;
        let names: Vec<&str> = hosts.iter().map(String::as_str).collect();
        let token = harness.token(&names);
        let last = names.last().unwrap();
        let head = connect_head(&format!("{last}:443"), Some(&basic(&token)));
        assert!(
            head.len() > 4000 && head.len() < HEAD_LIMIT,
            "head is {} bytes",
            head.len()
        );
        let mut stream = harness.tunnel(last, &token).await;
        let hello = client_hello(last);
        stream.write_all(&hello).await.unwrap();
        let mut echoed = vec![0; hello.len()];
        stream.read_exact(&mut echoed).await.unwrap();
        assert_eq!(echoed, hello);
    }

    /// A test must fail, not hang, when the proxy never closes.
    const WAIT: Duration = Duration::from_secs(5);

    /// 1000.95 s after the epoch: a token expiring at 1001 has 50 ms left.
    fn clock_50_ms_before_1001() -> Option<Duration> {
        Some(Duration::from_millis(1_000_950))
    }

    fn unreadable_clock() -> Option<Duration> {
        None
    }

    #[tokio::test]
    async fn a_pipelined_connect_and_client_hello_tunnel_intact() {
        let harness = start(&[]).await;
        let token = harness.token(&["example.com"]);
        let hello = client_hello("example.com");
        let mut request = connect_head("example.com:443", Some(&basic(&token))).into_bytes();
        request.extend_from_slice(&hello);
        let mut stream = TcpStream::connect(harness.proxy).await.unwrap();
        stream.write_all(&request).await.unwrap();
        let mut answer = vec![0; CONNECT_OK.len()];
        stream.read_exact(&mut answer).await.unwrap();
        assert_eq!(answer, CONNECT_OK);
        let mut echoed = vec![0; hello.len()];
        stream.read_exact(&mut echoed).await.unwrap();
        assert_eq!(echoed, hello, "the hello sent with the head arrived intact");
    }

    #[tokio::test]
    async fn a_silent_client_is_closed_at_the_read_timeout() {
        let limits = Limits {
            read_timeout: Duration::from_millis(50),
            ..Limits::default()
        };
        let harness = start_with(&[], limits, unix_now).await;
        let mut stream = TcpStream::connect(harness.proxy).await.unwrap();
        let mut answer = Vec::new();
        timeout(WAIT, stream.read_to_end(&mut answer))
            .await
            .expect("the proxy closed the connection")
            .unwrap();
        assert!(harness.nothing_dialed());
    }

    #[tokio::test]
    async fn a_peer_over_its_connection_cap_is_refused() {
        let limits = Limits {
            max_per_peer: 1,
            ..Limits::default()
        };
        let harness = start_with(&[], limits, unix_now).await;
        // Accepted in order: the first holds the peer's only place by staying silent.
        let _first = TcpStream::connect(harness.proxy).await.unwrap();
        let mut second = TcpStream::connect(harness.proxy).await.unwrap();
        let mut answer = Vec::new();
        timeout(WAIT, second.read_to_end(&mut answer))
            .await
            .expect("the proxy closed the second connection")
            .unwrap();
        assert!(answer.is_empty(), "closed unanswered");
    }

    #[tokio::test]
    async fn a_connection_over_the_total_cap_is_refused() {
        let limits = Limits {
            max_connections: 1,
            ..Limits::default()
        };
        let harness = start_with(&[], limits, unix_now).await;
        let _first = TcpStream::connect(harness.proxy).await.unwrap();
        let mut second = TcpStream::connect(harness.proxy).await.unwrap();
        let mut answer = Vec::new();
        timeout(WAIT, second.read_to_end(&mut answer))
            .await
            .expect("the proxy closed the second connection")
            .unwrap();
        assert!(answer.is_empty(), "closed unanswered");
    }

    #[tokio::test]
    async fn a_slot_is_reusable_after_its_tunnel_closes() {
        let limits = Limits {
            max_connections: 1,
            ..Limits::default()
        };
        let harness = start_with(&[], limits, unix_now).await;
        let token = harness.token(&["example.com"]);
        drop(harness.tunnel("example.com", &token).await);
        // The proxy frees the slot when it sees the close, so retry until it has: a refused
        // connection is closed unanswered.
        let head = connect_head("example.com:443", Some(&basic(&token)));
        let admitted = timeout(WAIT, async {
            loop {
                let mut stream = TcpStream::connect(harness.proxy).await.unwrap();
                stream.write_all(head.as_bytes()).await.unwrap();
                let mut answer = vec![0; CONNECT_OK.len()];
                if stream.read_exact(&mut answer).await.is_ok() {
                    return answer;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the freed slot admitted a new tunnel");
        assert_eq!(admitted, CONNECT_OK);
    }

    #[tokio::test]
    async fn a_tunnel_closes_when_its_token_expires() {
        let harness = start_with(&[], Limits::default(), clock_50_ms_before_1001).await;
        let token = harness.token_expiring(&["example.com"], 1001);
        let mut stream = harness.tunnel("example.com", &token).await;
        let hello = client_hello("example.com");
        stream.write_all(&hello).await.unwrap();
        let mut echoed = vec![0; hello.len()];
        stream.read_exact(&mut echoed).await.unwrap();
        let mut rest = Vec::new();
        timeout(WAIT, stream.read_to_end(&mut rest))
            .await
            .expect("the proxy closed the tunnel at the deadline")
            .unwrap();
        assert!(rest.is_empty());
    }

    #[tokio::test]
    async fn an_unreadable_clock_refuses_every_token() {
        let harness = start_with(&[], Limits::default(), unreadable_clock).await;
        let token = harness.token(&["example.com"]);
        let head = connect_head("example.com:443", Some(&basic(&token)));
        assert_eq!(harness.status_of(head.as_bytes()).await, 407);
        assert!(harness.nothing_dialed());
    }

    #[tokio::test]
    async fn attest_returns_the_key_fingerprint() {
        let harness = start(&[]).await;
        let mut stream = TcpStream::connect(harness.proxy).await.unwrap();
        stream
            .write_all(b"GET /attest HTTP/1.1\r\nHost: proxy\r\n\r\n")
            .await
            .unwrap();
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).await.unwrap();
        let text = String::from_utf8(answer).unwrap();
        assert!(text.starts_with("HTTP/1.1 200 "), "{text}");
        // The SPKI DER of an Ed25519 key, built by hand: the fixed 12-byte header, then the key.
        let mut der = vec![
            0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
        ];
        der.extend_from_slice(harness.key.verifying_key().as_bytes());
        let expected: String = Sha256::digest(&der)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(text.rsplit("\r\n\r\n").next().unwrap(), expected);
    }
}
