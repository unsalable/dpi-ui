//! Pencere sureci: Slint arayuzu + servis durumunun ekrana yansitilmasi.
//! Tum ayar degisiklikleri servise gonderilir; ekran servisten gelen olaylarla guncellenir
//! (tek dogruluk kaynagi servis).

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use engine::presets;
use shared::config::{AdblockLevel, AppConfig, CustomDns, CustomDnsKind, DnsMode, UpdateMode};
use shared::i18n::{self, Language};
use shared::t;
use shared::update::{UpdateState, UpdateStatus};
use shared::ipc::{self, AdblockStatus, EngineState, EngineStatus, Event, LearnedHost, Request, Response, StateSnapshot};
// Android'de pencere winit'in degil, Slint'in Android katmaninin.
#[cfg(not(target_os = "android"))]
use slint::winit_030::{WinitWindowAccessor, winit};
use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};

use crate::client::{Client, Incoming};
use crate::prefs::{self, Prefs};
use crate::winsys;
use crate::{AppState, AppWindow, BenchItem, CategoryItem, Choice, HostItem, Motion, PowerState, Theme};

/// Dokununca tarama animasyonu en az bu kadar gorunur (sonuc daha once gelse bile).
const MIN_BUSY: Duration = Duration::from_millis(750);
/// Baglanma istegine bu sure icinde hic yanit gelmezse gercek durum gosterilir.
const MAX_PENDING: Duration = Duration::from_secs(6);
/// Guncelleme kurulurken pencere bu kadar sonra kapanir (bildirim okunabilsin; servis 5 sn bekler).
const UPDATE_CLOSE_DELAY: Duration = Duration::from_millis(1500);
/// Telefonda motor uygulamayla birlikte baslar: ilk anda baglanti yoksa "motor hizmeti kapali"
/// denmez, bu kadar beklenir.
const STARTUP_GRACE: Duration = Duration::from_secs(4);
/// Reklam engelleyicinin sayaci ekrandayken bu arayla yenilenir.
const ADBLOCK_POLL: Duration = Duration::from_secs(2);
/// Reklam engelleyici sayfasinda gosterilen son engellenen adres sayisi.
const ADBLOCK_RECENT: usize = 5;
/// `Shell.sub`: reklam engelleyici sayfasi.
const ADBLOCK_PAGE: i32 = 7;
/// Hizmet kapaliyken degistirilen ayar: hizmet bu surede acilmazsa degisiklik geri alinir.
const SERVICE_START_WAIT: Duration = Duration::from_secs(15);

/// Hizmet kapaliyken yapilan ayar degisikligi; hizmet acilinca onun ayarina uygulanir.
type PendingEdit = Box<dyn FnOnce(&mut AppConfig)>;

struct Ctx {
    app: slint::Weak<AppWindow>,
    client: RefCell<Option<Client>>,
    config: RefCell<Option<AppConfig>>,
    engine: RefCell<EngineStatus>,
    conflicts: RefCell<Vec<shared::ipc::Conflict>>,
    learned: RefCell<Vec<LearnedHost>>,
    connected: Cell<bool>,
    prefs: RefCell<Prefs>,
    toast_serial: Cell<i32>,
    method_ids: RefCell<Vec<String>>,
    dns_ids: RefCell<Vec<String>>,
    /// Kullanici "baglan" dedi; sonuc gelene (ve en az MIN_BUSY gecene) kadar tarama gosterilir.
    pending_connect: Cell<Option<Instant>>,
    /// Kapanma basladi.
    closing: Cell<bool>,
    update: RefCell<UpdateStatus>,
    /// Servis guncellemeyi kuruyor; pencere kapanmak uzere.
    update_closing: Cell<bool>,
    /// Kullanici "simdi denetle" dedi: hata olursa bildirim gosterilir.
    update_requested: Cell<bool>,
    /// Hizmet kapaliyken yapilan degisiklikler (sirayla). Her yeni grup bir sira numarasi alir;
    /// suresi dolan zamanlayici yalnizca kendi grubunu atar.
    pending_edits: RefCell<Vec<PendingEdit>>,
    pending_batch: Cell<u32>,
    /// Gonderilen ama hizmetten yankisi henuz gelmemis ayarlar (gonderim sirasiyla).
    /// Eski bir yanki, daha yeni iyimser duzenlemeyi ezmesin diye tutulur.
    in_flight_configs: RefCell<VecDeque<AppConfig>>,
    /// Telefonda reklam engelleyicinin sayacini yeniler; uygulama arkadayken durur.
    adblock_timer: Timer,
    /// Yaniti beklenen ac/kapa istekleri (VPN izni ve kurulumu birkac saniye surebilir). Hizli
    /// dokunusta ilk yanit gelince anahtar eski haline donmesin diye sayilir.
    adblock_pending: Cell<u32>,
    /// Hizmetin veri klasoru: hizmet kapaliyken ayar buradan okunur. Testlerde gercek klasor
    /// okunmaz (`GDPI3_DATA_DIR` verilmedikce).
    saved_dir: RefCell<Option<std::path::PathBuf>>,
    /// GDPI3_TEST: gercek oturum acilisi kaydina, tepsiye ve v1 gocune dokunma.
    test_mode: bool,
    opened: Instant,
}

thread_local! {
    static CTX: RefCell<Option<Rc<Ctx>>> = const { RefCell::new(None) };
}

fn with_ctx(f: impl FnOnce(&Rc<Ctx>)) {
    CTX.with(|c| {
        if let Some(ctx) = c.borrow().as_ref() {
            f(ctx);
        }
    });
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn s(v: impl Into<SharedString>) -> SharedString {
    v.into()
}

/// "Hizli" ve "yavas" sinirlari (ms): DNS yaniti ve bir sitenin acilmasi (DNS + TLS + ilk yanit).
const DNS_SPEED: (u32, u32) = (80, 150);
const SITE_SPEED: (u32, u32) = (400, 800);

/// Hiz testi cubuklarinin olcegi. Cubuk sureyle uzar: en yavas sonuc tam dolu; hepsi hizliysa
/// hepsi kisa kalir (olcek "yavas" sinirinin altina inmez). Tek bir asiri yavas sonuc
/// digerlerini gorunmez yapmasin diye ust siniri da var.
struct SpeedScale {
    fast: u32,
    slow: u32,
    full: u32,
}

impl SpeedScale {
    fn new((fast, slow): (u32, u32), slowest: Option<u32>) -> Self {
        Self { fast, slow, full: slowest.unwrap_or(slow).clamp(slow, slow * 2) }
    }

    /// `ms` yoksa olcum basarisizdir; `error` gosterilir.
    fn item(&self, id: &str, name: &str, ms: Option<u32>, error: String) -> BenchItem {
        let value = ms.unwrap_or(0);
        BenchItem {
            id: s(id),
            name: s(name),
            ms: value as i32,
            ok: ms.is_some(),
            ratio: (value as f32 / self.full as f32).min(1.0),
            note: s(ms.map_or(error, |ms| format!("{ms} ms"))),
            level: if value <= self.fast { 0 } else if value <= self.slow { 1 } else { 2 },
        }
    }
}

/// DNS hiz testinin satirlari: en hizli ustte, yanit vermeyenler altta.
pub(crate) fn bench_items(results: &[ipc::BenchEntry]) -> Vec<BenchItem> {
    let ms = |r: &ipc::BenchEntry| r.median_ms.filter(|_| r.ok == r.total);
    let mut sorted: Vec<_> = results.iter().collect();
    sorted.sort_by_key(|r| ms(r).unwrap_or(u32::MAX));
    let scale = SpeedScale::new(DNS_SPEED, results.iter().filter_map(ms).max());
    sorted.iter().map(|r| scale.item(&r.id, &r.name, ms(r), t!("hata", "error"))).collect()
}

/// Detayli hiz testinin satirlari (ayni duzen).
pub(crate) fn ping_items(results: &[ipc::SitePingEntry]) -> Vec<BenchItem> {
    let ms = |r: &ipc::SitePingEntry| r.total_ms.filter(|_| r.ok);
    let mut sorted: Vec<_> = results.iter().collect();
    sorted.sort_by_key(|r| ms(r).unwrap_or(u32::MAX));
    let scale = SpeedScale::new(SITE_SPEED, results.iter().filter_map(ms).max());
    sorted.iter().map(|r| scale.item(&r.id, &r.name, ms(r), r.error.as_deref().map_or_else(|| t!("hata", "error"), ping_error))).collect()
}

fn ping_error(code: &str) -> String {
    match code {
        "iptal" => t!("iptal", "cancelled"),
        "zaman aşımı" => t!("zaman aşımı", "timeout"),
        other => other.to_owned(),
    }
}

/// Bolum basligi icin buyuk harf; Turkcede i -> İ, ı -> I.
#[cfg(windows)]
fn upper(text: &str, en: bool) -> String {
    if en {
        return text.to_uppercase();
    }
    text.chars()
        .flat_map(|c| match c {
            'i' => "İ".chars().collect::<Vec<_>>(),
            'ı' => vec!['I'],
            c => c.to_uppercase().collect(),
        })
        .collect()
}

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

/// Listeyi yerinde gunceller: satir sayisi ayniysa yalnizca degisen satirlar yazilir, model
/// degismez. Servis her ayar degisikliginde tum ayari yeniden gonderir; model her seferinde
/// degisseydi satirlar bastan kurulur, secim isareti, aciklama ve anahtar gibi animasyonlar
/// calismadan son haline atlardi.
fn update<T: Clone + PartialEq + 'static>(current: ModelRc<T>, items: Vec<T>, set: impl FnOnce(ModelRc<T>)) {
    if current.row_count() != items.len() {
        set(model(items));
        return;
    }
    for (i, item) in items.into_iter().enumerate() {
        if current.row_data(i).as_ref() != Some(&item) {
            current.set_row_data(i, item);
        }
    }
}

/// IPC is parcacigindan arayuze bildirim gonderir.
fn post_toast(message: String, error: bool) {
    let _ = slint::invoke_from_event_loop(move || with_ctx(|c| c.toast(&message, error)));
}

impl Ctx {
    fn new(app: &AppWindow, prefs: Prefs, test_mode: bool) -> Self {
        Ctx {
            app: app.as_weak(),
            client: RefCell::new(None),
            config: RefCell::new(None),
            engine: RefCell::new(EngineStatus::default()),
            conflicts: RefCell::new(Vec::new()),
            learned: RefCell::new(Vec::new()),
            connected: Cell::new(false),
            prefs: RefCell::new(prefs),
            toast_serial: Cell::new(0),
            method_ids: RefCell::new(Vec::new()),
            dns_ids: RefCell::new(Vec::new()),
            pending_connect: Cell::new(None),
            closing: Cell::new(false),
            update: RefCell::new(UpdateStatus::default()),
            update_closing: Cell::new(false),
            update_requested: Cell::new(false),
            pending_edits: RefCell::new(Vec::new()),
            pending_batch: Cell::new(0),
            in_flight_configs: RefCell::new(VecDeque::new()),
            adblock_timer: Timer::default(),
            adblock_pending: Cell::new(0),
            saved_dir: RefCell::new(
                (!test_mode || std::env::var_os("GDPI3_DATA_DIR").is_some()).then(shared::paths::service_data_dir),
            ),
            test_mode,
            opened: Instant::now(),
        }
    }

    fn ui(&self) -> Option<AppWindow> {
        self.app.upgrade()
    }

    fn client(&self) -> Option<Client> {
        self.client.borrow().clone()
    }

    /// Gonderilen ayari yanki takibine ekler (en cok 16; eskiler dusurulur). Hizmet ayari
    /// duzelterek (or. site listesini siralayarak) yankiladigi icin duzeltilmis hali tutulur.
    fn track_in_flight(&self, cfg: &AppConfig) {
        let mut q = self.in_flight_configs.borrow_mut();
        while q.len() >= 16 {
            q.pop_front();
        }
        q.push_back(cfg.clone().sanitized());
    }

    fn clear_in_flight(&self) {
        self.in_flight_configs.borrow_mut().clear();
    }

    fn toast(&self, message: &str, error: bool) {
        let Some(app) = self.ui() else { return };
        let st = app.global::<AppState>();
        st.set_toast(s(message));
        st.set_toast_error(error);
        self.toast_serial.set(self.toast_serial.get() + 1);
        st.set_toast_serial(self.toast_serial.get());
    }

    /// Ayari kopyalayip degistirir ve servise gonderir. Degisiklik hemen `self.config` ve
    /// ekrana yazilir; böylece ard arda gelen duzenlemeler eski kopyayi ezmez. Gonderilen
    /// ayar `in_flight_configs` ile izlenir; böylece hizmetten gelen eski bir yanki daha
    /// yeni iyimser duzenlemeyi ezmez. Hizmet reddederse hata gosterilir ve ayar servisten
    /// yeniden alinir. Hizmet kapaliysa degisiklik hemen ekranda gorunur, hizmet (otomatik
    /// baglanmadan) baslatilir ve acilinca ona uygulanir.
    fn edit<F: FnOnce(&mut AppConfig) + Clone + 'static>(&self, f: F) {
        if !self.connected.get() {
            self.edit_offline(f);
            return;
        }
        let (Some(mut cfg), Some(client)) = (self.config.borrow().clone(), self.client()) else {
            self.toast(&t!("Motor hizmetine bağlı değil.", "Not connected to the engine service."), true);
            return;
        };
        f(&mut cfg);
        self.apply_config(cfg.clone().sanitized());
        self.track_in_flight(&cfg);
        client.request(Request::SetConfig { config: Box::new(cfg) }, |r| {
            if let Response::Error { message } = r {
                let _ = slint::invoke_from_event_loop(move || {
                    with_ctx(|c| {
                        c.toast(&message, true);
                        c.resync_config();
                    })
                });
            }
        });
    }

    fn edit_offline<F: FnOnce(&mut AppConfig) + Clone + 'static>(&self, f: F) {
        let mut cfg = self.config.borrow().clone().unwrap_or_else(|| AppConfig::default().sanitized());
        f.clone()(&mut cfg);
        self.apply_config(cfg);
        let first = self.pending_edits.borrow().is_empty();
        self.pending_edits.borrow_mut().push(Box::new(f));
        if !first {
            return;
        }
        let batch = self.pending_batch.get().wrapping_add(1);
        self.pending_batch.set(batch);
        // Testler gercek hizmete dokunmaz; baglanti sahte hizmetle (ya da elle) gelir.
        let started = if self.test_mode { Ok(()) } else { start_service_for_settings() };
        if let Err(e) = started {
            self.drop_pending_edits(&e);
            return;
        }
        Timer::single_shot(SERVICE_START_WAIT, move || {
            with_ctx(|c| {
                let waiting = c.pending_batch.get() == batch && !c.pending_edits.borrow().is_empty();
                if waiting && !c.connected.get() {
                    c.drop_pending_edits(&t!("Motor hizmeti başlamadı.", "The engine service didn't start."));
                }
            })
        });
    }

    /// Hizmet acilmadi: bekleyen degisiklikler atilir, ekran kayitli ayara doner.
    fn drop_pending_edits(&self, reason: &str) {
        self.pending_edits.borrow_mut().clear();
        self.show_saved_state();
        self.toast(&t!("Ayar kaydedilemedi. {reason}", "Couldn't save the setting. {reason}"), true);
    }

    /// Hizmet kapali: ekranda hizmetin diske kaydettigi ayar ve ogrenilen siteler gorunur
    /// (yoksa varsayilanlar degil, son bilinen hal kalir).
    fn show_saved_state(&self) {
        let Some(dir) = self.saved_dir.borrow().clone() else { return };
        if let Some(cfg) = prefs::saved_config(&dir) {
            self.apply_language(cfg.language);
            self.apply_config(cfg);
        }
        *self.learned.borrow_mut() = prefs::saved_learned(&dir);
        self.apply_learned();
    }

    fn save_prefs(&self) {
        prefs::save(&self.prefs.borrow());
    }

    // ------------------------------------------------------------ durum yansitma

    fn on_incoming(&self, inc: Incoming) {
        match inc {
            Incoming::Connected(state) => self.apply_snapshot(*state),
            Incoming::Disconnected => {
                self.connected.set(false);
                self.clear_in_flight();
                // Bekleyen degisiklik varsa ekranda o kalir (hizmet acilinca uygulanacak).
                if self.pending_edits.borrow().is_empty() {
                    self.show_saved_state();
                }
                self.apply_engine();
            }
            Incoming::Event(ev) => match ev {
                Event::Engine { status } => {
                    *self.engine.borrow_mut() = status;
                    self.apply_engine();
                }
                Event::Config { config } => {
                    let config = *config;
                    // Kendi gonderdigimiz ayarin yankisi mi? Eslesene kadarki
                    // girisler duser; geride daha yenisi varsa bu eski yankidir
                    // ve iyimser duzenlemeyi ezmemeli. Eslesme yoksa dis
                    // degisikliktir (or. en iyi yontem bulundu): kuyruk temizlenir.
                    let stale = {
                        let mut q = self.in_flight_configs.borrow_mut();
                        if let Some(pos) = q.iter().position(|c| c == &config) {
                            q.drain(..=pos);
                            !q.is_empty()
                        } else {
                            q.clear();
                            false
                        }
                    };
                    if !stale {
                        self.apply_language(config.language);
                        self.apply_config(config);
                    }
                }
                Event::Learned { host } => {
                    self.toast(&t!("{} açılmıyordu; artık otomatik atlatılıyor.", "{} wasn't loading; it's now bypassed automatically.", host.host), false);
                    self.learned.borrow_mut().push(host);
                    self.apply_learned();
                }
                Event::Conflicts { conflicts } => {
                    *self.conflicts.borrow_mut() = conflicts;
                    self.apply_engine();
                }
                Event::Update { status } => {
                    let failed_now = matches!(status.state, UpdateState::Failed { .. })
                        && !matches!(self.update.borrow().state, UpdateState::Failed { .. });
                    *self.update.borrow_mut() = status;
                    self.apply_update();
                    if failed_now && self.update_requested.get() {
                        if let UpdateState::Failed { message } = &self.update.borrow().state {
                            self.toast(&t!("Güncelleme denetlenemedi: {message}", "Couldn't check for updates: {message}"), true);
                        }
                    }
                    self.close_for_update();
                }
            },
        }
    }

    fn apply_snapshot(&self, state: StateSnapshot) {
        self.clear_in_flight();
        self.connected.set(true);
        *self.engine.borrow_mut() = state.engine;
        *self.conflicts.borrow_mut() = state.conflicts;
        *self.learned.borrow_mut() = state.learned;
        if let Some(app) = self.ui() {
            app.global::<AppState>().set_version(s(state.service_version.as_str()));
        }
        *self.update.borrow_mut() = state.update;
        // Hizmet kapaliyken yapilan degisiklikler simdi onun ayarina uygulanir; ekran zaten
        // yeni hali gosteriyordu, bu yuzden araya eski hal girmez.
        let pending = std::mem::take(&mut *self.pending_edits.borrow_mut());
        // v1 ayarlari yalnizca hic degistirilmemis ayarin yerine aktarilir.
        let fresh = pending.is_empty() && state.config == AppConfig::default().sanitized();
        let mut config = state.config;
        if !pending.is_empty() {
            for f in pending {
                f(&mut config);
            }
            if let Some(client) = self.client() {
                self.track_in_flight(&config);
                client.request(Request::SetConfig { config: Box::new(config.clone()) }, |r| {
                    if let Response::Error { message } = r {
                        let _ = slint::invoke_from_event_loop(move || {
                            with_ctx(|c| {
                                c.toast(&message, true);
                                c.resync_config();
                            })
                        });
                    }
                });
            }
        }
        self.apply_language(config.language);
        self.apply_config(config);
        self.apply_learned();
        self.apply_engine();
        self.apply_update();
        self.first_run_tasks(fresh);
        // Uygulama acilinca ilk is guncellemeyi denetlemek (servis yakin zamanda baktiysa aga cikmaz).
        if let Some(client) = self.client() {
            client.send(Request::CheckUpdate { forced: false });
        }
        self.close_for_update();
    }

    fn apply_update(&self) {
        let Some(app) = self.ui() else { return };
        let st = app.global::<AppState>();
        let u = self.update.borrow();
        let (text, ready, busy) = match &u.state {
            UpdateState::Idle => (t!("Henüz denetlenmedi", "Not checked yet"), false, false),
            UpdateState::Checking => (t!("Denetleniyor…", "Checking…"), false, true),
            UpdateState::UpToDate => (t!("Güncel", "Up to date"), false, false),
            UpdateState::Downloading { version, percent } => (t!("{version} indiriliyor · %{percent}", "Downloading {version} · {percent}%"), false, true),
            UpdateState::Ready { version, .. } => (t!("{version} hazır", "{version} ready"), true, false),
            UpdateState::Installing { version } => (t!("{version} yükleniyor…", "Installing {version}…"), false, true),
            UpdateState::Failed { .. } => (t!("Denetlenemedi", "Couldn't check"), false, false),
        };
        st.set_update_text(s(text));
        st.set_update_ready(ready);
        st.set_update_busy(busy);
    }

    /// "Simdi yukle" ("Otomatik yukle" kapaliyken). Kurulumu servis sessizce yapar.
    fn install_update(&self) {
        let Some(client) = self.client() else {
            self.toast(&t!("Motor hizmetine bağlı değil.", "Not connected to the engine service."), true);
            return;
        };
        client.request(Request::InstallUpdate, |r| {
            if let Response::Error { message } = r {
                post_toast(message, true);
            }
        });
    }

    /// Servis guncellemeyi kuruyor: pencerenin dosyasi degisecegi icin pencere kapanir;
    /// kurulumdan sonra servis pencereyi yeniden acar.
    fn close_for_update(&self) {
        // Android: paket yukleyicisi onaydan sonra uygulamayi kendisi kapatir.
        if cfg!(target_os = "android") {
            return;
        }
        let UpdateState::Installing { version } = &self.update.borrow().state else { return };
        if self.closing.get() || self.update_closing.replace(true) {
            return;
        }
        self.toast(
            &t!(
                "Sürüm {version} yükleniyor; uygulama birkaç saniye içinde yeniden açılacak.",
                "Installing version {version}; the app will reopen in a few seconds."
            ),
            false,
        );
        Timer::single_shot(UPDATE_CLOSE_DELAY, || with_ctx(|c| c.quit_now()));
    }

    fn apply_engine(&self) {
        let Some(app) = self.ui() else { return };
        let st = app.global::<AppState>();
        let e = self.engine.borrow();
        st.set_service_missing(!self.connected.get());
        // Dokunulan anahtar hizmetin yanitini beklerken eski degerine donmesin.
        if self.adblock_pending.get() == 0 {
            st.set_ad_on(self.connected.get() && e.ad_blocking);
        }
        if !self.connected.get() && cfg!(target_os = "android") && self.opened.elapsed() < STARTUP_GRACE {
            // Durum gelince yazi belirir; gelmezse `run`daki zamanlayici gercek durumu gosterir.
            st.set_power(PowerState::Off);
            st.set_status_title(s(""));
            st.set_status_sub(s(""));
            return;
        }
        if !self.connected.get() {
            st.set_power(PowerState::Off);
            st.set_status_title(s(t!("Motor hizmeti kapalı", "Engine service is off")));
            st.set_status_sub(s(t!("Başlatmak için dokun", "Tap to start")));
            st.set_banner(s(""));
            #[cfg(target_os = "macos")]
            crate::macapp::show_state(PowerState::Off, &t!("Motor hizmeti kapalı", "Engine service is off"));
            return;
        }
        let (mut power, mut title, mut sub) = match e.state {
            EngineState::Off => (PowerState::Off, t!("Kapalı", "Off"), t!("Bağlanmak için dokun", "Tap to connect")),
            EngineState::Starting => (PowerState::Connecting, t!("Bağlanıyor…", "Connecting…"), String::new()),
            EngineState::On => (PowerState::On, t!("Korumalı", "Protected"), String::new()),
            EngineState::Paused => (
                PowerState::Off,
                t!("Duraklatıldı", "Paused"),
                e.message.clone().unwrap_or_else(|| t!("Bir uygulama için geçici olarak durduruldu", "Temporarily stopped for an app")),
            ),
            EngineState::Error => (
                PowerState::Error,
                t!("Bağlanamadı", "Couldn't connect"),
                e.message.clone().unwrap_or_else(|| t!("Bilinmeyen hata", "Unknown error")),
            ),
        };
        if let Some(since) = self.pending_connect.get() {
            let elapsed = since.elapsed();
            let settled = matches!(e.state, EngineState::On | EngineState::Error | EngineState::Paused);
            let hold = if settled { elapsed < MIN_BUSY } else { elapsed < MAX_PENDING };
            if hold {
                if settled {
                    Timer::single_shot(MIN_BUSY - elapsed, || with_ctx(|c| c.apply_engine()));
                }
                (power, title, sub) = (PowerState::Connecting, t!("Bağlanıyor…", "Connecting…"), String::new());
            } else {
                self.pending_connect.set(None);
            }
        }
        #[cfg(target_os = "macos")]
        crate::macapp::show_state(power, &title);
        st.set_power(power);
        st.set_status_title(s(title));
        st.set_status_sub(s(sub));
        st.set_method_name(s(e.method_name.as_str()));
        st.set_dns_name(s(e.dns_name.as_str()));

        let conflicts = self.conflicts.borrow();
        let banner = if !conflicts.is_empty() {
            let names: Vec<&str> = conflicts.iter().map(|c| c.description.as_str()).collect();
            t!(
                "{}. Aynı anda iki DPI aracı bağlantıları bozabilir; diğerini kapat.",
                "{}. Running two DPI tools at once can break connections; close the other one.",
                names.join(", ")
            )
        } else if e.state == EngineState::On {
            e.message.clone().unwrap_or_default()
        } else {
            String::new()
        };
        st.set_banner(s(banner));
        if e.state != EngineState::On {
        }
    }

    fn apply_config(&self, cfg: AppConfig) {
        let Some(app) = self.ui() else { return };
        let st = app.global::<AppState>();

        let en = i18n::english();
        // Saglayicilar.
        let isps: Vec<Choice> = presets::ISPS
            .iter()
            .map(|i| Choice { id: s(i.id), title: s(i.label(en)), subtitle: s(i.about(en)), badge: s("") })
            .collect();
        let isp_index = presets::ISPS.iter().position(|i| i.id.eq_ignore_ascii_case(&cfg.isp)).unwrap_or(0);
        update(st.get_isp_names(), isps.iter().map(|c| c.title.clone()).collect(), |m| st.set_isp_names(m));
        update(st.get_isps(), isps, |m| st.set_isps(m));
        st.set_isp_index(isp_index as i32);

        // Yontemler: secili saglayicinin onerileri (ayri bolum), sonra digerleri, sonra ozeller.
        // Alt satir yontemin ne yaptigini anlatir; ekranda yalnizca secili satirda gorunur.
        let MethodList { header, main, more, ids, index: method_index } = method_list(&cfg, isp_index, en);
        update(st.get_methods(), main.iter().chain(more.iter()).cloned().collect(), |m| st.set_methods(m));
        update(st.get_methods_main(), main, |m| st.set_methods_main(m));
        update(st.get_methods_more(), more, |m| st.set_methods_more(m));
        st.set_method_header(s(header));
        st.set_method_index(method_index as i32);
        *self.method_ids.borrow_mut() = ids;

        // DNS.
        st.set_dns_mode(match cfg.dns.mode {
            DnsMode::Off => 0,
            DnsMode::Encrypted => 1,
            DnsMode::Redirect => 2,
        });
        st.set_dns_standard_port(cfg.dns_on_standard_port());
        let mut dns_ids = Vec::new();
        let mut providers = Vec::new();
        for p in shared::dns::PRESETS {
            let fits = match cfg.dns.mode {
                DnsMode::Encrypted => p.supports_doh(),
                DnsMode::Redirect => p.supports_redirect(),
                DnsMode::Off => false,
            };
            if fits {
                // Yonlendirmede adres (53 disindaki port onemli) satirin saginda durur.
                let address = match (cfg.dns.mode, p.udp_v4) {
                    (DnsMode::Redirect, Some((a, 53))) => a.to_owned(),
                    (DnsMode::Redirect, Some((a, port))) => format!("{a}:{port}"),
                    _ => String::new(),
                };
                providers.push(Choice { id: s(p.id), title: s(p.label(en)), subtitle: s(p.about(en)), badge: s(address) });
                dns_ids.push(p.id.to_owned());
            }
        }
        for c in &cfg.dns.custom {
            let fits = matches!((cfg.dns.mode, c.kind), (DnsMode::Encrypted, CustomDnsKind::Doh) | (DnsMode::Redirect, CustomDnsKind::Udp));
            if fits {
                providers.push(Choice {
                    id: s(c.id.as_str()),
                    title: s(t!("Özel · {}", "Custom · {}", c.name)),
                    subtitle: s(custom_dns_address(c)),
                    badge: s(""),
                });
                dns_ids.push(c.id.clone());
            }
        }
        let dns_index = dns_ids.iter().position(|i| i.eq_ignore_ascii_case(&cfg.dns.provider)).map_or(-1, |i| i as i32);
        update(st.get_dns_providers(), providers, |m| st.set_dns_providers(m));
        st.set_dns_index(dns_index);
        *self.dns_ids.borrow_mut() = dns_ids;
        update(
            st.get_custom_dns(),
            cfg.dns.custom.iter().map(|c| HostItem { key: s(c.id.as_str()), name: s(c.name.as_str()), note: s(custom_dns_address(c)) }).collect(),
            |m| st.set_custom_dns(m),
        );
        st.set_dns_fallback(cfg.dns.fallback_to_system);
        st.set_dns_skip_vpn(cfg.dns.skip_on_vpn);

        // Siteler.
        st.set_scope_mode(if cfg.scope.mode == engine::ScopeMode::Smart { 0 } else { 1 });
        st.set_learning(cfg.scope.learning);
        update(
            st.get_categories(),
            engine::scope::BUILTIN_TARGETS
                .iter()
                .map(|(id, _)| CategoryItem {
                    id: s(*id),
                    title: s(category_title(id)),
                    checked: cfg.scope.categories.iter().any(|c| c.eq_ignore_ascii_case(id)),
                })
                .collect(),
            |m| st.set_categories(m),
        );
        update(st.get_targets(), host_items(&cfg.scope.targets), |m| st.set_targets(m));
        update(st.get_excluded(), host_items(&cfg.scope.excluded), |m| st.set_excluded(m));

        // Reklam engelleyici (telefon).
        st.set_ad_level(match cfg.adblock.level {
            AdblockLevel::Low => 0,
            AdblockLevel::Medium => 1,
            AdblockLevel::Max => 2,
        });
        update(st.get_ad_allowed(), host_items(&cfg.adblock.allowed), |m| st.set_ad_allowed(m));

        // Genel.
        st.set_start_with_windows(cfg.start_with_windows);
        st.set_auto_connect(cfg.auto_connect);
        st.set_auto_update(cfg.updates == UpdateMode::Auto);
        st.set_method_name(s(method_name(&cfg)));
        st.set_dns_name(s(cfg.active_dns().display_name()));

        *self.config.borrow_mut() = Some(cfg);
    }

    fn apply_adblock(&self, status: &AdblockStatus) {
        let Some(app) = self.ui() else { return };
        let st = app.global::<AppState>();
        st.set_ad_count(s(grouped(status.blocked, i18n::english())));
        // Izin verilen adres listeden hemen duser (hizmet eski kayitlari tutar).
        let allowed = engine::HostSet::new(self.config.borrow().as_ref().map(|c| c.adblock.allowed.clone()).unwrap_or_default());
        let recent = status.recent.iter().filter(|b| !allowed.matches(&b.host)).take(ADBLOCK_RECENT);
        let items = recent.map(|b| HostItem { key: s(b.host.as_str()), name: s(b.host.as_str()), note: s("") }).collect();
        update(st.get_ad_recent(), items, |m| st.set_ad_recent(m));
    }

    /// Telefonda: sayac ve son engellenenler yalnizca kendi sayfasi gorunurken yenilenir.
    fn poll_adblock(&self) {
        let (Some(app), Some(client)) = (self.ui(), self.client()) else { return };
        if !self.connected.get() || app.get_depth() != 2 || app.get_sub() != ADBLOCK_PAGE {
            return;
        }
        client.request(Request::GetAdblock, |r| {
            if let Response::Adblock { status } = r {
                let _ = slint::invoke_from_event_loop(move || with_ctx(|c| c.apply_adblock(&status)));
            }
        });
    }

    fn watch_adblock(&self, on: bool) {
        if on {
            self.adblock_timer.start(TimerMode::Repeated, ADBLOCK_POLL, || with_ctx(|c| c.poll_adblock()));
            self.poll_adblock();
        } else {
            self.adblock_timer.stop();
        }
    }

    /// Reklam engelleyicinin anahtari. Telefonda ilk acilista VPN izni sorulur; acilamazsa anahtar
    /// geri doner.
    fn set_adblock(&self, on: bool) {
        let (Some(app), Some(_)) = (self.ui(), self.client()) else {
            self.toast(&t!("Motor hizmetine bağlı değil.", "Not connected to the engine service."), true);
            return;
        };
        self.adblock_pending.set(self.adblock_pending.get() + 1);
        app.global::<AppState>().set_ad_on(on);
        #[cfg(target_os = "android")]
        if on && !winsys::vpn_permitted() {
            winsys::request_vpn_permission(|granted| {
                with_ctx(|c| {
                    if granted {
                        c.send_adblock(true);
                    } else {
                        c.adblock_done(Some(&t!("Reklam engelleyici için VPN izni gerekiyor.", "The ad blocker needs VPN permission.")));
                    }
                })
            });
            return;
        }
        self.send_adblock(on);
    }

    fn send_adblock(&self, on: bool) {
        let Some(client) = self.client() else { return };
        client.request(Request::SetAdblock { on }, |r| {
            let _ = slint::invoke_from_event_loop(move || {
                with_ctx(|c| match r {
                    Response::Error { message } => c.adblock_done(Some(&message)),
                    _ => c.adblock_done(None),
                })
            });
        });
    }

    fn adblock_done(&self, error: Option<&str>) {
        self.adblock_pending.set(self.adblock_pending.get().saturating_sub(1));
        self.apply_engine();
        self.poll_adblock();
        if let Some(e) = error {
            self.toast(e, true);
        }
    }

    fn apply_learned(&self) {
        let Some(app) = self.ui() else { return };
        let items: Vec<HostItem> = self
            .learned
            .borrow()
            .iter()
            .rev()
            .map(|h| HostItem { key: s(h.host.as_str()), name: s(h.host.as_str()), note: s(learn_reason(&h.reason)) })
            .collect();
        let st = app.global::<AppState>();
        update(st.get_learned(), items, |m| st.set_learned(m));
    }

    /// Dili uygular: Slint ekranlari (`@tr`) ve Rust'in urettigi metinler birlikte degisir.
    /// Son secim tercihlere de yazilir; pencere bir sonraki acilista ayar gelmeden o dilde acilir.
    fn apply_language(&self, language: Language) {
        let was_english = i18n::english();
        i18n::set(language);
        let _ = slint::select_bundled_translation(if i18n::english() { "en" } else { "" });
        if let Some(app) = self.ui() {
            let index = match language {
                Language::System => 0,
                Language::Turkish => 1,
                Language::English => 2,
            };
            app.global::<AppState>().set_language_index(index);
        }
        if self.prefs.borrow().language != language && !self.test_mode {
            self.prefs.borrow_mut().language = language;
            self.save_prefs();
        }
        if was_english != i18n::english() {
            let cfg = self.config.borrow().clone();
            if let Some(cfg) = cfg {
                self.apply_config(cfg);
            }
            self.apply_engine();
            self.apply_update();
            self.apply_learned();
        }
    }

    fn apply_prefs(&self) {
        let Some(app) = self.ui() else { return };
        let p = self.prefs.borrow();
        let st = app.global::<AppState>();
        st.set_theme_index(p.theme as i32);
        st.set_close_to_tray(p.close_to_tray);
        st.set_tray_at_login(p.tray_at_login);
        let dark = match p.theme {
            1 => true,
            2 => false,
            _ => !winsys::system_prefers_light(),
        };
        app.global::<Theme>().set_dark(dark);
        #[cfg(windows)]
        if let Some(hwnd) = hwnd_of(&app) {
            winsys::set_window_theme(hwnd, dark);
        }
        #[cfg(target_os = "macos")]
        winsys::set_window_theme(&app, dark);
        // Android: durum ve gezinme cubugu simgeleri zemine gore acik/koyu.
        #[cfg(target_os = "android")]
        {
            winsys::remember_theme(p.theme);
            winsys::set_window_theme(dark);
        }
    }

    // ------------------------------------------------------------ ilk calistirma

    fn first_run_tasks(&self, fresh_config: bool) {
        if self.test_mode {
            return;
        }
        let mut p = self.prefs.borrow_mut();
        if !p.autorun_initialized {
            winsys::set_autorun(p.tray_at_login);
            p.autorun_initialized = true;
        } else {
            winsys::repair_autorun(p.tray_at_login);
        }
        if !p.v1_checked {
            p.v1_checked = true;
            if fresh_config {
                if let Some(text) = shared::paths::v1_settings_file().and_then(|f| std::fs::read_to_string(f).ok()) {
                    if let Some(m) = shared::migrate::from_v1(&text) {
                        if let Some(dark) = m.ui.dark_mode {
                            p.theme = if dark { 1 } else { 2 };
                        }
                        if let Some(client) = self.client() {
                            let summary = if m.summary.is_empty() { t!("varsayılanlar", "defaults") } else { m.summary.join(", ") };
                            self.track_in_flight(&m.config);
                            client.request(Request::SetConfig { config: Box::new(m.config) }, move |r| match r {
                                Response::Ok => post_toast(t!("Eski sürüm ayarların aktarıldı: {summary}.", "Your settings from the old version were imported: {summary}."), false),
                                Response::Error { message } => post_toast(t!("Eski ayarlar aktarılamadı: {message}", "Couldn't import the old settings: {message}"), true),
                                _ => {}
                            });
                        }
                    }
                }
            }
        }
        drop(p);
        self.save_prefs();
        self.apply_prefs();
    }

    // ------------------------------------------------------------ eylemler

    fn power_toggle(&self) {
        let Some(client) = self.client() else { return };
        let state = self.engine.borrow().state;
        // Tarama surerken ikinci dokunus vazgecmektir.
        let was_pending = self.pending_connect.take().is_some();
        let connect = !was_pending && !matches!(state, EngineState::On | EngineState::Starting);
        // Android: ilk baglantida sistem VPN iznini sorar; onay gelince yeniden denenir.
        #[cfg(target_os = "android")]
        if connect && !winsys::vpn_permitted() {
            winsys::request_vpn_permission(|granted| {
                with_ctx(|c| {
                    if granted {
                        c.power_toggle();
                    } else {
                        c.toast(&t!("Bağlanmak için VPN izni gerekiyor.", "VPN permission is needed to connect."), true);
                    }
                })
            });
            return;
        }
        if connect {
            // Simge hemen taramaya gecer; sonuc gelince (en erken MIN_BUSY sonra) yerine oturur.
            self.pending_connect.set(Some(Instant::now()));
            Timer::single_shot(MAX_PENDING, || with_ctx(|c| c.apply_engine()));
        }
        self.apply_engine();
        client.request(if connect { Request::Connect } else { Request::Disconnect }, |r| {
            if let Response::Error { message } = r {
                let _ = slint::invoke_from_event_loop(move || {
                    with_ctx(|c| {
                        c.pending_connect.set(None);
                        c.apply_engine();
                        c.toast(&message, true);
                    })
                });
            }
        });
    }

    /// Kapat dugmesi ve Alt+F4: tercihe gore bildirim alaninda kalir ya da her seyi kapatir.
    fn close_window(&self) {
        if self.closing.get() {
            return;
        }
        self.cancel_measurements();
        // Mac: tek surec. Menu cubugunda kalinacaksa yalnizca pencere gizlenir.
        #[cfg(target_os = "macos")]
        {
            if self.prefs.borrow().close_to_tray {
                if let Some(app) = self.ui() {
                    let _ = app.hide();
                }
                crate::macapp::hide_app();
                return;
            }
            self.quit_now();
        }
        #[cfg(windows)]
        if self.prefs.borrow().close_to_tray {
            if !self.test_mode {
                spawn_tray();
            }
        } else {
            winsys::signal_quit();
        }
        self.quit_now();
    }

    /// Pencereyi gizler ve sureci bitirir. (Solma bilerek yok: pencereyi katmanli moda almak
    /// Windows'ta icerigi siler, uygulama yalnizca degisen yeri yeniden cizdigi icin pencere bir
    /// an bos gorunuyordu.)
    fn quit_now(&self) {
        if self.closing.replace(true) {
            return;
        }
        self.cancel_measurements();
        if let Some(app) = self.ui() {
            let _ = app.hide();
        }
        let _ = slint::quit_event_loop();
    }

    fn add_custom_dns(&self, name: &str, address: &str, bootstrap: &str) -> String {
        let entry = match parse_custom_dns(name, address, bootstrap) {
            Ok(e) => e,
            Err(e) => return e,
        };
        let taken: Vec<String> = self.config.borrow().as_ref().map(|c| c.dns.custom.iter().map(|d| d.id.clone()).collect()).unwrap_or_default();
        let id = new_custom_id(&taken);
        let mode = if entry.kind == CustomDnsKind::Doh { DnsMode::Encrypted } else { DnsMode::Redirect };
        self.edit(move |c| {
            c.dns.custom.push(CustomDns { id: id.clone(), ..entry });
            c.dns.provider = id;
            c.dns.mode = mode;
        });
        String::new()
    }

    /// Protokol 1 hizmeti yeni istekleri cozemeyip pipe'i kapatir; istek gondermeden uyar.
    fn refuse_old_service(&self) -> bool {
        if !self.connected.get() {
            return false;
        }
        let Some(client) = self.client() else { return false };
        if client.protocol() >= ipc::PROTOCOL_VERSION {
            return false;
        }
        self.toast(
            &t!(
                "Motor hizmeti eski; güncellenmesi gerekiyor.",
                "The engine service is old and must be updated."
            ),
            true,
        );
        true
    }

    fn cancel_bench(&self) {
        if self.refuse_old_service() {
            return;
        }
        if let Some(client) = self.client() {
            client.send(Request::CancelBench);
        }
    }

    fn cancel_ping(&self) {
        if self.refuse_old_service() {
            return;
        }
        if let Some(client) = self.client() {
            client.send(Request::CancelSitePing);
        }
    }

    /// Eski hizmette pipe kopmamasi icin iptal istekleri yalnizca protokol >= 2'de gider.
    fn cancel_measurements(&self) {
        let v2 = self.client().is_some_and(|c| c.protocol() >= ipc::PROTOCOL_VERSION);
        if v2 {
            if let Some(client) = self.client() {
                client.send(Request::CancelBench);
                client.send(Request::CancelSitePing);
            }
        }
        if let Some(app) = self.ui() {
            let st = app.global::<AppState>();
            st.set_bench_running(false);
            st.set_ping_running(false);
        }
    }

    fn run_bench(&self) {
        let (Some(app), Some(client)) = (self.ui(), self.client()) else { return };
        if self.refuse_old_service() {
            return;
        }
        if app.global::<AppState>().get_bench_running() {
            return;
        }
        app.global::<AppState>().set_bench_running(true);
        client.request(Request::BenchDns, |r| {
            let _ = slint::invoke_from_event_loop(move || {
                with_ctx(|c| {
                    let Some(app) = c.ui() else { return };
                    let st = app.global::<AppState>();
                    st.set_bench_running(false);
                    match r {
                        Response::DnsBench { results, cancelled } => {
                            if cancelled && results.is_empty() {
                                c.toast(&t!("Hız testi durduruldu.", "Speed test stopped."), false);
                            }
                            st.set_bench(model(bench_items(&results)));
                        }
                        Response::Error { message } => c.toast(&message, true),
                        _ => {}
                    }
                });
            });
        });
    }

    fn run_ping(&self) {
        let (Some(app), Some(client)) = (self.ui(), self.client()) else { return };
        if self.refuse_old_service() {
            return;
        }
        if app.global::<AppState>().get_ping_running() {
            return;
        }
        app.global::<AppState>().set_ping_running(true);
        client.request(Request::SitePing, |r| {
            let _ = slint::invoke_from_event_loop(move || {
                with_ctx(|c| {
                    let Some(app) = c.ui() else { return };
                    let st = app.global::<AppState>();
                    st.set_ping_running(false);
                    match r {
                        Response::SitePing { results, cancelled, .. } => {
                            st.set_ping(model(ping_items(&results)));
                            if cancelled {
                                c.toast(&t!("Detaylı hız testi durduruldu.", "Detailed speed test stopped."), false);
                            }
                        }
                        Response::Error { message } => c.toast(&message, true),
                        _ => {}
                    }
                });
            });
        });
    }

    /// Yontemleri bu hatta dener; servis en iyisini secip kaydeder (ayar olayi gelir).
    fn find_method(&self) {
        let (Some(app), Some(client)) = (self.ui(), self.client()) else { return };
        if app.global::<AppState>().get_find_running() {
            return;
        }
        app.global::<AppState>().set_find_running(true);
        client.request(Request::FindMethod, |r| {
            let _ = slint::invoke_from_event_loop(move || {
                with_ctx(|c| {
                    if let Some(app) = c.ui() {
                        app.global::<AppState>().set_find_running(false);
                    }
                    match r {
                        Response::MethodSearch { best, blocked, results } => {
                            let picked = best.and_then(|id| results.into_iter().find(|t| t.id == id));
                            let text = match (blocked, picked) {
                                (false, _) => t!(
                                    "Bu hatta engel görünmüyor; yöntem değiştirilmedi.",
                                    "No blocking detected on this connection; the method wasn't changed."
                                ),
                                (true, Some(t)) => match t.ms {
                                    Some(ms) => t!(
                                        "{} seçildi: {}/{} engelli site açıldı (medyan {} ms).",
                                        "{} selected: {}/{} blocked sites opened (median {} ms).",
                                        t.name,
                                        t.opened,
                                        t.total,
                                        ms
                                    ),
                                    None => t!(
                                        "{} seçildi: {}/{} engelli site açıldı.",
                                        "{} selected: {}/{} blocked sites opened.",
                                        t.name,
                                        t.opened,
                                        t.total
                                    ),
                                },
                                (true, None) => t!(
                                    "Hiçbir yöntem engelli siteleri yöntemsiz halden iyi açamadı; yöntem değiştirilmedi.",
                                    "No method opened the blocked sites better than with no method; the method wasn't changed."
                                ),
                            };
                            c.toast(&text, false);
                        }
                        Response::Error { message } => c.toast(&message, true),
                        _ => {}
                    }
                })
            });
        });
    }

    fn add_host(&self, host: &str, list: fn(&mut AppConfig) -> &mut Vec<String>) -> String {
        // Toplu giriste tek gecersiz oge bile varsa hicbiri eklenmez; sessizce
        // dusurmek kullaniciyi ekledim sanmasiyla birakir.
        let rejected: Vec<&str> =
            host_tokens(host).filter(|token| engine::scope::normalize_input(token).is_none()).collect();
        if !rejected.is_empty() {
            return t!("Geçersiz alan adı: {}. Hiçbiri eklenmedi.", "Invalid domain: {}. Nothing was added.", rejected.join(", "));
        }
        let names = parse_hosts(host);
        if names.is_empty() {
            return t!("Geçerli bir alan adı gir (örn. site.com).", "Enter a valid domain (e.g. site.com).");
        }
        let new: Vec<String> = match self.config.borrow().clone() {
            Some(mut cfg) => names.into_iter().filter(|name| !list(&mut cfg).contains(name)).collect(),
            None => names,
        };
        if new.is_empty() {
            return t!("Zaten listede.", "Already in the list.");
        }
        self.edit(move |c| {
            let dest = list(c);
            for name in new {
                if !dest.contains(&name) {
                    dest.push(name);
                }
            }
        });
        String::new()
    }

    fn refresh_state(&self) {
        let Some(client) = self.client() else { return };
        client.request(Request::GetState, |r| {
            if let Response::State { state } = r {
                let _ = slint::invoke_from_event_loop(move || {
                    with_ctx(|c| {
                        *c.learned.borrow_mut() = state.learned;
                        c.apply_learned();
                    })
                });
            }
        });
    }

    /// Hizmetin reddettigi degisiklik ekranda kalmasin: gecerli ayar yeniden alinir.
    fn resync_config(&self) {
        self.clear_in_flight();
        let Some(client) = self.client() else { return };
        client.request(Request::GetState, |r| {
            if let Response::State { state } = r {
                let _ = slint::invoke_from_event_loop(move || with_ctx(|c| c.apply_config(state.config)));
            }
        });
    }

}

/// Virgul, noktali virgul, bosluk veya satir sonuyla ayrilmis ogeleri dondurur.
fn host_tokens(input: &str) -> impl Iterator<Item = &str> {
    input
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | ';'))
        .map(|token| token.trim_matches(|c| matches!(c, '"' | '\'')))
        .filter(|token| !token.is_empty())
}

/// Yapistirilan URL, host:port ve coklu listeyi alan adlarina cevirir.
fn parse_hosts(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    for token in host_tokens(input) {
        if let Some(name) = engine::scope::normalize_input(token)
            && !out.iter().any(|h| h == &name)
        {
            out.push(name);
        }
    }
    out
}

/// Yontem ekrani: bolum basligi, ana bolum, diger yontemler, sirali kimlikler, secili sira.
struct MethodList {
    header: String,
    main: Vec<Choice>,
    more: Vec<Choice>,
    ids: Vec<String>,
    index: usize,
}

#[cfg(windows)]
fn method_list(cfg: &AppConfig, isp_index: usize, en: bool) -> MethodList {
    let isp = &presets::ISPS[isp_index];
    let mut ids: Vec<String> = Vec::new();
    let mut main: Vec<Choice> = Vec::new();
    let mut more: Vec<Choice> = Vec::new();
    for (n, id) in isp.methods.iter().enumerate() {
        if let Some(m) = presets::method(id) {
            let badge = if n == 0 { t!("Önerilen", "Recommended") } else { String::new() };
            main.push(Choice { id: s(m.id), title: s(m.label(en)), subtitle: s(m.about(en)), badge: s(badge) });
            ids.push(m.id.into());
        }
    }
    for m in presets::ALL.iter().filter(|m| !isp.methods.contains(&m.id)) {
        more.push(Choice { id: s(m.id), title: s(m.label(en)), subtitle: s(m.about(en)), badge: s("") });
        ids.push(m.id.into());
    }
    for c in &cfg.custom_methods {
        more.push(Choice {
            id: s(c.id.as_str()),
            title: s(t!("Özel · {}", "Custom · {}", c.name)),
            subtitle: s(c.config.short_summary(en)),
            badge: s(""),
        });
        ids.push(c.id.clone());
    }
    let index = ids.iter().position(|i| i.eq_ignore_ascii_case(&cfg.method)).unwrap_or(0);
    let header = if isp.id == "general" {
        t!("ÖNERİLEN", "RECOMMENDED")
    } else {
        upper(&t!("{} için", "For {}", isp.label(en)), en)
    };
    MethodList { header, main, more, ids, index }
}

/// Mac ve Android: proxy motorunun yontemleri. Saglayiciya gore oneri yok (yalnizca Kablonet olculdu);
/// TLS kaydini bolen ilk iki yontem onerilen bolumde.
#[cfg(not(windows))]
fn method_list(cfg: &AppConfig, _isp_index: usize, en: bool) -> MethodList {
    let (mut main, mut more, mut ids) = (Vec::new(), Vec::new(), Vec::new());
    for (n, m) in proxy::presets::METHODS.iter().enumerate() {
        let badge = if n == 0 { t!("Önerilen", "Recommended") } else { String::new() };
        let choice = Choice { id: s(m.id), title: s(m.label(en)), subtitle: s(m.about(en)), badge: s(badge) };
        if n < 2 { main.push(choice) } else { more.push(choice) }
        ids.push(m.id.to_owned());
    }
    let active = proxy::presets::method_or_default(&cfg.proxy_method).id;
    let index = ids.iter().position(|i| i == active).unwrap_or(0);
    MethodList { header: t!("ÖNERİLEN", "RECOMMENDED"), main, more, ids, index }
}

#[cfg(windows)]
fn method_name(cfg: &AppConfig) -> String {
    cfg.active_method().name
}

#[cfg(not(windows))]
fn method_name(cfg: &AppConfig) -> String {
    proxy::presets::method_or_default(&cfg.proxy_method).label(i18n::english()).into()
}

#[cfg(windows)]
fn set_method(cfg: &mut AppConfig, id: String) {
    cfg.method = id;
}

#[cfg(not(windows))]
fn set_method(cfg: &mut AppConfig, id: String) {
    cfg.proxy_method = id;
}

fn category_title(id: &str) -> String {
    match id {
        "discord" => "Discord".into(),
        "roblox" => "Roblox".into(),
        "wattpad" => "Wattpad".into(),
        "vpn" => t!("VPN sağlayıcılarının siteleri", "VPN providers' sites"),
        "other" => t!("Diğer (Pastebin, Azar)", "Other (Pastebin, Azar)"),
        _ => t!("Diğer", "Other"),
    }
}

/// Servisin ogrenilen siteye yazdigi neden (kayitta Turkce durur).
fn learn_reason(reason: &str) -> String {
    match reason {
        "yanıtsız kaldı" => t!("yanıtsız kaldı", "timed out"),
        "bağlantı sıfırlandı" => t!("bağlantı sıfırlandı", "connection reset"),
        other => other.to_owned(),
    }
}

/// Binlik ayracli sayi: 1.284 (Ingilizcede 1,284).
fn grouped(n: u64, en: bool) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, d) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(if en { ',' } else { '.' });
        }
        out.push(d);
    }
    out
}

fn host_items(list: &[String]) -> Vec<HostItem> {
    list.iter().map(|h| HostItem { key: s(h.as_str()), name: s(h.as_str()), note: s("") }).collect()
}

fn custom_dns_address(c: &CustomDns) -> String {
    match c.kind {
        CustomDnsKind::Doh => c.doh_url.clone(),
        CustomDnsKind::Udp => {
            if !c.v4.is_empty() {
                format!("{}:{}", c.v4, c.v4_port)
            } else {
                format!("[{}]:{}", c.v6, c.v6_port)
            }
        }
    }
}

fn new_custom_id(taken: &[String]) -> String {
    if !taken.iter().any(|t| t.eq_ignore_ascii_case("custom")) {
        return "custom".into();
    }
    let seed = now_ms();
    (0..1000u64)
        .map(|i| format!("custom:{:08x}", (seed.wrapping_mul(2_654_435_761).wrapping_add(i)) & 0xffff_ffff))
        .find(|id| !taken.iter().any(|t| t.eq_ignore_ascii_case(id)))
        .unwrap_or_else(|| "custom:ffffffff".into())
}

/// Kullanicinin yazdigi adresi ozel DNS girisine cevirir.
fn parse_custom_dns(name: &str, address: &str, bootstrap: &str) -> Result<CustomDns, String> {
    let a = address.trim();
    if a.is_empty() {
        return Err(t!("Bir adres gir.", "Enter an address."));
    }
    let name = if name.trim().is_empty() { t!("Özel DNS", "Custom DNS") } else { name.trim().to_owned() };
    let mut d = CustomDns { name, ..CustomDns::default() };
    if a.starts_with("https://") || a.starts_with("tls://") {
        d.kind = CustomDnsKind::Doh;
        d.doh_url = a.to_owned();
        d.bootstrap = bootstrap.trim().to_owned();
    } else if let Ok(sa) = a.parse::<std::net::SocketAddr>() {
        match sa {
            std::net::SocketAddr::V4(v) => {
                d.v4 = v.ip().to_string();
                d.v4_port = v.port();
            }
            std::net::SocketAddr::V6(v) => {
                d.v6 = v.ip().to_string();
                d.v6_port = v.port();
            }
        }
    } else if let Ok(ip) = a.parse::<std::net::IpAddr>() {
        match ip {
            std::net::IpAddr::V4(v) => {
                d.v4 = v.to_string();
                d.v4_port = 53;
            }
            std::net::IpAddr::V6(v) => {
                d.v6 = v.to_string();
                d.v6_port = 53;
            }
        }
    } else {
        return Err(t!(
            "Adres anlaşılamadı. IP (1.2.3.4), IP:port ya da https://… / tls://… gir.",
            "Couldn't understand the address. Enter an IP (1.2.3.4), IP:port or https://… / tls://…."
        ));
    }
    d.validate()?;
    Ok(d)
}

// ================================================================ pencere

/// Ikinci acilisi bildiren olay (Windows). Mac'te uygulamayi tek ornek tutan macOS'tur.
#[cfg(windows)]
pub type ShowEvent = windows_sys::Win32::Foundation::HANDLE;
#[cfg(not(windows))]
pub type ShowEvent = ();

pub fn run(show_event: ShowEvent) -> Result<(), slint::PlatformError> {
    // Mac: yerli pencere cubugu (trafik isiklari) icin pencere ozellikleri Slint'ten once secilir.
    #[cfg(target_os = "macos")]
    crate::macapp::select_backend()?;
    let app = AppWindow::new()?;
    let ctx = Rc::new(Ctx::new(&app, prefs::load(), std::env::var_os("GDPI3_TEST").is_some()));
    CTX.with(|c| *c.borrow_mut() = Some(ctx.clone()));
    let language = ctx.prefs.borrow().language;
    ctx.apply_language(language);
    app.global::<Motion>().set_enabled(winsys::animations_enabled());
    ctx.apply_prefs();
    // Hizmete baglanmadan once (ve hizmet kapaliysa hep) ekranda kayitli ayar gorunur;
    // varsayilanlar degil.
    ctx.show_saved_state();
    ctx.apply_engine();
    app.global::<AppState>().set_version(s(shared::VERSION));
    #[cfg(target_os = "macos")]
    {
        app.global::<AppState>().set_mac(true);
        let font = crate::macapp::ui_font();
        app.global::<crate::Type>().set_text(s(font.as_str()));
        app.global::<crate::Type>().set_display(s(font.as_str()));
    }
    // Android: sistemin yazi tipi (Segoe yok).
    #[cfg(target_os = "android")]
    {
        app.global::<AppState>().set_mobile(true);
        app.global::<crate::Type>().set_text(s("sans-serif"));
        app.global::<crate::Type>().set_display(s("sans-serif"));
        winsys::announce_first_frame(app.window());
    }

    bind_callbacks(&app);
    app.on_page_changed(|_, _| with_ctx(|c| c.poll_adblock()));
    if app.global::<AppState>().get_mobile() {
        ctx.watch_adblock(true);
        Timer::single_shot(STARTUP_GRACE, || with_ctx(|c| c.apply_engine()));
    }

    // Windows simge durumuna kucultmede (ve bazen ortulup acilinca) pencere icerigini atar;
    // Slint ise yalnizca degisen yerleri yeniden cizer. Pencere geri gelince tamami cizilsin.
    #[cfg(not(target_os = "android"))]
    app.window().on_winit_window_event({
        let weak = app.as_weak();
        move |_, event| {
            use winit::event::WindowEvent;
            let restore = match event {
                WindowEvent::Resized(size) => size.width > 0 && size.height > 0,
                WindowEvent::Occluded(false) | WindowEvent::Focused(true) => true,
                _ => false,
            };
            if restore {
                let weak = weak.clone();
                Timer::single_shot(Duration::from_millis(0), move || {
                    if let Some(app) = weak.upgrade() {
                        app.set_repaint_epoch(app.get_repaint_epoch().wrapping_add(1));
                    }
                });
            }
            slint::winit_030::EventResult::Propagate
        }
    });

    // Servis baglantisi: olaylar IPC is parcacigindan arayuz dongusune aktarilir.
    let client = Client::start("pencere", |inc| {
        let _ = slint::invoke_from_event_loop(move || with_ctx(|c| c.on_incoming(inc)));
    });
    *ctx.client.borrow_mut() = Some(client.clone());

    // Ikinci kez acilinca var olan pencere one gelir; tepsiden "Cik" denince pencere de kapanir.
    #[cfg(windows)]
    {
        let quit = winsys::quit_event() as usize;
        let show = show_event as usize;
        std::thread::Builder::new()
            .name("tek-ornek".into())
            .stack_size(64 * 1024)
            .spawn(move || {
                use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
                use windows_sys::Win32::System::Threading::{INFINITE, WaitForMultipleObjects};
                let handles = [quit as windows_sys::Win32::Foundation::HANDLE, show as _];
                loop {
                    let r = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
                    if r == WAIT_OBJECT_0 {
                        let _ = slint::invoke_from_event_loop(|| with_ctx(|c| c.quit_now()));
                        return;
                    }
                    if r != WAIT_OBJECT_0 + 1 {
                        return;
                    }
                    let _ = slint::invoke_from_event_loop(|| {
                        with_ctx(|c| {
                            if let Some(app) = c.ui() {
                                let _ = app.show();
                                app.window().with_winit_window(|w| {
                                    w.set_minimized(false);
                                    w.focus_window();
                                });
                            }
                        })
                    });
                }
            })
            .ok();
    }
    #[cfg(not(windows))]
    let _ = show_event;

    // Kapatinca tepside kalinacaksa tepsi sureci simdiden acilsin.
    #[cfg(windows)]
    if ctx.prefs.borrow().close_to_tray && !ctx.test_mode {
        spawn_tray();
    }

    // Test/ekran goruntusu: GDPI3_PAGE="derinlik:altsayfa", GDPI3_LIGHT=1.
    if ctx.test_mode {
        if let Some((d, sub)) = std::env::var("GDPI3_PAGE").ok().and_then(|v| {
            let (a, b) = v.split_once(':')?;
            Some((a.parse::<i32>().ok()?, b.parse::<i32>().ok()?))
        }) {
            app.set_depth(d);
            app.set_sub(sub);
        }
        if std::env::var_os("GDPI3_LIGHT").is_some() {
            app.global::<Theme>().set_dark(false);
        }
        // Gercek acilistaki gibi tercihler (ve pencere cercevesi) sonradan yeniden uygulansin:
        // servisten durum gelince first_run_tasks bunu yapar; test modunda o adim atlanir.
        if let Some(ms) = std::env::var("GDPI3_REAPPLY_MS").ok().and_then(|v| v.parse::<u64>().ok()) {
            Timer::single_shot(Duration::from_millis(ms), || with_ctx(|c| c.apply_prefs()));
        }
    }

    // Mac: oturum acilisinda (`--background`) pencere acilmaz, uygulama menu cubugunda bekler.
    let start_hidden = cfg!(target_os = "macos") && std::env::args().any(|a| a == "--background");
    if !start_hidden {
        app.show()?;
    }
    // Slint winit penceresini olay dongusu baslayinca olusturur; o ana kadar HWND yoktur.
    // Yuvarlak kose, golge, simge ve koyu cerceve pencere olusur olusmaz uygulanir.
    #[cfg(windows)]
    let styler = {
        let styler = Rc::new(Timer::default());
        let tries = Cell::new(0);
        let weak = app.as_weak();
        let keep = Rc::downgrade(&styler);
        styler.start(TimerMode::Repeated, Duration::from_millis(10), move || {
            tries.set(tries.get() + 1);
            let done = weak.upgrade().is_none_or(|app| style_window(&app));
            if done || tries.get() > 200 {
                if let Some(t) = keep.upgrade() {
                    t.stop();
                }
            }
        });
        styler
    };
    // Mac: menu cubugu simgesi, Dock'tan geri acma.
    #[cfg(target_os = "macos")]
    crate::macapp::install();
    #[cfg(windows)]
    slint::run_event_loop()?;
    // Mac: pencere gizlenince de uygulama menu cubugunda calismaya devam eder.
    #[cfg(target_os = "macos")]
    slint::run_event_loop_until_quit()?;
    // Android: etkinlik (activity) kapaninca doner; surec ve motor calismaya devam eder, etkinlik
    // yeniden acilinca bu islev bastan cagrilir. Eski istemci baglantisi birakilir.
    #[cfg(target_os = "android")]
    {
        slint::run_event_loop()?;
        client.stop();
    }
    #[cfg(windows)]
    drop(styler);
    CTX.with(|c| *c.borrow_mut() = None);
    Ok(())
}

/// Mac menu cubugu: Baglan / Kes.
#[cfg(target_os = "macos")]
pub fn menu_power_toggle() {
    with_ctx(|c| c.power_toggle());
}

/// Mac: menu cubugu, Dock ya da yeniden acilis pencereyi one getirir.
#[cfg(target_os = "macos")]
pub fn show_window() {
    with_ctx(|c| {
        if c.closing.get() {
            return;
        }
        crate::macapp::unhide_app();
        if let Some(app) = c.ui() {
            let _ = app.show();
            app.window().with_winit_window(|w| {
                w.set_minimized(false);
                w.focus_window();
            });
        }
    });
}

/// Mac menu cubugu: uygulamadan cik (sistem proxy ayari main'deki kapanista geri alinir).
#[cfg(target_os = "macos")]
pub fn quit_app() {
    with_ctx(|c| c.quit_now());
}

/// Android: uygulama one geldi ya da arkaya gitti; arkadayken ekrandaki sayac yenilenmez.
#[cfg(target_os = "android")]
pub fn set_foreground(on: bool) {
    with_ctx(|c| c.watch_adblock(on));
}

/// Android: cizilecek yuzey hazir; ilk kare hemen cizilsin.
#[cfg(target_os = "android")]
pub fn surface_ready() {
    with_ctx(|c| {
        if let Some(app) = c.app.upgrade() {
            app.window().request_redraw();
        }
    });
}

/// Android: sistemin koyu/acik gorunumu degisti; tema "Sistem"se yeniden uygulanir.
#[cfg(target_os = "android")]
pub fn system_theme_changed() {
    with_ctx(|c| c.apply_prefs());
}

/// Ayar degisikligi icin hizmeti baslatir. Windows'ta "acilista otomatik baglan" bu kez
/// uygulanmaz: ayar degistirmek baglanti acmamali. Mac ve Android'de motor uygulamanin icindedir.
fn start_service_for_settings() -> Result<(), String> {
    #[cfg(windows)]
    return winsys::start_service_without_connecting();
    #[cfg(not(windows))]
    return winsys::start_service();
}

#[cfg(windows)]
fn spawn_tray() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::process::Command::new(exe).arg("--tray").spawn();
    }
}

fn bind_callbacks(app: &AppWindow) {
    #[cfg(not(target_os = "android"))]
    app.global::<AppState>().on_drag_window({
        let weak = app.as_weak();
        move || {
            // Sol tus gercekten basili degilse suruklemeye girilmez: birakildiktan sonra baslayan
            // surukleme pencereyi bir sonraki tiklamaya kadar imlece yapistirir ve dongu durur.
            #[cfg(windows)]
            {
                use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
                if unsafe { GetAsyncKeyState(VK_LBUTTON as i32) } as u16 & 0x8000 == 0 {
                    return;
                }
            }
            if let Some(app) = weak.upgrade() {
                app.window().with_winit_window(|w| {
                    let _ = w.drag_window();
                });
            }
        }
    });
    app.on_minimize({
        let weak = app.as_weak();
        move || {
            if let Some(app) = weak.upgrade() {
                app.window().set_minimized(true);
            }
        }
    });
    app.on_close_window(|| with_ctx(|c| c.close_window()));
    app.window().on_close_requested(|| {
        with_ctx(|c| c.close_window());
        slint::CloseRequestResponse::KeepWindowShown
    });

    let st = app.global::<AppState>();
    st.on_power_toggle(|| with_ctx(|c| c.power_toggle()));
    st.on_start_service(|| {
        with_ctx(|c| match winsys::start_service() {
            Ok(()) => c.toast(&t!("Motor hizmeti başlatılıyor…", "Starting the engine service…"), false),
            Err(e) => c.toast(&e, true),
        })
    });
    st.on_select_isp(|i| {
        with_ctx(|c| {
            let Some(isp) = presets::ISPS.get(i as usize) else { return };
            let rec = isp.recommended();
            c.edit(move |cfg| {
                cfg.isp = isp.id.into();
                cfg.method = rec.id.into();
            });
            if isp.id != "general" {
                let en = i18n::english();
                c.toast(&t!("{} için önerilen yöntem seçildi: {}.", "Recommended method for {} selected: {}.", isp.label(en), rec.label(en)), false);
            }
        })
    });
    st.on_select_method(|i| {
        with_ctx(|c| {
            let Some(id) = c.method_ids.borrow().get(i as usize).cloned() else { return };
            c.edit(move |cfg| set_method(cfg, id));
        })
    });
    st.on_set_dns_mode(|i| {
        with_ctx(|c| {
            c.edit(move |cfg| {
                cfg.switch_dns_mode(match i {
                    0 => DnsMode::Off,
                    2 => DnsMode::Redirect,
                    _ => DnsMode::Encrypted,
                });
            })
        })
    });
    st.on_select_dns(|i| {
        with_ctx(|c| {
            let Some(id) = c.dns_ids.borrow().get(i as usize).cloned() else { return };
            c.edit(move |cfg| cfg.dns.provider = id);
        })
    });
    st.on_set_dns_fallback(|v| with_ctx(|c| c.edit(move |cfg| cfg.dns.fallback_to_system = v)));
    st.on_set_dns_skip_vpn(|v| with_ctx(|c| c.edit(move |cfg| cfg.dns.skip_on_vpn = v)));
    st.on_add_custom_dns(|name, addr, boot| {
        let mut out = String::new();
        with_ctx(|c| out = c.add_custom_dns(&name, &addr, &boot));
        s(out)
    });
    st.on_remove_custom_dns(|id| {
        let id = id.to_string();
        with_ctx(|c| {
            c.edit(move |cfg| {
                cfg.dns.custom.retain(|d| d.id != id);
                if cfg.dns.provider == id {
                    cfg.dns.provider = if cfg.dns.mode == DnsMode::Redirect { "yandex".into() } else { "cloudflare".into() };
                }
            })
        })
    });
    st.on_run_bench(|| with_ctx(|c| c.run_bench()));
    st.on_cancel_bench(|| with_ctx(|c| c.cancel_bench()));
    st.on_run_ping(|| with_ctx(|c| c.run_ping()));
    st.on_cancel_ping(|| with_ctx(|c| c.cancel_ping()));
    st.on_find_method(|| with_ctx(|c| c.find_method()));
    st.on_use_bench(|id| {
        let id = id.to_string();
        with_ctx(|c| {
            c.edit(move |cfg| {
                cfg.dns.mode = DnsMode::Encrypted;
                cfg.dns.provider = id;
            });
            c.toast(&t!("DNS değiştirildi.", "DNS changed."), false);
        })
    });
    st.on_set_scope_mode(|i| {
        with_ctx(|c| c.edit(move |cfg| cfg.scope.mode = if i == 1 { engine::ScopeMode::All } else { engine::ScopeMode::Smart }))
    });
    st.on_set_learning(|v| with_ctx(|c| c.edit(move |cfg| cfg.scope.learning = v)));
    st.on_toggle_category(|id, on| {
        let id = id.to_string();
        with_ctx(|c| {
            c.edit(move |cfg| {
                cfg.scope.categories.retain(|x| !x.eq_ignore_ascii_case(&id));
                if on {
                    cfg.scope.categories.push(id);
                }
            })
        })
    });
    st.on_add_target(|h| {
        let mut out = String::new();
        with_ctx(|c| out = c.add_host(&h, |c| &mut c.scope.targets));
        s(out)
    });
    st.on_remove_target(|h| {
        let h = h.to_string();
        with_ctx(|c| c.edit(move |cfg| cfg.scope.targets.retain(|x| x != &h)))
    });
    st.on_add_excluded(|h| {
        let mut out = String::new();
        with_ctx(|c| out = c.add_host(&h, |c| &mut c.scope.excluded));
        s(out)
    });
    st.on_remove_excluded(|h| {
        let h = h.to_string();
        with_ctx(|c| c.edit(move |cfg| cfg.scope.excluded.retain(|x| x != &h)))
    });
    st.on_set_adblock(|on| with_ctx(|c| c.set_adblock(on)));
    st.on_set_ad_level(|i| {
        let level = match i {
            0 => AdblockLevel::Low,
            2 => AdblockLevel::Max,
            _ => AdblockLevel::Medium,
        };
        with_ctx(|c| c.edit(move |cfg| cfg.adblock.level = level))
    });
    st.on_allow_ad(|h| {
        with_ctx(|c| {
            c.add_host(&h, |c| &mut c.adblock.allowed);
        })
    });
    st.on_remove_ad_allowed(|h| {
        let h = h.to_string();
        with_ctx(|c| c.edit(move |cfg| cfg.adblock.allowed.retain(|x| x != &h)))
    });
    st.on_forget_learned(|h| {
        let host = h.to_string();
        with_ctx(|c| {
            if let Some(client) = c.client() {
                client.request(Request::ForgetLearned { host }, |_| {});
            }
            c.refresh_state();
        })
    });
    st.on_clear_learned(|| {
        with_ctx(|c| {
            if let Some(client) = c.client() {
                client.request(Request::ClearLearned, |_| {});
            }
            c.refresh_state();
        })
    });
    st.on_set_start_with_windows(|v| with_ctx(|c| c.edit(move |cfg| cfg.start_with_windows = v)));
    st.on_set_auto_update(|v| with_ctx(|c| c.edit(move |cfg| cfg.updates = if v { UpdateMode::Auto } else { UpdateMode::Notify })));
    st.on_check_update(|| {
        with_ctx(|c| {
            let Some(client) = c.client() else {
                c.toast(&t!("Motor hizmetine bağlı değil.", "Not connected to the engine service."), true);
                return;
            };
            c.update_requested.set(true);
            client.send(Request::CheckUpdate { forced: true });
        })
    });
    st.on_install_update(|| with_ctx(|c| c.install_update()));
    st.on_set_auto_connect(|v| with_ctx(|c| c.edit(move |cfg| cfg.auto_connect = v)));
    st.on_set_tray_at_login(|v| {
        with_ctx(|c| {
            c.prefs.borrow_mut().tray_at_login = v;
            if !winsys::set_autorun(v) {
                c.toast(&t!("Oturum açılışı ayarı yazılamadı.", "Couldn't save the sign-in setting."), true);
            }
            c.save_prefs();
            c.apply_prefs();
        })
    });
    st.on_set_close_to_tray(|v| {
        with_ctx(|c| {
            c.prefs.borrow_mut().close_to_tray = v;
            c.save_prefs();
            c.apply_prefs();
        })
    });
    st.on_select_theme(|i| {
        with_ctx(|c| {
            c.prefs.borrow_mut().theme = i.clamp(0, 2) as u8;
            c.save_prefs();
            c.apply_prefs();
        })
    });
    st.on_select_language(|i| {
        let language = match i {
            1 => Language::Turkish,
            2 => Language::English,
            _ => Language::System,
        };
        with_ctx(|c| {
            c.apply_language(language);
            c.edit(move |cfg| cfg.language = language);
        })
    });
    st.on_open_url(|url| {
        if url.starts_with("https://") {
            winsys::shell_open(&url);
        }
    });
    st.on_open_logs(|| {
        let log = shared::paths::log_dir().join("service.log");
        if !log.exists() {
            with_ctx(|c| c.toast(&t!("Henüz günlük dosyası yok.", "There's no log file yet."), false));
            return;
        }
        // Android'de dosya acilamaz; gunluk metni paylasma menusuyle gonderilir.
        #[cfg(target_os = "android")]
        winsys::share_file_text(&log, "DPI UI");
        #[cfg(not(target_os = "android"))]
        winsys::shell_open(&log.display().to_string());
    });
}

/// Win11'de cercevesiz pencereye yuvarlak kose, DWM golgesi ve simge verir. Pencere henuz
/// olusmadiysa false doner.
#[cfg(windows)]
fn style_window(app: &AppWindow) -> bool {
    use windows_sys::Win32::Graphics::Dwm::{
        DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmExtendFrameIntoClientArea, DwmSetWindowAttribute,
    };
    use windows_sys::Win32::UI::Controls::MARGINS;

    let Some(hwnd) = hwnd_of(app) else { return false };
    {
        unsafe {
            let corner = DWMWCP_ROUND;
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                &corner as *const _ as *const core::ffi::c_void,
                size_of_val(&corner) as u32,
            );
            let margins = MARGINS { cxLeftWidth: 1, cxRightWidth: 1, cyTopHeight: 1, cyBottomHeight: 1 };
            DwmExtendFrameIntoClientArea(hwnd, &margins);
        }
        winsys::set_window_icons(hwnd);
        winsys::set_window_theme(hwnd, app.global::<Theme>().get_dark());
    }
    true
}

#[cfg(windows)]
fn hwnd_of(app: &AppWindow) -> Option<windows_sys::Win32::Foundation::HWND> {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    app.window()
        .with_winit_window(|w| match w.window_handle().map(|h| h.as_raw()) {
            Ok(RawWindowHandle::Win32(h)) => Some(h.hwnd.get() as windows_sys::Win32::Foundation::HWND),
            _ => None,
        })
        .flatten()
}

/// Arayuz testleri: ekrani gercek ayarlarla (hazir saglayici/yontem/DNS listeleri) doldurur.
#[cfg(test)]
pub(crate) fn populate_for_test(app: &AppWindow, engine: EngineStatus, learned: Vec<LearnedHost>) {
    let ctx = Ctx::new(app, Prefs::default(), true);
    ctx.connected.set(true);
    *ctx.engine.borrow_mut() = engine;
    *ctx.learned.borrow_mut() = learned;
    let mut cfg = AppConfig::default().sanitized();
    cfg.scope.targets = vec!["ornek-site.com".into()];
    cfg.scope.excluded = vec!["banka.com.tr".into()];
    ctx.apply_config(cfg);
    ctx.apply_learned();
    ctx.apply_engine();
    app.global::<AppState>().set_version(s(shared::VERSION));
}

/// Arayuz testleri: ayari degistirip ekrana uygular (orn. saglayici, DNS kipi).
#[cfg(test)]
pub(crate) fn config_for_test(app: &AppWindow, f: impl FnOnce(&mut AppConfig)) {
    let ctx = Ctx::new(app, Prefs::default(), true);
    let mut cfg = AppConfig::default().sanitized();
    f(&mut cfg);
    ctx.apply_config(cfg);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Dusuk sure kisa cubuk: hizli olan ustte ve kisa, yavas olan altta ve uzun.
    #[test]
    fn speed_bars_grow_with_the_time() {
        let site = |name: &str, ms: Option<u32>| ipc::SitePingEntry {
            id: name.into(), name: name.into(), host: name.into(), ok: ms.is_some(), dns_ms: Some(5), total_ms: ms, http_status: Some(200),
            error: ms.is_none().then(|| "zaman aşımı".into()),
        };
        let items = ping_items(&[site("Kick", Some(910)), site("X", None), site("YouTube", Some(140)), site("Netflix", Some(455))]);
        let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["YouTube", "Netflix", "Kick", "X"]);
        assert!(items[0].ratio < items[1].ratio && items[1].ratio < items[2].ratio);
        assert_eq!((items[2].ratio, items[2].note.as_str()), (1.0, "910 ms"));
        assert_eq!(items.iter().map(|i| i.level).take(3).collect::<Vec<_>>(), [0, 1, 2]);
        assert!(!items[3].ok && items[3].ratio == 0.0);
        // Hepsi hizliysa hepsi kisa; tek bir asiri yavas site digerlerini yok etmez.
        assert!(ping_items(&[site("a", Some(100)), site("b", Some(140))]).iter().all(|i| i.ratio <= 0.2 && i.level == 0));
        let far = ping_items(&[site("a", Some(140)), site("b", Some(9000))]);
        assert!(far[0].ratio > 0.08 && far[1].ratio == 1.0);
    }

    #[test]
    fn parses_custom_dns_inputs() {
        let a = parse_custom_dns("Ev", "9.9.9.9", "").unwrap();
        assert_eq!((a.kind, a.v4.as_str(), a.v4_port), (CustomDnsKind::Udp, "9.9.9.9", 53));
        let b = parse_custom_dns("", "77.88.8.8:1253", "").unwrap();
        assert_eq!((b.v4_port, b.name.as_str()), (1253, "Özel DNS"));
        let c = parse_custom_dns("v6", "[2a02:6b8::feed:ff]:1253", "").unwrap();
        assert_eq!(c.v6_port, 1253);
        let d = parse_custom_dns("NextDNS", "https://dns.nextdns.io/abc123", "45.90.28.0").unwrap();
        assert_eq!(d.kind, CustomDnsKind::Doh);
        assert!(parse_custom_dns("x", "https://dns.nextdns.io/abc", "").unwrap_err().contains("IP"));
        assert!(parse_custom_dns("x", "dns.google", "").is_err());
    }

    /// Gecici veri klasoru: hizmetin diske kaydettigi ayar ve ogrenilen siteler.
    fn saved_dir(name: &str, cfg: &AppConfig, learned: &[LearnedHost]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("gdpi3-saved-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.json"), serde_json::to_vec_pretty(cfg).unwrap()).unwrap();
        std::fs::write(dir.join("learned.json"), serde_json::to_vec_pretty(learned).unwrap()).unwrap();
        dir
    }

    /// Kullanicinin degistirdigi ayar: varsayilanlardan farkli (Slint'in baslangic degerleri
    /// varsayilanlarla ayni oldugu icin fark ekranda gorunur).
    fn user_settings() -> AppConfig {
        let mut cfg = AppConfig::default().sanitized();
        cfg.start_with_windows = false;
        cfg.auto_connect = false;
        let isp = &presets::ISPS[1];
        cfg.isp = isp.id.into();
        cfg.method = isp.recommended().id.into();
        cfg
    }

    fn snapshot(config: AppConfig) -> Box<StateSnapshot> {
        Box::new(StateSnapshot {
            service_version: shared::VERSION.into(),
            engine: EngineStatus::default(),
            config,
            learned: Vec::new(),
            conflicts: Vec::new(),
            update: UpdateStatus::default(),
        })
    }

    /// Pencere baglami ve ayar ekranina bagli geri cagrilar (tiklamalar `edit`e ulasir).
    fn wired(h: &crate::uitest::Harness, dir: std::path::PathBuf) -> Rc<Ctx> {
        let ctx = Rc::new(Ctx::new(&h.app, Prefs::default(), true));
        *ctx.saved_dir.borrow_mut() = Some(dir);
        CTX.with(|c| *c.borrow_mut() = Some(ctx.clone()));
        bind_callbacks(&h.app);
        ctx
    }

    /// Hizmet kapaliyken (orn. "Windows ile baslat" kapali, bilgisayar yeni acildi) ekran
    /// varsayilanlari degil, hizmetin kaydettigi ayari gosterir.
    #[test]
    fn offline_window_shows_saved_settings() {
        let h = crate::uitest::Harness::new(1.0);
        let ctx = Ctx::new(&h.app, Prefs::default(), true);
        let cfg = user_settings();
        let learned = vec![LearnedHost { host: "ornek.com".into(), reason: "yanıtsız kaldı".into(), at_ms: 1 }];
        *ctx.saved_dir.borrow_mut() = Some(saved_dir("show", &cfg, &learned));
        let st = h.app.global::<AppState>();
        assert!(st.get_start_with_windows() && st.get_auto_connect(), "baslangicta varsayilanlar");

        ctx.on_incoming(Incoming::Disconnected);
        assert!(st.get_service_missing());
        assert!(!st.get_start_with_windows(), "kayitli ayar: Windows ile baslat kapali");
        assert!(!st.get_auto_connect());
        assert_eq!(st.get_isp_index(), 1);
        assert_eq!(st.get_method_name(), method_name(&cfg).as_str());
        assert_eq!(st.get_learned().row_count(), 1);

        // Dosya hic yoksa hizmet de varsayilanlarla calisir; ekran da onlari gosterir.
        let empty = std::env::temp_dir().join(format!("gdpi3-saved-{}-none", std::process::id()));
        *ctx.saved_dir.borrow_mut() = Some(empty);
        ctx.on_incoming(Incoming::Disconnected);
        assert!(st.get_start_with_windows() && st.get_auto_connect());
        let _ = std::fs::remove_dir_all(saved_dir("show", &cfg, &[]));
    }

    /// Hizmet kapaliyken anahtar hemen yeni degerini gosterir; hizmet acilinca degisiklik onun
    /// (bu arada degismis olabilecek) ayarina uygulanir, hizmetin diger ayarlari korunur.
    #[test]
    fn offline_edit_shows_at_once_and_reaches_the_service() {
        let mut h = crate::uitest::Harness::new(1.0);
        let cfg = user_settings();
        let ctx = wired(&h, saved_dir("edit", &cfg, &[]));
        ctx.on_incoming(Incoming::Disconnected);
        h.app.set_depth(2);
        h.app.set_sub(4);
        h.advance(500);
        assert!(!h.state().get_start_with_windows());

        h.click(200.0, 110.0);
        h.advance(300);
        assert!(h.state().get_start_with_windows(), "degisiklik beklemeden gorunmeli");
        assert_eq!(ctx.pending_edits.borrow().len(), 1);
        assert!(!h.state().get_toast_error(), "bagli degil hatasi gosterilmemeli");

        // Hizmet ayarin bir baska alanini da tutuyor (otomatik guncelleme kapali).
        let mut service_cfg = cfg.clone();
        service_cfg.updates = UpdateMode::Notify;
        ctx.on_incoming(Incoming::Connected(snapshot(service_cfg)));
        let shown = ctx.config.borrow().clone().unwrap();
        assert!(shown.start_with_windows, "bekleyen degisiklik uygulanmali");
        assert_eq!(shown.updates, UpdateMode::Notify, "hizmetin ayari korunmali");
        assert!(ctx.pending_edits.borrow().is_empty());
        assert!(h.state().get_start_with_windows());
        assert!(!h.state().get_auto_update());
        assert!(!h.state().get_service_missing());
        CTX.with(|c| *c.borrow_mut() = None);
        let _ = std::fs::remove_dir_all(saved_dir("edit", &cfg, &[]));
    }

    /// Hizmet belirli surede acilmazsa degisiklik atilir, ekran kayitli ayara doner.
    #[test]
    fn offline_edit_is_undone_if_the_service_never_starts() {
        let mut h = crate::uitest::Harness::new(1.0);
        let ctx = wired(&h, saved_dir("timeout", &user_settings(), &[]));
        ctx.on_incoming(Incoming::Disconnected);
        h.app.set_depth(2);
        h.app.set_sub(4);
        h.advance(500);
        h.click(200.0, 110.0);
        h.advance(300);
        assert!(h.state().get_start_with_windows());

        h.advance(SERVICE_START_WAIT.as_millis() as u64);
        assert!(ctx.pending_edits.borrow().is_empty());
        assert!(!h.state().get_start_with_windows(), "kayitli ayara donmeli");
        assert!(h.state().get_toast_error());
        CTX.with(|c| *c.borrow_mut() = None);
        let _ = std::fs::remove_dir_all(saved_dir("timeout", &user_settings(), &[]));
    }

    /// Dokununca tarama en az MIN_BUSY gorunur; hic yanit gelmezse MAX_PENDING sonra gercek durum.
    #[test]
    fn connecting_is_shown_long_enough() {
        let h = crate::uitest::Harness::new(1.0);
        let ctx = Ctx::new(&h.app, Prefs::default(), true);
        let power = || h.app.global::<AppState>().get_power();
        ctx.connected.set(true);

        ctx.engine.borrow_mut().state = EngineState::On;
        ctx.pending_connect.set(Some(Instant::now()));
        ctx.apply_engine();
        assert_eq!(power(), PowerState::Connecting, "sonuc hemen geldi ama tarama surmeli");
        ctx.pending_connect.set(Some(Instant::now() - MIN_BUSY));
        ctx.apply_engine();
        assert_eq!(power(), PowerState::On);
        assert!(ctx.pending_connect.get().is_none());

        ctx.engine.borrow_mut().state = EngineState::Off;
        ctx.pending_connect.set(Some(Instant::now() - Duration::from_secs(2)));
        ctx.apply_engine();
        assert_eq!(power(), PowerState::Connecting, "motor henuz yanit vermedi");
        ctx.pending_connect.set(Some(Instant::now() - MAX_PENDING));
        ctx.apply_engine();
        assert_eq!(power(), PowerState::Off, "yanit gelmezse gercek durum gosterilmeli");
    }

    /// Bagliyken ard arda iki duzenleme: ikincisi birincinin yazdigi ayari gormeli.
    #[test]
    fn consecutive_edits_keep_both_changes() {
        let h = crate::uitest::Harness::new(1.0);
        let ctx = Ctx::new(&h.app, Prefs::default(), true);
        ctx.connected.set(true);
        *ctx.client.borrow_mut() = Some(Client::disconnected_for_test());
        ctx.apply_config(AppConfig::default().sanitized());

        ctx.edit(|c| c.scope.targets.push("bir.com".into()));
        ctx.edit(|c| c.scope.targets.push("iki.com".into()));
        let targets = ctx.config.borrow().as_ref().unwrap().scope.targets.clone();
        assert!(targets.iter().any(|h| h == "bir.com"), "ilk duzenleme durmali: {targets:?}");
        assert!(targets.iter().any(|h| h == "iki.com"), "ikinci duzenleme durmali: {targets:?}");
    }

    /// Eski yanki yarisi: A ve B gonderildikten sonra A'nin yankisi gelirse
    /// B ezilmemeli; ardindan C de uzerine eklenebilmeli.
    #[test]
    fn stale_config_echo_does_not_overwrite_newer_edits() {
        let h = crate::uitest::Harness::new(1.0);
        let ctx = Ctx::new(&h.app, Prefs::default(), true);
        ctx.connected.set(true);
        *ctx.client.borrow_mut() = Some(Client::disconnected_for_test());
        ctx.apply_config(AppConfig::default().sanitized());

        ctx.edit(|c| c.scope.targets.push("a.example.com".into()));
        let cfg_a = ctx.config.borrow().clone().unwrap();
        ctx.edit(|c| c.scope.targets.push("b.example.com".into()));
        let cfg_b = ctx.config.borrow().clone().unwrap();
        assert_eq!(ctx.in_flight_configs.borrow().len(), 2);

        // A'nin (eski) yankisi: B hala yolda oldugu icin uygulanmamali.
        ctx.on_incoming(Incoming::Event(Event::Config { config: Box::new(cfg_a) }));
        assert_eq!(ctx.config.borrow().as_ref().unwrap(), &cfg_b, "eski yanki B'yi ezmemeli");
        assert_eq!(ctx.in_flight_configs.borrow().len(), 1, "A duser, B kalir");

        ctx.edit(|c| c.scope.targets.push("c.example.com".into()));
        let targets = ctx.config.borrow().as_ref().unwrap().scope.targets.clone();
        assert!(targets.iter().any(|t| t == "a.example.com"), "A durmali: {targets:?}");
        assert!(targets.iter().any(|t| t == "b.example.com"), "B durmali: {targets:?}");
        assert!(targets.iter().any(|t| t == "c.example.com"), "C durmali: {targets:?}");

        // Dis degisiklik (kuyrukta yok): kuyruk temizlenir ve uygulanir.
        let mut external = AppConfig::default().sanitized();
        external.scope.targets = vec!["dis.example.com".into()];
        ctx.on_incoming(Incoming::Event(Event::Config { config: Box::new(external.clone()) }));
        assert_eq!(ctx.config.borrow().as_ref().unwrap(), &external);
        assert!(ctx.in_flight_configs.borrow().is_empty());
    }

    /// Hizmet site listesini siralayip yankilar: alfabetik olmayan eklemelerde de eski yanki taninmali.
    #[test]
    fn reordered_echo_from_the_service_is_still_recognized() {
        let h = crate::uitest::Harness::new(1.0);
        let ctx = Ctx::new(&h.app, Prefs::default(), true);
        ctx.connected.set(true);
        *ctx.client.borrow_mut() = Some(Client::disconnected_for_test());
        ctx.apply_config(AppConfig::default().sanitized());

        let mut first = ctx.config.borrow().clone().unwrap();
        first.scope.targets = vec!["z.example.com".into(), "a.example.com".into()];
        let sent = first.scope.targets.clone();
        ctx.edit(move |c| c.scope.targets = sent);
        ctx.edit(|c| c.scope.targets.push("b.example.com".into()));
        ctx.on_incoming(Incoming::Event(Event::Config { config: Box::new(first.sanitized()) }));
        assert_eq!(ctx.config.borrow().as_ref().unwrap().scope.targets, ["a.example.com", "b.example.com", "z.example.com"]);
        assert_eq!(ctx.in_flight_configs.borrow().len(), 1);
    }

    #[test]
    fn add_host_accepts_urls_and_many_domains() {
        let h = crate::uitest::Harness::new(1.0);
        let ctx = Ctx::new(&h.app, Prefs::default(), true);
        ctx.apply_config(AppConfig::default().sanitized());

        let err = ctx.add_host("https://libgen.bz/path, http://libgen.li:443\nlibgen.gl", |c| &mut c.scope.targets);
        assert!(err.is_empty(), "{err}");
        let targets = ctx.config.borrow().as_ref().unwrap().scope.targets.clone();
        assert_eq!(targets, ["libgen.bz", "libgen.li", "libgen.gl"]);

        let err = ctx.add_host("\"libgen.li, libgen.gl,libgen.la; libgen.vg\"", |c| &mut c.scope.targets);
        assert!(err.is_empty(), "{err}");
        let targets = ctx.config.borrow().as_ref().unwrap().scope.targets.clone();
        assert_eq!(targets, ["libgen.bz", "libgen.li", "libgen.gl", "libgen.la", "libgen.vg"]);

        let bad = ctx.add_host("bu bir alan adi degil", |c| &mut c.scope.targets);
        assert!(!bad.is_empty(), "gecersiz girdi hata vermeli");
        let again = ctx.add_host("https://libgen.bz/", |c| &mut c.scope.targets);
        assert!(!again.is_empty(), "listedeki alan yeniden eklenmemeli");
        assert_eq!(ctx.config.borrow().as_ref().unwrap().scope.targets, targets);
    }

    #[test]
    fn add_host_rejects_mixed_valid_and_invalid_batch() {
        let h = crate::uitest::Harness::new(1.0);
        let ctx = Ctx::new(&h.app, Prefs::default(), true);
        ctx.apply_config(AppConfig::default().sanitized());

        let err = ctx.add_host("good.com, not a domain", |c| &mut c.scope.targets);
        assert!(!err.is_empty(), "karisik toplu giris hata vermeli: {err}");
        assert!(err.contains("not"), "hata gecersiz ogeyi saymali: {err}");
        assert!(ctx.config.borrow().as_ref().unwrap().scope.targets.is_empty(), "hicbiri eklenmemeli");

        let ok = ctx.add_host("good.com", |c| &mut c.scope.targets);
        assert!(ok.is_empty(), "{ok}");
        assert_eq!(ctx.config.borrow().as_ref().unwrap().scope.targets, ["good.com"]);
    }
}
