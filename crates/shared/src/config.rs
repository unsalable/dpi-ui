//! Servisin sakladigi uygulama ayarlari (`%ProgramData%\GoodbyeDPI3\config.json`).
//! Tek dogruluk kaynagi servistir; arayuz degisiklikleri IPC ile gonderir ve
//! servis dogrulayip kaydeder. Arayuze ozel tercihler (tema) ayri tutulur; dil buradadir
//! cunku servisin arayuze gonderdigi mesajlar da o dilde olmali.

use std::net::{Ipv4Addr, Ipv6Addr};

use engine::{DpiConfig, ScopeMode, presets};
use serde::{Deserialize, Serialize};

use crate::dns;
use crate::i18n::Language;
use crate::t;

/// 2: hazir listeye "other" kategorisi eklendi.
pub const CONFIG_VERSION: u32 = 2;

const MAX_CUSTOM_METHODS: usize = 64;
const MAX_CUSTOM_DNS: usize = 32;
const MAX_HOSTS: usize = 4000;
const MAX_NAME: usize = 48;
const MAX_PROCESSES: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AppConfig {
    pub version: u32,
    /// Secili internet saglayicisi ([`presets::ISPS`] kimligi).
    pub isp: String,
    /// Secili yontem: hazir yontem kimligi ya da ozel yontemin kimligi.
    pub method: String,
    pub custom_methods: Vec<CustomMethod>,
    /// Mac surumunun (proxy motoru) yontemi: `proxy::presets` kimligi. Bos ya da bilinmiyorsa
    /// o motorun varsayilani. Windows motoru bunu kullanmaz.
    pub proxy_method: String,
    pub dns: DnsSettings,
    pub scope: ScopeSettings,
    /// Reklam engelleyici (yalnizca Android surumunde).
    pub adblock: AdblockSettings,
    /// Servis acilinca (ya da arayuz acilinca) baglantiyi da baslat.
    pub auto_connect: bool,
    /// Servis Windows ile otomatik baslasin (aksi halde el ile).
    pub start_with_windows: bool,
    pub updates: UpdateMode,
    pub update_channel: UpdateChannel,
    /// Bu surecler calisirken motor duraklatilir (anti-cheat uyumu).
    pub pause_for: Vec<String>,
    pub verbose_log: bool,
    /// Arayuz, tepsi ve servis mesajlarinin dili.
    pub language: Language,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            isp: "general".into(),
            method: presets::DEFAULT.id.into(),
            custom_methods: Vec::new(),
            proxy_method: String::new(),
            dns: DnsSettings::default(),
            scope: ScopeSettings::default(),
            adblock: AdblockSettings::default(),
            auto_connect: true,
            start_with_windows: true,
            updates: UpdateMode::Auto,
            update_channel: UpdateChannel::Stable,
            pause_for: Vec::new(),
            verbose_log: false,
            language: Language::System,
        }
    }
}

/// Reklam engelleyicinin koruma seviyesi; her seviye bir oncekini kapsar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AdblockLevel {
    /// Yalnizca reklamlar.
    Low,
    /// Izleyiciler ve zararli siteler de.
    #[default]
    Medium,
    /// Siki listeler, cerez onay pencereleri, sifresiz (http) sitelerde uyari.
    Max,
}

/// Reklam engelleyici. Engel asmadan bagimsizdir: ikisi ayri ayri acilip kapanir.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AdblockSettings {
    /// Son secim; uygulama ya da telefon acilinca buna gore baslar. Yalnizca
    /// `Request::SetAdblock` degistirir.
    pub enabled: bool,
    pub level: AdblockLevel,
    /// Listede olsa da engellenmeyen alan adlari (alt adlariyla).
    pub allowed: Vec<String>,
}

impl Default for AdblockSettings {
    fn default() -> Self {
        Self { enabled: false, level: AdblockLevel::Medium, allowed: Vec::new() }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CustomMethod {
    pub id: String,
    pub name: String,
    pub config: DpiConfig,
}

impl Default for CustomMethod {
    fn default() -> Self {
        Self { id: "custom".into(), name: "Özel".into(), config: DpiConfig::default() }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DnsMode {
    /// Sistem DNS'ine dokunma.
    Off,
    /// Sifreli DNS (DoH): sorgular yakalanir, servis cozer.
    #[default]
    Encrypted,
    /// Duz UDP sorgulari secilen sunucunun portuna yonlendirilir (v1 yontemi).
    Redirect,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DnsSettings {
    pub mode: DnsMode,
    /// Hazir saglayici kimligi ya da ozel DNS kimligi.
    pub provider: String,
    pub custom: Vec<CustomDns>,
    /// Sifreli DNS ulasilamazsa gecici olarak sistem DNS'ine dus.
    pub fallback_to_system: bool,
    /// VPN bagliyken DNS'e dokunma.
    pub skip_on_vpn: bool,
}

impl Default for DnsSettings {
    fn default() -> Self {
        Self {
            mode: DnsMode::Encrypted,
            provider: "cloudflare".into(),
            custom: Vec::new(),
            fallback_to_system: true,
            skip_on_vpn: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CustomDnsKind {
    /// Duz UDP: IPv4/IPv6 adres + port.
    #[default]
    Udp,
    /// Sifreli: `https://` (DoH) ya da `tls://` (DoT) adresi + baslangic IP'leri.
    Doh,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CustomDns {
    pub id: String,
    pub name: String,
    pub kind: CustomDnsKind,
    pub v4: String,
    pub v4_port: u16,
    pub v6: String,
    pub v6_port: u16,
    pub doh_url: String,
    /// Virgulle ayrilmis baslangic IP'leri (DoH sunucusunun adresi).
    pub bootstrap: String,
}

impl CustomDns {
    pub fn validate(&self) -> Result<(), String> {
        match self.kind {
            CustomDnsKind::Udp => {
                let v4 = self.v4.trim();
                let v6 = self.v6.trim();
                if v4.is_empty() && v6.is_empty() {
                    return Err(t!("En az bir IPv4 ya da IPv6 adresi gir.", "Enter at least one IPv4 or IPv6 address."));
                }
                if !v4.is_empty() && v4.parse::<Ipv4Addr>().is_err() {
                    return Err(t!("“{v4}” geçerli bir IPv4 adresi değil.", "“{v4}” isn't a valid IPv4 address."));
                }
                if !v6.is_empty() && v6.parse::<Ipv6Addr>().is_err() {
                    return Err(t!("“{v6}” geçerli bir IPv6 adresi değil.", "“{v6}” isn't a valid IPv6 address."));
                }
                Ok(())
            }
            CustomDnsKind::Doh => {
                let url = self.doh_url.trim();
                if dns::url_host(url).is_none() {
                    return Err(t!(
                        "Adres https:// (DoH) ya da tls:// (DoT) ile başlamalı (örn. https://dns.ornek.com/dns-query).",
                        "The address must start with https:// (DoH) or tls:// (DoT) (e.g. https://dns.example.com/dns-query)."
                    ));
                }
                let ips = self.bootstrap_ips();
                if ips.is_empty() {
                    return Err(t!(
                        "DoH sunucusunun IP adresini de gir (başlangıç adresi).",
                        "Also enter the DoH server's IP address (bootstrap address)."
                    ));
                }
                for ip in self.bootstrap.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    if ip.parse::<std::net::IpAddr>().is_err() {
                        return Err(t!("“{ip}” geçerli bir IP adresi değil.", "“{ip}” isn't a valid IP address."));
                    }
                }
                Ok(())
            }
        }
    }

    pub fn bootstrap_ips(&self) -> Vec<std::net::IpAddr> {
        self.bootstrap.split(',').filter_map(|s| s.trim().parse().ok()).collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ScopeSettings {
    pub mode: ScopeMode,
    /// Etkin hazir liste kategorileri ([`engine::scope::BUILTIN_TARGETS`]).
    pub categories: Vec<String>,
    /// Kullanicinin ekledigi hedef alan adlari.
    pub targets: Vec<String>,
    /// Asla dokunulmayacak alan adlari.
    pub excluded: Vec<String>,
    /// Akilli modda otomatik ogrenme.
    pub learning: bool,
}

impl Default for ScopeSettings {
    fn default() -> Self {
        Self {
            mode: ScopeMode::Smart,
            categories: engine::scope::BUILTIN_TARGETS.iter().map(|(c, _)| (*c).to_owned()).collect(),
            targets: Vec::new(),
            excluded: Vec::new(),
            learning: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdateMode {
    #[default]
    Auto,
    Notify,
    Off,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdateChannel {
    #[default]
    Stable,
    Beta,
}

/// Secili yontemin cozulmus hali.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveMethod {
    pub id: String,
    pub name: String,
    pub config: DpiConfig,
}

/// Secili DNS'in cozulmus hali.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActiveDns {
    Off,
    Encrypted { name: String, url: String, bootstrap: Vec<std::net::IpAddr> },
    Redirect { name: String, v4: Option<(Ipv4Addr, u16)>, v6: Option<(Ipv6Addr, u16)> },
}

impl ActiveDns {
    pub fn display_name(&self) -> String {
        match self {
            Self::Off => t!("Sistem DNS'i", "System DNS"),
            Self::Encrypted { name, url, .. } => {
                let proto = if url.starts_with("tls://") { "DoT" } else { "DoH" };
                format!("{name} {proto}")
            }
            Self::Redirect { name, v4, v6 } => {
                let port = v4.map(|(_, p)| p).or(v6.map(|(_, p)| p)).unwrap_or(53);
                if port == 53 { name.clone() } else { format!("{name} ({port})") }
            }
        }
    }
}

pub fn is_custom_id(id: &str) -> bool {
    id.eq_ignore_ascii_case("custom") || id.to_ascii_lowercase().starts_with("custom:")
}

impl AppConfig {
    /// Degerleri guvenli araliklara ceker; eksik/bozuk alanlari onarir.
    pub fn sanitized(mut self) -> Self {
        // Eski ayarda yeni kategori yok: hazir listeyi kullananlara eklenir, hepsini kapatana eklenmez.
        if self.version < 2 && !self.scope.categories.is_empty() && !self.scope.categories.iter().any(|c| c == "other") {
            self.scope.categories.push("other".into());
        }
        self.version = CONFIG_VERSION;
        self.custom_methods.truncate(MAX_CUSTOM_METHODS);
        for m in &mut self.custom_methods {
            m.name = clean_name(&m.name, "Özel");
            m.config = m.config.clone().sanitized();
        }
        dedup_ids(&mut self.custom_methods, |m| &mut m.id);
        self.dns.custom.truncate(MAX_CUSTOM_DNS);
        for d in &mut self.dns.custom {
            d.name = clean_name(&d.name, "Özel DNS");
            if d.v4_port == 0 {
                d.v4_port = 53;
            }
            if d.v6_port == 0 {
                d.v6_port = 53;
            }
        }
        dedup_ids(&mut self.dns.custom, |d| &mut d.id);
        for list in [&mut self.scope.targets, &mut self.scope.excluded, &mut self.adblock.allowed] {
            let mut cleaned: Vec<String> = list.iter().filter_map(|h| engine::scope::normalize(h)).collect();
            cleaned.sort();
            cleaned.dedup();
            cleaned.truncate(MAX_HOSTS);
            *list = cleaned;
        }
        self.pause_for.retain(|p| !p.trim().is_empty() && p.len() <= 64);
        self.pause_for.truncate(MAX_PROCESSES);
        if self.resolve_method_opt().is_none() {
            self.method = presets::DEFAULT.id.into();
        }
        if presets::ISPS.iter().all(|i| !i.id.eq_ignore_ascii_case(&self.isp)) {
            self.isp = "general".into();
        }
        // Listeden cikarilmis hazir saglayiciysa varsayilana dus; ozel DNS korunur.
        if self.dns.mode != DnsMode::Off
            && dns::preset(&self.dns.provider).is_none()
            && !self.dns.custom.iter().any(|c| c.id.eq_ignore_ascii_case(&self.dns.provider))
        {
            self.dns.provider = if self.dns.mode == DnsMode::Redirect { "yandex".into() } else { "cloudflare".into() };
        }
        self
    }

    /// Arayuzden gelen ayar icin kullaniciya gosterilecek hata.
    pub fn validate(&self) -> Result<(), String> {
        if self.resolve_method_opt().is_none() {
            return Err(t!("Seçili yöntem bulunamadı.", "The selected method wasn't found."));
        }
        for d in &self.dns.custom {
            d.validate().map_err(|e| format!("{}: {e}", d.name))?;
        }
        if self.dns.mode != DnsMode::Off && self.resolve_dns_opt().is_none() {
            return Err(t!("Seçili DNS bu modu desteklemiyor ya da bulunamadı.", "The selected DNS doesn't support this mode or wasn't found."));
        }
        Ok(())
    }

    fn resolve_method_opt(&self) -> Option<ActiveMethod> {
        if let Some(m) = presets::method(&self.method) {
            return Some(ActiveMethod { id: m.id.into(), name: m.label(crate::i18n::english()).into(), config: m.config() });
        }
        self.custom_methods
            .iter()
            .find(|c| c.id.eq_ignore_ascii_case(&self.method))
            .map(|c| ActiveMethod { id: c.id.clone(), name: c.name.clone(), config: c.config.clone().sanitized() })
    }

    pub fn active_method(&self) -> ActiveMethod {
        self.resolve_method_opt().unwrap_or_else(|| ActiveMethod {
            id: presets::DEFAULT.id.into(),
            name: presets::DEFAULT.label(crate::i18n::english()).into(),
            config: presets::DEFAULT.config(),
        })
    }

    fn resolve_dns_opt(&self) -> Option<ActiveDns> {
        if self.dns.mode == DnsMode::Off {
            return Some(ActiveDns::Off);
        }
        if let Some(p) = dns::preset(&self.dns.provider) {
            return match self.dns.mode {
                DnsMode::Encrypted if p.supports_doh() => Some(ActiveDns::Encrypted {
                    name: p.label(crate::i18n::english()).into(),
                    url: p.doh_url.into(),
                    bootstrap: p.bootstrap_v4.iter().chain(p.bootstrap_v6).filter_map(|s| s.parse().ok()).collect(),
                }),
                DnsMode::Redirect if p.supports_redirect() => Some(ActiveDns::Redirect {
                    name: p.label(crate::i18n::english()).into(),
                    v4: p.udp_v4.and_then(|(a, port)| Some((a.parse().ok()?, port))),
                    v6: p.udp_v6.and_then(|(a, port)| Some((a.parse().ok()?, port))),
                }),
                _ => None,
            };
        }
        let c = self.dns.custom.iter().find(|c| c.id.eq_ignore_ascii_case(&self.dns.provider))?;
        c.validate().ok()?;
        match (self.dns.mode, c.kind) {
            (DnsMode::Encrypted, CustomDnsKind::Doh) => Some(ActiveDns::Encrypted {
                name: c.name.clone(),
                url: c.doh_url.trim().into(),
                bootstrap: c.bootstrap_ips(),
            }),
            (DnsMode::Redirect, CustomDnsKind::Udp) | (DnsMode::Encrypted, CustomDnsKind::Udp) => Some(ActiveDns::Redirect {
                name: c.name.clone(),
                v4: c.v4.trim().parse().ok().map(|a| (a, c.v4_port)),
                v6: c.v6.trim().parse().ok().map(|a| (a, c.v6_port)),
            }),
            _ => None,
        }
    }

    /// Secili DNS; desteklenmiyorsa guvenli taraf: kapali.
    pub fn active_dns(&self) -> ActiveDns {
        self.resolve_dns_opt().unwrap_or(ActiveDns::Off)
    }

    /// DNS kipini degistirir ve saglayiciyi kipe uydurur. Yonlendirmenin anlami sorgulari 53
    /// disindaki bir porttan gecirmektir: ag 53'teki sifresiz sorgulari ada bakarak dusurebiliyor.
    /// Hazir saglayici 53'ten yanit veriyorsa (or. Cloudflare) baska port sunan Yandex secilir.
    pub fn switch_dns_mode(&mut self, mode: DnsMode) {
        let entering = mode == DnsMode::Redirect && self.dns.mode != DnsMode::Redirect;
        self.dns.mode = mode;
        let preset = dns::preset(&self.dns.provider).is_some();
        if self.validate().is_err() || (entering && preset && self.dns_on_standard_port()) {
            self.dns.provider = if mode == DnsMode::Redirect { "yandex".into() } else { "cloudflare".into() };
        }
    }

    /// Sorgular sifresiz ve standart porttan (53) mi gidiyor? Ag onlari gorup engelleyebilir.
    pub fn dns_on_standard_port(&self) -> bool {
        match self.active_dns() {
            ActiveDns::Redirect { v4, v6, .. } => v4.map(|(_, p)| p).or(v6.map(|(_, p)| p)) == Some(53),
            _ => false,
        }
    }

    /// Motor kapsamini kurar (ogrenilenler cagiran tarafca eklenir).
    pub fn build_scope(&self, learned: impl IntoIterator<Item = String>) -> engine::Scope {
        let cats: Vec<&str> = self.scope.categories.iter().map(String::as_str).collect();
        let mut targets = engine::HostSet::default();
        if !cats.is_empty() {
            for h in engine::scope::builtin_targets(&cats) {
                targets.insert(h);
            }
        }
        for h in &self.scope.targets {
            targets.insert(h);
        }
        // Sifreli DNS sunucusunun kendisi engelliyse DNS de calismaz: hedeflere ekle.
        if let ActiveDns::Encrypted { url, .. } = self.active_dns() {
            if let Some(h) = dns::url_host(&url) {
                targets.insert(h);
            }
            // Ana sunucuya ulasilamayinca yedege gecilir; o da ayni sekilde korunur.
            if let Some(h) = dns::backup_for(&url).map(|b| b.doh_host()) {
                targets.insert(h);
            }
        }
        engine::Scope {
            mode: self.scope.mode,
            targets,
            learned: engine::HostSet::new(learned),
            excluded: engine::HostSet::new(&self.scope.excluded),
            learning: self.scope.learning,
        }
    }

    /// Motoru yeniden baslatmayi gerektiren alanlar degisti mi?
    pub fn engine_differs(&self, other: &AppConfig) -> bool {
        self.active_method() != other.active_method()
            || self.active_dns() != other.active_dns()
            || self.scope != other.scope
            || self.dns.skip_on_vpn != other.dns.skip_on_vpn
            || self.dns.fallback_to_system != other.dns.fallback_to_system
    }
}

fn clean_name(name: &str, fallback: &str) -> String {
    let t: String = name.trim().chars().filter(|c| !c.is_control()).take(MAX_NAME).collect();
    if t.is_empty() { fallback.to_owned() } else { t }
}

fn dedup_ids<T>(items: &mut [T], id: impl Fn(&mut T) -> &mut String) {
    let mut seen = std::collections::HashSet::new();
    for (i, item) in items.iter_mut().enumerate() {
        let current = id(item);
        let valid = is_custom_id(current) && current.len() <= 40;
        if !valid || !seen.insert(current.to_ascii_lowercase()) {
            *current = if i == 0 && seen.insert("custom".into()) { "custom".into() } else { format!("custom:{i:04}") };
            seen.insert(current.to_ascii_lowercase());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_resolve() {
        let c = AppConfig::default();
        assert!(c.validate().is_ok());
        assert_eq!(c.active_method().id, "default");
        assert!(matches!(c.active_dns(), ActiveDns::Encrypted { ref url, .. } if url.contains("cloudflare-dns.com")));
        let scope = c.build_scope(vec!["learned.example".to_owned()]);
        assert!(scope.targets.matches("gateway.discord.gg"));
        assert!(scope.targets.matches("cloudflare-dns.com"), "DoH sunucusu hedeflerde");
        assert!(scope.targets.matches("dns.google"), "yedek DoH sunucusu da hedeflerde");
        assert!(scope.learned.matches("learned.example"));
    }

    #[test]
    fn sanitizes_bad_input() {
        let mut c = AppConfig::default();
        c.method = "yok".into();
        c.isp = "bilinmeyen".into();
        c.scope.targets = vec!["*.Discord.COM".into(), "discord.com".into(), "geçersiz ad".into()];
        c.custom_methods = vec![
            CustomMethod { id: "custom".into(), name: "  ".into(), ..CustomMethod::default() },
            CustomMethod { id: "custom".into(), name: "İkinci".into(), ..CustomMethod::default() },
        ];
        let s = c.sanitized();
        assert_eq!(s.method, "default");
        assert_eq!(s.isp, "general");
        assert_eq!(s.scope.targets, vec!["discord.com".to_owned()]);
        assert_eq!(s.custom_methods[0].name, "Özel");
        assert_ne!(s.custom_methods[0].id, s.custom_methods[1].id);
    }

    /// "Sistem DNS'ine dus" motor acikken degistirilince hemen gecerli olmali.
    #[test]
    fn dns_options_restart_the_engine() {
        let _order = crate::i18n::LANGUAGE.lock().unwrap();
        let base = AppConfig::default();
        assert!(!base.engine_differs(&base));
        let mut c = base.clone();
        c.dns.fallback_to_system = !c.dns.fallback_to_system;
        assert!(base.engine_differs(&c));
        let mut c = base.clone();
        c.auto_connect = !c.auto_connect;
        assert!(!base.engine_differs(&c), "motoru ilgilendirmeyen ayar yeniden baslatmaz");
    }

    #[test]
    fn new_category_reaches_existing_settings_once() {
        let load = |json: &str| serde_json::from_str::<AppConfig>(json).unwrap().sanitized();
        let old = load(r#"{"version":1,"scope":{"categories":["discord","roblox"]}}"#);
        assert_eq!(old.scope.categories, ["discord", "roblox", "other"]);
        assert!(old.build_scope([]).targets.matches("pastebin.com"));
        let off = load(r#"{"version":1,"scope":{"categories":[]}}"#);
        assert!(off.scope.categories.is_empty(), "hazir listeyi kapatana eklenmez");
        let removed = load(r#"{"version":2,"scope":{"categories":["discord"]}}"#);
        assert_eq!(removed.scope.categories, ["discord"], "kullanicinin kapattigi geri gelmez");
    }

    #[test]
    fn custom_dns_validation_messages() {
        let bad = CustomDns { name: "X".into(), kind: CustomDnsKind::Udp, v4: "1.2.3".into(), ..CustomDns::default() };
        assert!(bad.validate().unwrap_err().contains("IPv4"));
        let doh = CustomDns {
            name: "D".into(),
            kind: CustomDnsKind::Doh,
            doh_url: "https://dns.example/dns-query".into(),
            bootstrap: "9.9.9.9, 2620:fe::fe".into(),
            ..CustomDns::default()
        };
        assert!(doh.validate().is_ok());
        assert_eq!(doh.bootstrap_ips().len(), 2);

        let mut c = AppConfig::default();
        c.dns.custom.push(CustomDns { id: "custom".into(), ..doh });
        c.dns.provider = "custom".into();
        assert!(matches!(c.active_dns(), ActiveDns::Encrypted { .. }));
        c.dns.mode = DnsMode::Redirect;
        assert!(c.validate().is_err(), "DoH girisi yonlendirme modunda kullanilamaz");
    }

    #[test]
    fn redirect_names() {
        let mut c = AppConfig::default();
        c.dns.mode = DnsMode::Redirect;
        c.dns.provider = "yandex".into();
        assert_eq!(c.active_dns().display_name(), "Yandex (1253)");
        c.dns.provider = "mullvad".into();
        assert!(c.validate().is_err());
        assert_eq!(c.active_dns(), ActiveDns::Off);
        assert_eq!(c.sanitized().dns.provider, "yandex");
    }

    /// "Sifreli" + Cloudflare'dan yonlendirmeye gecince sorgular 53'te kalmasin.
    #[test]
    fn switching_to_redirect_leaves_the_standard_port() {
        let mut c = AppConfig::default();
        assert_eq!(c.dns.provider, "cloudflare");
        assert!(!c.dns_on_standard_port(), "sifreli DNS");
        c.switch_dns_mode(DnsMode::Redirect);
        assert_eq!((c.dns.provider.as_str(), c.dns_on_standard_port()), ("yandex", false));

        // Kullanici yonlendirmedeyken Cloudflare'i kendisi secerse secimi korunur, ekran uyarir.
        c.dns.provider = "cloudflare".into();
        c.switch_dns_mode(DnsMode::Redirect);
        assert_eq!((c.dns.provider.as_str(), c.dns_on_standard_port()), ("cloudflare", true));

        // Baska port sunan saglayici ve kipler arasi gecis.
        c.switch_dns_mode(DnsMode::Encrypted);
        c.dns.provider = "opendns".into();
        c.switch_dns_mode(DnsMode::Redirect);
        assert_eq!((c.dns.provider.as_str(), c.dns_on_standard_port()), ("opendns", false));
        c.switch_dns_mode(DnsMode::Off);
        assert!(!c.dns_on_standard_port());
    }

    #[test]
    fn new_presets_resolve() {
        for id in ["controld", "cleanbrowsing", "dnssb", "quad9", "opendns", "cloudflare-family"] {
            let mut c = AppConfig::default();
            c.dns.provider = id.into();
            assert!(c.validate().is_ok(), "{id}");
            assert!(matches!(c.active_dns(), ActiveDns::Encrypted { .. }), "{id}");
        }
        let mut c = AppConfig::default();
        c.dns.provider = "quad9".into();
        assert_eq!(c.active_dns().display_name(), "Quad9 DoT");
        c.dns.provider = "opendns".into();
        assert_eq!(c.active_dns().display_name(), "OpenDNS DoT");
        c.dns.provider = "controld".into();
        match c.active_dns() {
            ActiveDns::Encrypted { url, .. } => assert_eq!(url, "https://freedns.controld.com/p0"),
            other => panic!("{other:?}"),
        }
        assert!(dns::preset("mullvad").is_none(), "kapanan servis listede olmamali");
    }
}
