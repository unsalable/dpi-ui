//! Servisin merkezi durumu: ayar, motor, ogrenilenler ve abone istemciler.
//! Tum degisiklikler buradan gecer; arayuzler yalnizca istek gonderir.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dnsclient::failover::DnsHealth;
use engine::{DnsMode, Processor, Redirect};
use shared::config::{ActiveDns, AppConfig};
use shared::ipc::{Conflict, EngineState, EngineStatus, Event, LearnedHost, Request, Response, ServerMessage, StateSnapshot, StatsSnapshot};
use shared::t;
use shared::update::{UpdateState, UpdateStatus};

use crate::engine_loop::{self, EngineMsg, RunningEngine};
use crate::updater::{self, UiSession, Updater};
use crate::{conflicts, error, info, scm, search, store, warn};

/// "En iyi yontemi bul" calistiricisi (testlerde sahte islev verilebilir).
type Searcher = Arc<dyn Fn(&Path, &AppConfig, bool, &AtomicBool) -> Result<search::Outcome, String> + Send + Sync>;

/// Cakisan bir arac calistigi surece listenin yenilenme araligi (arac kapaninca uyari kalksin).
const CONFLICT_POLL: Duration = Duration::from_secs(2);
/// Motor acilamazsa (or. baska bir arac WinDivert'i tutuyor) yeniden deneme araligi ve sayisi.
const RETRY_EVERY: Duration = Duration::from_secs(4);
const RETRY_ATTEMPTS: u32 = 45;

pub struct Controller {
    inner: Mutex<Inner>,
    tx: Sender<EngineMsg>,
    exe_dir: PathBuf,
    as_service: bool,
    me: Weak<Controller>,
    updater: Updater,
    update: Mutex<UpdateStatus>,
    /// Cakisma izleyicisi calisiyor mu (yalnizca liste doluyken calisir).
    conflict_watch: AtomicBool,
    /// Motor acilamadiginda yeniden deneyen is parcacigi calisiyor mu.
    retrying: AtomicBool,
    /// "En iyi yontemi bul" calisiyor mu.
    searching: AtomicBool,
    searcher: Searcher,
    bench_cancel: TestSlot,
    ping_cancel: TestSlot,
    search_cancel: TestSlot,
}

/// Olcum basina ayri bayrak: iptal edilen eski is parcacigi sonraki testi etkilemez.
#[derive(Default)]
struct TestSlot(Mutex<Option<(u64, Weak<AtomicBool>)>>);

impl TestSlot {
    fn start(&self, owner: u64, replace_cancelled: bool) -> Result<Arc<AtomicBool>, String> {
        self.reserve(owner, replace_cancelled).ok_or_else(|| t!("Hız testi zaten sürüyor.", "A speed test is already running."))
    }

    fn reserve(&self, owner: u64, replace_cancelled: bool) -> Option<Arc<AtomicBool>> {
        let mut slot = self.0.lock().unwrap();
        if let Some(active) = slot.as_ref().and_then(|(_, flag)| flag.upgrade())
            && (!replace_cancelled || !active.load(Ordering::SeqCst))
        {
            return None;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        *slot = Some((owner, Arc::downgrade(&cancel)));
        Some(cancel)
    }

    fn cancel(&self, client: Option<u64>) {
        let slot = self.0.lock().unwrap();
        if let Some((owner, flag)) = &*slot
            && client.is_none_or(|id| id == *owner)
            && let Some(flag) = flag.upgrade()
        {
            flag.store(true, Ordering::SeqCst);
        }
    }
}

pub enum Measurement {
    Bench(Arc<AtomicBool>),
    Ping(Arc<AtomicBool>),
    Search(Arc<AtomicBool>),
}

struct Inner {
    config: AppConfig,
    learned: Vec<LearnedHost>,
    engine: Option<RunningEngine>,
    status: EngineStatus,
    conflicts: Vec<Conflict>,
    subscribers: Vec<(u64, SyncSender<ServerMessage>)>,
    /// Bagli arayuz surecleri: (istemci, Windows oturumu, tepsi mi).
    ui_clients: Vec<(u64, u32, bool)>,
    /// Kullanici (ya da otomatik baglanma) motorun acik olmasini istiyor mu.
    want_on: bool,
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

impl Controller {
    pub fn new(exe_dir: PathBuf, as_service: bool) -> (Arc<Self>, Receiver<EngineMsg>) {
        Self::with_searcher(exe_dir, as_service, Arc::new(search::run))
    }

    fn with_searcher(exe_dir: PathBuf, as_service: bool, searcher: Searcher) -> (Arc<Self>, Receiver<EngineMsg>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let config = store::load_config();
        // Arayuze giden mesajlar (hata, uyari, yontem adi) ayarli dilde olur.
        shared::i18n::set(config.language);
        let learned = store::load_learned();
        let status = EngineStatus { method_name: config.active_method().name, dns_name: config.active_dns().display_name(), ..Default::default() };
        let ctrl = Arc::new_cyclic(|me| Self {
            inner: Mutex::new(Inner {
                config,
                learned,
                engine: None,
                status,
                conflicts: Vec::new(),
                subscribers: Vec::new(),
                ui_clients: Vec::new(),
                want_on: false,
            }),
            tx,
            exe_dir,
            as_service,
            me: me.clone(),
            updater: Updater::new(),
            update: Mutex::new(UpdateStatus::default()),
            conflict_watch: AtomicBool::new(false),
            retrying: AtomicBool::new(false),
            searching: AtomicBool::new(false),
            searcher,
            bench_cancel: TestSlot::default(),
            ping_cancel: TestSlot::default(),
            search_cancel: TestSlot::default(),
        });
        (ctrl, rx)
    }

    /// Motordan gelen bildirimleri isleyen arka plan is parcacigi.
    pub fn spawn_worker(self: &Arc<Self>, rx: Receiver<EngineMsg>) {
        let me = Arc::downgrade(self);
        std::thread::Builder::new()
            .name("denetleyici".into())
            .stack_size(128 * 1024)
            .spawn(move || {
                for msg in rx {
                    let Some(ctrl) = me.upgrade() else { break };
                    ctrl.on_engine_msg(msg);
                }
            })
            .expect("denetleyici is parcacigi");
    }

    fn on_engine_msg(&self, msg: EngineMsg) {
        let mut inner = self.inner.lock().unwrap();
        match msg {
            EngineMsg::Learned { host, reason } => {
                if inner.learned.iter().any(|h| h.host.eq_ignore_ascii_case(&host)) {
                    return;
                }
                let reason = match reason {
                    engine::LearnReason::Retransmit => "yanıtsız kaldı",
                    engine::LearnReason::Reset => "bağlantı sıfırlandı",
                };
                info!("Akıllı liste: {host} öğrenildi ({reason}).");
                let entry = LearnedHost { host, reason: reason.into(), at_ms: now_ms() };
                inner.learned.push(entry.clone());
                if let Err(e) = store::save_learned(&inner.learned) {
                    warn!("Öğrenilenler kaydedilemedi: {e}");
                }
                broadcast(&mut inner, Event::Learned { host: entry });
            }
            EngineMsg::Stopped { error } => {
                if let Some(engine) = inner.engine.take() {
                    engine.stop();
                }
                inner.status.state = EngineState::Error;
                inner.status.message = Some(error);
                inner.status.since_ms = None;
                let status = inner.status.clone();
                broadcast(&mut inner, Event::Engine { status });
                if inner.want_on {
                    self.schedule_retry();
                }
            }
            EngineMsg::DnsHealth { health } => {
                if inner.status.state != EngineState::On {
                    return;
                }
                let ok = health == DnsHealth::Ok;
                let fallback = inner.config.dns.fallback_to_system;
                inner.status.message = (!ok).then(|| shared::dns::trouble_message(health == DnsHealth::Intercepted, fallback));
                if ok {
                    info!("Şifreli DNS yeniden erişilebilir.");
                    // Kesinti sirasinda sistem DNS'inden onbellege giren yanitlari at.
                    crate::dns::flush::flush_system_cache();
                } else {
                    warn!("Şifreli DNS kullanılamıyor ({health:?}); sistem DNS'ine düşme: {fallback}.");
                }
                let status = inner.status.clone();
                broadcast(&mut inner, Event::Engine { status });
            }
        }
    }

    pub fn config(&self) -> AppConfig {
        self.inner.lock().unwrap().config.clone()
    }

    pub fn handle(&self, req: Request, client: Option<(u64, &SyncSender<ServerMessage>)>) -> Response {
        match req {
            Request::Hello { client, protocol } => {
                info!("İstemci bağlandı: {client} (protokol {protocol}).");
                Response::Hello { service_version: shared::VERSION.into(), protocol: shared::ipc::PROTOCOL_VERSION }
            }
            Request::GetState => {
                // Arayuz acilirken liste tazelenir: kapanmis arac icin eski uyari gorunmesin.
                self.refresh_conflicts();
                Response::State { state: Box::new(self.snapshot()) }
            }
            Request::Subscribe => {
                if let Some((id, tx)) = client {
                    let mut inner = self.inner.lock().unwrap();
                    if inner.subscribers.iter().all(|(i, _)| *i != id) {
                        inner.subscribers.push((id, tx.clone()));
                    }
                }
                Response::Ok
            }
            Request::Connect => match self.connect() {
                Ok(()) => Response::Ok,
                Err(message) => Response::Error { message },
            },
            Request::Disconnect => {
                self.disconnect();
                Response::Ok
            }
            Request::SetConfig { config } => match self.set_config(*config) {
                Ok(()) => Response::Ok,
                Err(message) => Response::Error { message },
            },
            Request::GetStats => Response::Stats { stats: self.stats() },
            Request::ForgetLearned { host } => {
                self.edit_learned(|list| list.retain(|h| !h.host.eq_ignore_ascii_case(&host)));
                Response::Ok
            }
            Request::ClearLearned => {
                self.edit_learned(Vec::clear);
                Response::Ok
            }
            Request::GetLogs => Response::Logs { lines: crate::log::lines() },
            Request::CheckUpdate { forced } => {
                if let Some(me) = self.me.upgrade() {
                    updater::request_check(&me, forced);
                }
                Response::Ok
            }
            Request::InstallUpdate => match self.me.upgrade().map(|me| updater::request_install(&me)) {
                Some(Err(message)) => Response::Error { message },
                _ => Response::Ok,
            },
            // Reklam engelleyici yalnizca Android surumunde.
            Request::GetAdblock | Request::SetAdblock { .. } => Response::Adblock { status: Default::default() },
            Request::BenchDns | Request::SitePing | Request::FindMethod => {
                match self.prepare_measurement(req, client.map_or(0, |(id, _)| id)) {
                    Ok(job) => self.measure(job),
                    Err(message) => Response::Error { message },
                }
            }
            Request::CancelBench => {
                self.bench_cancel.cancel(Some(client.map_or(0, |(id, _)| id)));
                Response::Ok
            }
            Request::CancelSitePing => {
                self.ping_cancel.cancel(Some(client.map_or(0, |(id, _)| id)));
                Response::Ok
            }
        }
    }

    /// IPC okuyucusu iptal istegini okumadan once olcumu kaydeder.
    pub fn prepare_measurement(&self, req: Request, id: u64) -> Result<Measurement, String> {
        match req {
            Request::BenchDns => self.bench_cancel.start(id, true).map(Measurement::Bench),
            // Iptal edilen olcumun is parcaciklari bitmeden ikinci havuz acma.
            Request::SitePing => self.ping_cancel.start(id, false).map(Measurement::Ping),
            // Iptal edilen arama motoru geri yukleyene kadar yenisi baslamasin.
            Request::FindMethod => self.search_cancel.reserve(id, false).map(Measurement::Search)
                .ok_or_else(|| t!("Yöntem araması zaten sürüyor.", "A method search is already running.")),
            _ => unreachable!("olcum istegi bekleniyor"),
        }
    }

    pub fn measure(&self, job: Measurement) -> Response {
        match job {
            Measurement::Search(cancel) => self.find_method(&cancel),
            Measurement::Bench(cancel) => {
                let (results, cancelled) = crate::dns::bench::run_all_cancellable(&cancel);
                Response::DnsBench {
                    results: results
                        .into_iter()
                        .map(|r| shared::ipc::BenchEntry {
                            id: r.id,
                            name: r.name,
                            ok: r.ok,
                            total: r.total,
                            median_ms: r.median_ms,
                            error: r.error,
                        })
                        .collect(),
                    cancelled,
                }
            }
            Measurement::Ping(cancel) => {
                let cfg = self.config();
                let method_name = cfg.active_method().name;
                let dns_name = cfg.active_dns().display_name();
                let (results, cancelled) = crate::siteping::run(&cfg, &cancel);
                Response::SitePing { results, method_name, dns_name, cancelled }
            }
        }
    }

    pub fn snapshot(&self) -> StateSnapshot {
        let inner = self.inner.lock().unwrap();
        StateSnapshot {
            service_version: shared::VERSION.into(),
            engine: inner.status.clone(),
            config: inner.config.clone(),
            learned: inner.learned.clone(),
            conflicts: inner.conflicts.clone(),
            update: self.update_status(),
        }
    }

    pub fn updater(&self) -> &Updater {
        &self.updater
    }

    pub fn is_service(&self) -> bool {
        self.as_service
    }

    pub fn exe_dir(&self) -> &std::path::Path {
        &self.exe_dir
    }

    /// Istemci kendini tanittiginda: tepsi ve pencere hangi Windows oturumunda calisiyor
    /// (guncellemeden sonra ayni oturumda yeniden acilmalari icin).
    pub fn register_client(&self, id: u64, session: Option<u32>, name: &str) {
        let tray = match name {
            "tepsi" => true,
            "pencere" => false,
            _ => return,
        };
        let Some(session) = session else { return };
        let mut inner = self.inner.lock().unwrap();
        inner.ui_clients.retain(|(i, _, _)| *i != id);
        inner.ui_clients.push((id, session, tray));
    }

    /// Arayuzun acik oldugu oturumlar.
    pub fn ui_sessions(&self) -> Vec<UiSession> {
        let inner = self.inner.lock().unwrap();
        let mut out: Vec<UiSession> = Vec::new();
        for &(_, session, tray) in &inner.ui_clients {
            let i = match out.iter().position(|s| s.session == session) {
                Some(i) => i,
                None => {
                    out.push(UiSession { session, ..Default::default() });
                    out.len() - 1
                }
            };
            if tray {
                out[i].tray = true;
            } else {
                out[i].window = true;
            }
        }
        out
    }

    pub fn update_status(&self) -> UpdateStatus {
        self.update.lock().unwrap().clone()
    }

    /// Guncelleme durumunu kaydeder ve abonelere duyurur. `finished`: denetim tamamlandi.
    pub fn set_update(&self, state: UpdateState, finished: bool) {
        let status = {
            let mut u = self.update.lock().unwrap();
            if finished && !matches!(state, UpdateState::Failed { .. }) {
                u.checked_at_ms = Some(now_ms());
            }
            if let UpdateState::Ready { version, .. } = &state {
                updater::remember_ready(version);
            }
            u.state = state;
            u.clone()
        };
        let mut inner = self.inner.lock().unwrap();
        broadcast(&mut inner, Event::Update { status });
    }

    fn stats(&self) -> StatsSnapshot {
        let inner = self.inner.lock().unwrap();
        inner.engine.as_ref().map(RunningEngine::stats).unwrap_or_default()
    }

    pub fn connect(&self) -> Result<(), String> {
        let mut inner = self.inner.lock().unwrap();
        inner.want_on = true;
        if self.searching.load(Ordering::SeqCst) {
            // Arama kendi motorunu acip kapatiyor; ikinci motor ayni paketleri bir daha degistirir
            // ve olcumu bozar. Arama bitince (`finish_search`) secilen yontemle baglanilir.
            info!("Yöntem araması sürüyor; bitince bağlanılacak.");
            inner.status.state = EngineState::Starting;
            inner.status.message = None;
            let status = inner.status.clone();
            broadcast(&mut inner, Event::Engine { status });
            return Ok(());
        }
        self.start_engine(&mut inner)
    }

    fn start_engine(&self, inner: &mut Inner) -> Result<(), String> {
        let result = self.try_start_engine(inner, false);
        if result.is_err() && inner.want_on {
            self.schedule_retry();
        }
        result
    }

    /// Motor acilamadiysa bir sure araliklarla yeniden dener. Acilista eski GoodbyeDPI gibi bir
    /// arac WinDivert'i tutuyorsa motor o kapaninca kendiliginden acilir; kullanici "Bağlan"a
    /// basmak zorunda kalmaz.
    fn schedule_retry(&self) {
        if self.retrying.swap(true, Ordering::SeqCst) {
            return;
        }
        let me = self.me.clone();
        let spawned = std::thread::Builder::new().name("yeniden-dene".into()).stack_size(128 * 1024).spawn(move || {
            for attempt in 1..=RETRY_ATTEMPTS {
                std::thread::sleep(RETRY_EVERY);
                let Some(ctrl) = me.upgrade() else { return };
                let mut inner = ctrl.inner.lock().unwrap();
                if !inner.want_on || inner.status.state != EngineState::Error || ctrl.searching.load(Ordering::SeqCst) {
                    break;
                }
                if ctrl.try_start_engine(&mut inner, true).is_ok() {
                    info!("Motor {attempt}. yeniden denemede açıldı.");
                    break;
                }
                if attempt == RETRY_ATTEMPTS {
                    warn!("Motor yeniden denemelerde de açılamadı; Bağlan'a basınca tekrar denenir.");
                }
            }
            if let Some(ctrl) = me.upgrade() {
                ctrl.retrying.store(false, Ordering::SeqCst);
            }
        });
        if spawned.is_err() {
            self.retrying.store(false, Ordering::SeqCst);
        }
    }

    /// `retry`: arka plandaki yeniden deneme; "Başlatılıyor" duyurulmaz, hata gunluge yazilmaz.
    fn try_start_engine(&self, inner: &mut Inner, retry: bool) -> Result<(), String> {
        if let Some(engine) = inner.engine.take() {
            engine.stop();
        }
        let method = inner.config.active_method();
        let dns = inner.config.active_dns();
        let (dns_mode, dns_setup, tcp_dns_fallback) = match &dns {
            ActiveDns::Off => (DnsMode::Off, None, None),
            ActiveDns::Encrypted { url, bootstrap, .. } => {
                let fallback = encrypted_tcp_dns_redirect(&inner.config.dns.provider);
                (
                    DnsMode::Intercept,
                    Some(engine_loop::DnsSetup {
                        url: url.clone(),
                        bootstrap: bootstrap.clone(),
                        options: crate::dns::Options {
                            fallback_to_system: inner.config.dns.fallback_to_system,
                            skip_on_vpn: inner.config.dns.skip_on_vpn,
                        },
                    }),
                    fallback,
                )
            }
            ActiveDns::Redirect { v4, v6, .. } => (
                DnsMode::Redirect(Redirect { v4: v4.map(|(a, p)| (a.octets(), p)), v6: v6.map(|(a, p)| (a.octets(), p)) }),
                None,
                None,
            ),
        };
        let scope = inner.config.build_scope(inner.learned.iter().map(|h| h.host.clone()));
        let mut processor = Processor::new(method.config.clone(), dns_mode, scope).with_tcp_dns_policy(engine::TcpDnsPolicy {
            fallback_to_system: inner.config.dns.fallback_to_system,
            skip_on_vpn: inner.config.dns.skip_on_vpn,
        });
        if let Some(fallback) = tcp_dns_fallback {
            processor = processor.with_tcp_dns_redirect(fallback);
        }

        self.set_conflicts(inner, conflicts::scan());

        if !retry {
            inner.status = EngineStatus {
                state: EngineState::Starting,
                message: None,
                since_ms: None,
                method_name: method.name.clone(),
                dns_name: dns.display_name(),
                ad_blocking: false,
            };
            let status = inner.status.clone();
            broadcast(inner, Event::Engine { status });
        }

        let result = match engine_loop::start(&self.exe_dir, processor, dns_setup, self.tx.clone()) {
            Ok(engine) => {
                info!("Motor başlatıldı: {} · {}", method.name, dns.display_name());
                inner.engine = Some(engine);
                inner.status.state = EngineState::On;
                inner.status.since_ms = Some(now_ms());
                Ok(())
            }
            Err(e) => {
                if retry && inner.status.message.as_deref() == Some(e.as_str()) {
                    // Ayni hata: arayuze yeniden duyurmaya gerek yok.
                    return Err(e);
                }
                if !retry {
                    error!("Motor başlatılamadı: {e}");
                }
                inner.status.state = EngineState::Error;
                inner.status.message = Some(e.clone());
                Err(e)
            }
        };
        let status = inner.status.clone();
        broadcast(inner, Event::Engine { status });
        result
    }

    pub fn disconnect(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.want_on = false;
        if let Some(engine) = inner.engine.take() {
            engine.stop();
            info!("Motor durduruldu.");
        }
        inner.status.state = EngineState::Off;
        inner.status.message = None;
        inner.status.since_ms = None;
        let status = inner.status.clone();
        broadcast(&mut inner, Event::Engine { status });
    }

    fn set_config(&self, new: AppConfig) -> Result<(), String> {
        new.validate()?;
        let new = new.sanitized();
        let mut inner = self.inner.lock().unwrap();
        // Once diske: kaydedilemeyen ayar bellekte gecerliymis gibi kalmasin.
        store::save_config(&new).map_err(|e| t!("Ayarlar kaydedilemedi: {e}", "Couldn't save the settings: {e}"))?;
        shared::i18n::set(new.language);
        let old = std::mem::replace(&mut inner.config, new.clone());

        if old.start_with_windows != new.start_with_windows && self.as_service
            && let Err(e) = scm::set_auto_start(new.start_with_windows)
        {
            warn!("{e}");
        }
        inner.status.method_name = new.active_method().name;
        inner.status.dns_name = new.active_dns().display_name();
        broadcast(&mut inner, Event::Config { config: Box::new(new.clone()) });

        if inner.engine.is_some() && old.engine_differs(&new) {
            info!("Ayarlar değişti; motor yeni ayarlarla yeniden başlatılıyor.");
            self.start_engine(&mut inner)?;
        } else {
            let status = inner.status.clone();
            broadcast(&mut inner, Event::Engine { status });
        }
        Ok(())
    }

    /// Hazir yontemleri bu hatta dener; engel varsa en iyisini secip kaydeder.
    fn find_method(&self, cancel: &AtomicBool) -> Response {
        if cancel.load(Ordering::SeqCst) {
            return Response::Error { message: t!("Yöntem araması durduruldu.", "Method search stopped.") };
        }
        if self.searching.swap(true, Ordering::SeqCst) {
            return Response::Error {
                message: t!("Yöntem araması zaten sürüyor.", "A method search is already running."),
            };
        }
        let result = self.run_find_method(cancel);
        self.finish_search();
        result
    }

    /// Arama bitti (sonuc, hata ya da iptal): motor acik istenmisse guncel ayarla acilir. Bayrak
    /// kilit altinda iner; araya giren "Bağlan" ya burada ya da `connect` icinde karsilanir.
    fn finish_search(&self) {
        let mut inner = self.inner.lock().unwrap();
        self.searching.store(false, Ordering::SeqCst);
        if inner.want_on && inner.engine.is_none() {
            let _ = self.start_engine(&mut inner);
        }
    }

    fn run_find_method(&self, cancel: &AtomicBool) -> Response {
        let cfg = {
            let mut inner = self.inner.lock().unwrap();
            if let Some(engine) = inner.engine.take() {
                engine.stop();
            }
            inner.config.clone()
        };

        let out = match (self.searcher)(&self.exe_dir, &cfg, shared::i18n::english(), cancel) {
            Ok(out) => out,
            Err(message) => return Response::Error { message },
        };

        if cancel.load(Ordering::SeqCst) {
            return Response::Error {
                message: t!("Yöntem araması durduruldu.", "Method search stopped."),
            };
        }

        let summary: Vec<String> = out.trials.iter().map(|t| format!("{} {}/{}", t.id, t.opened, t.total)).collect();
        info!("Yöntem araması: yöntemsiz {}/{}, {}", out.baseline, search::TARGETS.len(), summary.join(", "));
        if !out.online && out.baseline == 0 && out.best().is_none() {
            return Response::Error {
                message: t!("İnternete ulaşılamadı; bağlantını kontrol et.", "Couldn't reach the internet; check your connection."),
            };
        }

        let blocked = out.blocked();
        // Yontemsiz halden daha az site acan yontem secilmez.
        let best = if blocked {
            out.best().filter(|t| t.opened >= out.baseline).map(|t| t.id.clone())
        } else {
            None
        };
        {
            let mut inner = self.inner.lock().unwrap();
            if let Some(id) = &best {
                let mut selected = inner.config.clone();
                selected.method = id.clone();
                if let Err(e) = store::save_config(&selected) {
                    return Response::Error {
                        message: t!("Ayarlar kaydedilemedi: {e}", "Couldn't save the settings: {e}"),
                    };
                }
                inner.config = selected;
                inner.status.method_name = inner.config.active_method().name;
                let config = inner.config.clone();
                broadcast(&mut inner, Event::Config { config: Box::new(config) });
            }
            if best.is_some() {
                let status = inner.status.clone();
                broadcast(&mut inner, Event::Engine { status });
            }
        }
        Response::MethodSearch { best, blocked, results: out.trials }
    }

    fn edit_learned(&self, f: impl FnOnce(&mut Vec<LearnedHost>)) {
        let mut inner = self.inner.lock().unwrap();
        f(&mut inner.learned);
        if let Err(e) = store::save_learned(&inner.learned) {
            warn!("Öğrenilenler kaydedilemedi: {e}");
        }
        // Calisan motor eski listeyle devam etmesin.
        if inner.engine.is_some() {
            let _ = self.start_engine(&mut inner);
        }
    }

    /// Cakisan araclari yeniden tarar.
    pub fn refresh_conflicts(&self) {
        let found = conflicts::scan();
        let mut inner = self.inner.lock().unwrap();
        self.set_conflicts(&mut inner, found);
    }

    /// Yeni cakisma listesini kaydeder, degistiyse duyurur; liste doluysa izleyiciyi baslatir.
    fn set_conflicts(&self, inner: &mut Inner, found: Vec<Conflict>) {
        apply_conflicts(inner, found);
        if inner.conflicts.is_empty() || self.conflict_watch.swap(true, Ordering::SeqCst) {
            return;
        }
        // Liste dolu oldugu surece izlenir: cakisan arac kapaninca uyari motor yeniden baslamadan
        // kalkar. Bayrak kilit altinda birakilir; izleyici cikarken gelen yeni cakisma kacmaz.
        let me = self.me.clone();
        let spawned = std::thread::Builder::new().name("cakisma".into()).stack_size(64 * 1024).spawn(move || {
            loop {
                std::thread::sleep(CONFLICT_POLL);
                let Some(ctrl) = me.upgrade() else { return };
                let found = conflicts::scan();
                let mut inner = ctrl.inner.lock().unwrap();
                apply_conflicts(&mut inner, found);
                if inner.conflicts.is_empty() {
                    ctrl.conflict_watch.store(false, Ordering::SeqCst);
                    return;
                }
            }
        });
        if spawned.is_err() {
            self.conflict_watch.store(false, Ordering::SeqCst);
        }
    }

    /// Istemci ayrilinca aboneligini hemen sil (yazici is parcacigi beklemesin).
    /// Yalnizca bu baglantinin baslattigi olcumleri durdur.
    pub fn unsubscribe(&self, id: u64) {
        self.bench_cancel.cancel(Some(id));
        self.ping_cancel.cancel(Some(id));
        self.search_cancel.cancel(Some(id));
        let mut inner = self.inner.lock().unwrap();
        inner.subscribers.retain(|(i, _)| *i != id);
        inner.ui_clients.retain(|(i, _, _)| *i != id);
    }

    pub fn shutdown(&self) {
        self.bench_cancel.cancel(None);
        self.ping_cancel.cancel(None);
        self.search_cancel.cancel(None);
        let mut inner = self.inner.lock().unwrap();
        inner.want_on = false;
        if let Some(engine) = inner.engine.take() {
            engine.stop();
        }
        inner.subscribers.clear();
    }
}

/// Liste degistiyse kaydeder, gunluge yazar ve abonelere duyurur.
fn apply_conflicts(inner: &mut Inner, found: Vec<Conflict>) {
    if found == inner.conflicts {
        return;
    }
    if found.is_empty() {
        info!("Çakışan araç kapandı; uyarı kaldırıldı.");
    } else {
        let names: Vec<_> = found.iter().map(|c| c.process.as_str()).collect();
        warn!("Çakışabilecek araçlar çalışıyor: {}", names.join(", "));
    }
    inner.conflicts = found;
    let conflicts = inner.conflicts.clone();
    broadcast(inner, Event::Conflicts { conflicts });
}

/// Sifreli DNS kipinde TCP/53'e dusen sorgulari secili hazir saglayiciya yonlendirir.
fn encrypted_tcp_dns_redirect(provider: &str) -> Option<Redirect> {
    let p = shared::dns::preset(provider)?;
    let v4 = p.udp_v4.and_then(|(a, port)| {
        let port = if matches!(port, 53 | 5353) { port } else { 53 };
        Some((a.parse::<std::net::Ipv4Addr>().ok()?.octets(), port))
    });
    let v6 = p.udp_v6.and_then(|(a, port)| {
        let port = if matches!(port, 53 | 5353) { port } else { 53 };
        Some((a.parse::<std::net::Ipv6Addr>().ok()?.octets(), port))
    });
    (v4.is_some() || v6.is_some()).then_some(Redirect { v4, v6 })
}

fn broadcast(inner: &mut Inner, event: Event) {
    let msg = ServerMessage::Event { event };
    // Yavas ya da kopmus istemci denetleyiciyi bekletmesin: kuyruk doluysa atilir.
    inner.subscribers.retain(|(_, s)| !matches!(s.try_send(msg.clone()), Err(TrySendError::Disconnected(_))));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// Eski surum kapaninca "iki DPI araci" uyarisi motor yeniden baslamadan kalkar. Gercek bir
    /// surec kullanilir: ping.exe "goodbyedpi-ui.exe" adiyla calistirilip sonra kapatilir.
    #[test]
    fn conflict_warning_clears_when_tool_exits() {
        let dir = std::env::temp_dir().join(format!("gdpi3-cakisma-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("goodbyedpi-ui.exe");
        std::fs::copy(r"C:\Windows\System32\PING.EXE", &fake).unwrap();
        let mut child = std::process::Command::new(&fake)
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();

        let (ctrl, _rx) = Controller::new(dir.clone(), false);
        let (tx, rx) = std::sync::mpsc::sync_channel(64);
        ctrl.handle(Request::Subscribe, Some((1, &tx)));
        let Response::State { state } = ctrl.handle(Request::GetState, None) else { panic!("durum gelmedi") };
        assert!(state.conflicts.iter().any(|c| c.pid == pid), "calisan arac uyarida olmali: {:?}", state.conflicts);

        let _ = child.kill();
        let _ = child.wait();
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut cleared = false;
        while let Ok(msg) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            if let ServerMessage::Event { event: Event::Conflicts { conflicts } } = msg
                && conflicts.iter().all(|c| c.pid != pid)
            {
                cleared = true;
                break;
            }
        }
        assert!(cleared, "arac kapaninca bos liste duyurulmali");
        assert!(ctrl.snapshot().conflicts.iter().all(|c| c.pid != pid));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancelled_site_ping_holds_slot_until_workers_exit() {
        let (ctrl, _rx) = Controller::new(std::env::temp_dir(), false);
        let job = ctrl.prepare_measurement(Request::SitePing, 10).unwrap();
        ctrl.unsubscribe(10);
        assert!(ctrl.prepare_measurement(Request::SitePing, 11).is_err());
        drop(job);
        assert!(ctrl.prepare_measurement(Request::SitePing, 11).is_ok());
    }

    #[test]
    fn method_search_is_owned_by_the_requesting_connection() {
        let (ctrl, _rx) = Controller::new(std::env::temp_dir(), false);
        let Measurement::Search(cancel) = ctrl.prepare_measurement(Request::FindMethod, 10).unwrap() else { unreachable!() };
        assert!(ctrl.prepare_measurement(Request::FindMethod, 11).is_err());
        ctrl.unsubscribe(11);
        assert!(!cancel.load(Ordering::SeqCst));
        ctrl.unsubscribe(10);
        assert!(cancel.load(Ordering::SeqCst));
        assert!(ctrl.prepare_measurement(Request::FindMethod, 11).is_err());
        drop(cancel);
        let Measurement::Search(next) = ctrl.prepare_measurement(Request::FindMethod, 11).unwrap() else { unreachable!() };
        ctrl.unsubscribe(10);
        assert!(!next.load(Ordering::SeqCst));
        ctrl.shutdown();
        assert!(next.load(Ordering::SeqCst));
    }

    #[test]
    fn find_method_handles_offline_unblocked_and_winning_method() {
        use shared::ipc::MethodTrial;

        let dir = std::env::temp_dir().join(format!("gdpi3-find-method-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let prev = std::env::var_os("GDPI3_DATA_DIR");
        // SAFETY: Bu test dizisinde GDPI3_DATA_DIR yalnizca burada degistirilir.
        unsafe { std::env::set_var("GDPI3_DATA_DIR", &dir) };

        // 1. Internet yok: hata doner, yontem degismez.
        let (offline, _rx) = Controller::with_searcher(
            dir.clone(),
            false,
            Arc::new(|_, _, _, _| Ok(search::Outcome { baseline: 0, online: false, trials: Vec::new() })),
        );
        let r = offline.handle(Request::FindMethod, None);
        assert!(matches!(&r, Response::Error { message } if message.contains("İnternet") || message.contains("internet")), "{r:?}");
        assert_eq!(offline.config().method, "default");

        // 2. Engel yoksa yontem degismez; aday denemeleri kayda yazilmaz.
        let (open, _rx) = Controller::with_searcher(
            dir.clone(),
            false,
            Arc::new(|_, _, _, _| {
                Ok(search::Outcome {
                    baseline: 3,
                    online: true,
                    trials: vec![
                        MethodTrial { id: "default".into(), name: "Varsayılan".into(), opened: 2, total: 3, ms: Some(50) },
                        MethodTrial { id: "fixedttl".into(), name: "Sabit TTL".into(), opened: 3, total: 3, ms: Some(80) },
                    ],
                })
            }),
        );
        let Response::MethodSearch { best, blocked, .. } = open.handle(Request::FindMethod, None) else { panic!("sonuc yok") };
        assert!(!blocked);
        assert!(best.is_none(), "engel yoksa yontem secilmemeli: {best:?}");
        assert_eq!(open.config().method, "default");
        assert_eq!(store::load_config().method, "default");

        // 3. Engel var: en iyi yontem secilir, kaydedilir ve abonelere duyurulur.
        let (ctrl, _rx) = Controller::with_searcher(
            dir.clone(),
            false,
            Arc::new(|_, _, _, _| {
                Ok(search::Outcome {
                    baseline: 0,
                    online: true,
                    trials: vec![
                        MethodTrial { id: "default".into(), name: "Varsayılan".into(), opened: 0, total: 3, ms: None },
                        MethodTrial { id: "fakesplit5".into(), name: "Bölünmüş sahte".into(), opened: 3, total: 3, ms: Some(90) },
                    ],
                })
            }),
        );
        let (tx, rx) = std::sync::mpsc::sync_channel(16);
        ctrl.handle(Request::Subscribe, Some((1, &tx)));
        let Response::MethodSearch { best, blocked, results } = ctrl.handle(Request::FindMethod, None) else { panic!("sonuc yok") };
        assert!(blocked);
        assert_eq!(best.as_deref(), Some("fakesplit5"));
        assert_eq!(results.len(), 2);
        assert_eq!(ctrl.config().method, "fakesplit5");
        assert_eq!(store::load_config().method, "fakesplit5");
        assert!(matches!(rx.try_recv(), Ok(ServerMessage::Event { event: Event::Config { config } }) if config.method == "fakesplit5"));

        // 4. Arama surerken ikinci istek reddedilir.
        ctrl.searching.store(true, Ordering::SeqCst);
        let busy = ctrl.handle(Request::FindMethod, None);
        ctrl.searching.store(false, Ordering::SeqCst);
        assert!(matches!(&busy, Response::Error { .. }), "{busy:?}");

        // 4b. Arama surerken "Baglan": ikinci motor acilmaz, arama bitince baglanilir.
        let seen = Arc::new(Mutex::new(Vec::new()));
        let slot: Arc<Mutex<Weak<Controller>>> = Arc::new(Mutex::new(Weak::new()));
        let (during, _rx) = Controller::with_searcher(
            dir.clone(),
            false,
            Arc::new({
                let (seen, slot) = (seen.clone(), slot.clone());
                move |_, _, _, _| {
                    let ctrl = slot.lock().unwrap().upgrade().unwrap();
                    assert_eq!(ctrl.handle(Request::Connect, None), Response::Ok);
                    seen.lock().unwrap().push(ctrl.snapshot().engine.state);
                    Err("arama yarıda kaldı".into())
                }
            }),
        );
        *slot.lock().unwrap() = Arc::downgrade(&during);
        assert!(matches!(during.handle(Request::FindMethod, None), Response::Error { .. }));
        assert_eq!(*seen.lock().unwrap(), [EngineState::Starting], "arama surerken yalnizca siraya alinir");
        // Test klasorunde WinDivert yok: baglanma denendi ve hata verdi (Starting'de takilmadi).
        assert_eq!(during.snapshot().engine.state, EngineState::Error);
        during.disconnect();

        // 5. Baz korumasi: yontemsizden daha az site acan yontem secilmez.
        store::save_config(&AppConfig::default()).unwrap();
        let (worse, _rx) = Controller::with_searcher(
            dir.clone(),
            false,
            Arc::new(|_, _, _, _| {
                Ok(search::Outcome {
                    baseline: 2,
                    online: true,
                    trials: vec![
                        MethodTrial { id: "default".into(), name: "Varsayılan".into(), opened: 0, total: 3, ms: None },
                        MethodTrial { id: "fakesplit5".into(), name: "Bölünmüş sahte".into(), opened: 1, total: 3, ms: Some(70) },
                    ],
                })
            }),
        );
        let Response::MethodSearch { best, blocked, .. } = worse.handle(Request::FindMethod, None) else { panic!("sonuc yok") };
        assert!(blocked);
        assert!(best.is_none(), "bazdan kotu yontem secilmemeli: {best:?}");
        assert_eq!(worse.config().method, "default");

        unsafe {
            match prev {
                Some(v) => std::env::set_var("GDPI3_DATA_DIR", v),
                None => std::env::remove_var("GDPI3_DATA_DIR"),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tcp_dns_fallback_requires_a_preset() {
        assert!(encrypted_tcp_dns_redirect("custom").is_none());
        let redirect = encrypted_tcp_dns_redirect("cloudflare").unwrap();
        assert_eq!(redirect.v4, Some(([1, 1, 1, 1], 53)));
    }
}
