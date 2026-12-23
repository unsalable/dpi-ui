//! Sifreli DNS sunuculari (secili + yedek) ve sagliklari; Windows servisi ve Mac motoru ortak
//! kullanir.
//!
//! Okul/is yeri aglarinda (orn. eduroam, Fortinet) sifreli DNS engellenir ya da sertifikasi
//! degistirilir. Her sorguda sunucuyu bastan beklemek siteleri zaman asimina ugratiyordu. Burada
//! yanit vermeyen sunucu devre disi kalir ve arka planda yoklanir: sorgular beklemeden siradakine
//! gecer. Yoklamayi sorgular tetikler; bosta hicbir is parcacigi uyanmaz.

use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use crate::doh::{DohClient, DohError};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DnsHealth {
    Ok,
    /// Hicbir sunucu yanit vermiyor.
    Unreachable,
    /// Ag, TLS baglantisinin arasina girip sertifikayi degistiriyor.
    Intercepted,
}

/// Saglik degisince cagrilir. Bildirimler sirali gitsin diye kilit altinda calisir: icinden
/// `Failover::resolve` cagrilmamali.
pub type HealthCallback = Arc<dyn Fn(DnsHealth) + Send + Sync>;

/// Bir sifreli DNS sunucusu (testlerde sahte).
pub trait Server: Send + Sync {
    fn query(&self, query: &[u8]) -> Result<Vec<u8>, DohError>;
    /// Acik baglantilari birakir.
    fn reset(&self) {}
}

impl Server for DohClient {
    fn query(&self, query: &[u8]) -> Result<Vec<u8>, DohError> {
        self.try_resolve(query)
    }
    fn reset(&self) {
        DohClient::reset(self);
    }
}

/// Hicbir sunucudan yanit alinamadi.
#[derive(Debug)]
pub struct Failed {
    /// Bu sorgu icin aga cikildi mi (yoksa hepsi zaten devre disi miydi)?
    pub tried: bool,
    pub message: String,
}

#[derive(Clone, Copy)]
struct Timing {
    /// Yakin zamanda yanit vermis sunucuda tek tuk hata hos gorulur.
    recent: Duration,
    /// Devre disi sunucu once bu arayla, sonra her seferinde iki katiyla yoklanir.
    retry_min: Duration,
    retry_max: Duration,
    /// Yoklamayi baslatan sorgu en fazla bu kadar bekler.
    probe_wait: Duration,
}

const TIMING: Timing = Timing {
    recent: Duration::from_secs(60),
    retry_min: Duration::from_secs(5),
    retry_max: Duration::from_secs(30),
    probe_wait: Duration::from_secs(1),
};
const FAILS_BEFORE_DOWN: u32 = 3;

struct Down {
    retry_at: Instant,
    wait: Duration,
    probing: bool,
    intercepted: bool,
}

#[derive(Default)]
struct State {
    fails: u32,
    last_ok: Option<Instant>,
    down: Option<Down>,
}

enum Gate {
    Up,
    Probe,
    Skip,
}

struct Upstream {
    server: Box<dyn Server>,
    state: Mutex<State>,
}

impl Upstream {
    fn gate(&self) -> Gate {
        match &mut self.state.lock().unwrap().down {
            None => Gate::Up,
            Some(d) if !d.probing && Instant::now() >= d.retry_at => {
                d.probing = true;
                Gate::Probe
            }
            Some(_) => Gate::Skip,
        }
    }

    fn query(&self, query: &[u8], probe: bool, t: &Timing) -> Result<Vec<u8>, DohError> {
        let result = self.server.query(query).and_then(|r| if r.len() >= 12 { Ok(r) } else { Err("geçersiz DNS yanıtı".into()) });
        let now = Instant::now();
        let mut s = self.state.lock().unwrap();
        match &result {
            Ok(_) => *s = State { last_ok: Some(now), ..State::default() },
            Err(e) => match &mut s.down {
                Some(d) if probe => {
                    let wait = (d.wait * 2).min(t.retry_max);
                    *d = Down { retry_at: now + wait, wait, probing: false, intercepted: e.intercepted };
                }
                // Sunucu bu sorgu surerken devre disi kaldi.
                Some(_) => {}
                None => {
                    s.fails += 1;
                    let recent = s.last_ok.is_some_and(|at| now.duration_since(at) < t.recent);
                    if e.intercepted || !recent || s.fails >= FAILS_BEFORE_DOWN {
                        s.down = Some(Down { retry_at: now + t.retry_min, wait: t.retry_min, probing: false, intercepted: e.intercepted });
                        self.server.reset();
                    }
                }
            },
        }
        result
    }

    /// Devre disiysa: sertifika mi degistiriliyor?
    fn down(&self) -> Option<bool> {
        self.state.lock().unwrap().down.as_ref().map(|d| d.intercepted)
    }
}

struct Inner {
    upstreams: Vec<Arc<Upstream>>,
    health: Mutex<DnsHealth>,
    on_health: Option<HealthCallback>,
    timing: Timing,
}

impl Inner {
    /// Sagligi yeniden hesaplar: bir sunucu bile calisiyorsa `Ok`.
    fn report(&self) {
        let mut health = self.health.lock().unwrap();
        let down: Option<Vec<bool>> = self.upstreams.iter().map(|u| u.down()).collect();
        let new = match down {
            None => DnsHealth::Ok,
            Some(d) if d.contains(&true) => DnsHealth::Intercepted,
            Some(_) => DnsHealth::Unreachable,
        };
        if *health != new {
            *health = new;
            if let Some(cb) = &self.on_health {
                cb(new);
            }
        }
    }
}

pub struct Failover {
    inner: Arc<Inner>,
}

impl Failover {
    /// `servers`: once secili sunucu, sonra (varsa) yedekler.
    pub fn new(servers: Vec<Box<dyn Server>>, on_health: Option<HealthCallback>) -> Self {
        Self::with_timing(servers, on_health, TIMING)
    }

    fn with_timing(servers: Vec<Box<dyn Server>>, on_health: Option<HealthCallback>, timing: Timing) -> Self {
        let upstreams = servers.into_iter().map(|server| Arc::new(Upstream { server, state: Mutex::default() })).collect();
        Self { inner: Arc::new(Inner { upstreams, health: Mutex::new(DnsHealth::Ok), on_health, timing }) }
    }

    /// Ham DNS sorgusunu calisan ilk sunucuya sorar.
    pub fn resolve(&self, query: &[u8]) -> Result<Vec<u8>, Failed> {
        let mut failed = Failed { tried: false, message: "şifreli DNS sunucusu yanıt vermiyor".into() };
        for u in &self.inner.upstreams {
            let result = match u.gate() {
                Gate::Skip => continue,
                Gate::Up => {
                    let r = u.query(query, false, &self.inner.timing);
                    self.inner.report();
                    r
                }
                Gate::Probe => match self.probe(u, query) {
                    Some(r) => r,
                    None => continue,
                },
            };
            failed.tried = true;
            match result {
                Ok(resp) => return Ok(resp),
                Err(e) => failed.message = e.message,
            }
        }
        Err(failed)
    }

    /// Devre disi sunucuyu ayri is parcaciginda yoklar. `None`: yanit hemen gelmedi (yoklama
    /// surer, sonucu sonraki sorgulari etkiler).
    fn probe(&self, u: &Arc<Upstream>, query: &[u8]) -> Option<Result<Vec<u8>, DohError>> {
        let (tx, rx) = mpsc::sync_channel(1);
        let (inner, up, query) = (self.inner.clone(), u.clone(), query.to_vec());
        let spawned = std::thread::Builder::new().name("dns-yokla".into()).stack_size(256 * 1024).spawn(move || {
            let r = up.query(&query, true, &inner.timing);
            inner.report();
            let _ = tx.send(r);
        });
        if spawned.is_err() {
            if let Some(d) = &mut u.state.lock().unwrap().down {
                d.probing = false;
            }
            return None;
        }
        rx.recv_timeout(self.inner.timing.probe_wait).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const FAST: Timing = Timing {
        recent: Duration::from_secs(60),
        retry_min: Duration::from_millis(600),
        retry_max: Duration::from_millis(1200),
        probe_wait: Duration::from_millis(50),
    };

    #[derive(Clone, Copy)]
    enum Mode {
        Answer,
        Fail,
        Hang(Duration),
        Intercept,
    }

    #[derive(Clone)]
    struct Fake {
        mode: Arc<Mutex<Mode>>,
        calls: Arc<AtomicUsize>,
        tag: u8,
    }

    impl Fake {
        fn new(tag: u8, mode: Mode) -> Self {
            Self { mode: Arc::new(Mutex::new(mode)), calls: Arc::default(), tag }
        }
        fn set(&self, mode: Mode) {
            *self.mode.lock().unwrap() = mode;
        }
        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl Server for Fake {
        fn query(&self, _: &[u8]) -> Result<Vec<u8>, DohError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mode = *self.mode.lock().unwrap();
            match mode {
                Mode::Answer => Ok(vec![self.tag; 12]),
                Mode::Fail => Err("kapalı".into()),
                Mode::Hang(d) => {
                    std::thread::sleep(d);
                    Err("zaman aşımı".into())
                }
                Mode::Intercept => Err(DohError { message: "sertifika".into(), intercepted: true }),
            }
        }
    }

    fn setup(servers: &[&Fake]) -> (Failover, Arc<Mutex<Vec<DnsHealth>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let boxed = servers.iter().map(|f| Box::new((*f).clone()) as Box<dyn Server>).collect();
        (Failover::with_timing(boxed, Some(Arc::new(move |h| sink.lock().unwrap().push(h))), FAST), seen)
    }

    #[test]
    fn blocked_server_costs_one_wait_not_one_per_query() {
        let hang = Duration::from_millis(300);
        let (a, b) = (Fake::new(1, Mode::Hang(hang)), Fake::new(2, Mode::Hang(hang)));
        let (f, seen) = setup(&[&a, &b]);
        assert!(f.resolve(b"x").unwrap_err().tried);
        assert_eq!(*seen.lock().unwrap(), [DnsHealth::Unreachable]);
        let t = Instant::now();
        for _ in 0..50 {
            assert!(!f.resolve(b"x").unwrap_err().tried);
        }
        assert!(t.elapsed() < Duration::from_millis(200), "{:?}", t.elapsed());
        assert_eq!((a.calls(), b.calls()), (1, 1));

        // Sure dolunca yoklanir ama sorgu yoklamanin bitmesini beklemez.
        std::thread::sleep(Duration::from_millis(650));
        let t = Instant::now();
        assert!(f.resolve(b"x").is_err());
        assert!(t.elapsed() < Duration::from_millis(280), "{:?}", t.elapsed());
        assert_eq!((a.calls(), b.calls()), (2, 2));
    }

    #[test]
    fn recovers_when_the_network_changes() {
        let a = Fake::new(1, Mode::Fail);
        let (f, seen) = setup(&[&a]);
        assert!(f.resolve(b"x").is_err());
        a.set(Mode::Answer);
        assert!(f.resolve(b"x").is_err(), "yoklama suresi dolmadi");
        std::thread::sleep(Duration::from_millis(650));
        assert_eq!(f.resolve(b"x").unwrap()[0], 1);
        assert_eq!(f.resolve(b"x").unwrap()[0], 1);
        assert_eq!(*seen.lock().unwrap(), [DnsHealth::Unreachable, DnsHealth::Ok]);
    }

    #[test]
    fn backup_answers_and_keeps_health_ok() {
        let (a, b) = (Fake::new(1, Mode::Intercept), Fake::new(2, Mode::Answer));
        let (f, seen) = setup(&[&a, &b]);
        for _ in 0..5 {
            assert_eq!(f.resolve(b"x").unwrap()[0], 2);
        }
        assert_eq!(a.calls(), 1);
        assert!(seen.lock().unwrap().is_empty());
    }

    #[test]
    fn working_server_survives_a_stray_error() {
        let a = Fake::new(1, Mode::Answer);
        let (f, seen) = setup(&[&a]);
        f.resolve(b"x").unwrap();
        a.set(Mode::Fail);
        assert!(f.resolve(b"x").is_err() && f.resolve(b"x").is_err());
        assert!(seen.lock().unwrap().is_empty());
        a.set(Mode::Answer);
        f.resolve(b"x").unwrap();
        a.set(Mode::Fail);
        for _ in 0..3 {
            assert!(f.resolve(b"x").is_err());
        }
        assert_eq!(*seen.lock().unwrap(), [DnsHealth::Unreachable]);
    }

    #[test]
    fn replaced_certificate_is_reported_at_once() {
        let a = Fake::new(1, Mode::Answer);
        let (f, seen) = setup(&[&a]);
        f.resolve(b"x").unwrap();
        a.set(Mode::Intercept);
        assert!(f.resolve(b"x").is_err());
        assert_eq!(*seen.lock().unwrap(), [DnsHealth::Intercepted]);
    }
}
