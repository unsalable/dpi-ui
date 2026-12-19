//! "En hizli DNS'i bul": her saglayiciya sifreli sorgular gonderip basari ve
//! gecikmeyi olcer. Yonetici gerektirmez (motorla ilgisi yok, dogrudan DoH).
//! Bootstrap IP'lerine dogrudan TLS acilir (DoH :443, DoT :853; DNS ile isim cozulmez).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use serde::Serialize;

use super::doh::DohClient;
use super::message;

pub const NAMES: &[&str] = &["discord.com", "google.com", "youtube.com", "wikipedia.org", "github.com"];

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BenchResult {
    pub id: String,
    pub name: String,
    pub ok: u32,
    pub total: u32,
    /// Basarili sorgularin medyan suresi (ms); hic basari yoksa `None`.
    pub median_ms: Option<u32>,
    /// Ilk sorgu (TLS el sikismasi dahil) suresi.
    pub first_ms: Option<u32>,
    pub error: Option<String>,
}

pub fn query_packet(name: &str, qtype: u16) -> Vec<u8> {
    let mut m = vec![0, 0, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in name.split('.') {
        m.push(label.len() as u8);
        m.extend_from_slice(label.as_bytes());
    }
    m.extend_from_slice(&[0, (qtype >> 8) as u8, qtype as u8, 0, 1]);
    m
}

pub fn run_one_cancellable(
    id: &str,
    name: &str,
    url: &str,
    bootstrap: &[std::net::IpAddr],
    cancel: &AtomicBool,
) -> BenchResult {
    let mut r = BenchResult { id: id.into(), name: name.into(), ok: 0, total: 0, median_ms: None, first_ms: None, error: None };
    let client = match DohClient::new(url, bootstrap) {
        Ok(c) => c,
        Err(e) => {
            r.error = Some(e);
            return r;
        }
    };
    let mut times = Vec::new();
    for (i, n) in NAMES.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            r.error.get_or_insert_with(|| "iptal edildi".into());
            break;
        }
        r.total += 1;
        let t = Instant::now();
        match client.resolve_cancellable(&query_packet(n, 1), cancel) {
            Ok(resp) if message::rcode(&resp) == Some(0) && message::min_answer_ttl(&resp).is_some() => {
                let ms = t.elapsed().as_millis() as u32;
                if i == 0 {
                    r.first_ms = Some(ms);
                } else {
                    times.push(ms);
                }
                r.ok += 1;
            }
            Ok(_) => {
                r.error.get_or_insert_with(|| "geçersiz yanıt".into());
            }
            Err(e) => {
                r.error.get_or_insert(e);
            }
        }
    }
    times.sort_unstable();
    r.median_ms = times.get(times.len() / 2).copied().or(r.first_ms);
    if r.total > 0 && r.ok == r.total {
        r.error = None;
    }
    r
}

/// Tum hazir saglayicilari paralel olcer (her biri kendi is parcaciginda).
pub fn run_all() -> Vec<BenchResult> {
    run_all_cancellable(&std::sync::Arc::new(AtomicBool::new(false))).0
}

/// Iptalde biten sonuclarla hemen doner; bekleyen is parcaciklari arka planda sonlanir.
pub fn run_all_cancellable(cancel: &std::sync::Arc<AtomicBool>) -> (Vec<BenchResult>, bool) {
    let (tx, rx) = std::sync::mpsc::channel();
    let mut pending = 0usize;
    for p in shared::dns::PRESETS.iter().filter(|p| p.supports_doh()) {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let bootstrap: Vec<std::net::IpAddr> =
            p.bootstrap_v4.iter().chain(p.bootstrap_v6).filter_map(|s| s.parse().ok()).collect();
        let (id, name, url) = (p.id, p.label(shared::i18n::english()), p.doh_url);
        let tx = tx.clone();
        let cancel = cancel.clone();
        pending += 1;
        let spawned = std::thread::Builder::new().stack_size(256 * 1024).spawn(move || {
            let result = run_one_cancellable(id, name, url, &bootstrap, &cancel);
            drop(cancel);
            let _ = tx.send(result);
        });
        if spawned.is_err() {
            pending -= 1;
        }
    }
    drop(tx);
    let mut results = Vec::new();
    while results.len() < pending {
        if cancel.load(Ordering::Relaxed) {
            results.sort_by_key(|r: &BenchResult| (r.ok != r.total, r.median_ms.unwrap_or(u32::MAX)));
            return (results, true);
        }
        match rx.recv_timeout(std::time::Duration::from_millis(50)) {
            Ok(r) => results.push(r),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    results.sort_by_key(|r| (r.ok != r.total, r.median_ms.unwrap_or(u32::MAX)));
    (results, cancel.load(Ordering::Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_run_all_returns_promptly() {
        let cancel = std::sync::Arc::new(AtomicBool::new(true));
        let start = Instant::now();
        let (results, cancelled) = run_all_cancellable(&cancel);
        assert!(cancelled);
        assert!(results.is_empty());
        assert!(start.elapsed() < std::time::Duration::from_secs(2), "iptal beklememeli");
    }

    #[test]
    fn cancelled_run_one_marks_error() {
        let cancel = AtomicBool::new(true);
        let r = run_one_cancellable("x", "X", "https://dns.google/dns-query", &["8.8.8.8".parse().unwrap()], &cancel);
        assert_eq!(r.total, 0);
        assert_eq!(r.error.as_deref(), Some("iptal edildi"));
    }
}
