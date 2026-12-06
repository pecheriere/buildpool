//! The CONNECT-only egress proxy.
//!
//! Everything a client sends is untrusted: reads are bounded in size and time, a refusal says why
//! in a fixed string, and neither the token nor the key reaches a log or an error text.

use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::VerifyingKey;
use rustls::server::Acceptor;
use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::time::{sleep, timeout};

use crate::{Claims, fingerprint, unix_now, verify};

/// The largest request head the proxy reads.
const HEAD_LIMIT: usize = 8 * 1024;
const MAX_HEADERS: usize = 64;
/// A TLS record holds at most 16 KiB, so a ClientHello never needs more.
const HELLO_LIMIT: usize = 20 * 1024;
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
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            read_timeout: Duration::from_secs(10),
            upstream_timeout: Duration::from_secs(10),
            max_connections: 256,
        }
    }
}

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

/// Plain TCP.
pub struct TcpConnector;

impl Connect for TcpConnector {
    async fn connect(&self, addr: SocketAddr) -> io::Result<TcpStream> {
        TcpStream::connect(addr).await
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
    },
}

/// The proxy: a verifying key, a resolver and a connector.
pub struct Proxy<R, C> {
    key: VerifyingKey,
    resolver: R,
    connector: C,
    limits: Limits,
}

impl<R: Resolve, C: Connect> Proxy<R, C> {
    pub fn new(key: VerifyingKey, resolver: R, connector: C, limits: Limits) -> Self {
        Self {
            key,
            resolver,
            connector,
            limits,
        }
    }

    /// Accepts connections for good, each on its own task, at most `max_connections` at once.
    pub async fn serve(self: Arc<Self>, listener: TcpListener) -> Infallible {
        let permits = Arc::new(Semaphore::new(self.limits.max_connections));
        loop {
            let stream = match listener.accept().await {
                Ok((stream, _)) => stream,
                Err(error) => {
                    // Usually out of file descriptors: back off instead of spinning.
                    eprintln!("buildpool-egress: accept failed: {}", error.kind());
                    sleep(Duration::from_millis(50)).await;
                    continue;
                }
            };
            let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
                continue;
            };
            let proxy = Arc::clone(&self);
            tokio::spawn(async move {
                proxy.handle(stream).await;
                drop(permit);
            });
        }
    }

    async fn handle(&self, mut client: TcpStream) {
        match self.admit(&mut client).await {
            Ok(Admitted::Attested) => {}
            Ok(Admitted::Tunnel { host, addrs, early }) => {
                if let Err(reason) = self.tunnel(client, &host, &addrs, early).await {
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
        verify(token, &self.key, unix_now()).map_err(|_| PROXY_AUTH_REQUIRED)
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

    /// After the 200: check the ClientHello names the host, connect to a vetted address and copy.
    async fn tunnel(
        &self,
        mut client: TcpStream,
        host: &str,
        addrs: &[SocketAddr],
        early: Vec<u8>,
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
        // The tunnel ends when either side closes; how it ends is not an error worth a log line.
        copy_bidirectional(&mut client, &mut upstream).await.ok();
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

/// Reads the ClientHello through rustls' [`Acceptor`] and returns every byte read, to forward
/// unchanged, with the server name the hello carries.
async fn read_client_hello(
    client: &mut TcpStream,
    early: Vec<u8>,
) -> Result<(Vec<u8>, Option<String>), &'static str> {
    let mut acceptor = Acceptor::default();
    let mut seen = Vec::new();
    let mut chunk = early;
    chunk.reserve(4096);
    loop {
        if chunk.is_empty() {
            let read = client.read_buf(&mut chunk).await;
            if read.map_err(|_| "client closed before the client hello")? == 0 {
                return Err("client closed before the client hello");
            }
        }
        seen.extend_from_slice(&chunk);
        if seen.len() > HELLO_LIMIT {
            return Err("client hello too large");
        }
        let mut reader = chunk.as_slice();
        while !reader.is_empty() {
            match acceptor.read_tls(&mut reader) {
                Ok(read) if read > 0 => {}
                _ => return Err("client hello not accepted"),
            }
        }
        chunk.clear();
        match acceptor.accept() {
            Ok(Some(accepted)) => {
                let name = accepted.client_hello().server_name().map(str::to_owned);
                return Ok((seen, name));
            }
            Ok(None) => {}
            Err(_) => return Err("not a TLS client hello"),
        }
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

/// Whether `ip` is a public address: not loopback, private, link-local (the metadata address
/// `169.254.169.254` included), CGNAT, unique-local, multicast, reserved or documentation. std's
/// `is_global` is unstable, so this is the one definition.
#[must_use]
pub fn is_global(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_global_v4(v4),
        IpAddr::V6(v6) => is_global_v6(v6),
    }
}

fn is_global_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    let reserved = a == 0
        || a == 10
        || (a == 100 && (64..=127).contains(&b))
        || a == 127
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 0 && (c == 0 || c == 2))
        || (a == 192 && b == 168)
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || a >= 224;
    !reserved
}

fn is_global_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_global_v4(v4);
    }
    let [a, b, c, d, e, f, _, _] = ip.segments();
    let reserved = (a, b, c, d, e, f) == (0, 0, 0, 0, 0, 0) // ::/96: unspecified, loopback, IPv4-compatible
        || (a == 0x64 && b == 0xff9b) // NAT64
        || (a == 0x100 && b == 0 && c == 0 && d == 0) // discard-only
        || (a == 0x2001 && (b < 0x200 || b == 0xdb8)) // protocol assignments, Teredo, documentation
        || a == 0x2002 // 6to4
        || (a == 0x3fff && b < 0x1000) // documentation
        || (a & 0xfe00) == 0xfc00 // unique-local
        || (a & 0xffc0) == 0xfe80 // link-local
        || (a & 0xffc0) == 0xfec0 // site-local
        || (a & 0xff00) == 0xff00; // multicast
    !reserved
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ed25519_dalek::SigningKey;
    use rustls::pki_types::ServerName;
    use rustls::{ClientConfig, ClientConnection, RootCertStore};

    use super::*;
    use crate::sign;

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
            self.token_expiring(hosts, unix_now() + 3600)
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
            Limits::default(),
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
        let reserved = [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "fd00::1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
            "2001:db8::1",
            "ff02::1",
            "64:ff9b::a00:1",
        ];
        for text in reserved {
            assert!(
                !is_global(text.parse().unwrap()),
                "{text} must not be global"
            );
        }
        for text in [
            "1.1.1.1",
            "8.8.8.8",
            "100.63.255.255",
            "172.32.0.1",
            "2606:4700:4700::1111",
            "::ffff:1.1.1.1",
        ] {
            assert!(is_global(text.parse().unwrap()), "{text} must be global");
        }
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
        assert_eq!(
            text.rsplit("\r\n\r\n").next().unwrap(),
            fingerprint(&harness.key.verifying_key())
        );
    }
}
