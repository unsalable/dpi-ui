//! Tarayicida acilan sifresiz (http://) sayfalarin korumasi. Boyle bir istek acik metin oldugu icin
//! proxy onu gorur ve yerine kendi yanitini verebilir; sifreli sayfalarda (https://) bu olanaksizdir,
//! orada gecersiz sertifikayi zaten tarayici soyler.
//!
//! - Engelli adres: neden engellendigini soyleyen sayfa ("Yine de ac" ile gecilir).
//! - En yuksek seviyede: sitenin https surumu calisiyorsa oraya gecilir, calismiyorsa uyari sayfasi.
//!
//! Yalnizca sayfa acilislari buraya gelir (`proxy::PageRequest`); uygulamalarin http istekleri gecer.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use adblock::Category;
use proxy::PageRequest;
use ring::hmac;
use ring::rand::SystemRandom;
use shared::t;

use crate::adblock::AdBlocker;
use crate::http;

/// "Yine de ac" baglantisinin yolu. Sitenin kendisi bu baglantiyi uretemesin diye icinde bu
/// acilisa ozel imza var.
const OPEN_PATH: &str = "/.dpi-ui/open?t=";
const PROBE_DEADLINE: Duration = Duration::from_secs(5);
/// https denetiminin sonucu bu kadar saklanir. Olumsuz sonuc kisa: site yalnizca o an yavas olabilir.
const REMEMBER: Duration = Duration::from_secs(1800);
const REMEMBER_BAD: Duration = Duration::from_secs(120);
/// https'e gonderilen adres bu surede yine http ile gelirse site geri gonderiyor demektir (dongu).
const LOOP: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Https {
    Works,
    Missing,
    BadCertificate,
}

/// Adresin https surumunu dener (testlerde sahte).
pub type Probe = dyn Fn(&str, SocketAddr) -> Https + Send + Sync;

pub struct WebGuard {
    ads: Arc<AdBlocker>,
    probe: Box<Probe>,
    key: hmac::Key,
    proxy: Mutex<Option<SocketAddr>>,
    https_first: AtomicBool,
    approved: Mutex<engine::HostSet>,
    known: Mutex<HashMap<String, (Https, Instant)>>,
    sent: Mutex<HashMap<String, Instant>>,
}

impl WebGuard {
    pub fn new(ads: Arc<AdBlocker>) -> Arc<Self> {
        Self::with_probe(ads, Box::new(probe))
    }

    pub fn with_probe(ads: Arc<AdBlocker>, probe: Box<Probe>) -> Arc<Self> {
        Arc::new(Self {
            ads,
            probe,
            key: hmac::Key::generate(hmac::HMAC_SHA256, &SystemRandom::new()).expect("rastgele anahtar"),
            proxy: Mutex::new(None),
            https_first: AtomicBool::new(false),
            approved: Mutex::default(),
            known: Mutex::default(),
            sent: Mutex::default(),
        })
    }

    /// Denetimler bu proxy uzerinden gider: engelli siteler ve secili DNS orada gecerli.
    pub fn set_proxy(&self, addr: SocketAddr) {
        *self.proxy.lock().unwrap() = Some(addr);
        self.known.lock().unwrap().clear();
    }

    /// Sifresiz sitelerde https'e gecme ve uyari (en yuksek seviye).
    pub fn set_https_first(&self, on: bool) {
        self.https_first.store(on, Ordering::Relaxed);
    }

    /// Sayfa yerine verilecek yanit; `None`: istek oldugu gibi gitsin.
    pub fn answer(&self, r: &PageRequest<'_>) -> Option<Vec<u8>> {
        if let Some(rest) = r.path.strip_prefix(OPEN_PATH) {
            return Some(self.open_anyway(r.host, rest));
        }
        if self.approved.lock().unwrap().matches(r.host) {
            return None;
        }
        if r.blocked {
            let harmful = self.ads.blocked_as(r.host) == Some(Category::Harmful);
            return Some(self.page(r, if harmful { Warning::Harmful } else { Warning::Blocked }));
        }
        if !self.https_first.load(Ordering::Relaxed) || is_local(r.host) {
            return None;
        }
        let secure = format!("https://{}{}", r.host, r.path);
        match self.https(r.host, &secure)? {
            Https::Works if !self.bounced(&secure) => Some(redirect(&secure)),
            Https::BadCertificate => Some(self.page(r, Warning::BadCertificate)),
            _ => Some(self.page(r, Warning::NoHttps)),
        }
    }

    fn https(&self, host: &str, url: &str) -> Option<Https> {
        let now = Instant::now();
        {
            let mut known = self.known.lock().unwrap();
            known.retain(|_, (result, at)| now.duration_since(*at) < if *result == Https::Works { REMEMBER } else { REMEMBER_BAD });
            if let Some((result, _)) = known.get(host) {
                return Some(*result);
            }
        }
        let proxy = (*self.proxy.lock().unwrap())?;
        let result = (self.probe)(url, proxy);
        self.known.lock().unwrap().insert(host.to_owned(), (result, now));
        Some(result)
    }

    /// Bu adres az once https'e gonderilmisti: site http'ye geri gonderiyor.
    fn bounced(&self, url: &str) -> bool {
        let now = Instant::now();
        let mut sent = self.sent.lock().unwrap();
        sent.retain(|_, at| now.duration_since(*at) < LOOP);
        sent.insert(url.to_owned(), now).is_some()
    }

    fn token(&self, host: &str) -> String {
        hmac::sign(&self.key, host.as_bytes()).as_ref()[..12].iter().map(|b| format!("{b:02x}")).collect()
    }

    fn open_anyway(&self, host: &str, rest: &str) -> Vec<u8> {
        let (token, path) = rest.split_once("&p=").unwrap_or((rest, "%2F"));
        let path = decode(path).filter(|p| p.starts_with('/') && !p.starts_with("//") && p.bytes().all(|b| b > b' ' && b != 0x7f));
        match path {
            Some(path) if token == self.token(host) => {
                self.approved.lock().unwrap().insert(host);
                self.ads.allow_for_now(host);
                redirect(&format!("http://{host}{path}"))
            }
            _ => response("404 Not Found", "", ""),
        }
    }

    fn page(&self, r: &PageRequest<'_>, warning: Warning) -> Vec<u8> {
        let host = escape(r.host);
        let (title, text) = match warning {
            Warning::NoHttps => (
                t!("Bu site güvenli değil", "This site isn't secure"),
                t!("<b>{host}</b> şifresiz bağlantı kullanıyor. Yazdıkların başkaları tarafından görülebilir.", "<b>{host}</b> uses an unencrypted connection. Others may see what you type."),
            ),
            Warning::BadCertificate => (
                t!("Sertifika geçersiz", "Invalid certificate"),
                t!("<b>{host}</b> kimliğini kanıtlayamıyor. Sahte bir site olabilir.", "<b>{host}</b> can't prove its identity. It may be a fake site."),
            ),
            Warning::Harmful => (
                t!("Tehlikeli site engellendi", "Dangerous site blocked"),
                t!("<b>{host}</b> dolandırıcı ve zararlı siteler listesinde.", "<b>{host}</b> is on the list of scam and harmful sites."),
            ),
            Warning::Blocked => (
                t!("Bu adres engellendi", "This address is blocked"),
                t!("<b>{host}</b> bir reklam ya da izleme adresi.", "<b>{host}</b> is an ad or tracking address."),
            ),
        };
        let (back, open) = (t!("Geri dön", "Go back"), t!("Yine de aç", "Open anyway"));
        let link = format!("{OPEN_PATH}{}&amp;p={}", self.token(r.host), encode(r.path));
        let color = if matches!(warning, Warning::Blocked) { "#ff9f0a" } else { "#ff3b30" };
        let lang = if shared::i18n::english() { "en" } else { "tr" };
        let body = format!(
            r##"<!doctype html><html lang="{lang}"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><meta name="color-scheme" content="light dark"><title>{title}</title><style>
:root{{--bg:#f2f2f7;--fg:#000;--dim:#6e6e73;--cell:#fff;--blue:#007aff}}
@media(prefers-color-scheme:dark){{:root{{--bg:#000;--fg:#fff;--dim:#98989f;--cell:#1c1c1e;--blue:#0a84ff}}}}
*{{box-sizing:border-box}}body{{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;background:var(--bg);color:var(--fg);font:16px/1.45 -apple-system,"Segoe UI Variable Text","Segoe UI",Roboto,sans-serif}}
main{{width:100%;max-width:400px;padding:24px;text-align:center}}h1{{font-size:24px;line-height:1.2;margin:20px 0 10px}}p{{margin:0 0 32px;color:var(--dim)}}b{{color:var(--fg);overflow-wrap:anywhere}}
button,a{{display:block;width:100%;padding:14px;border:0;border-radius:12px;font-family:inherit;font-size:16px;font-weight:600;line-height:1.2;text-decoration:none;cursor:pointer}}button{{background:var(--blue);color:#fff}}a{{margin-top:10px;background:var(--cell);color:var(--dim)}}
</style></head><body><main><svg width="64" height="64" viewBox="0 0 24 24" fill="{color}" aria-hidden="true"><path fill-rule="evenodd" d="M10.3 3.9c.8-1.3 2.6-1.3 3.4 0l7.9 13.7c.8 1.4-.2 3-1.7 3H4.1c-1.5 0-2.5-1.6-1.7-3zM11 8.4l.3 5.8h1.4l.3-5.8zm1 7.5a1.2 1.2 0 1 0 0 2.4 1.2 1.2 0 0 0 0-2.4z"/></svg><h1>{title}</h1><p>{text}</p><button onclick="history.length>1?history.back():location.replace('about:blank')">{back}</button><a href="{link}">{open}</a></main></body></html>"##
        );
        response("403 Forbidden", "Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'\r\nX-Frame-Options: DENY\r\n", &body)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Warning {
    NoHttps,
    BadCertificate,
    Harmful,
    Blocked,
}

/// Modem arayuzu, ev agi ve tek etiketli adlar: https beklenmez.
fn is_local(host: &str) -> bool {
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => ip.is_private() || ip.is_loopback() || ip.is_link_local() || (ip.octets()[0] == 100 && ip.octets()[1] & 0xC0 == 64),
        Ok(IpAddr::V6(ip)) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
        Err(_) => !host.contains('.') || [".local", ".lan", ".home", ".internal", ".home.arpa", ".test", ".localhost"].iter().any(|s| host.ends_with(s)),
    }
}

/// https surumu acilip acilmadigi. Site http'ye geri gonderiyorsa https'i yok sayilir.
fn probe(url: &str, proxy: SocketAddr) -> Https {
    let opts = http::Options { proxy: Some(proxy), deadline: PROBE_DEADLINE, head_only: true, ..http::Options::default() };
    match http::get(url, &opts, &mut std::io::sink()) {
        Ok(h) if h.location.as_deref().is_some_and(|l| l.starts_with("http://")) => Https::Missing,
        Ok(h) if h.status == 404 || h.status == 421 || h.status >= 500 => Https::Missing,
        Ok(_) => Https::Works,
        Err(e) if e.contains("certificate") => Https::BadCertificate,
        Err(_) => Https::Missing,
    }
}

fn redirect(url: &str) -> Vec<u8> {
    response("307 Temporary Redirect", &format!("Location: {url}\r\n"), "")
}

fn response(status: &str, headers: &str, body: &str) -> Vec<u8> {
    format!("HTTP/1.1 {status}\r\n{headers}Content-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}", body.len()).into_bytes()
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

fn encode(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn decode(s: &str) -> Option<String> {
    let (b, mut out, mut i) = (s.as_bytes(), Vec::with_capacity(s.len()), 0);
    while i < b.len() {
        if b[i] == b'%' {
            out.push(u8::from_str_radix(std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::config::{AdblockLevel, AdblockSettings};

    fn guard(https: Https) -> (Arc<WebGuard>, Arc<AdBlocker>) {
        let dir = std::env::temp_dir().join(format!("dpi-webguard-{}-{:?}", std::process::id(), std::thread::current().id()));
        let ads = AdBlocker::with_fetch(dir, Box::new(|_| Err("ag yok".into())));
        ads.set_options(&AdblockSettings { level: AdblockLevel::Max, ..AdblockSettings::default() });
        let g = WebGuard::with_probe(ads.clone(), Box::new(move |_, _| https));
        g.set_proxy("127.0.0.1:1".parse().unwrap());
        g.set_https_first(true);
        (g, ads)
    }

    fn ask(g: &WebGuard, host: &str, path: &str, blocked: bool) -> Option<String> {
        g.answer(&PageRequest { host, path, blocked }).map(|b| String::from_utf8(b).unwrap())
    }

    fn link(page: &str) -> String {
        let i = page.find("href=\"").unwrap() + 6;
        page[i..i + page[i..].find('"').unwrap()].replace("&amp;", "&")
    }

    #[test]
    fn moves_to_https_when_the_site_has_it() {
        let (g, _) = guard(Https::Works);
        let r = ask(&g, "site.example", "/a?b=1&c=2", false).unwrap();
        assert!(r.starts_with("HTTP/1.1 307") && r.contains("Location: https://site.example/a?b=1&c=2\r\n"), "{r}");
        // Site https'ten http'ye geri gonderiyor: sonsuz dongu yerine uyari.
        assert!(ask(&g, "site.example", "/a?b=1&c=2", false).unwrap().starts_with("HTTP/1.1 403"));
        for local in ["192.168.1.1", "10.0.0.5", "modem", "yazici.local", "127.0.0.1"] {
            assert!(ask(&g, local, "/", false).is_none(), "{local}");
        }
        g.set_https_first(false);
        assert!(ask(&g, "baska.example", "/", false).is_none(), "yalnizca en yuksek seviyede");
    }

    #[test]
    fn warns_and_opens_only_with_its_own_link() {
        shared::i18n::set(shared::i18n::Language::Turkish);
        let (g, _) = guard(Https::Missing);
        let page = ask(&g, "eski.example", "/giris?x=%C3%A7&y='\"", false).unwrap();
        assert!(page.contains("Bu site güvenli değil") && page.contains("<b>eski.example</b>"));
        // Sitenin kendi uydurdugu baglanti gecmez.
        assert!(ask(&g, "eski.example", "/.dpi-ui/open?t=000000&p=%2F", false).unwrap().starts_with("HTTP/1.1 404"));
        let (other, _) = guard(Https::Missing);
        assert!(ask(&other, "eski.example", &link(&page), false).unwrap().starts_with("HTTP/1.1 404"));
        let r = ask(&g, "eski.example", &link(&page), false).unwrap();
        assert!(r.contains("Location: http://eski.example/giris?x=%C3%A7&y='\"\r\n"), "{r}");
        assert!(ask(&g, "eski.example", "/giris", false).is_none(), "onaylanan site artik sorulmaz");
        // Baska siteye ya da basliga sizma yok.
        let t = link(&page);
        let t = &t[..t.find("&p=").unwrap()];
        for bad in ["%2F%2Fkotu.example", "%2Fa%0D%0ASet-Cookie:x", "kotu"] {
            assert!(ask(&g, "eski.example", &format!("{t}&p={bad}"), false).unwrap().starts_with("HTTP/1.1 404"), "{bad}");
        }
    }

    #[test]
    fn explains_blocked_and_untrusted_sites() {
        shared::i18n::set(shared::i18n::Language::Turkish);
        let (g, ads) = guard(Https::BadCertificate);
        assert!(ask(&g, "sahte.example", "/", false).unwrap().contains("Sertifika geçersiz"));
        let page = ask(&g, "x.doubleclick.net", "/tik", true).unwrap();
        assert!(page.contains("Bu adres engellendi") && ads.blocked_as("x.doubleclick.net").is_some());
        ask(&g, "x.doubleclick.net", &link(&page), true).unwrap();
        assert!(ads.blocked_as("x.doubleclick.net").is_none(), "yine de ac: engel de kalkar");
        assert!(!ask(&g, "<img src=x>.example", "/", false).unwrap().contains("<img"), "ad sayfaya kod sokamaz");
    }

    /// Gercek siteler (ag gerekir): `cargo test -p macservice real_https -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn real_https_probe() {
        let p = proxy::Proxy::start(proxy::Options::new(0, proxy::presets::TLS_RECORD.desync(), Arc::new(proxy::SystemResolver))).unwrap();
        for (url, want) in [
            ("https://www.wikipedia.org/", Https::Works),
            ("https://neverssl.com/", Https::Missing),
            ("https://expired.badssl.com/", Https::BadCertificate),
            ("https://wrong.host.badssl.com/", Https::BadCertificate),
            ("https://self-signed.badssl.com/", Https::BadCertificate),
        ] {
            let t = Instant::now();
            println!("{url}: {:?} (beklenen {want:?}) {:?}", probe(url, p.local_addr()), t.elapsed());
        }
    }
}
