//! "En iyi yontemi bul" (Windows): engelli bilinen siteleri once yontemsiz,
//! engel gorunurse secili saglayicinin onerilerinden baslayarak hazir yontemlerle
//! dener. Her denemede gecici bir WinDivert oturumu acilir ve hedefler paralel
//! yoklanir; tum hedefleri acan ilk yontemde durulur.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use engine::{DnsMode, DpiConfig, HostSet, Processor, Redirect, Scope, ScopeMode, presets};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use shared::config::{ActiveDns, AppConfig};
use shared::ipc::MethodTrial;

use crate::dns::{self, doh::DohClient, message};
use crate::engine_loop::{self, EngineMsg};

/// Turkiye'de engelli bilinen siteler (Ekim 2026). clientsettingscdn: Roblox acilirken ayarlarini
/// buradan indirir; www.roblox.com'u acan bir yontem bunu acmayabilir (farkli sunucular).
pub const TARGETS: &[&str] = &[
    "https://discord.com/",
    "https://gateway.discord.gg/",
    "https://www.roblox.com/",
    "https://clientsettingscdn.roblox.com/",
    "https://www.wattpad.com/",
];
/// Engelsiz site: buna da ulasilamiyorsa internet yok demektir.
pub const CONTROL: &str = "https://example.com/";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
const DEADLINE: Duration = Duration::from_secs(6);
const ENGINE_SETTLE: Duration = Duration::from_millis(50);

#[derive(Debug, PartialEq, Eq)]
pub struct Outcome {
    /// Yontemsiz denemede acilan engelli site sayisi.
    pub baseline: u32,
    /// Engelsiz siteye ulasildi mi?
    pub online: bool,
    pub trials: Vec<MethodTrial>,
}

impl Outcome {
    pub fn blocked(&self) -> bool {
        self.baseline < TARGETS.len() as u32
    }

    /// Engelli siteleri en cok acan ilk yontem (hicbiri acmadiysa yok).
    pub fn best(&self) -> Option<&MethodTrial> {
        let max = self.trials.iter().map(|t| t.opened).max().filter(|&m| m > 0)?;
        self.trials.iter().find(|t| t.opened == max)
    }
}

/// Denenecek yontemler: once secili saglayicinin onerileri, ardindan geri kalan hazir yontemler.
pub fn candidates(isp_id: &str) -> Vec<&'static presets::Method> {
    let isp = presets::isp(isp_id);
    let mut list: Vec<&'static presets::Method> = Vec::with_capacity(presets::ALL.len());
    for id in isp.methods {
        if let Some(m) = presets::method(id) {
            if !list.iter().any(|x| x.id == m.id) {
                list.push(m);
            }
        }
    }
    for m in presets::ALL {
        if !list.iter().any(|x| x.id == m.id) {
            list.push(m);
        }
    }
    list
}

/// Arama mantigi (testler WinDivert ve ag olmadan kendi deneme islevini verir).
/// `try_method(None)` -> yontemsiz (acilan hedef sayisi, kontrol sitesi acildi mi).
/// `try_method(Some(m))` -> `m` yontemiyle acilan hedef sayisi.
pub fn run_with<F>(isp_id: &str, en: bool, mut try_method: F) -> Result<Outcome, String>
where
    F: FnMut(Option<&'static presets::Method>) -> Result<(u32, bool), String>,
{
    let total = TARGETS.len() as u32;
    let (baseline, online) = try_method(None)?;
    // Internet yoksa ya da engelli sitelerin tamami yontemsiz aciliyorsa deneme yapma.
    if (!online && baseline == 0) || baseline >= total {
        return Ok(Outcome { baseline, online, trials: Vec::new() });
    }

    let mut trials = Vec::new();
    for m in candidates(isp_id) {
        let (opened, _) = try_method(Some(m))?;
        trials.push(MethodTrial { id: m.id.into(), name: m.label(en).into(), opened, total });
        if opened >= total {
            break;
        }
    }
    Ok(Outcome { baseline, online, trials })
}

/// Canli arama: her aday icin gecici WinDivert oturumu acar, hedefleri paralel dener.
pub fn run(exe_dir: &Path, cfg: &AppConfig, en: bool) -> Result<Outcome, String> {
    let active_dns = cfg.active_dns();
    let resolver = Arc::new(ProbeDns::new(&active_dns));
    let dns_mode = match &active_dns {
        ActiveDns::Redirect { v4, v6, .. } => {
            DnsMode::Redirect(Redirect { v4: v4.map(|(a, p)| (a.octets(), p)), v6: v6.map(|(a, p)| (a.octets(), p)) })
        }
        ActiveDns::Encrypted { .. } | ActiveDns::Off => DnsMode::Off,
    };

    run_with(&cfg.isp, en, |method| match method {
        None => {
            let guard = if matches!(dns_mode, DnsMode::Redirect(_)) {
                let proc = Processor::new(no_bypass_config(), dns_mode, Scope::default());
                let (tx, _rx) = mpsc::channel::<EngineMsg>();
                let eng = engine_loop::start(exe_dir, proc, None, tx)?;
                dns::flush::flush_system_cache();
                std::thread::sleep(ENGINE_SETTLE);
                Some(eng)
            } else {
                None
            };
            let result = probe_batch(&resolver, true);
            if let Some(eng) = guard {
                eng.stop();
            }
            Ok(result)
        }
        Some(m) => {
            let proc = Processor::new(m.config(), dns_mode, probe_scope(&active_dns));
            let (tx, _rx) = mpsc::channel::<EngineMsg>();
            let eng = engine_loop::start(exe_dir, proc, None, tx)?;
            if matches!(dns_mode, DnsMode::Redirect(_)) {
                dns::flush::flush_system_cache();
            }
            std::thread::sleep(ENGINE_SETTLE);
            let (opened, _) = probe_batch(&resolver, false);
            eng.stop();
            Ok((opened, false))
        }
    })
}

fn no_bypass_config() -> DpiConfig {
    DpiConfig {
        fake_packet: false,
        split_tls: false,
        block_quic: false,
        fragment_http: false,
        voice_fake: false,
        ..DpiConfig::default()
    }
}

fn probe_scope(dns: &ActiveDns) -> Scope {
    let mut targets = HostSet::default();
    for url in TARGETS {
        if let Some(h) = host_of(url) {
            targets.insert(h);
        }
    }
    // Sifreli DNS sunucusu da engelliyse aday yontem ona da uygulanmali.
    if let ActiveDns::Encrypted { url, .. } = dns {
        if let Some(h) = shared::dns::url_host(url) {
            targets.insert(h);
        }
        if let Some(backup) = dns::backup_client(url) {
            targets.insert(backup.host());
        }
    }
    Scope { mode: ScopeMode::Smart, targets, learned: HostSet::default(), excluded: HostSet::default(), learning: false }
}

fn host_of(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("https://")?;
    let authority = rest.split('/').next()?;
    let host = authority.split(':').next()?;
    (!host.is_empty()).then_some(host)
}

/// Hedefleri (ve istenirse kontrol sitesini) paralel yoklar.
fn probe_batch(resolver: &Arc<ProbeDns>, include_control: bool) -> (u32, bool) {
    let urls: Vec<&'static str> = TARGETS.iter().copied().chain(include_control.then_some(CONTROL)).collect();
    let handles: Vec<_> = urls
        .into_iter()
        .map(|u| {
            let resolver = resolver.clone();
            std::thread::Builder::new()
                .name("yontem-dene".into())
                .stack_size(256 * 1024)
                .spawn(move || (u, probe_url(&resolver, u, u == CONTROL)))
        })
        .collect();
    let mut opened = 0;
    let mut online = false;
    for h in handles.into_iter().flatten() {
        if let Ok((u, ok)) = h.join() {
            if u == CONTROL {
                online = ok;
            } else if ok {
                opened += 1;
            }
        }
    }
    (opened, online)
}

fn probe_url(resolver: &ProbeDns, url: &str, allow_system_fallback: bool) -> bool {
    let Some(host) = host_of(url) else { return false };
    let addrs = resolver.resolve(host, allow_system_fallback);
    if addrs.is_empty() {
        return false;
    }
    probe_https(host, &addrs)
}

struct ProbeDns {
    doh: Vec<DohClient>,
    encrypted: bool,
    cache: Mutex<HashMap<String, Vec<IpAddr>>>,
}

impl ProbeDns {
    fn new(dns: &ActiveDns) -> Self {
        let mut doh = Vec::new();
        let encrypted = matches!(dns, ActiveDns::Encrypted { .. });
        if let ActiveDns::Encrypted { url, bootstrap, .. } = dns {
            if let Ok(primary) = DohClient::new(url, bootstrap) {
                doh.push(primary);
            }
            if let Some(backup) = dns::backup_client(url) {
                doh.push(backup);
            }
        }
        Self { doh, encrypted, cache: Mutex::new(HashMap::new()) }
    }

    fn resolve(&self, host: &str, allow_system_fallback: bool) -> Vec<IpAddr> {
        if let Some(ips) = self.cache.lock().unwrap().get(host).cloned() {
            return ips;
        }
        if self.encrypted {
            for client in &self.doh {
                let ips = resolve_doh(client, host);
                if !ips.is_empty() {
                    self.cache.lock().unwrap().insert(host.to_owned(), ips.clone());
                    return ips;
                }
                // Baglanti engellendiyse bir sonraki aday yontemle temiz baslasin.
                client.reset();
            }
            if !allow_system_fallback {
                return Vec::new();
            }
        }
        let ips: Vec<IpAddr> = (host, 443)
            .to_socket_addrs()
            .map(|iter| iter.map(|sa| sa.ip()).collect())
            .unwrap_or_default();
        if !ips.is_empty() && !self.encrypted {
            self.cache.lock().unwrap().insert(host.to_owned(), ips.clone());
        }
        ips
    }
}

fn resolve_doh(client: &DohClient, host: &str) -> Vec<IpAddr> {
    let mut out = Vec::new();
    // Once A (IPv4), bos donerse AAAA (IPv6).
    for qtype in [1u16, 28u16] {
        let q = message::build_query(host, qtype);
        if let Ok(resp) = client.resolve(&q) {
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

fn tls_config() -> Arc<ClientConfig> {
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

/// TLS el sikismasi ve ilk HTTP durum satirini dogrular; gercek sunucu yanit verdiyse true.
fn probe_https(host: &str, addrs: &[IpAddr]) -> bool {
    let deadline = Instant::now() + DEADLINE;
    let Ok(name) = ServerName::try_from(host.to_owned()) else { return false };
    for &ip in addrs.iter().take(2) {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else { return false };
        if left.is_zero() {
            return false;
        }
        let Ok(tcp) = TcpStream::connect_timeout(&SocketAddr::new(ip, 443), CONNECT_TIMEOUT.min(left)) else {
            continue;
        };
        let Some(left) = deadline.checked_duration_since(Instant::now()) else { return false };
        let _ = tcp.set_read_timeout(Some(left));
        let _ = tcp.set_write_timeout(Some(left));
        let Ok(conn) = ClientConnection::new(tls_config(), name.clone()) else { return false };
        let mut tls = StreamOwned::new(conn, tcp);
        let req = format!(
            "GET / HTTP/1.1\r\nHost: {host}\r\nUser-Agent: DPI-UI/{}\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n",
            shared::VERSION
        );
        if tls.write_all(req.as_bytes()).is_err() {
            continue;
        }
        let mut head = [0u8; 16];
        let mut filled = 0;
        while filled < 5 {
            match tls.read(&mut head[filled..]) {
                Ok(0) | Err(_) => break,
                Ok(n) => filled += n,
            }
        }
        if head[..filled].starts_with(b"HTTP/") {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidates_prioritize_selected_isp_then_remaining_methods() {
        let vf: Vec<&str> = candidates("vodafone").into_iter().map(|m| m.id).collect();
        assert_eq!(&vf[..3], &["fakesplit5", "disorder", "default"]);
        assert_eq!(vf.len(), presets::ALL.len());

        let general: Vec<&str> = candidates("general").into_iter().map(|m| m.id).collect();
        assert_eq!(general.len(), presets::ALL.len());
        assert!(general[..7].contains(&"fakesplit5"));
    }

    #[test]
    fn stops_early_when_all_targets_open() {
        let mut tried = Vec::new();
        let out = run_with("general", false, |m| {
            match m {
                None => Ok((0, true)),
                Some(method) => {
                    tried.push(method.id);
                    let opened = if method.id == "fakesplit5" { TARGETS.len() as u32 } else { 0 };
                    Ok((opened, false))
                }
            }
        })
        .unwrap();
        assert!(out.blocked());
        assert_eq!(out.best().unwrap().id, "fakesplit5");
        assert_eq!(tried, vec!["default", "fixedttl", "disorder", "fakesplit5"]);
    }

    #[test]
    fn skips_trials_when_unblocked_or_offline() {
        let mut count = 0;
        let open = run_with("general", false, |m| {
            if m.is_some() {
                count += 1;
            }
            Ok((TARGETS.len() as u32, true))
        })
        .unwrap();
        assert!(!open.blocked());
        assert_eq!(count, 0);

        let offline = run_with("general", false, |m| {
            if m.is_some() {
                count += 1;
            }
            Ok((0, false))
        })
        .unwrap();
        assert!(!offline.online);
        assert_eq!(count, 0);
    }

    #[test]
    fn picks_highest_partial_score_in_candidate_order() {
        let out = run_with("vodafone", true, |m| match m {
            None => Ok((1, true)),
            Some(method) => {
                let opened = match method.id {
                    "fakesplit5" => 2,
                    "disorder" => 3,
                    "default" => 3,
                    _ => 1,
                };
                Ok((opened, false))
            }
        })
        .unwrap();
        assert!(out.blocked());
        assert_eq!(out.trials.len(), presets::ALL.len());
        let best = out.best().unwrap();
        assert_eq!(best.id, "disorder");
        assert_eq!(best.name, "Reverse order");
        assert_eq!(best.opened, 3);
    }

    #[test]
    fn probe_scope_includes_targets_and_doh_hosts_without_learning() {
        let dns = AppConfig::default().active_dns();
        let scope = probe_scope(&dns);
        assert_eq!(scope.mode, ScopeMode::Smart);
        assert!(!scope.learning);
        assert!(scope.targets.matches("discord.com"));
        assert!(scope.targets.matches("gateway.discord.gg"));
        assert!(scope.targets.matches("www.roblox.com"));
        assert!(scope.targets.matches("clientsettingscdn.roblox.com"));
        assert!(scope.targets.matches("www.wattpad.com"));
        assert!(scope.targets.matches("cloudflare-dns.com"));
        assert!(scope.targets.matches("dns.google"));
        assert!(!scope.targets.matches("example.com"));
    }
}
