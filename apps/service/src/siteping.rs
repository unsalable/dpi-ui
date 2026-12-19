//! Detayli hiz testi: secili DNS ile populer sitelere erisim suresini olcer.
//! Motor aciksa servis surecinin trafigi de motor kapsamindan gecer.

use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use dnsclient::doh::DohClient;
use dnsclient::ping;
use shared::config::{ActiveDns, AppConfig};
use shared::ipc::SitePingEntry;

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

/// Tum siteleri paralel olcer; iptalde biten sonuclarla doner.
pub fn run(cfg: &AppConfig, cancel: &Arc<AtomicBool>) -> (Vec<SitePingEntry>, bool) {
    if cancel.load(Ordering::Relaxed) {
        return (Vec::new(), true);
    }
    let resolve = resolver(cfg, cancel.clone());
    let (tx, rx) = std::sync::mpsc::channel();
    let mut pending = 0usize;
    for site in shared::sites::PING_SITES {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let tx = tx.clone();
        let resolve = resolve.clone();
        let cancel = cancel.clone();
        pending += 1;
        let spawned = std::thread::Builder::new()
            .name("detayli-hiz".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                let out = ping::probe_site(site.host, site.path, &|h| resolve(h), &cancel);
                drop(resolve);
                drop(cancel);
                let _ = tx.send(SitePingEntry {
                    id: site.id.into(),
                    name: site.name.into(),
                    host: site.host.into(),
                    ok: out.ok,
                    dns_ms: out.dns_ms,
                    total_ms: out.total_ms,
                    http_status: out.http_status,
                    error: out.error,
                });
            });
        if spawned.is_err() {
            pending -= 1;
        }
    }
    drop(tx);
    let mut results = Vec::new();
    while results.len() < pending {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        match rx.recv_timeout(std::time::Duration::from_millis(50)) {
            Ok(r) => results.push(r),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    // Sonuclar liste sirasiyla donsun (hiza gore UI siralar).
    results.sort_by_key(|r| {
        shared::sites::PING_SITES.iter().position(|s| s.id == r.id).unwrap_or(usize::MAX)
    });
    (results, cancel.load(Ordering::Relaxed))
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
