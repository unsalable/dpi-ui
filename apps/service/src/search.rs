//! "En iyi yontemi bul" (Windows): once yontemsiz, ardindan saglayicinin
//! onerilerinden baslayarak hazir yontemlerle dener. Her yontem icin gecici
//! bir WinDivert oturumu acilir; tum siteleri acan ilk yontemde durulur.

use std::collections::HashMap;
use std::net::{IpAddr, ToSocketAddrs};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::Duration;

use dnsclient::{doh::DohClient, ping};
use engine::{DnsMode, DpiConfig, HostSet, Processor, Redirect, Scope, ScopeMode, presets};
use shared::config::{ActiveDns, AppConfig};
use shared::ipc::MethodTrial;

use crate::dns;
use crate::engine_loop::{self, EngineMsg};

/// Yalnizca ana sayfalar puanlanir; CDN veya ag gecidi hata sayfalari sayilmaz.
pub const TARGETS: &[&str] = &["discord.com", "www.roblox.com", "www.wattpad.com"];
const CONTROL: &str = "example.com";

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
    /// Esitlikte aday sirasi kazanir; `ms` yalnizca bilgi amaclidir (olcum gurultusu sirayi bozmasin).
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

/// `try_method`: `None` yontemsiz, `Some(m)` aday icin `(acilan, kontrol_ok, medyan_ms)`.
#[cfg(test)]
fn run_with<F>(isp_id: &str, en: bool, try_method: F) -> Result<Outcome, String>
where
    F: FnMut(Option<&'static presets::Method>) -> Result<(u32, bool, Option<u32>), String>,
{
    run_with_cancel(isp_id, en, &AtomicBool::new(false), try_method)
}

pub fn run_with_cancel<F>(isp_id: &str, en: bool, cancel: &AtomicBool, mut try_method: F) -> Result<Outcome, String>
where
    F: FnMut(Option<&'static presets::Method>) -> Result<(u32, bool, Option<u32>), String>,
{
    let total = TARGETS.len() as u32;
    let check_cancel = || {
        if cancel.load(Ordering::Relaxed) {
            Err(shared::t!("Yöntem araması durduruldu.", "Method search stopped."))
        } else {
            Ok(())
        }
    };
    check_cancel()?;
    let (baseline, online, _) = try_method(None)?;
    check_cancel()?;
    // Yontemsiz sonuc karsilastirma icindir; 3/3 olsa da adaylari dene.
    if !online && baseline == 0 {
        return Ok(Outcome { baseline, online, trials: Vec::new() });
    }

    let mut trials = Vec::new();
    for m in candidates(isp_id) {
        let (opened, _, ms) = try_method(Some(m))?;
        check_cancel()?;
        trials.push(MethodTrial { id: m.id.into(), name: m.label(en).into(), opened, total, ms });
        if opened >= total {
            break;
        }
    }
    Ok(Outcome { baseline, online, trials })
}

/// Canli arama: her aday icin gecici WinDivert oturumu acar, hedefleri paralel dener.
pub fn run(exe_dir: &Path, cfg: &AppConfig, en: bool, cancel: &AtomicBool) -> Result<Outcome, String> {
    let active_dns = cfg.active_dns();
    let resolver = ProbeDns::new(&active_dns);
    let dns_mode = match &active_dns {
        ActiveDns::Redirect { v4, v6, .. } => {
            DnsMode::Redirect(Redirect { v4: v4.map(|(a, p)| (a.octets(), p)), v6: v6.map(|(a, p)| (a.octets(), p)) })
        }
        ActiveDns::Encrypted { .. } | ActiveDns::Off => DnsMode::Off,
    };

    run_with_cancel(&cfg.isp, en, cancel, |method| match method {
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
            let result = probe_batch(&resolver, true, cancel);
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
            let (opened, _, ms) = probe_batch(&resolver, false, cancel);
            eng.stop();
            Ok((opened, false, ms))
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
    let mut targets = HostSet::new(TARGETS.iter().copied());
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

fn accessible(status: Option<u16>) -> bool {
    matches!(status, Some(200..=299 | 301 | 302 | 303 | 307 | 308))
}

/// Onceki adaydan kalan trafik sizmamasi icin tum is parcaciklari beklenir.
fn probe_batch(resolver: &ProbeDns, include_control: bool, cancel: &AtomicBool) -> (u32, bool, Option<u32>) {
    std::thread::scope(|scope| {
        let handles: Vec<_> = TARGETS.iter().copied().chain(include_control.then_some(CONTROL))
            .map(|host| {
                std::thread::Builder::new()
                    .name("yontem-dene".into())
                    .stack_size(256 * 1024)
                    .spawn_scoped(scope, move || {
                        let resolve = |h: &str| (resolver.resolve(h, host == CONTROL, cancel), None);
                        let result = ping::probe_once(host, "/", &resolve, cancel);
                        (host, result)
                    })
            })
            .collect();
        let mut online = false;
        let mut times = Vec::new();
        for handle in handles.into_iter().flatten() {
            if let Ok((host, result)) = handle.join() {
                if host == CONTROL {
                    online = result.ok;
                } else if accessible(result.http_status) {
                    times.extend(result.total_ms);
                }
            }
        }
        times.sort_unstable();
        let median = times.get(times.len() / 2).copied();
        (times.len() as u32, online, median)
    })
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

    fn resolve(&self, host: &str, allow_system_fallback: bool, cancel: &AtomicBool) -> Vec<IpAddr> {
        if let Some(ips) = self.cache.lock().unwrap().get(host).cloned() {
            return ips;
        }
        if self.encrypted {
            for client in &self.doh {
                let ips = ping::resolve_doh(client, host, cancel);
                if !ips.is_empty() {
                    self.cache.lock().unwrap().insert(host.to_owned(), ips.clone());
                    return ips;
                }
                // Baglanti engellendiyse bir sonraki aday yontemle temiz baslasin.
                client.reset();
            }
            if !allow_system_fallback || cancel.load(Ordering::Relaxed) {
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
                None => Ok((0, true, None)),
                Some(method) => {
                    tried.push(method.id);
                    let opened = if method.id == "fakesplit5" { TARGETS.len() as u32 } else { 0 };
                    Ok((opened, false, Some(100)))
                }
            }
        })
        .unwrap();
        assert!(out.blocked());
        assert_eq!(out.best().unwrap().id, "fakesplit5");
        assert_eq!(tried, vec!["default", "fixedttl", "disorder", "fakesplit5"]);
    }

    #[test]
    fn open_baseline_still_requires_a_real_winning_trial() {
        let out = run_with("general", false, |m| match m {
            None => Ok((3, true, None)),
            Some(method) if method.id == "default" => Ok((2, false, Some(50))),
            Some(_) => Ok((3, false, Some(100))),
        })
        .unwrap();
        assert!(!out.blocked());
        assert_eq!(out.trials.len(), 2);
        assert_eq!(out.best().unwrap().id, "fixedttl");
    }

    #[test]
    fn skips_trials_when_offline() {
        let out = run_with("general", false, |m| {
            assert!(m.is_none());
            Ok((0, false, None))
        })
        .unwrap();
        assert!(!out.online);
        assert!(out.trials.is_empty());
    }

    #[test]
    fn one_point_per_site_and_no_http_error_pages() {
        assert_eq!(TARGETS, &["discord.com", "www.roblox.com", "www.wattpad.com"]);
        assert!(accessible(Some(200)));
        assert!(accessible(Some(302)));
        for code in [None, Some(101), Some(403), Some(404), Some(429), Some(451), Some(503)] {
            assert!(!accessible(code));
        }
    }

    #[test]
    fn cancellation_during_winning_trial_discards_result() {
        let cancel = AtomicBool::new(false);
        let result = run_with_cancel("general", false, &cancel, |m| {
            if m.is_some() {
                cancel.store(true, Ordering::SeqCst);
            }
            Ok((3, true, None))
        });
        assert!(result.is_err());
    }

    #[test]
    fn picks_highest_partial_score_in_candidate_order() {
        let out = run_with("vodafone", true, |m| match m {
            None => Ok((1, true, None)),
            Some(method) => {
                let opened = match method.id {
                    "disorder" | "default" => 2,
                    _ => 1,
                };
                Ok((opened, false, Some(100)))
            }
        })
        .unwrap();
        assert!(out.blocked());
        assert_eq!(out.trials.len(), presets::ALL.len());
        let best = out.best().unwrap();
        assert_eq!(best.id, "disorder");
        assert_eq!(best.name, "Reverse order");
        assert_eq!(best.opened, 2);
        assert_eq!(best.ms, Some(100), "sure bilgi amacli tasinir");
    }

    #[test]
    fn probe_scope_includes_targets_and_doh_hosts_without_learning() {
        let dns = AppConfig::default().active_dns();
        let scope = probe_scope(&dns);
        assert_eq!(scope.mode, ScopeMode::Smart);
        assert!(!scope.learning);
        assert!(scope.targets.matches("discord.com"));
        assert!(scope.targets.matches("www.roblox.com"));
        assert!(scope.targets.matches("www.wattpad.com"));
        assert!(scope.targets.matches("cloudflare-dns.com"));
        assert!(scope.targets.matches("dns.google"));
        assert!(!scope.targets.matches("example.com"));
    }
}
