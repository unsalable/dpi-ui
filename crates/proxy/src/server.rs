//! Yerel proxy sunucusu: HTTP CONNECT, duz HTTP vekil istekleri, SOCKS5 ve PAC dosyasi
//! ayni portta. Yalnizca geri dongu adresini (127.0.0.1) dinler.
//!
//! Her baglanti iki is parcacigiyla tasinir (yon basina bir tane). Sunucudan istemciye
//! yon once baslar; boylece once sunucunun konustugu protokoller de calisir. Istemcinin
//! ilk mesaji `desync::plan` ile parcalanip gonderilir, gerisi oldugu gibi aktarilir.

use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use socket2::{SockRef, TcpKeepalive};

use crate::desync::{self, Desync};
use crate::resolve::Resolve;

const STACK: usize = 128 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Ilk mesajin geri kalani en fazla bu kadar beklenir (TLS kaydi parcali geldiyse). Nagle
/// acik bir istemci ikinci parcayi ilkinin onayini (ACK) bekleyerek yollar; macOS onayi
/// 100-200 ms geciktirebildigi icin 150 ms Intel Mac'te yetmedi. Yalnizca eksik kayitta beklenir.
const FIRST_REST_WAIT: Duration = Duration::from_millis(500);
const MAX_HEAD: usize = 16 * 1024;
/// Bir yon kapandiktan sonra diger yon bu kadar sessiz kalirsa baglanti kapatilir.
const HALF_CLOSED_IDLE: Duration = Duration::from_secs(60);
const MAX_ADDRS: usize = 4;
const BUF: usize = 16 * 1024;

/// Varsayilan port (Mac'te PAC adresi sabit kalsin diye).
pub const DEFAULT_PORT: u16 = 47813;
pub const PAC_PATH: &str = "/proxy.pac";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// Hedefe baglanildi.
    Opened { host: String, port: u16, addr: SocketAddr },
    /// Ilk mesaj bu kadar parca halinde gitti.
    Desynced { host: String, segments: usize },
    Failed { host: String, port: u16, error: String },
    /// Ad engellenenler arasinda: hedefe hic baglanilmadi.
    Blocked { host: String },
}

/// Bu ada (ve porta) baglanti acilmasin mi? (Reklam engelleyici.)
pub type HostFilter = Arc<dyn Fn(&str, u16) -> bool + Send + Sync>;
/// Tarayicinin sifresiz (http://) sayfa acilisi.
pub struct PageRequest<'a> {
    pub host: &'a str,
    pub path: &'a str,
    /// Ad suzgecte engelli.
    pub blocked: bool,
}

/// Sayfa acilisina sunucu yerine verilecek yanit (uyari sayfasi, https'e yonlendirme); `None`:
/// istek oldugu gibi gitsin. Aga cikip birkac saniye surebilir.
pub type PageGuard = Arc<dyn Fn(&PageRequest<'_>) -> Option<Vec<u8>> + Send + Sync>;
pub type EventSink = Arc<dyn Fn(Event) + Send + Sync>;

pub struct Options {
    pub listen: SocketAddr,
    pub desync: Desync,
    pub resolver: Arc<dyn Resolve>,
    pub max_connections: usize,
    pub events: Option<EventSink>,
}

impl Options {
    pub fn new(port: u16, desync: Desync, resolver: Arc<dyn Resolve>) -> Self {
        Self { listen: SocketAddr::from((Ipv4Addr::LOCALHOST, port)), desync, resolver, max_connections: 512, events: None }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub accepted: u64,
    pub active: u64,
    pub desynced: u64,
    pub failed: u64,
    pub rejected: u64,
    pub blocked: u64,
}

#[derive(Default)]
struct Counters {
    accepted: AtomicU64,
    desynced: AtomicU64,
    failed: AtomicU64,
    rejected: AtomicU64,
    blocked: AtomicU64,
}

struct Shared {
    addr: SocketAddr,
    desync: RwLock<Arc<Desync>>,
    /// Hangi sitelere uygulanacagi (Windows motoruyla ayni kural). Yoksa her siteye.
    scope: RwLock<Option<Arc<engine::Scope>>>,
    pac: RwLock<Option<Arc<str>>>,
    filter: RwLock<Option<HostFilter>>,
    guard: RwLock<Option<PageGuard>>,
    resolver: Arc<dyn Resolve>,
    events: Option<EventSink>,
    stop: AtomicBool,
    active: AtomicUsize,
    max: usize,
    counters: Counters,
}

impl Shared {
    fn emit(&self, e: Event) {
        if let Some(sink) = &self.events {
            sink(e);
        }
    }

    fn blocks(&self, host: &str, port: u16) -> bool {
        // Kilit karar verilirken tutulmaz: ayar degisikligi baglantilari beklemesin.
        let filter = self.filter.read().unwrap().clone();
        let hit = filter.is_some_and(|f| f(host, port));
        if hit {
            self.counters.blocked.fetch_add(1, Ordering::Relaxed);
            self.emit(Event::Blocked { host: host.to_owned() });
        }
        hit
    }
}

pub struct Proxy {
    shared: Arc<Shared>,
    accept: Option<JoinHandle<()>>,
}

impl Proxy {
    pub fn start(opts: Options) -> io::Result<Self> {
        if !opts.listen.ip().is_loopback() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "proxy yalnızca 127.0.0.1'i dinler"));
        }
        let listener = TcpListener::bind(opts.listen)?;
        let shared = Arc::new(Shared {
            addr: listener.local_addr()?,
            desync: RwLock::new(Arc::new(opts.desync)),
            scope: RwLock::new(None),
            pac: RwLock::new(None),
            filter: RwLock::new(None),
            guard: RwLock::new(None),
            resolver: opts.resolver,
            events: opts.events,
            stop: AtomicBool::new(false),
            active: AtomicUsize::new(0),
            max: opts.max_connections.max(1),
            counters: Counters::default(),
        });
        let s = shared.clone();
        let accept = thread::Builder::new().name("proxy-accept".into()).stack_size(STACK).spawn(move || accept_loop(listener, s))?;
        Ok(Self { shared, accept: Some(accept) })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.shared.addr
    }

    /// Yeni baglantilar bu yontemle gider; acik olanlar etkilenmez.
    /// Yalnizca bu kapsamdaki sitelerin ilk mesaji parcalanir; digerleri oldugu gibi tasinir.
    /// Ortam degiskeniyle (HTTPS_PROXY) butun trafigini proxy'ye veren uygulamalar icin.
    /// `None`: her site.
    pub fn set_scope(&self, scope: Option<engine::Scope>) {
        *self.shared.scope.write().unwrap() = scope.map(Arc::new);
    }

    /// Bu adlara acilmak istenen baglantilar geri cevrilir. Aciklar etkilenmez.
    pub fn set_filter(&self, filter: Option<HostFilter>) {
        *self.shared.filter.write().unwrap() = filter;
    }

    /// Sifresiz sayfa acilislarina (SOCKS5, port 80) karisir.
    pub fn set_guard(&self, guard: Option<PageGuard>) {
        *self.shared.guard.write().unwrap() = guard;
    }

    pub fn set_desync(&self, d: Desync) {
        *self.shared.desync.write().unwrap() = Arc::new(d);
    }

    /// `GET /proxy.pac` yaniti. `None`: 404.
    pub fn set_pac(&self, script: Option<String>) {
        *self.shared.pac.write().unwrap() = script.map(Into::into);
    }

    pub fn stats(&self) -> Stats {
        let c = &self.shared.counters;
        Stats {
            accepted: c.accepted.load(Ordering::Relaxed),
            active: self.shared.active.load(Ordering::Relaxed) as u64,
            desynced: c.desynced.load(Ordering::Relaxed),
            failed: c.failed.load(Ordering::Relaxed),
            rejected: c.rejected.load(Ordering::Relaxed),
            blocked: c.blocked.load(Ordering::Relaxed),
        }
    }

    /// Dinlemeyi birakir. Acik tuneller kendi kapanana kadar surer.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        if let Some(h) = self.accept.take() {
            self.shared.stop.store(true, Ordering::SeqCst);
            // accept() uyansin.
            let _ = TcpStream::connect_timeout(&self.shared.addr, Duration::from_secs(1));
            let _ = h.join();
        }
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Is parcacigi bitince (panik dahil) etkin sayaci duser.
struct ActiveGuard(Arc<Shared>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
    }
}

fn accept_loop(listener: TcpListener, s: Arc<Shared>) {
    for conn in listener.incoming() {
        if s.stop.load(Ordering::SeqCst) {
            // Uyandiran baglanti once karsi taraftan kapansin: TIME_WAIT dinlenen portta
            // kalmasin (Windows'ta ayni port hemen yeniden acilabilsin).
            if let Ok(mut c) = conn {
                let _ = c.set_read_timeout(Some(Duration::from_millis(200)));
                let _ = c.read(&mut [0u8; 1]);
            }
            break;
        }
        let client = match conn {
            Ok(c) => c,
            Err(_) => {
                // Dosya tanitici siniri gibi gecici hatalarda donguyu dondurme.
                thread::sleep(Duration::from_millis(20));
                continue;
            }
        };
        if s.active.load(Ordering::SeqCst) >= s.max {
            s.counters.rejected.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        s.active.fetch_add(1, Ordering::SeqCst);
        s.counters.accepted.fetch_add(1, Ordering::Relaxed);
        let guard = ActiveGuard(s.clone());
        let _ = thread::Builder::new().name("proxy-conn".into()).stack_size(STACK).spawn(move || {
            let g = guard;
            handle(client, &g.0);
        });
    }
}

struct Upstream {
    stream: TcpStream,
    host: String,
    /// Istemciden okunmus, sunucuya gidecek ilk baytlar (yeniden yazilmis HTTP istegi ya
    /// da CONNECT basligindan sonra gelenler).
    pending: Vec<u8>,
}

fn handle(mut client: TcpStream, s: &Shared) {
    let _ = client.set_nodelay(true);
    let _ = client.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
    let mut first = [0u8; 1];
    if !matches!(client.peek(&mut first), Ok(1)) {
        return;
    }
    let upstream = if first[0] == 5 { socks5(&mut client, s) } else { http(&mut client, s) };
    if let Some(up) = upstream {
        tunnel(client, up, s);
    }
}

// ------------------------------------------------------------------- HTTP

fn http(client: &mut TcpStream, s: &Shared) -> Option<Upstream> {
    let (buf, head_end) = read_head(client).ok()?;
    let head = std::str::from_utf8(&buf[..head_end]).ok();
    let Some((method, target, version)) = head.and_then(|h| h.split("\r\n").next()).and_then(|line| {
        let mut p = line.split(' ');
        Some((p.next()?, p.next()?, p.next()?))
    }) else {
        let _ = client.write_all(status(400, "Bad Request").as_bytes());
        return None;
    };

    if method.eq_ignore_ascii_case("CONNECT") {
        let Some((host, port)) = split_host_port(target, 443) else {
            let _ = client.write_all(status(400, "Bad Request").as_bytes());
            return None;
        };
        if s.blocks(&host, port) {
            let _ = client.write_all(status(403, "Forbidden").as_bytes());
            return None;
        }
        return match connect(&host, port, s) {
            Ok(stream) => {
                client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").ok()?;
                Some(Upstream { stream, host, pending: buf[head_end..].to_vec() })
            }
            Err(e) => {
                let _ = client.write_all(status(502, "Bad Gateway").as_bytes());
                fail(s, host, port, &e);
                None
            }
        };
    }

    if target.starts_with('/') {
        let pac = s.pac.read().unwrap().clone();
        let path = target.split('?').next().unwrap_or(target);
        let reply = match pac {
            Some(script) if path == PAC_PATH && (method == "GET" || method == "HEAD") => {
                let body = if method == "HEAD" { "" } else { &script };
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/x-ns-proxy-autoconfig\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
                    script.len()
                )
            }
            _ => status(404, "Not Found"),
        };
        let _ = client.write_all(reply.as_bytes());
        return None;
    }

    // Mutlak bicim: "GET http://alan/yol HTTP/1.1".
    let Some(rest) = target.strip_prefix("http://").or_else(|| target.strip_prefix("HTTP://")) else {
        let _ = client.write_all(status(400, "Bad Request").as_bytes());
        return None;
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let Some((host, port)) = split_host_port(authority, 80) else {
        let _ = client.write_all(status(400, "Bad Request").as_bytes());
        return None;
    };
    if s.blocks(&host, port) {
        let _ = client.write_all(status(403, "Forbidden").as_bytes());
        return None;
    }
    let mut out = format!("{method} {path} {version}\r\n");
    let mut has_host = false;
    for line in head?.split("\r\n").skip(1).filter(|l| !l.is_empty()) {
        let name = line.split(':').next().unwrap_or("").trim();
        if ["proxy-connection", "proxy-authorization", "connection", "keep-alive"].iter().any(|h| name.eq_ignore_ascii_case(h)) {
            continue;
        }
        has_host |= name.eq_ignore_ascii_case("host");
        out.push_str(line);
        out.push_str("\r\n");
    }
    if !has_host {
        out.push_str(&format!("Host: {authority}\r\n"));
    }
    // Ayni baglantida baska siteye istek gelmesin: her istek kendi baglantisinda.
    out.push_str("Connection: close\r\n\r\n");
    let mut pending = out.into_bytes();
    pending.extend_from_slice(&buf[head_end..]);
    match connect(&host, port, s) {
        Ok(stream) => Some(Upstream { stream, host, pending }),
        Err(e) => {
            let _ = client.write_all(status(502, "Bad Gateway").as_bytes());
            fail(s, host, port, &e);
            None
        }
    }
}

fn status(code: u16, text: &str) -> String {
    format!("HTTP/1.1 {code} {text}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
}

/// Basligi "\r\n\r\n"e kadar okur. Doner: (okunanlar, basligin bittigi konum).
fn read_head(client: &mut TcpStream) -> io::Result<(Vec<u8>, usize)> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 2048];
    loop {
        let n = client.read(&mut chunk)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let from = buf.len().saturating_sub(3);
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf[from..].windows(4).position(|w| w == b"\r\n\r\n") {
            return Ok((buf, from + i + 4));
        }
        if buf.len() > MAX_HEAD {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "başlık çok uzun"));
        }
    }
}

/// "alan:port", "[v6]:port" ya da porttsuz "alan".
fn split_host_port(s: &str, default_port: u16) -> Option<(String, u16)> {
    let (host, port) = if let Some(rest) = s.strip_prefix('[') {
        let (h, after) = rest.split_once(']')?;
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse().ok()?,
            None if after.is_empty() => default_port,
            None => return None,
        };
        (h, port)
    } else {
        match s.rsplit_once(':') {
            Some((h, p)) => (h, p.parse().ok()?),
            None => (s, default_port),
        }
    };
    let host = host.trim_end_matches('.');
    if host.is_empty() || port == 0 {
        return None;
    }
    Some((host.to_ascii_lowercase(), port))
}

// ----------------------------------------------------------------- SOCKS5

fn socks5(c: &mut TcpStream, s: &Shared) -> Option<Upstream> {
    let mut hello = [0u8; 2];
    c.read_exact(&mut hello).ok()?;
    let mut methods = vec![0u8; hello[1] as usize];
    c.read_exact(&mut methods).ok()?;
    if !methods.contains(&0) {
        let _ = c.write_all(&[5, 0xFF]);
        return None;
    }
    c.write_all(&[5, 0]).ok()?;

    let mut req = [0u8; 4];
    c.read_exact(&mut req).ok()?;
    if req[0] != 5 {
        return None;
    }
    let host = match req[3] {
        1 => {
            let mut a = [0u8; 4];
            c.read_exact(&mut a).ok()?;
            Ipv4Addr::from(a).to_string()
        }
        3 => {
            let mut len = [0u8; 1];
            c.read_exact(&mut len).ok()?;
            let mut name = vec![0u8; len[0] as usize];
            c.read_exact(&mut name).ok()?;
            String::from_utf8(name).ok()?.to_ascii_lowercase()
        }
        4 => {
            let mut a = [0u8; 16];
            c.read_exact(&mut a).ok()?;
            Ipv6Addr::from(a).to_string()
        }
        _ => {
            let _ = c.write_all(&socks_reply(8));
            return None;
        }
    };
    let mut port = [0u8; 2];
    c.read_exact(&mut port).ok()?;
    let port = u16::from_be_bytes(port);
    if req[1] == 3 {
        udp_associate(c, s);
        return None;
    }
    if req[1] != 1 {
        // CONNECT ve UDP ASSOCIATE; BIND yok.
        let _ = c.write_all(&socks_reply(7));
        return None;
    }
    if port == 80 {
        let guard = s.guard.read().unwrap().clone();
        if let Some(guard) = guard {
            c.write_all(&socks_reply(0)).ok()?;
            return guarded_page(c, host, s, &guard);
        }
    }
    if s.blocks(&host, port) {
        // 2: kural geregi izin yok.
        let _ = c.write_all(&socks_reply(2));
        return None;
    }
    match connect(&host, port, s) {
        Ok(stream) => {
            c.write_all(&socks_reply(0)).ok()?;
            Some(Upstream { stream, host, pending: Vec::new() })
        }
        Err(e) => {
            let code = match e.kind() {
                io::ErrorKind::ConnectionRefused => 5,
                io::ErrorKind::NotFound | io::ErrorKind::TimedOut => 4,
                _ => 1,
            };
            let _ = c.write_all(&socks_reply(code));
            fail(s, host, port, &e);
            None
        }
    }
}

/// Port 80'e acilan baglanti: once istemcinin ilk mesaji okunur. Tarayicinin sayfa acilisi
/// `guard`a sorulur; geri kalan her sey (uygulama istekleri, HTTP olmayan protokoller) gecer.
fn guarded_page(c: &mut TcpStream, host: String, s: &Shared, guard: &PageGuard) -> Option<Upstream> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 4096];
    loop {
        let n = c.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        let get = buf.starts_with(b"GET ") || b"GET ".starts_with(&buf);
        if !get || buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > MAX_HEAD {
            break;
        }
    }
    // Uygulama adi kendi cozduyse (hedef IP) ad istekten okunur.
    let host = if host.parse::<IpAddr>().is_ok() { message_host(&buf).unwrap_or(host) } else { host };
    let blocked = s.blocks(&host, 80);
    if let Some(path) = page_path(&buf) {
        if let Some(reply) = guard(&PageRequest { host: &host, path, blocked }) {
            let _ = c.write_all(&reply);
            // Kalan istek baytlari okunmadan kapatilirsa yanit yarida kesilebilir (RST).
            let _ = c.shutdown(Shutdown::Write);
            let _ = c.set_read_timeout(Some(Duration::from_secs(2)));
            while matches!(c.read(&mut chunk), Ok(n) if n > 0) {}
            return None;
        }
    }
    if blocked {
        return None;
    }
    match connect(&host, 80, s) {
        Ok(stream) => Some(Upstream { stream, host, pending: buf }),
        Err(e) => {
            fail(s, host, 80, &e);
            None
        }
    }
}

/// Istek bir tarayicinin sayfa acilisiysa yolu. Tarayicilar sifresiz sayfa acarken
/// "Upgrade-Insecure-Requests: 1" yollar; uygulamalar ve sayfa ici istekler (resim, betik) yollamaz.
fn page_path(request: &[u8]) -> Option<&str> {
    let end = request.windows(4).position(|w| w == b"\r\n\r\n")?;
    let mut lines = std::str::from_utf8(&request[..end]).ok()?.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let (method, path) = (first.next()?, first.next()?);
    let page = lines.any(|l| l.split_once(':').is_some_and(|(n, v)| n.trim().eq_ignore_ascii_case("upgrade-insecure-requests") && v.trim() == "1"));
    (method == "GET" && path.starts_with('/') && page).then_some(path)
}

fn socks_reply(code: u8) -> [u8; 10] {
    [5, code, 0, 1, 0, 0, 0, 0, 0, 0]
}

// ------------------------------------------------------------ SOCKS5 UDP

/// SOCKS5 UDP ASSOCIATE (RFC 1928 7): datagramlar parcalanmadan, oldugu gibi hedefe gider.
/// Android'de VPN butun trafigi proxy'ye verir; oyunlar, sesli gorusmeler ve QUIC bu yoldan
/// gecer. Iliski, denetim baglantisi (bu TCP baglantisi) kapanana kadar surer. Bosta hicbir is
/// parcacigi uyanmaz: kapanista engelli `recv` cagrilari kendilerine yollanan bos datagramla
/// uyandirilir.
fn udp_associate(c: &mut TcpStream, s: &Shared) {
    let client_ip = match c.peer_addr() {
        Ok(a) => a.ip(),
        Err(_) => return,
    };
    let relay = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0));
    let out = outbound_udp();
    let (Ok(relay), Ok(out)) = (relay, out) else {
        let _ = c.write_all(&socks_reply(1));
        return;
    };
    let (Ok(relay_addr), Ok(out_port)) = (relay.local_addr(), out.local_addr().map(|a| a.port())) else { return };
    let mut reply = socks_reply(0);
    reply[4..8].copy_from_slice(&[127, 0, 0, 1]);
    reply[8..10].copy_from_slice(&relay_addr.port().to_be_bytes());
    if c.write_all(&reply).is_err() {
        return;
    }
    let _ = c.set_read_timeout(None);

    let relay = Arc::new(relay);
    let out = Arc::new(out);
    let stop = Arc::new(AtomicBool::new(false));
    // Istemcinin (tun2proxy) datagram adresi ilk datagramla ogrenilir.
    let client = Arc::new(RwLock::new(None::<SocketAddr>));

    let down = {
        let (relay, out, stop, client) = (relay.clone(), out.clone(), stop.clone(), client.clone());
        thread::Builder::new().name("proxy-udp-down".into()).stack_size(STACK).spawn(move || {
            let mut buf = vec![0u8; UDP_BUF];
            while let Ok((n, from)) = out.recv_from(&mut buf[UDP_HEAD..]) {
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                let Some(to) = *client.read().unwrap() else { continue };
                let from = unmap(from);
                let head = udp_header(from);
                let start = UDP_HEAD - head.len();
                buf[start..UDP_HEAD].copy_from_slice(&head);
                let _ = relay.send_to(&buf[start..UDP_HEAD + n], to);
            }
        })
    };
    let Ok(down) = down else { return };

    let up = {
        let (relay, out, stop, client) = (relay.clone(), out.clone(), stop.clone(), client.clone());
        let resolver = s.resolver.clone();
        let filter = s.filter.read().unwrap().clone();
        let own = s.addr;
        let out_v6 = out.local_addr().is_ok_and(|a| a.is_ipv6());
        thread::Builder::new().name("proxy-udp-up".into()).stack_size(STACK).spawn(move || {
            let mut buf = vec![0u8; UDP_BUF];
            // Engellenen ad `None`: karar iliski basina bir kez verilir.
            let mut names: std::collections::HashMap<String, Option<IpAddr>> = std::collections::HashMap::new();
            while let Ok((n, from)) = relay.recv_from(&mut buf) {
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                // Yalnizca denetim baglantisinin sahibi; ilk datagramin portuna kilitlenir.
                if from.ip() != client_ip {
                    continue;
                }
                {
                    let mut c = client.write().unwrap();
                    match *c {
                        Some(known) if known != from => continue,
                        Some(_) => {}
                        None => *c = Some(from),
                    }
                }
                let Some((target, data)) = parse_udp(&buf[..n]) else { continue };
                let ip = match target.0 {
                    // Uygulama adi kendi cozmus (orn. ozel DNS): QUIC'te ad sifreli oldugu icin
                    // engellenip engellenmeyecegi bilinemez. El sikismasi dusurulur; uygulama TCP'ye
                    // gecer, orada ad ilk mesajdan okunur.
                    UdpHost::Ip(_) if filter.is_some() && target.1 == 443 && is_quic_handshake(data) => continue,
                    UdpHost::Ip(ip) => ip,
                    UdpHost::Name(name) => match names.get(&name) {
                        Some(Some(ip)) => *ip,
                        Some(None) => continue,
                        None if filter.as_ref().is_some_and(|f| f(&name, target.1)) => {
                            names.insert(name, None);
                            continue;
                        }
                        None => {
                            let Some(ip) = resolver.resolve(&name).ok().and_then(|v| v.iter().copied().find(IpAddr::is_ipv4).or(v.first().copied())) else {
                                continue;
                            };
                            if names.len() >= 64 {
                                names.clear();
                            }
                            names.insert(name, Some(ip));
                            ip
                        }
                    },
                };
                if ip.is_unspecified() || (ip.is_loopback() && target.1 == own.port()) {
                    continue;
                }
                let _ = out.send_to(data, SocketAddr::new(map_v4(ip, out_v6), target.1));
            }
        })
    };
    let Ok(up) = up else {
        stop.store(true, Ordering::SeqCst);
        let _ = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).and_then(|w| w.send_to(&[], (Ipv4Addr::LOCALHOST, out_port)));
        let _ = down.join();
        return;
    };

    // Denetim baglantisi kapanana kadar bekle (istemci bu baglantiya bir sey yazmaz).
    let mut sink = [0u8; 64];
    while matches!(c.read(&mut sink), Ok(n) if n > 0) {}
    stop.store(true, Ordering::SeqCst);
    if let Ok(waker) = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)) {
        let _ = waker.send_to(&[], relay_addr);
        let _ = waker.send_to(&[], (Ipv4Addr::LOCALHOST, out_port));
    }
    let _ = up.join();
    let _ = down.join();
}

/// SOCKS UDP basligi en fazla bu kadar (IPv6 adresli); veri bunun arkasina okunur.
const UDP_HEAD: usize = 4 + 16 + 2;
const UDP_BUF: usize = UDP_HEAD + 65536;

/// Disariya giden datagramlarin soketi: tek soket hem IPv6 hem IPv4 hedeflere yollar (IPv4
/// adresler `::ffff:a.b.c.d` bicimine cevrilir). IPv6 yoksa yalnizca IPv4.
fn outbound_udp() -> io::Result<UdpSocket> {
    let dual = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::DGRAM, Some(socket2::Protocol::UDP)).and_then(|sock| {
        sock.set_only_v6(false)?;
        sock.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)).into())?;
        Ok(UdpSocket::from(sock))
    });
    dual.or_else(|_| UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)))
}

/// IPv6 soketten IPv4 hedefe yollamak icin `::ffff:a.b.c.d`; IPv4 sokette oldugu gibi kalir.
fn map_v4(ip: IpAddr, v6_socket: bool) -> IpAddr {
    match ip {
        IpAddr::V4(v4) if v6_socket => IpAddr::V6(v4.to_ipv6_mapped()),
        other => other,
    }
}

fn unmap(a: SocketAddr) -> SocketAddr {
    match a {
        SocketAddr::V6(v6) => match v6.ip().to_ipv4_mapped() {
            Some(v4) => SocketAddr::new(IpAddr::V4(v4), v6.port()),
            None => a,
        },
        v4 => v4,
    }
}

/// QUIC uzun baslik (RFC 9000 17.2): baglantinin ilk paketleri. Surum 0 (pazarlik) haric.
fn is_quic_handshake(d: &[u8]) -> bool {
    d.len() >= 1200 && d[0] & 0xC0 == 0xC0 && d[1..5] != [0; 4]
}

#[derive(Debug, PartialEq, Eq)]
enum UdpHost {
    Ip(IpAddr),
    Name(String),
}

/// "RSV RSV FRAG ATYP ADDR PORT DATA". Parcali (FRAG != 0) datagramlar desteklenmez.
fn parse_udp(d: &[u8]) -> Option<((UdpHost, u16), &[u8])> {
    if d.len() < 4 || d[0] != 0 || d[1] != 0 || d[2] != 0 {
        return None;
    }
    let (host, rest) = match d[3] {
        1 => (UdpHost::Ip(IpAddr::from(<[u8; 4]>::try_from(d.get(4..8)?).ok()?)), &d[8..]),
        4 => (UdpHost::Ip(IpAddr::from(<[u8; 16]>::try_from(d.get(4..20)?).ok()?)), &d[20..]),
        3 => {
            let len = *d.get(4)? as usize;
            let name = std::str::from_utf8(d.get(5..5 + len)?).ok()?.trim_end_matches('.').to_ascii_lowercase();
            if name.is_empty() {
                return None;
            }
            (UdpHost::Name(name), &d[5 + len..])
        }
        _ => return None,
    };
    let port = u16::from_be_bytes(rest.get(..2)?.try_into().ok()?);
    if port == 0 {
        return None;
    }
    Some(((host, port), &rest[2..]))
}

fn udp_header(from: SocketAddr) -> Vec<u8> {
    let mut h = vec![0, 0, 0];
    match from.ip() {
        IpAddr::V4(v4) => {
            h.push(1);
            h.extend_from_slice(&v4.octets());
        }
        IpAddr::V6(v6) => {
            h.push(4);
            h.extend_from_slice(&v6.octets());
        }
    }
    h.extend_from_slice(&from.port().to_be_bytes());
    h
}

// ---------------------------------------------------------------- hedefe baglanti

fn connect(host: &str, port: u16, s: &Shared) -> io::Result<TcpStream> {
    let mut addrs = match host.parse::<IpAddr>() {
        Ok(ip) => vec![ip],
        Err(_) => s.resolver.resolve(host)?,
    };
    // IPv6'si yarim calisan hatlar cok; once IPv4.
    addrs.sort_by_key(|ip| ip.is_ipv6());
    let mut last = io::Error::new(io::ErrorKind::NotFound, format!("{host}: adres yok"));
    for ip in addrs.into_iter().take(MAX_ADDRS) {
        let addr = SocketAddr::new(ip, port);
        if ip.is_unspecified() || (ip.is_loopback() && port == s.addr.port()) {
            last = io::Error::new(io::ErrorKind::InvalidInput, "proxy kendine bağlanamaz");
            continue;
        }
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                let keepalive = TcpKeepalive::new().with_time(Duration::from_secs(60)).with_interval(Duration::from_secs(15));
                let _ = SockRef::from(&stream).set_tcp_keepalive(&keepalive);
                s.emit(Event::Opened { host: host.to_owned(), port, addr });
                return Ok(stream);
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn fail(s: &Shared, host: String, port: u16, e: &io::Error) {
    s.counters.failed.fetch_add(1, Ordering::Relaxed);
    s.emit(Event::Failed { host, port, error: e.to_string() });
}

// ------------------------------------------------------------------ tasima

fn tunnel(client: TcpStream, up: Upstream, s: &Shared) {
    let _ = client.set_read_timeout(None);
    // Iki yon ayni soketleri paylasir (`&TcpStream` okur/yazar): `try_clone` her baglantiya iki
    // dosya tanitici daha harciyordu; macOS'un 256'lik varsayilan sinirina Roblox gibi cok
    // baglanti acan bir uygulama tek basina dayaniyordu.
    let client = Arc::new(client);
    let upstream = Arc::new(up.stream);
    let started = Instant::now();
    let activity = Arc::new(AtomicU64::new(0));
    let (to_client_done, rx_to_client) = mpsc::channel::<()>();
    let (to_server_done, rx_to_server) = mpsc::channel::<()>();

    let (c, u, act) = (client.clone(), upstream.clone(), activity.clone());
    let back = thread::Builder::new().name("proxy-down".into()).stack_size(STACK).spawn(move || {
        pump(&u, &c, &act, started);
        let _ = c.shutdown(Shutdown::Write);
        drop(to_client_done);
        wait_or_close(&rx_to_server, &act, started, &[&c, &u]);
    });
    let Ok(back) = back else { return };

    if send_first(&client, &upstream, up.pending, &up.host, s).is_ok() {
        pump(&client, &upstream, &activity, started);
    }
    let _ = upstream.shutdown(Shutdown::Write);
    drop(to_server_done);
    wait_or_close(&rx_to_client, &activity, started, &[&client, &upstream]);
    let _ = back.join();
}

/// Diger yonun bitmesini bekler; bir yon kapandiktan sonra baglanti uzun sure sessiz
/// kalirsa iki soketi de kapatir (yarim kapali baglantilar is parcacigi birakmasin).
fn wait_or_close(other_done: &mpsc::Receiver<()>, activity: &AtomicU64, started: Instant, socks: &[&TcpStream]) {
    loop {
        match other_done.recv_timeout(Duration::from_secs(5)) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {
                let idle = (started.elapsed().as_millis() as u64).saturating_sub(activity.load(Ordering::Relaxed));
                if idle >= HALF_CLOSED_IDLE.as_millis() as u64 {
                    for sock in socks {
                        let _ = sock.shutdown(Shutdown::Both);
                    }
                    return;
                }
            }
        }
    }
}

fn pump(mut from: &TcpStream, mut to: &TcpStream, activity: &AtomicU64, started: Instant) {
    let mut buf = vec![0u8; BUF];
    loop {
        match from.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                if to.write_all(&buf[..n]).is_err() {
                    return;
                }
                activity.store(started.elapsed().as_millis() as u64, Ordering::Relaxed);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

/// Istemcinin ilk mesajini toplar, yonteme gore parcalayip gonderir.
fn send_first(mut client: &TcpStream, mut up: &TcpStream, mut first: Vec<u8>, host: &str, s: &Shared) -> io::Result<()> {
    let mut chunk = vec![0u8; BUF];
    if first.is_empty() {
        let n = loop {
            match client.read(&mut chunk) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                other => break other?,
            }
        };
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        first.extend_from_slice(&chunk[..n]);
    }
    // ClientHello birden fazla okumada geldiyse kaydin tamamini kisa sure bekle.
    if let Some(want) = desync::wanted_len(&first) {
        if want > first.len() {
            client.set_read_timeout(Some(FIRST_REST_WAIT))?;
            while first.len() < want {
                match client.read(&mut chunk[..BUF.min(want - first.len())]) {
                    Ok(0) => break,
                    Ok(n) => first.extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            client.set_read_timeout(None)?;
        }
    }

    let scope = s.scope.read().unwrap().clone();
    // Hedef IP olarak geldiyse (uygulama adi kendi cozdu) kapsam ve engel icin ad ilk mesajdan okunur.
    let named;
    let host = match host.parse::<IpAddr>() {
        Ok(_) => {
            named = message_host(&first);
            if named.as_deref().is_some_and(|n| s.blocks(n, up.peer_addr().map_or(0, |a| a.port()))) {
                let _ = up.shutdown(Shutdown::Both);
                let _ = client.shutdown(Shutdown::Both);
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            named.as_deref().unwrap_or(host)
        }
        Err(_) => host,
    };
    if scope.is_some_and(|sc| sc.decide(Some(host)) != engine::scope::Decision::Bypass) {
        return up.write_all(&first);
    }
    let d = s.desync.read().unwrap().clone();
    let plan = desync::plan(&first, &d);
    if plan.is_plain() {
        return up.write_all(&plan.data);
    }
    s.counters.desynced.fetch_add(1, Ordering::Relaxed);
    s.emit(Event::Desynced { host: host.to_owned(), segments: plan.segments.len() });
    let v6 = up.peer_addr()?.is_ipv6();
    let sock = SockRef::from(up);
    let Ok(normal) = (if v6 { sock.unicast_hops_v6() } else { sock.ttl_v4() }) else {
        // TTL okunamiyorsa ters sira yapilamaz; parcalar normal TTL ile gider.
        for seg in &plan.segments {
            up.write_all(&plan.data[seg.range.clone()])?;
        }
        return Ok(());
    };
    for seg in &plan.segments {
        if seg.low_ttl {
            set_ttl(&sock, v6, 1)?;
        }
        let r = up.write_all(&plan.data[seg.range.clone()]);
        if seg.low_ttl {
            set_ttl(&sock, v6, normal)?;
        }
        r?;
    }
    Ok(())
}

/// TLS ClientHello'daki SNI ya da HTTP istegindeki Host adi (kucuk harf, portsuz).
fn message_host(msg: &[u8]) -> Option<String> {
    if msg.first() == Some(&0x16) {
        let name = engine::tls::sni_host(msg)?.trim_end_matches('.').to_ascii_lowercase();
        return (!name.is_empty()).then_some(name);
    }
    split_host_port(engine::tls::http_host(msg)?, 80).map(|(name, _)| name)
}

fn set_ttl(sock: &SockRef<'_>, v6: bool, ttl: u32) -> io::Result<()> {
    if v6 { sock.set_unicast_hops_v6(ttl) } else { sock.set_ttl_v4(ttl) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_sni_is_not_a_hostname() {
        let hello = engine::fakes::build_client_hello("Example.org.tr", 517, true);
        assert_eq!(message_host(&hello[..hello.len() - 3]), None);
        assert_eq!(message_host(&hello).as_deref(), Some("example.org.tr"));
    }

    #[test]
    fn host_port_forms() {
        assert_eq!(split_host_port("Discord.com:443", 1), Some(("discord.com".into(), 443)));
        assert_eq!(split_host_port("example.com", 80), Some(("example.com".into(), 80)));
        assert_eq!(split_host_port("[2606:4700::1111]:443", 1), Some(("2606:4700::1111".into(), 443)));
        assert_eq!(split_host_port("[::1]", 80), Some(("::1".into(), 80)));
        assert_eq!(split_host_port("a.com:x", 80), None);
        assert_eq!(split_host_port(":443", 80), None);
        assert_eq!(split_host_port("a.com:0", 80), None);
    }

    #[test]
    fn quic_handshake_is_recognised() {
        let mut d = vec![0u8; 1200];
        d[0] = 0xC3;
        d[4] = 1;
        assert!(is_quic_handshake(&d));
        assert!(!is_quic_handshake(&d[..600]), "ilk QUIC paketi en az 1200 bayttir");
        d[0] = 0x43;
        assert!(!is_quic_handshake(&d), "kisa baslik: suren baglanti");
        d[0] = 0x80;
        assert!(!is_quic_handshake(&d), "ses/oyun paketi");
    }
}
