//! Site erisim olcumu (DNS + TCP + TLS + ilk HTTP yaniti).
//! Dogru sertifikayla gelen her HTTP yaniti (403/429 dahil) basarili sayilir.

use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

use crate::doh::DohClient;
use crate::message;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const DEADLINE: Duration = Duration::from_secs(7);
/// Yanit beklerken iptalin denetlenme araligi.
const CANCEL_POLL: Duration = Duration::from_millis(200);

type Resolver<'a> = dyn Fn(&str) -> (Vec<IpAddr>, Option<u32>) + 'a;

#[derive(Clone, Debug, Default)]
pub struct PingOutcome {
    pub ok: bool,
    pub dns_ms: Option<u32>,
    pub total_ms: Option<u32>,
    pub http_status: Option<u16>,
    /// Dustugu asama: "DNS", "TCP", "TLS", "iptal".
    pub error: Option<String>,
}

fn tls_config() -> Arc<ClientConfig> {
    use std::sync::OnceLock;
    static CFG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    CFG.get_or_init(|| {
        let roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        let mut cfg = ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("TLS surumleri")
            .with_root_certificates(roots)
            .with_no_client_auth();
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Arc::new(cfg)
    })
    .clone()
}

/// DoH istemcisiyle A, genel adres yoksa AAAA cozer.
pub fn resolve_doh(client: &DohClient, host: &str, cancel: &AtomicBool) -> Vec<IpAddr> {
    resolve_public(host, cancel, |query| client.resolve_cancellable(query, cancel).ok())
}

/// Duz UDP DNS: yonlendirme kipindeki secili sunuculara sorar.
pub fn resolve_udp(servers: &[SocketAddr], host: &str, cancel: &AtomicBool) -> Vec<IpAddr> {
    resolve_public(host, cancel, |query| udp_query(servers, query, cancel))
}

fn resolve_public(host: &str, cancel: &AtomicBool, mut exchange: impl FnMut(&mut [u8]) -> Option<Vec<u8>>) -> Vec<IpAddr> {
    for qtype in [1, 28] {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let mut wire = message::build_query(host, qtype);
        let Some(query) = message::parse_query(&wire) else { break };
        let Some(resp) = exchange(&mut wire) else { continue };
        if !message::valid_response_for(&query, &resp) || message::extended_rcode(&resp) != Some(0) {
            continue;
        }
        let mut addrs = message::answer_addrs(&resp);
        addrs.retain(|ip| is_public_ip(*ip));
        if !addrs.is_empty() {
            return addrs;
        }
    }
    Vec::new()
}

fn udp_query(servers: &[SocketAddr], query: &mut [u8], cancel: &AtomicBool) -> Option<Vec<u8>> {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
    let id = ((nanos >> 4) ^ std::process::id()) as u16 ^ 0x5a5a;
    message::set_id(query, id);
    for server in servers {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let bind: SocketAddr = if server.is_ipv4() { "0.0.0.0:0".parse().ok()? } else { "[::]:0".parse().ok()? };
        let Ok(sock) = UdpSocket::bind(bind) else { continue };
        let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
        if sock.send_to(query, server).is_err() {
            continue;
        }
        let mut buf = [0u8; 4096];
        while let Ok((n, from)) = sock.recv_from(&mut buf) {
            if from != *server || n < 12 || buf[..2] != id.to_be_bytes() {
                continue;
            }
            return Some(buf[..n].to_vec());
        }
    }
    None
}

/// Yerel/ozel adreslere baglanti acilmasin (ozel site listesinden yerel ag taramasi onlenir).
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            !v4.is_private()
                && !v4.is_loopback()
                && !v4.is_link_local()
                && !v4.is_broadcast()
                && !v4.is_documentation()
                && !v4.is_unspecified()
                && !v4.is_multicast()
                && !matches!((a, b, c), (0 | 240.., _, _) | (100, 64..=127, _) | (192, 0, 0) | (198, 18..=19, _))
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(v4));
            }
            !v6.is_multicast()
                && !v6.is_unique_local()
                && !v6.is_unicast_link_local()
                && !matches!(
                    v6.segments(),
                    [0, 0, 0, 0, 0, 0, ..] // IPv4 uyumlu, :: ve ::1
                        | [0x64, 0xff9b, 0, 0, 0, 0, ..] | [0x64, 0xff9b, 1, ..] // NAT64
                        | [0x100, 0, 0, 0, ..] // discard
                        | [0x2001, 0, ..] | [0x2002, ..] // Teredo, 6to4
                        | [0x2001, 2, 0, ..] // karsilastirma testleri
                        | [0x2001, 0xdb8, ..] | [0x3fff, 0..=0xfff, ..] // belgeler
                )
        }
    }
}

// Tek bir TLS okumasi birden cok TCP okumasi yapabilir. Her birinde kalan sureyi kullan.
struct ProbeSocket<'a> {
    tcp: TcpStream,
    deadline: Instant,
    cancel: &'a AtomicBool,
}

impl ProbeSocket<'_> {
    fn remaining(&self) -> io::Result<Duration> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(left)
    }
}

impl Read for ProbeSocket<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            self.tcp.set_read_timeout(Some(self.remaining()?.min(CANCEL_POLL)))?;
            match self.tcp.read(buf) {
                // Bekleme dilimi doldu: iptal ve toplam sure yeniden denetlenir.
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {}
                r => return r,
            }
        }
    }
}

impl Write for ProbeSocket<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.tcp.set_write_timeout(Some(self.remaining()?))?;
        self.tcp.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.tcp.flush()
    }
}

/// Tek olcum: cozum + baglanti + TLS + ilk yanit.
pub fn probe_once(
    host: &str,
    path: &str,
    resolve: &Resolver<'_>,
    cancel: &AtomicBool,
) -> PingOutcome {
    let mut out = PingOutcome::default();
    if cancel.load(Ordering::Relaxed) {
        out.error = Some("iptal".into());
        return out;
    }
    if message::is_local_name(host) {
        out.error = Some("DNS".into());
        return out;
    }
    let (addrs, dns_ms) = resolve(host);
    out.dns_ms = dns_ms;
    let addrs: Vec<IpAddr> = addrs.into_iter().filter(|ip| is_public_ip(*ip)).collect();
    if addrs.is_empty() {
        out.error = Some("DNS".into());
        return out;
    }
    let deadline = Instant::now() + DEADLINE;
    let Ok(name) = ServerName::try_from(host.to_owned()) else {
        out.error = Some("TLS".into());
        return out;
    };
    let start = Instant::now();
    for &ip in addrs.iter().take(2) {
        if cancel.load(Ordering::Relaxed) {
            out.error = Some("iptal".into());
            return out;
        }
        let Some(left) = deadline.checked_duration_since(Instant::now()) else { break };
        let Ok(tcp) = TcpStream::connect_timeout(&SocketAddr::new(ip, 443), CONNECT_TIMEOUT.min(left)) else {
            out.error = Some("TCP".into());
            continue;
        };
        let Ok(conn) = ClientConnection::new(tls_config(), name.clone()) else {
            out.error = Some("TLS".into());
            continue;
        };
        let mut tls = StreamOwned::new(conn, ProbeSocket { tcp, deadline, cancel });
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: DPI-UI/{}\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n",
            shared_version()
        );
        if tls.write_all(req.as_bytes()).is_err() {
            out.error = Some("TLS".into());
            continue;
        }
        let mut head = Vec::with_capacity(128);
        let mut chunk = [0u8; 128];
        while !head.windows(2).any(|w| w == b"\r\n") && head.len() < 512 {
            match tls.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => head.extend_from_slice(&chunk[..n]),
            }
        }
        if head.starts_with(b"HTTP/") && head.windows(2).any(|w| w == b"\r\n") {
            out.ok = true;
            out.error = None;
            out.http_status = parse_status(&head);
            out.total_ms = Some(dns_ms.unwrap_or(0) + start.elapsed().as_millis() as u32);
            return out;
        }
        out.error = Some("TLS".into());
    }
    if out.error.is_none() {
        out.error = Some("zaman aşımı".into());
    }
    out
}

fn shared_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

pub fn parse_status(head: &[u8]) -> Option<u16> {
    let text = std::str::from_utf8(head).ok()?;
    let code = text.split_whitespace().nth(1)?;
    code.parse().ok()
}

/// Iki olcum yapar, basarili olanlarin en hizlisini (toplamda) raporlar.
pub fn probe_site(
    host: &str,
    path: &str,
    resolve: &Resolver<'_>,
    cancel: &AtomicBool,
) -> PingOutcome {
    let first = probe_once(host, path, resolve, cancel);
    if !first.ok || cancel.load(Ordering::Relaxed) {
        return first;
    }
    let second = probe_once(host, path, resolve, cancel);
    if !second.ok {
        return first;
    }
    match (first.total_ms, second.total_ms) {
        (Some(a), Some(b)) if b < a => second,
        _ => first,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_status_line() {
        assert_eq!(parse_status(b"HTTP/1.1 403 Forbidden\r\n"), Some(403));
        assert_eq!(parse_status(b"HTTP/2 200\r\n"), Some(200));
        assert_eq!(parse_status(b"HELLO"), None);
    }

    #[test]
    fn dns_failure_is_classified() {
        let cancel = AtomicBool::new(false);
        let out = probe_once("ornek.invalid", "/", &|_| (Vec::new(), Some(3)), &cancel);
        assert!(!out.ok);
        assert_eq!(out.error.as_deref(), Some("DNS"));
        assert_eq!(out.dns_ms, Some(3));
    }

    #[test]
    fn cancelled_before_start() {
        let cancel = AtomicBool::new(true);
        let out = probe_once("www.google.com", "/", &|_| (vec!["1.1.1.1".parse().unwrap()], Some(1)), &cancel);
        assert!(!out.ok);
        assert_eq!(out.error.as_deref(), Some("iptal"));
    }

    #[test]
    fn silent_server_read_stops_on_cancel_and_deadline() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let cancel = AtomicBool::new(false);
        let socket = |left| ProbeSocket {
            tcp: TcpStream::connect(listener.local_addr().unwrap()).unwrap(),
            deadline: Instant::now() + left,
            cancel: &cancel,
        };
        let start = Instant::now();
        assert_eq!(socket(Duration::from_millis(300)).read(&mut [0; 8]).unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() >= Duration::from_millis(300));

        let mut s = socket(Duration::from_secs(30));
        let start = Instant::now();
        std::thread::scope(|t| {
            t.spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                cancel.store(true, Ordering::Relaxed);
            });
            assert_eq!(s.read(&mut [0; 8]).unwrap_err().kind(), io::ErrorKind::ConnectionAborted);
        });
        assert!(start.elapsed() < Duration::from_secs(5), "iptal toplam sureyi beklememeli");
    }

    #[test]
    fn special_address_range_boundaries() {
        for (first, last, outside) in [
            ("192.0.0.0", "192.0.0.255", "192.0.1.0"),
            ("198.18.0.0", "198.19.255.255", "198.20.0.0"),
            ("240.0.0.0", "255.255.255.254", "223.255.255.255"),
            ("::", "::ffff:ffff", "::1:0:0"),
            ("64:ff9b::", "64:ff9b::ffff:ffff", "64:ff9b::1:0:0"),
            ("64:ff9b:1::", "64:ff9b:1:ffff:ffff:ffff:ffff:ffff", "64:ff9b:2::"),
            ("100::", "100::ffff:ffff:ffff:ffff", "100:0:0:1::"),
            ("2001::", "2001:0:ffff:ffff:ffff:ffff:ffff:ffff", "2001:1::"),
            ("2001:2::", "2001:2:0:ffff:ffff:ffff:ffff:ffff", "2001:2:1::"),
            ("2001:db8::", "2001:db8:ffff:ffff:ffff:ffff:ffff:ffff", "2001:db9::"),
            ("2002::", "2002:ffff:ffff:ffff:ffff:ffff:ffff:ffff", "2003::"),
            ("3fff::", "3fff:fff:ffff:ffff:ffff:ffff:ffff:ffff", "3fff:1000::"),
        ] {
            assert!(!is_public_ip(first.parse().unwrap()), "{first}");
            assert!(!is_public_ip(last.parse().unwrap()), "{last}");
            assert!(is_public_ip(outside.parse().unwrap()), "{outside}");
        }
        assert!(!is_public_ip("::ffff:198.18.0.1".parse().unwrap()));
        assert!(is_public_ip("::ffff:1.1.1.1".parse().unwrap()));
    }

    #[test]
    fn private_a_falls_back_to_public_aaaa() {
        let v6 = "2606:4700:4700::1111".parse::<std::net::Ipv6Addr>().unwrap();
        let mut types = Vec::new();
        let addrs = resolve_public("a.example", &AtomicBool::new(false), |wire| {
            let q = message::parse_query(wire).unwrap();
            types.push(q.qtype);
            let mut resp = message::tests::answer(wire, &[]);
            resp[7] = 1;
            if q.qtype == 1 {
                resp.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 10, 1, 2, 3]);
            } else {
                resp.extend_from_slice(&[0xc0, 12, 0, 28, 0, 1, 0, 0, 0, 60, 0, 16]);
                resp.extend_from_slice(&v6.octets());
            }
            Some(resp)
        });
        assert_eq!(types, [1, 28]);
        assert_eq!(addrs, [IpAddr::V6(v6)]);
    }

    #[test]
    fn rejects_truncated_failed_and_mismatched_answers() {
        for (index, mask) in [(2, 2), (3, 3), (13, 1)] {
            let ips = resolve_public("a.example", &AtomicBool::new(false), |wire| {
                let mut response = message::tests::answer(wire, &[60]);
                response[index] ^= mask;
                Some(response)
            });
            assert!(ips.is_empty(), "{index}");
        }
    }

    #[test]
    fn refuses_local_and_private_targets() {
        let cancel = AtomicBool::new(false);
        for ip in ["127.0.0.1", "10.0.0.1", "192.168.1.1", "169.254.1.1", "100.64.0.1", "::1", "fc00::1", "fe80::1", "::ffff:127.0.0.1"] {
            assert!(!is_public_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["1.1.1.1", "179.43.167.165", "2606:4700:4700::1111"] {
            assert!(is_public_ip(ip.parse().unwrap()), "{ip}");
        }
        let out = probe_once("example.com", "/", &|_| (vec!["127.0.0.1".parse().unwrap()], Some(2)), &cancel);
        assert!(!out.ok);
        assert_eq!(out.error.as_deref(), Some("DNS"));
        let local = probe_once("router.local", "/", &|_| (vec!["1.1.1.1".parse().unwrap()], Some(2)), &cancel);
        assert!(!local.ok);
        assert_eq!(local.error.as_deref(), Some("DNS"));
    }
}
