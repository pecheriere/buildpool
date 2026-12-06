//! The HTTP CONNECT proxy and its job credential format.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

pub use buildpool::egress_token::{
    Claims, TokenError, fingerprint, sign, signing_key_from_pem, unix_now, verify,
    verifying_key_from_pem,
};

#[cfg(feature = "proxy")]
pub mod proxy;

/// Connection bookkeeping for the proxy, kept out of `proxy.rs` to hold that file under its size
/// limit: per-peer counts, rate-limited refusal logs and TCP keepalive.
#[cfg(feature = "proxy")]
mod caps {
    use std::collections::HashMap;
    use std::net::{IpAddr, Ipv6Addr};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::{Duration, Instant};

    use socket2::{SockRef, TcpKeepalive};
    use tokio::net::TcpStream;

    /// Idle time before the kernel probes a silent connection, so a vanished peer is noticed.
    const KEEPALIVE_IDLE: Duration = Duration::from_secs(60);
    /// Time between probes once the connection has been idle that long.
    const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
    /// Unanswered probes before the kernel drops the connection: a dead peer goes in about 90 s.
    const KEEPALIVE_RETRIES: u32 = 3;
    /// At most one log line per cap in this interval, so a flood cannot fill the disk.
    const REFUSAL_LOG_INTERVAL_MS: u64 = 10_000;

    /// Turns on TCP keepalive so a peer that vanished without a FIN does not hold a slot for ever.
    pub(crate) fn enable_keepalive(stream: &TcpStream) {
        let keepalive = TcpKeepalive::new()
            .with_time(KEEPALIVE_IDLE)
            .with_interval(KEEPALIVE_INTERVAL)
            .with_retries(KEEPALIVE_RETRIES);
        if let Err(error) = SockRef::from(stream).set_tcp_keepalive(&keepalive) {
            eprintln!("buildpool-egress: keepalive not set: {}", error.kind());
        }
    }

    /// The key a peer is counted under: an IPv4 address in full, an IPv6 address by its /64 prefix,
    /// since one host usually holds a whole /64 and could otherwise dodge the cap by rotating
    /// addresses. An IPv4-mapped IPv6 address counts as the IPv4 address.
    pub(crate) fn peer_key(ip: IpAddr) -> IpAddr {
        match ip.to_canonical() {
            IpAddr::V4(v4) => IpAddr::V4(v4),
            IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(
                u128::from(v6) & 0xffff_ffff_ffff_ffff_0000_0000_0000_0000,
            )),
        }
    }

    /// Open connections per peer key (see [`peer_key`]).
    #[derive(Default)]
    pub(crate) struct PeerCounts(Mutex<HashMap<IpAddr, usize>>);

    impl PeerCounts {
        /// Counts one more connection from `ip`, or `None` when it already has `cap`.
        pub(crate) fn enter(self: &Arc<Self>, ip: IpAddr, cap: usize) -> Option<PeerGuard> {
            let mut counts = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            let open = counts.entry(ip).or_insert(0);
            if *open >= cap {
                return None;
            }
            *open = open.saturating_add(1);
            Some(PeerGuard {
                counts: Arc::clone(self),
                ip,
            })
        }
    }

    /// Holds one connection's place in [`PeerCounts`] until dropped.
    pub(crate) struct PeerGuard {
        counts: Arc<PeerCounts>,
        ip: IpAddr,
    }

    impl Drop for PeerGuard {
        fn drop(&mut self) {
            let mut counts = self.counts.0.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(open) = counts.get_mut(&self.ip) {
                *open = open.saturating_sub(1);
                if *open == 0 {
                    counts.remove(&self.ip);
                }
            }
        }
    }

    /// Lets one log line through per [`REFUSAL_LOG_INTERVAL_MS`].
    pub(crate) struct RefusalLog {
        start: Instant,
        /// Milliseconds since `start` of the last line, plus one; 0 when none was logged yet.
        last: AtomicU64,
    }

    impl RefusalLog {
        pub(crate) fn new() -> Self {
            Self {
                start: Instant::now(),
                last: AtomicU64::new(0),
            }
        }

        /// Whether a line may be logged now. A caller that loses a race gets `false`: the line the
        /// winner logs stands for it too.
        pub(crate) fn due(&self) -> bool {
            let elapsed = u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX);
            let now = elapsed.saturating_add(1);
            let last = self.last.load(Ordering::Relaxed);
            if last != 0 && now.saturating_sub(last) < REFUSAL_LOG_INTERVAL_MS {
                return false;
            }
            self.last
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        }
    }
}

/// Reading the TLS ClientHello a tunnel starts with, kept out of `proxy.rs` to hold that file under
/// its size limit.
#[cfg(feature = "proxy")]
mod hello {
    use rustls::server::Acceptor;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpStream;

    /// A TLS record holds at most 16 KiB, so a ClientHello never needs more.
    const HELLO_LIMIT: usize = 20 * 1024;

    /// Reads the ClientHello through rustls' [`Acceptor`] and returns every byte read, to forward
    /// unchanged, with the server name the hello carries.
    pub(crate) async fn read_client_hello(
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
    use super::*;

    #[test]
    fn reserved_addresses_are_not_global_and_public_ones_are() {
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
    }

    #[cfg(feature = "proxy")]
    #[test]
    fn peers_are_keyed_by_address_or_ipv6_64_prefix() {
        use caps::peer_key;
        let key = |text: &str| peer_key(text.parse().unwrap());
        assert_eq!(key("203.0.113.7"), "203.0.113.7".parse::<IpAddr>().unwrap());
        assert_ne!(key("203.0.113.7"), key("203.0.113.8"));
        assert_eq!(key("::ffff:203.0.113.7"), key("203.0.113.7"));
        assert_eq!(key("2001:db8:1:2::1"), key("2001:db8:1:2:ffff::9"));
        assert_eq!(
            key("2001:db8:1:2::1"),
            "2001:db8:1:2::".parse::<IpAddr>().unwrap()
        );
        assert_ne!(key("2001:db8:1:2::1"), key("2001:db8:1:3::1"));
    }
}
