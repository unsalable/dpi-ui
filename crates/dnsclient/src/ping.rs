//! Site erisim olcumu (DNS + TCP + TLS + ilk HTTP yaniti).
//! Dogru sertifikayla gelen her HTTP yaniti (403/429 dahil) basarili sayilir.

use std::io::{Read, Write};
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

/// DoH istemcisiyle A, bos donerse AAAA cozer.
pub fn resolve_doh(client: &DohClient, host: &str, cancel: &AtomicBool) -> Vec<IpAddr> {
    let mut out = Vec::new();
    for qtype in [1u16, 28u16] {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if let Ok(resp) = client.resolve_cancellable(&message::build_query(host, qtype), cancel) {
            if message::rcode(&resp) == Some(0) {
                out.extend(message::answer_addrs(&resp));
                if !out.is_empty() {
                    break;
                }
            }
        }
    }
    out
}

/// Duz UDP DNS: yonlendirme kipindeki secili sunuculara sorar.
pub fn resolve_udp(servers: &[SocketAddr], host: &str, cancel: &AtomicBool) -> Vec<IpAddr> {
    let mut out = Vec::new();
    for qtype in [1u16, 28u16] {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if let Some(resp) = udp_query(servers, host, qtype, cancel) {
            if message::rcode(&resp) == Some(0) {
                out.extend(message::answer_addrs(&resp));
                if !out.is_empty() {
                    break;
                }
            }
        }
    }
    out
}

fn udp_query(servers: &[SocketAddr], host: &str, qtype: u16, cancel: &AtomicBool) -> Option<Vec<u8>> {
    let mut query = message::build_query(host, qtype);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
    let id = ((nanos >> 4) ^ std::process::id()) as u16 ^ 0x5a5a;
    message::set_id(&mut query, id);
    for server in servers {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let bind: SocketAddr = if server.is_ipv4() { "0.0.0.0:0".parse().ok()? } else { "[::]:0".parse().ok()? };
        let Ok(sock) = UdpSocket::bind(bind) else { continue };
        let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
        if sock.send_to(&query, server).is_err() {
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

/// Tek olcum: cozum + baglanti + TLS + ilk yanit.
pub fn probe_once(
    host: &str,
    path: &str,
    resolve: &dyn Fn(&str) -> (Vec<IpAddr>, Option<u32>),
    cancel: &AtomicBool,
) -> PingOutcome {
    let mut out = PingOutcome::default();
    if cancel.load(Ordering::Relaxed) {
        out.error = Some("iptal".into());
        return out;
    }
    let (addrs, dns_ms) = resolve(host);
    out.dns_ms = dns_ms;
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
        let Some(left) = deadline.checked_duration_since(Instant::now()) else { break };
        let _ = tcp.set_read_timeout(Some(left));
        let _ = tcp.set_write_timeout(Some(left));
        let Ok(conn) = ClientConnection::new(tls_config(), name.clone()) else {
            out.error = Some("TLS".into());
            continue;
        };
        let mut tls = StreamOwned::new(conn, tcp);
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
        if head.starts_with(b"HTTP/") {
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
    resolve: &dyn Fn(&str) -> (Vec<IpAddr>, Option<u32>),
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
}
