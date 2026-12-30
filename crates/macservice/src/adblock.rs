//! Reklam engelleyicinin telefondaki yonetimi: filtre listesini indirir ve saklar, engellenenleri
//! sayar. Karari `adblock` paketi verir, baglantiyi proxy geri cevirir.
//!
//! Listeler topluluk projelerinin (GPLv3) kendi adreslerinden cihaza iner; uygulamayla dagitilmaz.
//! Inene kadar gomulu temel liste calisir. Engellenen adlar yalnizca bellekte tutulur; diske
//! sadece toplam sayi yazilir.

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use adblock::{Category, Filters, Options};
use shared::config::{AdblockLevel, AdblockSettings};
use shared::ipc::{AdblockStatus, BlockedHost};

use crate::http;
use crate::{info, warn};

struct Source {
    category: Category,
    /// Bu seviyeden itibaren indirilir.
    level: AdblockLevel,
    name: &'static str,
    /// Sirayla denenir.
    urls: &'static [&'static str],
    /// Inemezse guncelleme basarisiz sayilir (digerleri olmadan da liste kullanilir).
    required: bool,
}

macro_rules! hagezi {
    ($file:literal, $category:ident, $level:ident) => {
        Source {
            category: Category::$category,
            level: AdblockLevel::$level,
            name: concat!("HaGeZi ", $file),
            urls: &[
                concat!("https://raw.githubusercontent.com/hagezi/dns-blocklists/main/adblock/", $file, ".txt"),
                concat!("https://cdn.jsdelivr.net/gh/hagezi/dns-blocklists@latest/adblock/", $file, ".txt"),
            ],
            required: false,
        }
    };
}

const SOURCES: &[Source] = &[
    // Reklam ve izleme sunuculari (bircok listenin alan adi duzeyine indirilmis birlesimi; bolum
    // basliklari turu belirler).
    Source {
        category: Category::Ads,
        level: AdblockLevel::Low,
        name: "AdGuard DNS filter",
        urls: &[
            "https://raw.githubusercontent.com/AdguardTeam/AdGuardSDNSFilter/gh-pages/Filters/filter.txt",
            "https://cdn.jsdelivr.net/gh/AdguardTeam/AdGuardSDNSFilter@gh-pages/Filters/filter.txt",
            "https://adguardteam.github.io/AdGuardSDNSFilter/Filters/filter.txt",
        ],
        required: true,
    },
    // Acilir pencere reklamlari.
    hagezi!("popupads", Ads, Low),
    // Telefon ureticilerinin kendi uygulamalarina koydugu reklamlar.
    hagezi!("native.xiaomi", Ads, Low),
    hagezi!("native.samsung", Ads, Low),
    hagezi!("native.oppo-realme", Ads, Low),
    hagezi!("native.vivo", Ads, Low),
    hagezi!("native.huawei", Ads, Low),
    // Dolandirici ve zararli siteler.
    hagezi!("tif.mini", Harmful, Medium),
    Source {
        category: Category::Harmful,
        level: AdblockLevel::Medium,
        name: "uBlock filters - Badware risks",
        urls: &[
            "https://ublockorigin.github.io/uAssets/filters/badware.txt",
            "https://raw.githubusercontent.com/uBlockOrigin/uAssets/master/filters/badware.txt",
        ],
        required: false,
    },
    // En yuksek seviye: siki reklam/izleyici listesi ve cerez onay hizmetleri. ("Ultimate" listesi
    // Facebook'un kendi sunucusunu da kestigi icin kullanilmiyor; olcum 2026-12-30.)
    hagezi!("pro.plus", Strict, Max),
    Source {
        category: Category::Strict,
        level: AdblockLevel::Max,
        name: "EasyList Cookie (third-party)",
        urls: &[
            "https://raw.githubusercontent.com/easylist/easylist/master/easylist_cookie/easylist_cookie_thirdparty.txt",
            "https://cdn.jsdelivr.net/gh/easylist/easylist@master/easylist_cookie/easylist_cookie_thirdparty.txt",
        ],
        required: false,
    },
];

/// Bundan az kural cozulduyse inen sey liste degildir (hata sayfasi, yarim dosya).
const MIN_RULES: usize = 20_000;
const MAX_DOWNLOAD: u64 = 16 * 1024 * 1024;
const MAX_TEXT: u64 = 48 * 1024 * 1024;
const MAX_AGE_MS: u64 = 3 * 24 * 3600 * 1000;
const RECHECK: Duration = Duration::from_secs(6 * 3600);
const RETRY: Duration = Duration::from_secs(20 * 60);
const RECENT: usize = 24;
/// Tehlikeli site uyarisi: ayni site icin en sik bu arayla, farkli siteler arasinda en az `WARN_GAP`.
const WARN_AGAIN: Duration = Duration::from_secs(3600);
const WARN_GAP: Duration = Duration::from_secs(8);
/// Sayac bu kadar arttikca diske yazilir; her engellemede yazmak pili ve bellegi yorardi.
const SAVE_EVERY: u64 = 200;

/// Zararli listesindeki bir site engellendi: kullaniciya haber verilir (Android bildirimi).
pub static THREAT: OnceLock<fn(&str)> = OnceLock::new();

pub type Fetch = dyn Fn(&str) -> Result<String, String> + Send + Sync;

pub struct AdBlocker {
    dir: PathBuf,
    fetch: Box<Fetch>,
    builtin: Filters,
    list: RwLock<Arc<Filters>>,
    options: RwLock<Options>,
    level: Mutex<AdblockLevel>,
    /// Uyari sayfasinda ya da bildirimde "Yine de ac" denenler; uygulama kapanana kadar gecerli.
    passed: RwLock<engine::HostSet>,
    warned: Mutex<HashMap<String, Instant>>,
    /// Listenin indirildigi an ve seviye.
    updated: Mutex<Option<(u64, AdblockLevel)>>,
    loaded: Mutex<bool>,
    blocked: AtomicU64,
    saved: AtomicU64,
    recent: Mutex<VecDeque<BlockedHost>>,
    /// Yenileme is parcacigi (ilk acilista baslar) buradan uyandirilir.
    worker: Mutex<Option<SyncSender<()>>>,
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

impl AdBlocker {
    pub fn new(dir: PathBuf) -> Arc<Self> {
        Self::with_fetch(dir, Box::new(download))
    }

    /// `fetch`: adresteki metin (testlerde ag yerine sahte).
    pub fn with_fetch(dir: PathBuf, fetch: Box<Fetch>) -> Arc<Self> {
        let total = std::fs::read_to_string(dir.join("total")).ok().and_then(|t| t.trim().parse().ok()).unwrap_or(0);
        Arc::new(Self {
            dir,
            fetch,
            builtin: Filters::builtin(),
            list: RwLock::default(),
            options: RwLock::default(),
            level: Mutex::default(),
            passed: RwLock::default(),
            warned: Mutex::default(),
            updated: Mutex::new(None),
            loaded: Mutex::new(false),
            blocked: AtomicU64::new(total),
            saved: AtomicU64::new(total),
            recent: Mutex::default(),
            worker: Mutex::new(None),
        })
    }

    fn list_file(&self) -> PathBuf {
        self.dir.join("filters.bin")
    }

    /// Diskteki listeyi ilk gerektiginde yukler (engelleyiciyi hic acmayanda bellek harcanmaz).
    fn load(&self) {
        let mut loaded = self.loaded.lock().unwrap();
        if std::mem::replace(&mut *loaded, true) {
            return;
        }
        let Ok(data) = std::fs::read(self.list_file()) else { return };
        // Basinda indirilme ani (8 bayt) ve seviye (1 bayt), ardinda kurallar.
        let parsed = data.split_first_chunk::<9>().and_then(|(head, rules)| {
            let level = [AdblockLevel::Low, AdblockLevel::Medium, AdblockLevel::Max].into_iter().find(|l| *l as u8 == head[8])?;
            Some(((u64::from_le_bytes(head[..8].try_into().ok()?), level), Filters::from_bytes(rules)?))
        });
        match parsed {
            Some((at, rules)) => {
                info!("Filtre listesi yüklendi: {} kural.", rules.len());
                *self.list.write().unwrap() = Arc::new(rules);
                *self.updated.lock().unwrap() = Some(at);
            }
            None => warn!("Kayıtlı filtre listesi okunamadı; yeniden indirilecek."),
        }
    }

    /// Engelleme acildi: liste yuklenir; yoksa ya da eskiyse arka planda yenilenir ve acik
    /// kaldikca guncel tutulur.
    pub fn activate(self: &Arc<Self>) {
        self.load();
        let mut worker = self.worker.lock().unwrap();
        if let Some(tx) = worker.as_ref() {
            let _ = tx.try_send(());
            return;
        }
        let (tx, rx) = mpsc::sync_channel(1);
        let weak = Arc::downgrade(self);
        let started = std::thread::Builder::new().name("filtre-listesi".into()).spawn(move || {
            loop {
                let wait = {
                    let Some(me) = weak.upgrade() else { return };
                    match me.stale().then(|| me.update()) {
                        Some(Err(e)) => {
                            warn!("Filtre listesi indirilemedi: {e}");
                            RETRY
                        }
                        _ => RECHECK,
                    }
                };
                if matches!(rx.recv_timeout(wait), Err(RecvTimeoutError::Disconnected)) {
                    return;
                }
            }
        });
        if started.is_ok() {
            *worker = Some(tx);
        }
    }

    fn stale(&self) -> bool {
        let updated = *self.updated.lock().unwrap();
        // Saat geri alindiysa (gelecekteki tarih) ya da seviye yukseldiyse de yenilenir.
        updated.is_none_or(|(at, level)| level < *self.level.lock().unwrap() || now_ms().checked_sub(at).is_none_or(|age| age > MAX_AGE_MS))
    }

    /// Listeleri indirir, denetler ve kullanmaya baslar. Basarisizsa eldeki liste kalir.
    fn update(&self) -> Result<(), String> {
        let level = *self.level.lock().unwrap();
        let mut texts = Vec::new();
        for source in SOURCES.iter().filter(|s| s.level <= level) {
            let mut last = String::new();
            let text = source.urls.iter().find_map(|url| (self.fetch)(url).map_err(|e| last = e).ok());
            match text {
                Some(text) => texts.push((source.category, text)),
                None if source.required => return Err(format!("{}: {last}", source.name)),
                None => warn!("{} indirilemedi: {last}", source.name),
            }
        }
        let filters = Filters::parse(texts.iter().map(|(c, t)| (*c, t.as_str())));
        drop(texts);
        if filters.len() < MIN_RULES {
            return Err("indirilen liste geçersiz".into());
        }
        let at = now_ms();
        let mut data = at.to_le_bytes().to_vec();
        data.push(level as u8);
        data.extend(filters.to_bytes());
        if let Err(e) = self.write("filters.bin", &data) {
            // Bellekteki liste yine kullanilir; yeniden acilista bir daha iner.
            warn!("Filtre listesi kaydedilemedi: {e}");
        }
        info!("Filtre listesi güncellendi: {} kural.", filters.len());
        *self.list.write().unwrap() = Arc::new(filters);
        *self.updated.lock().unwrap() = Some((at, level));
        Ok(())
    }

    /// Once gecici dosyaya: yarim kalan yazma eski dosyayi bozmaz.
    fn write(&self, name: &str, data: &[u8]) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let tmp = self.dir.join(format!("{name}.tmp"));
        std::fs::write(&tmp, data)?;
        std::fs::rename(tmp, self.dir.join(name))
    }

    pub fn set_options(&self, s: &AdblockSettings) {
        let (medium, max) = (s.level >= AdblockLevel::Medium, s.level == AdblockLevel::Max);
        *self.options.write().unwrap() = Options { trackers: medium, harmful: medium, strict: max, allowed: engine::HostSet::new(&s.allowed) };
        let before = std::mem::replace(&mut *self.level.lock().unwrap(), s.level);
        // Yukselen seviyenin listeleri simdi inmeye baslasin (engelleyici aciksa).
        if s.level > before {
            if let Some(tx) = self.worker.lock().unwrap().as_ref() {
                let _ = tx.try_send(());
            }
        }
    }

    /// Ad neden engelli (degilse `None`)? Saymaz.
    pub fn blocked_as(&self, host: &str) -> Option<Category> {
        if self.passed.read().unwrap().matches(host) {
            return None;
        }
        let list = self.list.read().unwrap().clone();
        adblock::blocked_as(host, &self.options.read().unwrap(), &list, &self.builtin)
    }

    /// "Yine de ac": uygulama kapanana kadar engellenmez.
    pub fn allow_for_now(&self, host: &str) {
        self.passed.write().unwrap().insert(host);
    }

    fn warn_about(&self, host: &str) {
        let Some(notify) = THREAT.get() else { return };
        let now = Instant::now();
        let mut warned = self.warned.lock().unwrap();
        warned.retain(|_, at| now.duration_since(*at) < WARN_AGAIN);
        if warned.contains_key(host) || warned.values().any(|at| now.duration_since(*at) < WARN_GAP) {
            return;
        }
        warned.insert(host.to_owned(), now);
        drop(warned);
        notify(host);
    }

    /// Proxy'nin suzgeci: bu ada baglanilmasin mi? Engellenenler sayilir; `warn`: tehlikeli siteyse
    /// kullaniciya bildirilsin.
    pub fn check(&self, host: &str, warn: bool) -> bool {
        let Some(category) = self.blocked_as(host) else { return false };
        if warn && category == Category::Harmful {
            self.warn_about(host);
        }
        let total = self.blocked.fetch_add(1, Ordering::Relaxed) + 1;
        {
            let mut recent = self.recent.lock().unwrap();
            let seen = recent.iter().position(|b| b.host == host).and_then(|i| recent.remove(i));
            let entry = match seen {
                Some(b) => BlockedHost { count: b.count.saturating_add(1), ..b },
                None => BlockedHost { host: host.to_owned(), count: 1 },
            };
            recent.push_front(entry);
            recent.truncate(RECENT);
        }
        if total.saturating_sub(self.saved.load(Ordering::Relaxed)) >= SAVE_EVERY {
            self.save_total();
        }
        true
    }

    pub fn save_total(&self) {
        let total = self.blocked.load(Ordering::Relaxed);
        if self.saved.swap(total, Ordering::Relaxed) != total {
            let _ = self.write("total", total.to_string().as_bytes());
        }
    }

    pub fn status(&self) -> AdblockStatus {
        AdblockStatus { blocked: self.blocked.load(Ordering::Relaxed), recent: self.recent.lock().unwrap().iter().cloned().collect() }
    }
}

/// Listeyi (gzip ile) indirir. Yonlendirme yalnizca ayni sunucuda izlenir.
fn download(url: &str) -> Result<String, String> {
    let host = url.strip_prefix("https://").and_then(|r| r.split('/').next()).unwrap_or_default().to_owned();
    let opts = http::Options {
        deadline: Duration::from_secs(120),
        max_body: MAX_DOWNLOAD,
        headers: &[("Accept-Encoding", "gzip")],
        ..http::Options::default()
    };
    let mut body = Vec::new();
    let head = http::get_following(url, &opts, &|h| h == host, &mut body)?;
    let mut text = Vec::new();
    match head.encoding.as_deref() {
        Some("gzip") => {
            // Sinir: kucuk bir dosya acilinca bellegi dolduramasin.
            flate2::read::MultiGzDecoder::new(&body[..]).take(MAX_TEXT).read_to_end(&mut text).map_err(|e| e.to_string())?;
        }
        None | Some("identity") => text = body,
        Some(other) => return Err(format!("sıkıştırma: {other}")),
    }
    Ok(String::from_utf8_lossy(&text).into_owned())
}

#[cfg(test)]
impl AdBlocker {
    fn blocks(&self, host: &str) -> bool {
        self.check(host, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("dpi-adblock-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn big_list() -> String {
        (0..MIN_RULES).map(|i| format!("||reklam{i}.example^\n")).collect()
    }

    #[test]
    fn list_downloads_survives_restart_and_falls_back_to_mirrors() {
        let d = dir("indir");
        // Ilk adres ve istege bagli liste yanit vermiyor: yedek adres yeterli.
        let fetch = |url: &str| if url.contains("jsdelivr") { Ok(big_list()) } else { Err("yok".into()) };
        let a = AdBlocker::with_fetch(d.clone(), Box::new(fetch));
        assert!(a.blocks("x.doubleclick.net"), "liste inmeden gomulu liste calisir");
        assert!(!a.blocks("reklam7.example"));
        assert!(a.stale());
        a.update().unwrap();
        assert!(a.blocks("cdn.reklam7.example") && !a.stale());
        a.save_total();
        assert_eq!(a.status().blocked, 2);

        let b = AdBlocker::with_fetch(d.clone(), Box::new(|_| panic!("yeni liste varken indirilmemeli")));
        b.load();
        assert!(!b.stale() && b.blocks("reklam7.example"));
        assert_eq!(b.status().blocked, 3, "toplam yeniden acilista surer");
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn bad_download_keeps_the_working_list() {
        let d = dir("bozuk");
        let good = Arc::new(AtomicBool::new(true));
        let g = good.clone();
        let a = AdBlocker::with_fetch(d.clone(), Box::new(move |_| Ok(if g.load(Ordering::SeqCst) { big_list() } else { "<html>404</html>".into() })));
        a.update().unwrap();
        good.store(false, Ordering::SeqCst);
        assert!(a.update().is_err());
        assert!(a.blocks("reklam1.example"));
        // Diskteki dosya bozulursa gomulu listeyle devam edilir ve yeniden indirilir.
        std::fs::write(d.join("filters.bin"), b"bozuk").unwrap();
        let b = AdBlocker::with_fetch(d.clone(), Box::new(|_| Err("yok".into())));
        b.load();
        assert!(b.stale() && b.blocks("doubleclick.net") && !b.blocks("reklam1.example"));
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn recent_hosts_are_unique_newest_first_and_user_can_allow() {
        let d = dir("son");
        let a = AdBlocker::with_fetch(d.clone(), Box::new(|_| Err("yok".into())));
        for h in ["a.doubleclick.net", "criteo.com", "a.doubleclick.net"] {
            assert!(a.blocks(h));
        }
        let recent = a.status().recent;
        assert_eq!(recent, [BlockedHost { host: "a.doubleclick.net".into(), count: 2 }, BlockedHost { host: "criteo.com".into(), count: 1 }]);
        a.set_options(&AdblockSettings { allowed: vec!["criteo.com".into()], level: AdblockLevel::Low, ..AdblockSettings::default() });
        assert!(!a.blocks("criteo.com") && !a.blocks("www.google-analytics.com"), "izinli ad ve kapatilan izleyici turu");
        for i in 0..100 {
            a.blocks(&format!("r{i}.criteo.net"));
        }
        assert_eq!(a.status().recent.len(), RECENT);
    }

    /// Seviye yukselince eksik listeler iner; dusunce inenler kalir ama uygulanmaz.
    #[test]
    fn raising_the_level_fetches_the_missing_lists() {
        let d = dir("seviye");
        let asked = Arc::new(Mutex::new(Vec::<String>::new()));
        let log = asked.clone();
        let fetch = move |url: &str| {
            log.lock().unwrap().push(url.to_owned());
            Ok(if url.contains("AdGuard") { big_list() } else if url.contains("pro.plus") { "||siki.example^".into() } else if url.contains("tif") { "||tuzak.example^".into() } else { String::new() })
        };
        let a = AdBlocker::with_fetch(d.clone(), Box::new(fetch));
        let set = |level| a.set_options(&AdblockSettings { level, ..AdblockSettings::default() });
        let has = |name: &str| asked.lock().unwrap().iter().any(|u| u.contains(name));
        set(AdblockLevel::Low);
        a.update().unwrap();
        assert!(!has("tif") && !has("pro.plus") && !a.stale());
        set(AdblockLevel::Medium);
        assert!(a.stale());
        a.update().unwrap();
        assert!(has("tif") && !has("pro.plus") && a.blocks("tuzak.example") && !a.blocks("siki.example"));
        set(AdblockLevel::Max);
        a.update().unwrap();
        assert!(a.blocks("siki.example") && a.blocks("consent.cookiebot.com"));
        assert_eq!(a.blocked_as("tuzak.example"), Some(Category::Harmful));
        a.allow_for_now("tuzak.example");
        assert!(!a.blocks("www.tuzak.example"), "yine de ac");
        set(AdblockLevel::Low);
        assert!(!a.stale() && !a.blocks("siki.example") && a.blocks("reklam1.example"));
        std::fs::remove_dir_all(d).unwrap();
    }

    /// Gercek adreslerden indirir (ag gerekir): `cargo test -p macservice real_lists -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn real_lists_download() {
        for s in SOURCES {
            for url in s.urls {
                let t = std::time::Instant::now();
                let r = download(url);
                println!("{} {:?} {:?}", url, r.as_ref().map(String::len), t.elapsed());
                assert!(r.is_ok());
            }
        }
        let d = dir("gercek");
        let a = AdBlocker::new(d.clone());
        a.update().unwrap();
        println!("{} kural", a.list.read().unwrap().len());
        assert!(a.blocks("googleads.g.doubleclick.net") && !a.blocks("www.google.com"));
        std::fs::remove_dir_all(d).unwrap();
    }
}
