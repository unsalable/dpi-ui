//! Detayli hiz testi hedefleri. IPC bilerek istemciden URL/host kabul etmez; liste sabittir.

#[derive(Clone, Copy, Debug)]
pub struct PingSite {
    pub id: &'static str,
    pub name: &'static str,
    pub host: &'static str,
    pub path: &'static str,
}

pub const PING_SITES: &[PingSite] = &[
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

pub fn site(id: &str) -> Option<&'static PingSite> {
    PING_SITES.iter().find(|s| s.id.eq_ignore_ascii_case(id))
}
