//! Detayli hiz testi: populer sitelere, etkin hazir kategorilerdeki sitelere ve ozel hedeflere erisim suresini olcer.
//! Motor aciksa servis surecinin trafigi de motor kapsamindan gecer.

use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use dnsclient::doh::DohClient;
use dnsclient::ping;
use shared::config::{ActiveDns, AppConfig};
use shared::ipc::SitePingEntry;

const MAX_WORKERS: usize = 10;

type Resolver = Arc<dyn Fn(&str) -> (Vec<IpAddr>, Option<u32>) + Send + Sync>;

fn resolver(cfg: &AppConfig, cancel: Arc<AtomicBool>) -> Resolver {
    match cfg.active_dns() {
        ActiveDns::Encrypted { url, bootstrap, .. } => {
            let client = DohClient::new(&url, &bootstrap).ok();
            Arc::new(move |host: &str| {
                let t = Instant::now();
                let ips = client.as_ref().map(|c| ping::resolve_doh(c, host, &cancel)).unwrap_or_default();
                (ips, Some(t.elapsed().as_millis() as u32))
            })
        }
        ActiveDns::Redirect { v4, v6, .. } => {
            let servers: Vec<SocketAddr> =
                v4.map(|(a, p)| SocketAddr::from((a, p))).into_iter().chain(v6.map(|(a, p)| SocketAddr::from((a, p)))).collect();
            Arc::new(move |host: &str| {
                let t = Instant::now();
                let ips = ping::resolve_udp(&servers, host, &cancel);
                (ips, Some(t.elapsed().as_millis() as u32))
            })
        }
        ActiveDns::Off => Arc::new(move |host: &str| {
            let t = Instant::now();
            let ips: Vec<IpAddr> = (host, 443)
                .to_socket_addrs()
                .map(|it| it.map(|sa| sa.ip()).collect())
                .unwrap_or_default();
            let ms = t.elapsed().as_millis() as u32;
            (ips, Some(ms))
        }),
    }
}

/// Tum siteleri sinirli is parcacigi havuzuyla paralel olcer; iptalde biten sonuclarla doner.
pub fn run(cfg: &AppConfig, cancel: &Arc<AtomicBool>) -> (Vec<SitePingEntry>, bool) {
    if cancel.load(Ordering::Relaxed) {
        return (Vec::new(), true);
    }
    let targets = shared::sites::ping_targets(cfg);
    let total = targets.len();
    if total == 0 {
        return (Vec::new(), false);
    }
    let resolve = resolver(cfg, cancel.clone());
    let queue = Arc::new(Mutex::new(targets.into_iter().enumerate().collect::<VecDeque<_>>()));
    let (tx, rx) = std::sync::mpsc::channel();
    let workers = total.min(MAX_WORKERS);
    let mut handles = Vec::with_capacity(workers);
    for _ in 0..workers {
        let tx = tx.clone();
        let queue = queue.clone();
        let resolve = resolve.clone();
        let cancel = cancel.clone();
        let spawned = std::thread::Builder::new()
            .name("detayli-hiz".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                loop {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let next = queue.lock().ok().and_then(|mut q| q.pop_front());
                    let Some((idx, site)) = next else { break };
                    let out = ping::probe_site(&site.host, &site.path, &|h| resolve(h), &cancel);
                    let _ = tx.send((
                        idx,
                        SitePingEntry {
                            id: site.id,
                            name: site.name,
                            host: site.host,
                            ok: out.ok,
                            dns_ms: out.dns_ms,
                            total_ms: out.total_ms,
                            http_status: out.http_status,
                            error: out.error,
                        },
                    ));
                }
            });
        if let Ok(handle) = spawned {
            handles.push(handle);
        }
    }
    drop(tx);
    let mut results = Vec::with_capacity(total);
    // "Durdur" suren baglantiyi beklemez. Is parcaciklari `cancel`i tuttugu icin onlar bitene
    // kadar yeni test baslamaz (`TestSlot`).
    while !cancel.load(Ordering::Relaxed) {
        match rx.recv_timeout(std::time::Duration::from_millis(50)) {
            Ok(r) => results.push(r),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    if !cancel.load(Ordering::Relaxed) {
        for handle in handles {
            let _ = handle.join();
        }
    }
    // Sonuclar hedef sirasiyla donsun (hiza gore UI siralar).
    results.sort_by_key(|(idx, _)| *idx);
    (results.into_iter().map(|(_, entry)| entry).collect(), cancel.load(Ordering::Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_run_returns_promptly() {
        let cancel = Arc::new(AtomicBool::new(true));
        let (results, cancelled) = run(&AppConfig::default(), &cancel);
        assert!(cancelled);
        assert!(results.is_empty());
    }
}
