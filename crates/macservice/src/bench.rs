//! "En hizli DNS'i bul": hazir sifreli DNS saglayicilarina paralel sorgu atip basari ve
//! gecikmeyi olcer (Windows servisindeki olcumun Mac karsiligi). Iptal edilebilir.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use dnsclient::doh::DohClient;
use dnsclient::message;
use shared::ipc::BenchEntry;

const NAMES: &[&str] = &["discord.com", "google.com", "youtube.com", "wikipedia.org", "github.com"];

fn run_one_cancellable(
    id: &str,
    name: &str,
    url: &str,
    bootstrap: &[std::net::IpAddr],
    cancel: &AtomicBool,
) -> BenchEntry {
    let mut r = BenchEntry { id: id.into(), name: name.into(), ok: 0, total: 0, median_ms: None, error: None };
    let client = match DohClient::new(url, bootstrap) {
        Ok(c) => c,
        Err(e) => {
            r.error = Some(e);
            return r;
        }
    };
    let mut first = None;
    let mut times = Vec::new();
    for (i, n) in NAMES.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            r.error.get_or_insert_with(|| "iptal edildi".into());
            break;
        }
        r.total += 1;
        let t = Instant::now();
        match client.resolve_cancellable(&message::build_query(n, 1), cancel) {
            Ok(resp) if message::rcode(&resp) == Some(0) && message::min_answer_ttl(&resp).is_some() => {
                let ms = t.elapsed().as_millis() as u32;
                // Ilk sorgu TLS el sikismasini da icerir; medyana katilmaz.
                if i == 0 { first = Some(ms) } else { times.push(ms) }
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
    r.median_ms = times.get(times.len() / 2).copied().or(first);
    if r.total > 0 && r.ok == r.total {
        r.error = None;
    }
    r
}

pub fn run_all() -> Vec<BenchEntry> {
    run_all_cancellable(&Arc::new(AtomicBool::new(false))).0
}

pub fn run_all_cancellable(cancel: &Arc<AtomicBool>) -> (Vec<BenchEntry>, bool) {
    let en = shared::i18n::english();
    let (tx, rx) = std::sync::mpsc::channel();
    let mut pending = 0usize;
    for p in shared::dns::PRESETS.iter().filter(|p| p.supports_doh()) {
        let (id, name, url) = (p.id, p.label(en), p.doh_url);
        let bootstrap: Vec<std::net::IpAddr> =
            p.bootstrap_v4.iter().chain(p.bootstrap_v6).filter_map(|s| s.parse().ok()).collect();
        let tx = tx.clone();
        let cancel = cancel.clone();
        pending += 1;
        if std::thread::Builder::new().stack_size(256 * 1024).spawn(move || {
            let _ = tx.send(run_one_cancellable(id, name, url, &bootstrap, &cancel));
        }).is_err() {
            pending -= 1;
        }
    }
    drop(tx);
    let mut results = Vec::new();
    while results.len() < pending {
        if cancel.load(Ordering::Relaxed) {
            return (results, true);
        }
        match rx.recv_timeout(std::time::Duration::from_millis(50)) {
            Ok(r) => results.push(r),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    (results, cancel.load(Ordering::Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_run_all_returns_promptly() {
        let cancel = Arc::new(AtomicBool::new(true));
        let (results, cancelled) = run_all_cancellable(&cancel);
        assert!(cancelled);
        assert!(results.is_empty());
    }
}
