//! Guncelleme icin en kucuk HTTPS GET istemcisi (HTTP/1.1, rustls). Yalnizca GitHub
//! adreslerine gider (yonlendirmeler dahil), boyut ve sure sinirlidir.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use shared::t;
use shared::update::{DOWNLOAD_PACE, MAX_SLOW_SWITCHES, Pace, PaceMeter, content_range_start};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const IO_TIMEOUT: Duration = Duration::from_secs(30);
/// Hizi izlenen indirmede bu kadar hic veri gelmezse baglanti takilmis sayilir.
const STALL_TIMEOUT: Duration = Duration::from_secs(4);
/// Indirme sirasinda kopan baglanti en fazla bu kadar yenilenir.
const MAX_ERRORS: usize = 2;
const MAX_HEADER: usize = 32 * 1024;
const MAX_REDIRECTS: usize = 5;

fn tls() -> Result<Arc<ClientConfig>, String> {
    static CFG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    if let Some(c) = CFG.get() {
        return Ok(c.clone());
    }
    let roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    let mut cfg = ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(CFG.get_or_init(|| Arc::new(cfg)).clone())
}

struct Url {
    host: String,
    port: u16,
    path: String,
}

fn parse(url: &str) -> Result<Url, String> {
    let rest = url.strip_prefix("https://").ok_or_else(|| t!("yalnızca https adreslerine izin var", "only https addresses are allowed"))?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse().map_err(|_| t!("geçersiz port", "invalid port"))?),
        None => (authority, 443),
    };
    if !shared::update::allowed_host(host) {
        return Err(t!("izin verilmeyen sunucu: {host}", "server not allowed: {host}"));
    }
    Ok(Url { host: host.to_owned(), port, path: path.to_owned() })
}

/// `url`'yi indirir; govde `max` bayttan buyukse hata. `progress(okunan, toplam)`.
pub fn get(url: &str, accept: &str, max: u64, progress: &mut dyn FnMut(u64, Option<u64>)) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    follow(url, accept, max, Attempt::default(), &mut body, progress)?;
    Ok(body)
}

/// Buyuk dosya: `get` gibi, ama yavas kalan ya da kopan baglanti birakilip kaldigi yerden surer.
pub fn download(url: &str, accept: &str, max: u64, progress: &mut dyn FnMut(u64, Option<u64>)) -> Result<Vec<u8>, String> {
    download_paced(url, accept, max, DOWNLOAD_PACE, progress)
}

fn download_paced(url: &str, accept: &str, max: u64, pace: Pace, progress: &mut dyn FnMut(u64, Option<u64>)) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    let (mut slow, mut errors) = (0, 0);
    loop {
        let attempt = Attempt { number: slow + errors, pace: (slow < MAX_SLOW_SWITCHES).then_some(pace) };
        match follow(url, accept, max, attempt, &mut body, progress) {
            Ok(true) => return Ok(body),
            Ok(false) => {
                slow += 1;
                crate::info!("Güncelleme indirmesi yavaş; yeni bağlantıyla {} KB'den sürüyor.", body.len() / 1024);
            }
            Err(e) if errors >= MAX_ERRORS => return Err(e),
            Err(_) => errors += 1,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Attempt {
    /// Her denemede sunucunun siradaki adresi kullanilir.
    number: usize,
    pace: Option<Pace>,
}

/// Yonlendirmeleri izler; `false`: baglanti yavas oldugu icin birakildi (`body` o ana kadar inen).
fn follow(url: &str, accept: &str, max: u64, attempt: Attempt, body: &mut Vec<u8>, progress: &mut dyn FnMut(u64, Option<u64>)) -> Result<bool, String> {
    let mut current = url.to_owned();
    for _ in 0..=MAX_REDIRECTS {
        match fetch(&current, accept, max, attempt, body, progress)? {
            Fetched::Done => return Ok(true),
            Fetched::Slow => return Ok(false),
            Fetched::Redirect(to) => current = to,
        }
    }
    Err(t!("çok fazla yönlendirme", "too many redirects"))
}

enum Fetched {
    Done,
    Slow,
    Redirect(String),
}

fn timed_out(e: &std::io::Error) -> bool {
    matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
}

/// `body` doluysa kalani ister (Range) ve sonuna ekler.
fn fetch(
    url: &str,
    accept: &str,
    max: u64,
    attempt: Attempt,
    body: &mut Vec<u8>,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<Fetched, String> {
    let u = parse(url)?;
    let addrs: Vec<_> = (u.host.as_str(), u.port)
        .to_socket_addrs()
        .map_err(|e| t!("{} çözümlenemedi: {e}", "couldn't resolve {}: {e}", u.host))?
        .collect();
    if addrs.is_empty() {
        return Err(t!("{} için adres yok", "no address for {}", u.host));
    }
    let addr = addrs[attempt.number % addrs.len()];
    let tcp = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).map_err(|e| t!("{} bağlantısı: {e}", "connection to {}: {e}", u.host))?;
    let timeout = if attempt.pace.is_some() { STALL_TIMEOUT } else { IO_TIMEOUT };
    tcp.set_read_timeout(Some(timeout)).ok();
    tcp.set_write_timeout(Some(timeout)).ok();
    let name = ServerName::try_from(u.host.clone()).map_err(|_| t!("geçersiz sunucu adı", "invalid server name"))?;
    let conn = ClientConnection::new(tls()?, name).map_err(|e| e.to_string())?;
    let mut s = StreamOwned::new(conn, tcp);

    let range = if body.is_empty() { String::new() } else { format!("Range: bytes={}-\r\n", body.len()) };
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: DPI-UI/{}\r\nAccept: {accept}\r\nAccept-Encoding: identity\r\n{range}Connection: close\r\n\r\n",
        u.path,
        u.host,
        shared::VERSION
    );
    match s.write_all(req.as_bytes()) {
        Ok(()) => {}
        Err(e) if attempt.pace.is_some() && timed_out(&e) => return Ok(Fetched::Slow),
        Err(e) => return Err(e.to_string()),
    }

    // Baslik.
    let mut head = Vec::with_capacity(4096);
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() >= MAX_HEADER {
            return Err(t!("yanıt başlığı çok büyük", "response header too large"));
        }
        match s.read(&mut byte) {
            Ok(0) => return Err(t!("bağlantı erken kapandı", "the connection closed early")),
            Ok(_) => head.push(byte[0]),
            Err(e) if attempt.pace.is_some() && timed_out(&e) => return Ok(Fetched::Slow),
            Err(e) => return Err(e.to_string()),
        }
    }
    let head = String::from_utf8_lossy(&head);
    let mut lines = head.split("\r\n");
    let status: u16 = lines.next().and_then(|l| l.split_whitespace().nth(1)).and_then(|c| c.parse().ok()).ok_or_else(|| t!("geçersiz HTTP yanıtı", "invalid HTTP response"))?;
    let header = |name: &str| {
        head.split("\r\n").skip(1).find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim().eq_ignore_ascii_case(name).then(|| v.trim().to_owned())
        })
    };
    if matches!(status, 301 | 302 | 303 | 307 | 308) {
        let to = header("location").ok_or_else(|| t!("yönlendirme adresi yok", "no redirect address"))?;
        return Ok(Fetched::Redirect(to));
    }
    match status {
        // Sunucu parcayi degil dosyanin tamamini yolluyor.
        200 => body.clear(),
        206 if header("content-range").and_then(|v| content_range_start(&v)) == Some(body.len() as u64) => {}
        _ => return Err(t!("sunucu {status} döndü", "the server returned {status}")),
    }

    // Govde: chunked, Content-Length ya da baglanti kapanana kadar.
    let chunked = header("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    let length: Option<u64> = header("content-length").and_then(|v| v.parse::<u64>().ok()).and_then(|l| l.checked_add(body.len() as u64));
    if length.is_some_and(|l| l > max) {
        return Err(t!("dosya beklenenden büyük", "the file is larger than expected"));
    }
    body.reserve((length.unwrap_or(64 * 1024).min(max) as usize).saturating_sub(body.len()));
    let mut buf = vec![0u8; 64 * 1024];
    if chunked {
        let mut raw = Vec::new();
        loop {
            match s.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    raw.extend_from_slice(&buf[..n]);
                    if raw.len() as u64 > max + 64 * 1024 {
                        return Err(t!("dosya beklenenden büyük", "the file is larger than expected"));
                    }
                }
                // TLS kapanis bildirimi olmadan biten sunucular: govde zaten tam olabilir.
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(e.to_string()),
            }
        }
        *body = dechunk(&raw)?;
        progress(body.len() as u64, Some(body.len() as u64));
    } else {
        let mut meter = attempt.pace.filter(|_| length.is_some()).map(|p| PaceMeter::new(p, Instant::now()));
        loop {
            if length.is_some_and(|l| body.len() as u64 >= l) {
                break;
            }
            match s.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    body.extend_from_slice(&buf[..n]);
                    if body.len() as u64 > max {
                        return Err(t!("dosya beklenenden büyük", "the file is larger than expected"));
                    }
                    progress(body.len() as u64, length);
                    let done = length == Some(body.len() as u64);
                    if !done && meter.as_mut().is_some_and(|m| m.too_slow(n, Instant::now())) {
                        return Ok(Fetched::Slow);
                    }
                }
                Err(e) if meter.is_some() && timed_out(&e) => return Ok(Fetched::Slow),
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(e.to_string()),
            }
        }
        if let Some(l) = length {
            if body.len() as u64 != l {
                return Err(t!("indirme yarıda kaldı", "the download was cut off"));
            }
        }
    }
    Ok(Fetched::Done)
}

fn dechunk(raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    loop {
        let end = raw[i..].windows(2).position(|w| w == b"\r\n").ok_or_else(|| t!("bozuk parçalı yanıt", "corrupt chunked response"))? + i;
        let size_text = String::from_utf8_lossy(&raw[i..end]);
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16).map_err(|_| t!("bozuk parça boyutu", "corrupt chunk size"))?;
        i = end + 2;
        if size == 0 {
            return Ok(out);
        }
        if i + size > raw.len() {
            return Err(t!("parçalı yanıt yarıda kaldı", "the chunked response was cut off"));
        }
        out.extend_from_slice(&raw[i..i + size]);
        i += size + 2;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_chunked_bodies() {
        assert_eq!(dechunk(b"4\r\nWiki\r\n6;x=y\r\npedia \r\n0\r\n\r\n").unwrap(), b"Wikipedia ");
        assert!(dechunk(b"ff\r\nkisa").is_err());
    }

    /// Gercek yayin: her baglanti hemen birakilsa da parcalar dogru birlesir.
    #[test]
    #[ignore = "internet ister"]
    fn resumed_download_is_intact() {
        let base = format!("https://github.com/{}/releases/download/v3.1.9", shared::update::REPO);
        let json = get(&format!("{base}/update.json"), "*/*", 16 * 1024, &mut |_, _| {}).unwrap();
        let m: shared::update::Manifest = serde_json::from_slice(&json).unwrap();
        let pace = Pace { min_bytes_per_sec: u64::MAX, window: Duration::from_millis(20) };
        let mut last = 0;
        let data = download_paced(&format!("{base}/{}", m.file), "*/*", m.size, pace, &mut |got, total| {
            assert_eq!(total, Some(m.size));
            assert!(got > last, "ilerleme geri gitmemeli");
            last = got;
        })
        .unwrap();
        assert_eq!(data.len() as u64, m.size);
        assert_eq!(shared::update::to_hex(ring::digest::digest(&ring::digest::SHA256, &data).as_ref()), m.sha256);
        let start = Instant::now();
        download(&format!("{base}/{}", m.file), "*/*", m.size, &mut |_, _| {}).unwrap();
        println!("normal indirme {:?}", start.elapsed());
    }

    #[test]
    fn refuses_non_github_and_plain_http() {
        assert!(parse("http://api.github.com/x").is_err());
        assert!(parse("https://example.com/x").is_err());
        assert!(parse("https://github.com.evil.example/x").is_err());
        let u = parse("https://api.github.com/repos/a/b/releases?per_page=5").unwrap();
        assert_eq!((u.host.as_str(), u.port, u.path.as_str()), ("api.github.com", 443, "/repos/a/b/releases?per_page=5"));
    }
}
