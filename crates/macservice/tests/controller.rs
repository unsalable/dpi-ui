//! Mac hizmetinin denetleyicisi: baglan/kes, ayar degisikligi, PAC ve sistem ayari. Sistem
//! ayari sahte (cagrilari kaydeder); proxy gercek (127.0.0.1, rastgele port).

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Mutex};

use macservice::Controller;
use macservice::sysproxy::SystemProxy;
use shared::config::{AppConfig, DnsMode};
use shared::i18n::Language;
use shared::ipc::{EngineState, Event, Request, Response, ServerMessage};

#[derive(Clone, Default)]
struct FakeSys {
    calls: Arc<Mutex<Vec<String>>>,
    fail: Arc<Mutex<bool>>,
}

impl SystemProxy for FakeSys {
    fn enable(&mut self, url: &str, _proxy: std::net::SocketAddr) -> Result<(), String> {
        if *self.fail.lock().unwrap() {
            return Err("yetki yok".into());
        }
        self.calls.lock().unwrap().push(format!("enable {url}"));
        Ok(())
    }
    fn disable(&mut self) -> Result<(), String> {
        self.calls.lock().unwrap().push("disable".into());
        Ok(())
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("dpi-macservice-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn setup(name: &str) -> (Arc<Controller>, FakeSys, PathBuf) {
    let sys = FakeSys::default();
    let dir = temp_dir(name);
    // Metin karsilastirmalari makinenin dilinden bagimsiz olsun.
    let cfg = AppConfig { language: Language::Turkish, ..AppConfig::default() }.sanitized();
    shared::i18n::set(Language::Turkish);
    (Controller::new(cfg, Box::new(sys.clone()), dir.clone(), 0), sys, dir)
}

fn pac(ctrl: &Controller) -> String {
    let mut c = TcpStream::connect(ctrl.proxy_addr().unwrap()).unwrap();
    c.write_all(b"GET /proxy.pac HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
    let mut out = String::new();
    c.read_to_string(&mut out).unwrap();
    out
}

fn calls(sys: &FakeSys) -> Vec<String> {
    sys.calls.lock().unwrap().clone()
}

#[test]
fn connect_points_the_system_at_the_pac_and_disconnect_restores() {
    let (ctrl, sys, _) = setup("baglan");
    let (tx, rx) = sync_channel::<ServerMessage>(64);
    assert_eq!(ctrl.handle(Request::Subscribe, Some((1, &tx))), Response::Ok);

    assert_eq!(ctrl.handle(Request::Connect, None), Response::Ok);
    let addr = ctrl.proxy_addr().expect("proxy calisiyor");
    assert_eq!(calls(&sys), [format!("enable http://{addr}/proxy.pac?v=1")]);
    let status = ctrl.status();
    assert_eq!(status.state, EngineState::On);
    assert_eq!(status.method_name, "TLS kaydı bölme");
    let script = pac(&ctrl);
    assert!(script.contains("\"discord.com\": 1") && script.contains(&format!("PROXY {addr}; DIRECT")), "{script}");
    assert!(matches!(rx.try_recv(), Ok(ServerMessage::Event { event: Event::Engine { .. } })));

    ctrl.handle(Request::Disconnect, None);
    assert_eq!(calls(&sys).last().unwrap(), "disable");
    assert!(ctrl.proxy_addr().is_none());
    assert_eq!(ctrl.status().state, EngineState::Off);
}

#[test]
fn config_changes_apply_to_the_running_connection() {
    let (ctrl, sys, dir) = setup("ayar");
    ctrl.connect().unwrap();
    let addr = ctrl.proxy_addr().unwrap();

    // Yontem: proxy yerinde degisir, sistem ayarina dokunulmaz.
    let mut cfg = ctrl.config();
    cfg.proxy_method = "disorder".into();
    ctrl.set_config(cfg).unwrap();
    assert_eq!(ctrl.status().method_name, "Ters sıra");
    assert_eq!(calls(&sys).len(), 1);
    assert_eq!(ctrl.proxy_addr(), Some(addr));
    let saved: AppConfig = serde_json::from_str(&std::fs::read_to_string(dir.join("config.json")).unwrap()).unwrap();
    assert_eq!(saved.proxy_method, "disorder");

    // Liste: PAC yenilenir ve yeni surum adresi sisteme yazilir.
    let mut cfg = ctrl.config();
    cfg.scope.targets.push("ornek-site.com".into());
    ctrl.set_config(cfg).unwrap();
    assert_eq!(calls(&sys).last().unwrap(), &format!("enable http://{addr}/proxy.pac?v=2"));
    assert!(pac(&ctrl).contains("\"ornek-site.com\": 1"));

    // DNS: cozucu proxy'yle kurulur, baglanti yeniden acilir.
    let mut cfg = ctrl.config();
    cfg.dns.mode = DnsMode::Off;
    ctrl.set_config(cfg).unwrap();
    assert_eq!(ctrl.status().state, EngineState::On);
    assert_eq!(ctrl.status().dns_name, "Sistem DNS'i");
    assert!(calls(&sys).last().unwrap().ends_with("?v=3"), "{:?}", calls(&sys));

    // Bilinmeyen yontem reddedilir, bos kimlik varsayilana duser.
    let mut cfg = ctrl.config();
    cfg.proxy_method = "yok".into();
    assert!(ctrl.set_config(cfg).is_err());
    let mut cfg = ctrl.config();
    cfg.proxy_method = String::new();
    ctrl.set_config(cfg).unwrap();
    assert_eq!(ctrl.config().proxy_method, "tlsrec");
    ctrl.disconnect();
}

#[test]
fn failed_system_setting_leaves_nothing_running() {
    let (ctrl, sys, _) = setup("hata");
    *sys.fail.lock().unwrap() = true;
    let r = ctrl.handle(Request::Connect, None);
    let Response::Error { message } = r else { panic!("{r:?}") };
    assert!(message.contains("yetki yok"), "{message}");
    assert_eq!(ctrl.status().state, EngineState::Error);
    assert!(ctrl.proxy_addr().is_none(), "proxy acik kalmamali");
    assert_eq!(calls(&sys), ["disable"], "yarim kalan ayar geri alinir");
}

#[test]
fn snapshot_has_no_learning_or_conflicts() {
    let (ctrl, _, _) = setup("durum");
    let Response::State { state } = ctrl.handle(Request::GetState, None) else { panic!() };
    assert!(state.learned.is_empty() && state.conflicts.is_empty());
    assert_eq!(state.engine.state, EngineState::Off);
    assert_eq!(ctrl.handle(Request::ClearLearned, None), Response::Ok);
}

/// Okul/is yeri agi sifreli DNS'i engelliyor: baglanti acik kalir, ana ekranda uyari cikar; DNS
/// degisince uyari kalkar.
#[test]
fn blocked_encrypted_dns_is_explained_while_connected() {
    use shared::config::{CustomDns, CustomDnsKind};
    let (ctrl, _, _) = setup("dns-engelli");
    // Dinleyeni olmayan port. Aile filtresinin adi: yedek sunucu (gercek ag) denenmez.
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let mut cfg = ctrl.config();
    cfg.dns.custom.push(CustomDns {
        id: "custom:engelli".into(),
        name: "Engelli".into(),
        kind: CustomDnsKind::Doh,
        doh_url: format!("https://family.cloudflare-dns.com:{port}/dns-query"),
        bootstrap: "127.0.0.1".into(),
        ..CustomDns::default()
    });
    cfg.dns.provider = "custom:engelli".into();
    ctrl.set_config(cfg).unwrap();
    ctrl.connect().unwrap();
    assert_eq!(ctrl.status().message, None);

    let mut c = TcpStream::connect(ctrl.proxy_addr().unwrap()).unwrap();
    c.write_all(b"CONNECT yok.invalid:443 HTTP/1.1\r\n\r\n").unwrap();
    let mut out = String::new();
    c.read_to_string(&mut out).unwrap();
    assert!(out.starts_with("HTTP/1.1 502"), "{out}");
    let status = ctrl.status();
    assert_eq!(status.state, EngineState::On);
    assert!(status.message.as_deref().is_some_and(|m| m.contains("sistem DNS'i")), "{:?}", status.message);

    let mut cfg = ctrl.config();
    cfg.dns.mode = DnsMode::Off;
    ctrl.set_config(cfg).unwrap();
    assert_eq!(ctrl.status().message, None);
    ctrl.disconnect();
}

fn reply(ctrl: &Controller, host: &str) -> String {
    let mut c = TcpStream::connect(ctrl.proxy_addr().unwrap()).unwrap();
    write!(c, "CONNECT {host}:9 HTTP/1.1\r\n\r\n").unwrap();
    let mut out = String::new();
    c.read_to_string(&mut out).unwrap();
    out.split("\r\n").next().unwrap_or("").to_owned()
}

/// Listedeki bir siteye giden ilk mesaj parcalandi mi? (Hedef yerel bir sunucu, ad mesajin icinde.)
fn reshapes_discord(ctrl: &Controller) -> bool {
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let count = || match ctrl.handle(Request::GetStats, None) {
        Response::Stats { stats } => stats.bypassed,
        r => panic!("{r:?}"),
    };
    let before = count();
    let mut c = TcpStream::connect(ctrl.proxy_addr().unwrap()).unwrap();
    write!(c, "CONNECT {} HTTP/1.1\r\n\r\n", server.local_addr().unwrap()).unwrap();
    let mut head = [0u8; 39];
    c.read_exact(&mut head).unwrap();
    c.write_all(&engine::fakes::build_client_hello("discord.com", 517, false)).unwrap();
    let (mut up, _) = server.accept().unwrap();
    up.read_exact(&mut [0u8; 200]).unwrap();
    count() > before
}

/// Reklam engelleyici ve engel asma iki ayri anahtardir: her biri digerini bozmadan acilir,
/// kapanir; baglanti (VPN) yalnizca ilki acilirken kurulur, ikisi de kapaninca kapanir.
#[test]
fn ad_blocker_and_bypass_are_independent() {
    const AD: &str = "x.doubleclick.net";
    let (ctrl, sys, dir) = setup("reklam");
    // Bugun inmis gibi: test aga cikmasin.
    let list = adblock::Filters::parse([(adblock::Category::Ads, "||reklam.example^\n! Source name: EasyPrivacy\n||izle.example^")]);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    std::fs::create_dir_all(dir.join("adblock")).unwrap();
    std::fs::write(dir.join("adblock/filters.bin"), [now.to_le_bytes().to_vec(), vec![2], list.to_bytes()].concat()).unwrap();
    let set = |f: &dyn Fn(&mut AppConfig)| {
        let mut cfg = ctrl.config();
        f(&mut cfg);
        ctrl.set_config(cfg).unwrap();
    };
    // Sistem DNS'i: ".invalid" ve kapali port hemen hata verir.
    set(&|c| c.dns.mode = DnsMode::Off);
    let state = || (ctrl.status().state, ctrl.status().ad_blocking);
    let blocked = |host: &str| reply(&ctrl, host).contains("403");

    // Tek basina: engelli sitelere dokunulmaz, ana ekran "Kapali" kalir.
    assert_eq!(ctrl.handle(Request::SetAdblock { on: true }, None), Response::Ok);
    assert_eq!(state(), (EngineState::Off, true));
    assert!(blocked(AD) && blocked("a.reklam.example") && blocked("izle.example") && !blocked("yok.invalid"));
    assert!(!reshapes_discord(&ctrl), "yalnizca reklam engelleyici: sitelere dokunulmaz");
    let addr = ctrl.proxy_addr();

    // Engel asma sonradan acilir ve kapanir; reklam engelleyici surer, VPN yeniden kurulmaz.
    ctrl.connect().unwrap();
    assert_eq!(state(), (EngineState::On, true));
    assert!(blocked(AD) && reshapes_discord(&ctrl));
    ctrl.disconnect();
    assert_eq!(state(), (EngineState::Off, true));
    assert!(blocked(AD) && !reshapes_discord(&ctrl));
    assert_eq!((ctrl.proxy_addr(), calls(&sys).len()), (addr, 1), "baglanti yeniden kurulmamali");

    // Turler ve izinler bagliyken uygulanir.
    set(&|c| c.adblock.level = shared::config::AdblockLevel::Low);
    assert!(!blocked("izle.example") && blocked("a.reklam.example"));
    set(&|c| c.adblock.allowed.push("*.DoubleClick.net".into()));
    assert_eq!(ctrl.config().adblock.allowed, ["doubleclick.net"], "ad duzeltilir");
    assert!(!blocked(AD), "kullanicinin izni once gelir");
    let Response::Adblock { status } = ctrl.handle(Request::GetAdblock, None) else { panic!() };
    assert_eq!((status.blocked, status.recent[0].host.as_str()), (6, "a.reklam.example"));

    // Anahtar ayarla birlikte gelen eski degerle cevrilmez; secim diske yazilir.
    set(&|c| c.adblock.enabled = false);
    assert!(ctrl.config().adblock.enabled && macservice::store::load_config(&dir).adblock.enabled);

    // Tersi: engel asma acikken reklam engelleyici kapanir, engel asma surer.
    ctrl.connect().unwrap();
    ctrl.set_adblock(false).unwrap();
    assert_eq!(state(), (EngineState::On, false));
    assert!(!blocked("a.reklam.example") && reshapes_discord(&ctrl));
    assert!(!macservice::store::load_config(&dir).adblock.enabled);
    ctrl.disconnect();
    assert_eq!((state(), ctrl.proxy_addr()), ((EngineState::Off, false), None));
    assert_eq!(calls(&sys).last().unwrap(), "disable");
}

/// Acilista son secim surer; sistem VPN'i geri alirsa secim kalir, kullanici kapatirsa kalmaz.
#[test]
fn ad_blocker_resumes_unless_the_user_turned_it_off() {
    let (ctrl, sys, dir) = setup("surdur");
    let mut cfg = ctrl.config();
    cfg.dns.mode = DnsMode::Off;
    cfg.auto_connect = false;
    ctrl.set_config(cfg).unwrap();
    std::fs::create_dir_all(dir.join("adblock")).unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    std::fs::write(dir.join("adblock/filters.bin"), [now.to_le_bytes().to_vec(), vec![2], adblock::Filters::default().to_bytes()].concat()).unwrap();
    assert!(!ctrl.resume(false), "ikisi de kapali: VPN acilmaz");
    assert!(calls(&sys).is_empty());

    ctrl.set_adblock(true).unwrap();
    ctrl.stop_all(false);
    assert!(!ctrl.status().ad_blocking && ctrl.config().adblock.enabled);
    assert!(ctrl.resume(false));
    assert_eq!((ctrl.status().state, ctrl.status().ad_blocking), (EngineState::Off, true));
    ctrl.stop_all(true);
    assert!(!ctrl.config().adblock.enabled && !ctrl.resume(false));

    // Surec oldurulup geri gelince acilis secimi degil, son hal surer.
    ctrl.set_adblock(true).unwrap();
    ctrl.connect().unwrap();
    ctrl.disconnect();
    let revived = Controller::new(ctrl.config(), Box::new(FakeSys::default()), dir.clone(), 0);
    assert!(revived.restore());
    assert_eq!((revived.status().state, revived.status().ad_blocking), (EngineState::Off, true));
    revived.stop_all(true);
    ctrl.stop_all(true);
    assert!(!Controller::new(ctrl.config(), Box::new(FakeSys::default()), dir.clone(), 0).restore(), "duzgun kapanista geri acilmaz");

    // Acilamazsa anahtar kapali kalir, ana ekran hata gostermez.
    *sys.fail.lock().unwrap() = true;
    assert!(matches!(ctrl.handle(Request::SetAdblock { on: true }, None), Response::Error { .. }));
    assert_eq!((ctrl.status().state, ctrl.status().ad_blocking, ctrl.config().adblock.enabled), (EngineState::Off, false, false));
}
