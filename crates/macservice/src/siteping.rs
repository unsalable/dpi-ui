//! Detayli hiz testi (Mac/Android). Motor bagliyken istekler yerel proxy'den gecer;
//! uygulamanin dogrudan TCP baglantilari PAC/VPN disinda kalir.

use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use dnsclient::doh::DohClient;
use dnsclient::ping::{self, PingOutcome};
use shared::config::{ActiveDns, AppConfig};
use shared::ipc::SitePingEntry;

use crate::http::{self, Options};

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
    let (addrs, dns_ms) = resolve(host);
    out.dns_ms = dns_ms;
    if addrs.is_empty() {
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
    let resolve = resolver(cfg, cancel.clone());
    let (tx, rx) = std::sync::mpsc::channel();
    let mut pending = 0usize;
    for site in shared::sites::PING_SITES {
        let tx = tx.clone();
        let resolve = resolve.clone();
        let cancel = cancel.clone();
        pending += 1;
        let spawned = std::thread::Builder::new()
            .name("detayli-hiz".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                let out = probe_site_maybe_proxy(site.host, site.path, &|h| resolve(h), proxy, &cancel);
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
    results.sort_by_key(|r| shared::sites::PING_SITES.iter().position(|s| s.id == r.id).unwrap_or(usize::MAX));
    (results, cancel.load(Ordering::Relaxed))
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
