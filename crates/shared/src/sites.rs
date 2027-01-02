//! Detayli hiz testi hedefleri: populer siteler + etkin hazir liste kategorileri +
//! kullanicinin ekledigi siteler. IPC istemciden dogrudan URL/host kabul etmez;
//! liste yalnizca servisin dogrulanmis ayarindan uretilir.

use std::collections::HashSet;

use crate::config::AppConfig;

pub const MAX_CUSTOM_PING_TARGETS: usize = 64;

#[derive(Clone, Copy, Debug)]
pub struct PingSite {
    pub id: &'static str,
    pub name: &'static str,
    pub host: &'static str,
    pub path: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PingTarget {
    pub id: String,
    pub name: String,
    pub host: String,
    pub path: String,
}

pub const PING_SITES: &[PingSite] = &[
    PingSite { id: "discord", name: "Discord", host: "discord.com", path: "/" },
    PingSite { id: "youtube", name: "YouTube", host: "www.youtube.com", path: "/" },
    PingSite { id: "google", name: "Google", host: "www.google.com", path: "/generate_204" },
    PingSite { id: "netflix", name: "Netflix", host: "www.netflix.com", path: "/" },
    PingSite { id: "primevideo", name: "Prime Video", host: "www.primevideo.com", path: "/" },
    PingSite { id: "tiktok", name: "TikTok", host: "www.tiktok.com", path: "/" },
    PingSite { id: "instagram", name: "Instagram", host: "www.instagram.com", path: "/" },
    PingSite { id: "steam", name: "Steam", host: "store.steampowered.com", path: "/" },
    PingSite { id: "kick", name: "Kick", host: "kick.com", path: "/" },
    PingSite { id: "spotify", name: "Spotify", host: "open.spotify.com", path: "/" },
    PingSite { id: "x", name: "X", host: "x.com", path: "/" },
];

/// Hazir liste kategorilerinin detayli hiz testindeki temsilci siteleri.
/// Discord her zaman `PING_SITES` icindedir.
pub const CATEGORY_PING_SITES: &[(&str, &[PingSite])] = &[
    ("roblox", &[PingSite { id: "roblox", name: "Roblox", host: "www.roblox.com", path: "/" }]),
    ("wattpad", &[PingSite { id: "wattpad", name: "Wattpad", host: "www.wattpad.com", path: "/" }]),
    (
        "vpn",
        &[
            PingSite { id: "nordvpn", name: "NordVPN", host: "nordvpn.com", path: "/" },
            PingSite { id: "protonvpn", name: "Proton VPN", host: "protonvpn.com", path: "/" },
        ],
    ),
    (
        "other",
        &[
            PingSite { id: "pastebin", name: "Pastebin", host: "pastebin.com", path: "/" },
            PingSite { id: "azar", name: "Azar", host: "azarlive.com", path: "/" },
        ],
    ),
];

/// `www.` onekini atarak apex ile ayni anahtari uretir.
fn ping_dedup_key(host: &str) -> String {
    let host = host.to_ascii_lowercase();
    host.strip_prefix("www.").unwrap_or(&host).to_owned()
}

/// Detayli hiz testinde olculecek siteler: sabit liste + etkin hazir kategoriler +
/// kullanicinin kendi siteleri (yinelenenler atilir).
pub fn ping_targets(cfg: &AppConfig) -> Vec<PingTarget> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    let mut push_site = |s: &PingSite| {
        let key = ping_dedup_key(s.host);
        if seen.insert(key) {
            out.push(PingTarget {
                id: s.id.to_owned(),
                name: s.name.to_owned(),
                host: s.host.to_owned(),
                path: s.path.to_owned(),
            });
        }
    };

    for s in PING_SITES {
        push_site(s);
    }

    for (cat, sites) in CATEGORY_PING_SITES {
        if cfg.scope.categories.iter().any(|c| c.eq_ignore_ascii_case(cat)) {
            for s in *sites {
                push_site(s);
            }
        }
    }

    let mut added_custom = 0usize;
    for raw in &cfg.scope.targets {
        if added_custom >= MAX_CUSTOM_PING_TARGETS {
            break;
        }
        let Some(host) = engine::scope::normalize(raw) else { continue };
        if host.parse::<std::net::IpAddr>().is_ok() {
            continue;
        }
        if seen.insert(ping_dedup_key(&host)) {
            out.push(PingTarget {
                id: format!("target:{host}"),
                name: host.clone(),
                host,
                path: "/".to_owned(),
            });
            added_custom += 1;
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn includes_discord_enabled_categories_and_custom_targets() {
        let mut cfg = AppConfig::default();
        cfg.scope.categories = vec!["discord".into(), "roblox".into(), "other".into()];
        cfg.scope.targets = vec!["libgen.bz".into(), "discord.com".into(), "libgen.gl".into(), "bad host".into()];

        let list = ping_targets(&cfg);
        let ids: Vec<&str> = list.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids.iter().filter(|&&id| id == "discord").count(), 1, "Discord tek kez yer almali");
        assert!(ids.contains(&"roblox"));
        assert!(ids.contains(&"pastebin"));
        assert!(ids.contains(&"azar"));
        assert!(!ids.contains(&"wattpad"), "kapali kategori eklenmemeli");
        assert!(!ids.contains(&"nordvpn"), "kapali VPN kategorisi eklenmemeli");
        assert!(ids.contains(&"target:libgen.bz"));
        assert!(ids.contains(&"target:libgen.gl"));
        assert!(!ids.contains(&"target:discord.com"), "sabit listedeki alan adi yinelenmemeli");
    }

    #[test]
    fn bounds_custom_targets() {
        let mut cfg = AppConfig::default();
        cfg.scope.categories.clear();
        cfg.scope.targets = (0..100).map(|i| format!("site{i}.example")).collect();
        let list = ping_targets(&cfg);
        let custom = list.iter().filter(|t| t.id.starts_with("target:")).count();
        assert_eq!(custom, MAX_CUSTOM_PING_TARGETS);
    }

    #[test]
    fn www_and_apex_count_as_one_target() {
        let mut cfg = AppConfig::default();
        cfg.scope.categories.clear();
        cfg.scope.targets = vec!["youtube.com".into(), "www.discord.com".into(), "WWW.Google.com".into()];
        let list = ping_targets(&cfg);
        assert!(list.iter().any(|t| t.host == "www.youtube.com"));
        assert!(!list.iter().any(|t| t.id == "target:youtube.com"), "youtube.com, www.youtube.com ile ayni hedef");
        assert!(list.iter().any(|t| t.host == "discord.com"));
        assert!(!list.iter().any(|t| t.id == "target:www.discord.com"), "www.discord.com, discord.com ile ayni hedef");
        assert_eq!(list.iter().filter(|t| ping_dedup_key(&t.host) == "google.com").count(), 1);
    }
}
