//! Mac motor hizmetinin durumu. Istekler Windows servisindekiyle ayni (`shared::ipc`); farki
//! motor: WinDivert yerine yerel proxy + PAC dosyasi + sistem proxy ayari.
//!
//! Baglan: proxy baslar, PAC listedeki siteleri ona yonlendirir, sistem proxy'si PAC'i gosterir.
//! Kes: sistem ayari eski haline doner, proxy durur. Ayar degisince (yontem, liste, DNS) acik
//! baglanti yerinde guncellenir; PAC adresi her degisiklikte yeni surum numarasi alir ki
//! tarayicilar eski dosyayi onbellekten okumasin.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use dnsclient::doh::DohClient;
use dnsclient::failover::{DnsHealth, Failover, HealthCallback, Server};
use proxy::pac::PacScope;
use proxy::{DohResolver, Options, Proxy, Resolve, SystemResolver, UdpResolver, presets};
use shared::config::{ActiveDns, AdblockLevel, AppConfig, UpdateChannel, UpdateMode};
use shared::ipc::{EngineState, EngineStatus, Event, Request, Response, ServerMessage, StateSnapshot, StatsSnapshot};
use shared::t;
use shared::update::{UpdateState, UpdateStatus, Version};

use crate::adblock::AdBlocker;
use crate::sysproxy::SystemProxy;
use crate::webguard::WebGuard;
use crate::{error, info, search, updates, warn};

/// Kendiliginden guncelleme denetimi en sik bu kadar arayla.
const UPDATE_INTERVAL_MS: u64 = 6 * 3600 * 1000;

const RUNNING_BYPASS: &str = "dpi";
const RUNNING_ADS: &str = "reklam";

pub struct Controller {
    inner: Mutex<Inner>,
    ads: Arc<AdBlocker>,
    guard: Arc<WebGuard>,
    me: Weak<Controller>,
    data_dir: PathBuf,
    /// Tercih edilen proxy portu (0: rastgele; testler).
    port: u16,
    /// "En iyi yontemi bul" istekleri (testlerde sahte).
    fetch: Arc<search::Fetch>,
    bench_cancel: Arc<std::sync::atomic::AtomicBool>,
    /// Her hiz testi kendi bayragini alir: iptal edilen eski is parcaciklari yeni testi etkilemez.
    ping_cancel: Mutex<Arc<std::sync::atomic::AtomicBool>>,
    search_cancel: Arc<std::sync::atomic::AtomicBool>,
    searching: std::sync::atomic::AtomicBool,
}

struct Inner {
    config: AppConfig,
    /// Istenenler: engel asma (ana dugme) ve reklam engelleyici. Biri bile aciksa proxy calisir.
    bypass: bool,
    ads: bool,
    status: EngineStatus,
    proxy: Option<Proxy>,
    sys: Box<dyn SystemProxy>,
    pac_version: u64,
    /// Kacinci baglanti: eski cozucunun gec gelen saglik bildirimi yok sayilir.
    session: u64,
    subscribers: Vec<(u64, SyncSender<ServerMessage>)>,
    update: UpdateStatus,
    /// Elle kurulum icin disk goruntusu (imzali paket yoksa). Android'de yok.
    #[cfg_attr(target_os = "android", allow(dead_code))]
    update_url: Option<String>,
    /// Indirilip imzasi dogrulanmis paket.
    prepared: Option<updates::Prepared>,
    /// Denetim ya da indirme suruyor.
    update_busy: bool,
}

impl Inner {
    /// Engel asma kapaliyken (yalnizca reklam engelleyici) hicbir sitenin ilk mesajina dokunulmaz.
    fn scope(&self) -> engine::Scope {
        if self.bypass { proxy_scope(&self.config) } else { engine::Scope::default() }
    }

    fn announce(&mut self) {
        let ads = t!("Reklam engelleyici açık", "Ad blocker is on");
        let (title, detail) = match (self.bypass, self.ads) {
            (false, _) => (ads, "DPI UI".to_owned()),
            (true, true) => (t!("Korumalı", "Protected"), ads),
            (true, false) => (t!("Korumalı", "Protected"), format!("{} · {}", active_method(&self.config).label(shared::i18n::english()), self.config.active_dns().display_name())),
        };
        self.sys.announce(&title, &detail);
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn broadcast(inner: &mut Inner, event: Event) {
    let msg = ServerMessage::Event { event };
    // Dolu kuyruk (yavas istemci) mesaji kaybeder ama hizmeti bekletmez; kopan cikarilir.
    inner.subscribers.retain(|(_, tx)| !matches!(tx.try_send(msg.clone()), Err(std::sync::mpsc::TrySendError::Disconnected(_))));
}

/// Secili Mac yontemi (bos/bilinmeyen kimlikte varsayilan).
pub fn active_method(cfg: &AppConfig) -> &'static presets::Method {
    presets::method_or_default(&cfg.proxy_method)
}

fn resolver(cfg: &AppConfig, on_health: Option<HealthCallback>) -> Result<Arc<dyn Resolve>, String> {
    let fallback = cfg.dns.fallback_to_system;
    Ok(match cfg.active_dns() {
        ActiveDns::Off => Arc::new(SystemResolver),
        ActiveDns::Encrypted { url, bootstrap, .. } => {
            let mut servers: Vec<Box<dyn Server>> = vec![Box::new(DohClient::new(&url, &bootstrap)?)];
            if let Some(b) = shared::dns::backup_for(&url) {
                servers.push(Box::new(DohClient::new(b.doh_url, &b.bootstrap())?));
            }
            Arc::new(DohResolver::with_servers(Failover::new(servers, on_health), fallback))
        }
        ActiveDns::Redirect { v4, v6, .. } => {
            let servers: Vec<SocketAddr> =
                v4.map(|(a, p)| SocketAddr::from((a, p))).into_iter().chain(v6.map(|(a, p)| SocketAddr::from((a, p)))).collect();
            Arc::new(UdpResolver::new(servers, fallback)?)
        }
    })
}

/// PAC'in proxy'ye yonlendirecegi siteler (Windows'taki kapsamla ayni kural).
/// Proxy'nin ilk mesaji parcalayacagi siteler (ortam degiskeniyle her seyini proxy'ye veren
/// uygulamalarda listede olmayanlara dokunulmaz). Ogrenme yok.
pub fn proxy_scope(cfg: &AppConfig) -> engine::Scope {
    let mut scope = cfg.build_scope(Vec::<String>::new());
    scope.learning = false;
    scope
}

pub fn pac_scope(cfg: &AppConfig) -> PacScope {
    let cats: Vec<&str> = cfg.scope.categories.iter().map(String::as_str).collect();
    let mut targets: Vec<String> = Vec::new();
    if !cats.is_empty() {
        targets.extend(engine::scope::builtin_targets(&cats).map(str::to_owned));
    }
    targets.extend(cfg.scope.targets.iter().cloned());
    PacScope { all: cfg.scope.mode == engine::ScopeMode::All, targets, exclude: cfg.scope.excluded.clone() }
}

impl Controller {
    pub fn new(config: AppConfig, sys: Box<dyn SystemProxy>, data_dir: PathBuf, port: u16) -> Arc<Self> {
        #[cfg(not(target_os = "android"))]
        let fetch = search::curl;
        #[cfg(target_os = "android")]
        let fetch = search::native;
        Self::with_fetch(config, sys, data_dir, port, Arc::new(fetch))
    }

    /// `fetch`: yontem aramasinin istekleri (testlerde gercek siteler yerine sahte).
    pub fn with_fetch(config: AppConfig, sys: Box<dyn SystemProxy>, data_dir: PathBuf, port: u16, fetch: Arc<search::Fetch>) -> Arc<Self> {
        let ads = AdBlocker::new(data_dir.join("adblock"));
        ads.set_options(&config.adblock);
        let guard = WebGuard::new(ads.clone());
        Arc::new_cyclic(|me| Controller {
            ads,
            guard,
            inner: Mutex::new(Inner {
                status: EngineStatus { method_name: active_method(&config).label(shared::i18n::english()).into(), dns_name: config.active_dns().display_name(), ..Default::default() },
                config,
                bypass: false,
                ads: false,
                proxy: None,
                sys,
                pac_version: 0,
                session: 0,
                subscribers: Vec::new(),
                update: UpdateStatus::default(),
                update_url: None,
                prepared: None,
                update_busy: false,
            }),
            me: me.clone(),
            data_dir,
            port,
            fetch,
            bench_cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            ping_cancel: Mutex::new(Arc::new(std::sync::atomic::AtomicBool::new(false))),
            search_cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            searching: std::sync::atomic::AtomicBool::new(false),
        })
    }

    pub fn config(&self) -> AppConfig {
        self.inner.lock().unwrap().config.clone()
    }

    pub fn status(&self) -> EngineStatus {
        self.inner.lock().unwrap().status.clone()
    }

    /// Durum; hizmet o an mesgulse (baglaniyor) beklemeden `None`. Android'de Java'nin ana is
    /// parcacigi icin: baglanma o is parcacigindaki VPN hizmetini bekler.
    pub fn try_status(&self) -> Option<EngineStatus> {
        self.inner.try_lock().ok().map(|i| i.status.clone())
    }

    /// Calisan proxy'nin adresi (testler ve tanilama).
    pub fn proxy_addr(&self) -> Option<SocketAddr> {
        self.inner.lock().unwrap().proxy.as_ref().map(Proxy::local_addr)
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub fn arm_bench(&self) {
        self.bench_cancel.store(false, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub fn arm_ping(&self) {
        *self.ping_cancel.lock().unwrap() = Arc::new(std::sync::atomic::AtomicBool::new(false));
    }

    fn ping_flag(&self) -> Arc<std::sync::atomic::AtomicBool> {
        self.ping_cancel.lock().unwrap().clone()
    }

    fn cancel_ping(&self) {
        self.ping_flag().store(true, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub fn arm_search(&self) {
        if !self.searching.load(std::sync::atomic::Ordering::SeqCst) {
            self.search_cancel.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }

    pub fn unsubscribe(&self, id: u64) {
        use std::sync::atomic::Ordering;
        self.bench_cancel.store(true, Ordering::SeqCst);
        self.cancel_ping();
        self.search_cancel.store(true, Ordering::SeqCst);
        self.inner.lock().unwrap().subscribers.retain(|(i, _)| *i != id);
    }

    pub fn handle(&self, req: Request, client: Option<(u64, &SyncSender<ServerMessage>)>) -> Response {
        match req {
            Request::Hello { client, protocol } => {
                info!("İstemci bağlandı: {client} (protokol {protocol}).");
                Response::Hello { service_version: shared::VERSION.into(), protocol: shared::ipc::PROTOCOL_VERSION }
            }
            Request::GetState => Response::State { state: Box::new(self.snapshot()) },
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
            // Mac motoru (PAC ile yalnizca listedeki siteler) ogrenme yapmaz.
            Request::ForgetLearned { .. } | Request::ClearLearned => Response::Ok,
            Request::GetLogs => Response::Logs { lines: crate::log::lines() },
            Request::BenchDns => {
                let (results, cancelled) = crate::bench::run_all_cancellable(&self.bench_cancel);
                Response::DnsBench { results, cancelled }
            }
            Request::CancelBench => {
                self.bench_cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                Response::Ok
            }
            Request::SitePing => {
                let cfg = self.config();
                let cancel = self.ping_flag();
                let (results, cancelled) = crate::siteping::run(&cfg, &cancel, self.proxy_addr());
                Response::SitePing {
                    results,
                    method_name: active_method(&cfg).label(shared::i18n::english()).into(),
                    dns_name: cfg.active_dns().display_name(),
                    cancelled,
                }
            }
            Request::CancelSitePing => {
                self.cancel_ping();
                Response::Ok
            }
            Request::FindMethod => self.find_method(),
            Request::GetAdblock => Response::Adblock { status: self.ads.status() },
            Request::SetAdblock { on } => match self.set_adblock(on) {
                Ok(()) => Response::Ok,
                Err(message) => Response::Error { message },
            },
            Request::CheckUpdate { forced } => {
                self.check_update(forced);
                Response::Ok
            }
            Request::InstallUpdate => match self.install_update(false) {
                Ok(()) => Response::Ok,
                Err(message) => Response::Error { message },
            },
        }
    }

    pub fn snapshot(&self) -> StateSnapshot {
        let inner = self.inner.lock().unwrap();
        StateSnapshot {
            service_version: shared::VERSION.into(),
            engine: inner.status.clone(),
            config: inner.config.clone(),
            learned: Vec::new(),
            conflicts: Vec::new(),
            update: inner.update.clone(),
        }
    }

    fn stats(&self) -> StatsSnapshot {
        let inner = self.inner.lock().unwrap();
        let Some(p) = inner.proxy.as_ref() else { return StatsSnapshot::default() };
        let s = p.stats();
        StatsSnapshot { bypassed: s.desynced, untouched: s.accepted.saturating_sub(s.desynced), engine_errors: s.failed, ..Default::default() }
    }

    fn pac_url(inner: &Inner, addr: SocketAddr) -> String {
        format!("http://{addr}{}?v={}", proxy::PAC_PATH, inner.pac_version)
    }

    /// Engel asmayi acar.
    pub fn connect(&self) -> Result<(), String> {
        let mut inner = self.inner.lock().unwrap();
        inner.bypass = true;
        self.apply(&mut inner, false)
    }

    /// Engel asmayi kapatir; reklam engelleyici aciksa calismaya devam eder.
    pub fn disconnect(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.bypass = false;
        let _ = self.apply(&mut inner, false);
    }

    /// Reklam engelleyiciyi acar/kapatir; engel asmaya dokunmaz. Acilamazsa secim kaydedilmez.
    pub fn set_adblock(&self, on: bool) -> Result<(), String> {
        let mut inner = self.inner.lock().unwrap();
        inner.ads = on;
        self.apply(&mut inner, false)?;
        self.remember_adblock(&mut inner, on);
        Ok(())
    }

    fn remember_adblock(&self, inner: &mut Inner, on: bool) {
        if inner.config.adblock.enabled == on {
            return;
        }
        inner.config.adblock.enabled = on;
        if let Err(e) = crate::store::save_config(&self.data_dir, &inner.config) {
            warn!("Reklam engelleyici seçimi kaydedilemedi: {e}");
        }
        let config = Box::new(inner.config.clone());
        broadcast(inner, Event::Config { config });
    }

    /// Uygulama ya da telefon acildi: "Acilista otomatik baglan" ve reklam engelleyici secimine
    /// gore baslar. `bypass`: ayar kapali olsa da engel asma istendi (hizli ayar, her zaman acik
    /// VPN). Acilacak bir sey yoksa `false`.
    pub fn resume(&self, bypass: bool) -> bool {
        let mut inner = self.inner.lock().unwrap();
        inner.bypass |= bypass || inner.config.auto_connect;
        inner.ads |= inner.config.adblock.enabled;
        let wanted = inner.bypass || inner.ads;
        if wanted {
            let _ = self.apply(&mut inner, false);
        }
        wanted
    }

    /// Surec oldurulup geri geldi: oldurulmeden onceki hal (ayardaki acilis secimi degil) surer.
    /// Acik bir sey yoktuysa `false`.
    pub fn restore(&self) -> bool {
        let last = std::fs::read_to_string(self.running_file()).unwrap_or_default();
        let mut inner = self.inner.lock().unwrap();
        inner.bypass |= last.contains(RUNNING_BYPASS);
        inner.ads |= last.contains(RUNNING_ADS);
        let wanted = inner.bypass || inner.ads;
        if wanted {
            let _ = self.apply(&mut inner, false);
        }
        wanted
    }

    fn running_file(&self) -> PathBuf {
        self.data_dir.join("running")
    }

    /// Acik olanlari `restore` icin yazar; duzgun kapanista dosya kalmaz.
    fn remember_running(&self, inner: &Inner) {
        let names: Vec<&str> = [(inner.bypass, RUNNING_BYPASS), (inner.ads, RUNNING_ADS)].into_iter().filter(|(on, _)| *on).map(|(_, n)| n).collect();
        let _ = if names.is_empty() { std::fs::remove_file(self.running_file()) } else { std::fs::write(self.running_file(), names.join(" ")) };
    }

    /// Ikisini de kapatir. `by_user`: kullanici bildirimden kapatti, reklam engelleyici secimi de
    /// kapanir; degilse (VPN'i sistem geri aldi) bir sonraki acilista kaldigi yerden surer.
    pub fn stop_all(&self, by_user: bool) {
        let mut inner = self.inner.lock().unwrap();
        (inner.bypass, inner.ads) = (false, false);
        let _ = self.apply(&mut inner, false);
        if by_user {
            self.remember_adblock(&mut inner, false);
        }
    }

    /// Proxy'yi istenenlere gore baslatir, yerinde gunceller (baglantilar kopmaz) ya da kapatir.
    /// `restart`: cozucu degisti, bastan kurulmali.
    fn apply(&self, inner: &mut Inner, restart: bool) -> Result<(), String> {
        let was = (inner.status.state, inner.status.ad_blocking);
        let wanted = inner.bypass || inner.ads;
        let mut result = Ok(());
        if wanted && (restart || inner.proxy.is_none()) {
            result = self.start(inner);
        } else if wanted {
            let (scope, filter) = (inner.scope(), self.ad_filter(inner.ads));
            let proxy = inner.proxy.as_ref().unwrap();
            proxy.set_scope(Some(scope));
            proxy.set_filter(filter);
            proxy.set_guard(self.page_guard(inner.ads, &inner.config));
            inner.announce();
        }
        let failed_bypass = result.is_err() && inner.bypass;
        if let Err(message) = &result {
            error!("Bağlanılamadı: {message}");
            (inner.bypass, inner.ads) = (false, false);
        }
        if !wanted || result.is_err() {
            Self::stop(inner);
        }
        if !inner.ads {
            self.ads.save_total();
        }
        let same = !restart && was.0 == EngineState::On && inner.bypass;
        inner.status = EngineStatus {
            state: if inner.bypass { EngineState::On } else if failed_bypass { EngineState::Error } else { EngineState::Off },
            since_ms: if same { inner.status.since_ms } else { inner.bypass.then(now_ms) },
            message: if same { inner.status.message.clone() } else { result.as_ref().err().filter(|_| failed_bypass).cloned() },
            ad_blocking: inner.ads,
            ..Self::names(&inner.config)
        };
        if was != (inner.status.state, inner.status.ad_blocking) {
            self.remember_running(inner);
            info!("Engel aşma: {:?}, reklam engelleyici: {}.", inner.status.state, if inner.ads { "açık" } else { "kapalı" });
        }
        let status = inner.status.clone();
        broadcast(inner, Event::Engine { status });
        result
    }

    fn names(cfg: &AppConfig) -> EngineStatus {
        EngineStatus {
            method_name: active_method(cfg).label(shared::i18n::english()).into(),
            dns_name: cfg.active_dns().display_name(),
            ..Default::default()
        }
    }

    fn start(&self, inner: &mut Inner) -> Result<(), String> {
        if let Some(p) = inner.proxy.take() {
            p.stop();
        }
        inner.session += 1;
        let (me, session) = (self.me.clone(), inner.session);
        let on_health: HealthCallback = Arc::new(move |h| {
            if let Some(ctrl) = me.upgrade() {
                ctrl.dns_health(session, h);
            }
        });
        let resolver = resolver(&inner.config, Some(on_health))?;
        let desync = active_method(&inner.config).desync();
        let mut opts = Options::new(self.port, desync.clone(), resolver.clone());
        let proxy = match Proxy::start(opts) {
            Ok(p) => p,
            Err(e) if self.port != 0 => {
                // Port baska bir uygulamada: rastgele porta gec (PAC adresi onu gosterir).
                warn!("{} portu kullanılamadı ({e}); rastgele port deneniyor.", self.port);
                opts = Options::new(0, desync, resolver);
                Proxy::start(opts).map_err(|e| t!("Proxy başlatılamadı: {e}", "Couldn't start the proxy: {e}"))?
            }
            Err(e) => return Err(t!("Proxy başlatılamadı: {e}", "Couldn't start the proxy: {e}")),
        };
        let addr = proxy.local_addr();
        proxy.set_pac(Some(proxy::pac::script(addr, &pac_scope(&inner.config))));
        proxy.set_scope(Some(inner.scope()));
        proxy.set_filter(self.ad_filter(inner.ads));
        self.guard.set_proxy(addr);
        proxy.set_guard(self.page_guard(inner.ads, &inner.config));
        inner.pac_version += 1;
        let url = Self::pac_url(inner, addr);
        inner.proxy = Some(proxy);
        inner.announce();
        inner.sys.enable(&url, addr).map_err(|e| t!("Sistem proxy ayarı yapılamadı: {e}", "Couldn't set the system proxy: {e}"))?;
        info!("Proxy açık: {addr}, yöntem {}, PAC {url}", active_method(&inner.config).id);
        Ok(())
    }

    /// Reklam engelleme aciksa proxy'nin suzgeci. Liste ilk acilista yuklenir, eskiyse arka
    /// planda yenilenir.
    fn ad_filter(&self, on: bool) -> Option<proxy::HostFilter> {
        on.then(|| {
            self.ads.activate();
            let ads = self.ads.clone();
            // Port 80'de sayfa uyarisi cikar; ayrica bildirim gelmesin.
            Arc::new(move |host: &str, port: u16| ads.check(host, port != 80)) as proxy::HostFilter
        })
    }

    /// Sifresiz sayfalarin korumasi: tehlikeli site uyarisi, en yuksek seviyede https'e gecme.
    fn page_guard(&self, on: bool, cfg: &AppConfig) -> Option<proxy::PageGuard> {
        self.guard.set_https_first(cfg.adblock.level == AdblockLevel::Max);
        (on && cfg.adblock.level != AdblockLevel::Low).then(|| {
            let guard = self.guard.clone();
            Arc::new(move |r: &proxy::PageRequest<'_>| guard.answer(r)) as proxy::PageGuard
        })
    }

    /// Bildirimdeki "Yine de ac": site uygulama kapanana kadar engellenmez.
    pub fn allow_for_now(&self, host: &str) {
        info!("Kullanıcı izin verdi: engellenen site bu oturumda açılabilir.");
        self.ads.allow_for_now(host);
    }

    /// Sifreli DNS'in durumu degisti: bagliyken ana ekranda uyari gosterilir ya da kalkar.
    fn dns_health(&self, session: u64, health: DnsHealth) {
        let mut inner = self.inner.lock().unwrap();
        if inner.session != session || inner.status.state != EngineState::On {
            return;
        }
        let fallback = inner.config.dns.fallback_to_system;
        if health == DnsHealth::Ok {
            info!("Şifreli DNS yeniden erişilebilir.");
            inner.status.message = None;
        } else {
            warn!("Şifreli DNS kullanılamıyor ({health:?}); sistem DNS'ine düşme: {fallback}.");
            inner.status.message = Some(shared::dns::trouble_message(health == DnsHealth::Intercepted, fallback));
        }
        let status = inner.status.clone();
        broadcast(&mut inner, Event::Engine { status });
    }

    fn stop(inner: &mut Inner) {
        if let Err(e) = inner.sys.disable() {
            error!("Sistem proxy ayarı geri alınamadı: {e}");
        }
        if let Some(p) = inner.proxy.take() {
            p.stop();
        }
    }

    pub fn set_config(&self, new: AppConfig) -> Result<(), String> {
        let mut new = new.sanitized();
        new.validate()?;
        // Anahtari yalnizca `set_adblock` cevirir (VPN'i de acip kapatir).
        new.adblock.enabled = self.config().adblock.enabled;
        if !new.proxy_method.is_empty() && presets::method(&new.proxy_method).is_none() {
            return Err(t!("Seçili yöntem bulunamadı.", "The selected method wasn't found."));
        }
        new.proxy_method = active_method(&new).id.to_owned();
        crate::store::save_config(&self.data_dir, &new).map_err(|e| t!("Ayar kaydedilemedi: {e}", "Couldn't save the settings: {e}"))?;
        shared::i18n::set(new.language);

        let mut inner = self.inner.lock().unwrap();
        let old = std::mem::replace(&mut inner.config, new.clone());
        broadcast(&mut inner, Event::Config { config: Box::new(new.clone()) });

        self.ads.set_options(&new.adblock);
        let running = inner.proxy.is_some();
        let dns_changed = old.active_dns() != new.active_dns() || old.dns.fallback_to_system != new.dns.fallback_to_system;
        if running && dns_changed {
            // Cozucu proxy'yle birlikte kurulur: yeniden baslat.
            return self.apply(&mut inner, true);
        }
        if running {
            let proxy = inner.proxy.as_ref().unwrap();
            if old.adblock.level != new.adblock.level {
                proxy.set_guard(self.page_guard(inner.ads, &new));
            }
            if active_method(&old).id != active_method(&new).id {
                proxy.set_desync(active_method(&new).desync());
                info!("Yöntem değişti: {}", active_method(&new).id);
            }
            if pac_scope(&old) != pac_scope(&new) {
                let addr = proxy.local_addr();
                proxy.set_pac(Some(proxy::pac::script(addr, &pac_scope(&new))));
                proxy.set_scope(Some(inner.scope()));
                inner.pac_version += 1;
                let url = Self::pac_url(&inner, addr);
                if let Err(e) = inner.sys.enable(&url, addr) {
                    warn!("Yeni PAC adresi sisteme yazılamadı: {e}");
                }
            }
        }
        inner.status = EngineStatus { state: inner.status.state, since_ms: inner.status.since_ms, message: inner.status.message.clone(), ad_blocking: inner.status.ad_blocking, ..Self::names(&new) };
        inner.announce();
        let status = inner.status.clone();
        broadcast(&mut inner, Event::Engine { status });
        Ok(())
    }

    /// Yontemleri bu hatta dener; engel varsa en iyisini secip kaydeder.
    pub fn find_method(&self) -> Response {
        use std::sync::atomic::Ordering;
        if self.searching.swap(true, Ordering::SeqCst) {
            return Response::Error {
                message: t!("Yöntem araması zaten sürüyor.", "A method search is already running."),
            };
        }
        let result = self.run_find_method();
        self.searching.store(false, Ordering::SeqCst);
        result
    }

    fn run_find_method(&self) -> Response {
        use std::sync::atomic::Ordering;
        let cfg = self.config();
        let resolver = match resolver(&cfg, None) {
            Ok(r) => r,
            Err(message) => return Response::Error { message },
        };
        let out = search::run(resolver, self.fetch.clone(), shared::i18n::english());
        if self.search_cancel.load(Ordering::SeqCst) {
            return Response::Error { message: t!("Yöntem araması durduruldu.", "Method search stopped.") };
        }
        let summary: Vec<String> = out.trials.iter().map(|t| format!("{} {}/{}", t.id, t.opened, t.total)).collect();
        info!("Yöntem araması: yöntemsiz {}/{}, {}", out.baseline, search::TARGETS.len(), summary.join(", "));
        if !out.online && out.baseline == 0 && out.best().is_none() {
            return Response::Error { message: t!("İnternete ulaşılamadı; bağlantını kontrol et.", "Couldn't reach the internet; check your connection.") };
        }
        let blocked = out.blocked();
        // Baz korumasi: yontemsiz halden daha az site acan yontem secilmez.
        let best = if blocked {
            out.best().filter(|t| t.opened >= out.baseline).map(|t| t.id.clone())
        } else {
            None
        };
        if let Some(id) = &best {
            let mut c = cfg;
            c.proxy_method = id.clone();
            if let Err(message) = self.set_config(c) {
                return Response::Error { message };
            }
        }
        Response::MethodSearch { best, blocked, results: out.trials }
    }

    fn set_update(&self, state: UpdateState, finished: bool) {
        let mut inner = self.inner.lock().unwrap();
        if finished && !matches!(state, UpdateState::Failed { .. }) {
            inner.update.checked_at_ms = Some(now_ms());
        }
        inner.update.state = state;
        let status = inner.update.clone();
        broadcast(&mut inner, Event::Update { status });
    }

    /// Guncellemeyi arka planda denetler; imzali paket varsa indirip dogrular ve "Otomatik
    /// yukle" aciksa hemen kurar. Sonuc `Event::Update` olarak gider.
    pub fn check_update(&self, forced: bool) {
        let (mode, channel) = {
            let mut inner = self.inner.lock().unwrap();
            if inner.update_busy || matches!(inner.update.state, UpdateState::Installing { .. }) {
                return;
            }
            let last = inner.update.checked_at_ms;
            if !forced && (inner.config.updates == UpdateMode::Off || last.is_some_and(|t| now_ms().saturating_sub(t) < UPDATE_INTERVAL_MS)) {
                return;
            }
            inner.update_busy = true;
            (inner.config.updates, inner.config.update_channel)
        };
        let Some(me) = self.me.upgrade() else { return };
        self.set_update(UpdateState::Checking, false);
        std::thread::spawn(move || {
            let result = me.find_update(channel == UpdateChannel::Beta);
            me.inner.lock().unwrap().update_busy = false;
            match result {
                Ok(ready @ UpdateState::Ready { .. }) if mode == UpdateMode::Auto && me.inner.lock().unwrap().prepared.is_some() => {
                    if let Err(e) = me.install_update(true) {
                        // Kendiliginden kurulamadi (orn. klasor yazilamiyor): elle kurulum icin hazir.
                        warn!("Güncelleme kendiliğinden kurulamadı: {e}");
                        me.set_update(ready, true);
                    }
                }
                Ok(state) => me.set_update(state, true),
                Err(message) => {
                    warn!("Güncelleme denetlenemedi: {message}");
                    me.set_update(UpdateState::Failed { message }, true)
                }
            }
        });
    }

    #[cfg(not(target_os = "android"))]
    fn find_update(&self, beta: bool) -> Result<UpdateState, String> {
        let current = Version::parse(shared::VERSION).expect("surum");
        let found = match updates::fetch() {
            Ok(list) => updates::pick(&current, &list, beta),
            Err(e) => {
                warn!("Sürüm listesi alınamadı ({e}); yayın akışına bakılıyor.");
                updates::pick_from_feed(&current, beta)?
            }
        };
        let Some(found) = found else {
            return Ok(UpdateState::UpToDate);
        };
        info!("Mac güncellemesi var: {} (şu an {current}).", found.version);
        let version = found.version.to_string();
        let ready = UpdateState::Ready { version: version.clone(), notes: found.notes.clone(), sha256: String::new() };
        let Some(signed) = &found.signed else {
            // Imzali paket yok: "Simdi yukle" disk goruntusunu tarayicida acar.
            let mut inner = self.inner.lock().unwrap();
            inner.update_url = found.dmg_url.clone();
            inner.prepared = None;
            return Ok(ready);
        };
        self.set_update(UpdateState::Downloading { version: version.clone(), percent: 0 }, false);
        let prepared = updates::prepare(&found, signed, &self.data_dir.join("update"))?;
        info!("Sürüm {version} indirildi ve imzası doğrulandı.");
        let sha256 = prepared.sha256.clone();
        let mut inner = self.inner.lock().unwrap();
        inner.update_url = found.dmg_url.clone();
        inner.prepared = Some(prepared);
        Ok(UpdateState::Ready { version, notes: found.notes, sha256 })
    }

    /// Android: imzali APK'yi bulur, indirir ve dogrular.
    #[cfg(target_os = "android")]
    fn find_update(&self, beta: bool) -> Result<UpdateState, String> {
        use crate::apk;
        let current = Version::parse(shared::VERSION).expect("surum");
        let found = match apk::fetch() {
            Ok(list) => apk::pick(&current, &list, beta),
            Err(e) => {
                warn!("Sürüm listesi alınamadı ({e}); yayın akışına bakılıyor.");
                apk::pick_from_feed(&current, beta)?
            }
        };
        let Some(found) = found else {
            return Ok(UpdateState::UpToDate);
        };
        info!("Android güncellemesi var: {} (şu an {current}).", found.version);
        let version = found.version.to_string();
        self.set_update(UpdateState::Downloading { version: version.clone(), percent: 0 }, false);
        let prepared = apk::prepare(&found, &self.data_dir.join("update"))?;
        info!("Sürüm {version} indirildi ve imzası doğrulandı.");
        let sha256 = prepared.sha256.clone();
        self.inner.lock().unwrap().prepared = Some(prepared);
        Ok(UpdateState::Ready { version, notes: found.notes, sha256 })
    }

    /// Android: hazir APK'yi sistemin paket yukleyicisine verir. Kurulunca Android uygulamayi
    /// kapatir; yeni surum acilista (telefon acilinca baslat aciksa) yeniden baglanir.
    #[cfg(target_os = "android")]
    pub fn install_update(&self, background: bool) -> Result<(), String> {
        let prepared = self.inner.lock().unwrap().prepared.clone();
        let Some(p) = prepared else {
            return Err(t!("Kurulacak güncelleme yok.", "There's no update to install."));
        };
        crate::apk::install(&p, !background)?;
        info!("Sürüm {} paket yükleyicisine verildi.", p.version);
        self.set_update(UpdateState::Installing { version: p.version.to_string() }, false);
        Ok(())
    }

    /// Android: paket yukleyicisi kurmadi (kullanici vazgecti ya da hata); "Simdi yukle" yeniden
    /// denenebilir.
    pub fn install_failed(&self, message: &str) {
        let ready = {
            let inner = self.inner.lock().unwrap();
            inner.prepared.as_ref().map(|p| UpdateState::Ready { version: p.version.to_string(), notes: String::new(), sha256: p.sha256.clone() })
        };
        warn!("Güncelleme kurulmadı: {message}");
        if let Some(state) = ready {
            self.set_update(state, false);
        }
    }

    /// Hazir paketi kurar: betik uygulama kapaninca yeni paketi yerine koyup yeniden acar.
    /// `background`: kendiliginden kurulum; uygulama menu cubugunda yeniden acilir.
    #[cfg(not(target_os = "android"))]
    pub fn install_update(&self, background: bool) -> Result<(), String> {
        let (prepared, url) = {
            let inner = self.inner.lock().unwrap();
            (inner.prepared.clone(), inner.update_url.clone())
        };
        let manual = |url: Option<String>, why: String| match url {
            Some(url) if !background => {
                // Kurulum paketi tarayicida iner; kullanici uygulamayi Uygulamalar'a surukler.
                let _ = std::process::Command::new("/usr/bin/open").arg(url).spawn();
                Ok(())
            }
            _ => Err(why),
        };
        let Some(p) = prepared else {
            return manual(url, t!("Kurulacak güncelleme yok.", "There's no update to install."));
        };
        let Some(bundle) = updates::bundle_path() else {
            return manual(url, t!("Uygulama paketi bulunamadı.", "Couldn't find the app bundle."));
        };
        if let Err(e) = updates::install(&p.zip, &self.data_dir.join("update"), &bundle, std::process::id(), background) {
            warn!("Kendiliğinden kurulamadı: {e}");
            return manual(url, e);
        }
        info!("Sürüm {} kuruluyor; uygulama kapanıp yeniden açılacak.", p.version);
        self.set_update(UpdateState::Installing { version: p.version.to_string() }, false);
        // Arayuz "kuruluyor" olayini gorup kapanir; kapanmazsa betik 30 sn sonra kapatir.
        Ok(())
    }
}
