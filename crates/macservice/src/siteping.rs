//! Detayli hiz testi (Mac/Android). Motor bagliyken istekler yerel proxy'den gecer;
//! uygulamanin dogrudan TCP baglantilari PAC/VPN disinda kalir.

use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use dnsclient::doh::DohClient;
use dnsclient::ping::{self, PingOutcome};
use shared::config::{ActiveDns, AppConfig};
use shared::ipc::SitePingEntry;

use crate::http::{self, Options};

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
            (ips, Some(t.elapsed().as_millis() as u32))
        }),
    }
}

fn probe_via_proxy(host: &str, path: &str, resolve: &dyn Fn(&str) -> (Vec<IpAddr>, Option<u32>), proxy: SocketAddr, cancel: &AtomicBool) -> PingOutcome {
    let mut out = PingOutcome::default();
    if cancel.load(Ordering::Relaxed) {
        out.error = Some("iptal".into());
        return out;
    }
    if dnsclient::message::is_local_name(host) {
        out.error = Some("DNS".into());
        return out;
    }
    let (addrs, dns_ms) = resolve(host);
    out.dns_ms = dns_ms;
    if addrs.is_empty() || !addrs.iter().all(|ip| ping::is_public_ip(*ip)) {
        out.error = Some("DNS".into());
        return out;
    }
    let url = format!("https://{host}{path}");
    let start = Instant::now();
    match http::get(&url, &Options { proxy: Some(proxy), deadline: std::time::Duration::from_secs(7), head_only: true, ..Default::default() }, &mut std::io::sink()) {
        Ok(head) => {
            out.ok = true;
            out.http_status = Some(head.status);
            // Proxy CONNECT icinde adi yeniden cozer; DNS suresini ikinci kez ekleme.
            out.total_ms = Some(start.elapsed().as_millis() as u32);
        }
        Err(e) => {
            out.error = Some(if e.contains("proxy") { "TCP".into() } else { "TLS".into() });
        }
    }
    out
}

fn probe_site_maybe_proxy(
    host: &str,
    path: &str,
    resolve: &dyn Fn(&str) -> (Vec<IpAddr>, Option<u32>),
    proxy: Option<SocketAddr>,
    cancel: &AtomicBool,
) -> PingOutcome {
    let once = |cancel: &AtomicBool| match proxy {
        Some(addr) => probe_via_proxy(host, path, resolve, addr, cancel),
        None => ping::probe_once(host, path, resolve, cancel),
    };
    let first = once(cancel);
    if !first.ok || cancel.load(Ordering::Relaxed) {
        return first;
    }
    let second = once(cancel);
    if !second.ok {
        return first;
    }
    match (first.total_ms, second.total_ms) {
        (Some(a), Some(b)) if b < a => second,
        _ => first,
    }
}

pub fn run(cfg: &AppConfig, cancel: &Arc<AtomicBool>, proxy: Option<SocketAddr>) -> (Vec<SitePingEntry>, bool) {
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
                    let next = queue.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
                    let Some((idx, site)) = next else { break };
                    let out = probe_site_maybe_proxy(&site.host, &site.path, &|h| resolve(h), proxy, &cancel);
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
    if handles.is_empty() {
        return (Vec::new(), cancel.load(Ordering::Relaxed));
    }
    let mut results = Vec::with_capacity(total);
    while results.len() < total {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        match rx.recv_timeout(std::time::Duration::from_millis(50)) {
            Ok(r) => results.push(r),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    // "Durdur" suren baglantiyi beklemez; is parcaciklari kendi bayraklariyla biter.
    if !cancel.load(Ordering::Relaxed) {
        for handle in handles {
            let _ = handle.join();
        }
    }
    results.sort_by_key(|(idx, _)| *idx);
    (results.into_iter().map(|(_, entry)| entry).collect(), cancel.load(Ordering::Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_run_returns_promptly() {
        let cancel = Arc::new(AtomicBool::new(true));
        let (results, cancelled) = run(&AppConfig::default(), &cancel, None);
        assert!(cancelled);
        assert!(results.is_empty());
    }
}
