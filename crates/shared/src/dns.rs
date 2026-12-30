//! Hazir DNS saglayicilari. Her biri sifreli (DoH) ve/veya duz UDP yonlendirme
//! icin gereken bilgiyi tasir. DoH'ta adres cozumlemesi gerekmesin diye baslangic
//! (bootstrap) IP'leri sabittir; TLS baglantisi bu IP'lere, SNI ise `doh_host`'a gider.

use crate::t;

#[derive(Clone, Copy, Debug)]
pub struct DnsPreset {
    pub id: &'static str,
    pub name: &'static str,
    pub name_en: &'static str,
    /// Ekranda adin altinda: sunucuyu secmeye yarayan tek satir.
    pub description: &'static str,
    pub description_en: &'static str,
    /// Sifreli DNS adresi: `https://...` (DoH) ya da `tls://host` (DoT). Bos degilse desteklenir.
    pub doh_url: &'static str,
    pub bootstrap_v4: &'static [&'static str],
    pub bootstrap_v6: &'static [&'static str],
    /// Port yonlendirme modunda kullanilacak adresler (port 53 disi olani anlamli).
    pub udp_v4: Option<(&'static str, u16)>,
    pub udp_v6: Option<(&'static str, u16)>,
}

impl DnsPreset {
    /// Secili dildeki ad (`en`: Ingilizce).
    pub fn label(&self, en: bool) -> &'static str {
        if en { self.name_en } else { self.name }
    }

    pub fn about(&self, en: bool) -> &'static str {
        if en { self.description_en } else { self.description }
    }

    pub fn supports_doh(&self) -> bool {
        !self.doh_url.is_empty()
    }

    pub fn supports_redirect(&self) -> bool {
        self.udp_v4.is_some() || self.udp_v6.is_some()
    }

    /// DoH URL'sinin ana bilgisayar adi (TLS SNI'si).
    pub fn doh_host(&self) -> &'static str {
        url_host(self.doh_url).unwrap_or("")
    }
}

pub const PRESETS: &[DnsPreset] = &[
    DnsPreset {
        id: "cloudflare",
        name: "Cloudflare",
        name_en: "Cloudflare",
        description: "Hızlı, gizlilik odaklı",
        description_en: "Fast, privacy-focused",
        doh_url: "https://cloudflare-dns.com/dns-query",
        bootstrap_v4: &["1.1.1.1", "1.0.0.1"],
        bootstrap_v6: &["2606:4700:4700::1111", "2606:4700:4700::1001"],
        udp_v4: Some(("1.1.1.1", 53)),
        udp_v6: Some(("2606:4700:4700::1111", 53)),
    },
    DnsPreset {
        id: "google",
        name: "Google",
        name_en: "Google",
        description: "Yaygın ve kararlı",
        description_en: "Widespread and stable",
        doh_url: "https://dns.google/dns-query",
        bootstrap_v4: &["8.8.8.8", "8.8.4.4"],
        bootstrap_v6: &["2001:4860:4860::8888", "2001:4860:4860::8844"],
        udp_v4: Some(("8.8.8.8", 53)),
        udp_v6: Some(("2001:4860:4860::8888", 53)),
    },
    DnsPreset {
        id: "quad9",
        name: "Quad9",
        name_en: "Quad9",
        description: "Zararlı alan adlarını engeller",
        description_en: "Blocks malicious domains",
        doh_url: "tls://dns.quad9.net",
        bootstrap_v4: &["9.9.9.9", "149.112.112.112"],
        bootstrap_v6: &["2620:fe::fe", "2620:fe::9"],
        udp_v4: Some(("9.9.9.9", 53)),
        udp_v6: Some(("2620:fe::fe", 53)),
    },
    DnsPreset {
        id: "adguard",
        name: "AdGuard",
        name_en: "AdGuard",
        description: "Reklam ve izleyicileri engeller",
        description_en: "Blocks ads and trackers",
        doh_url: "https://dns.adguard-dns.com/dns-query",
        bootstrap_v4: &["94.140.14.14", "94.140.15.15"],
        bootstrap_v6: &["2a10:50c0::ad1:ff", "2a10:50c0::ad2:ff"],
        udp_v4: Some(("94.140.14.14", 53)),
        udp_v6: Some(("2a10:50c0::ad1:ff", 53)),
    },
    DnsPreset {
        id: "yandex",
        name: "Yandex",
        name_en: "Yandex",
        description: "1253 portuyla ISS yönlendirmesini aşar",
        description_en: "Gets around ISP redirection on port 1253",
        doh_url: "tls://common.dot.dns.yandex.net",
        bootstrap_v4: &["77.88.8.8", "77.88.8.1"],
        bootstrap_v6: &["2a02:6b8::feed:0ff"],
        udp_v4: Some(("77.88.8.8", 1253)),
        udp_v6: Some(("2a02:6b8::feed:0ff", 1253)),
    },
    DnsPreset {
        id: "opendns",
        name: "OpenDNS",
        name_en: "OpenDNS",
        description: "Cisco; 5353 portunda da yanıt verir",
        description_en: "Cisco; also answers on port 5353",
        // DoH'u yalnizca HTTP/2 ile calisiyor (bu istemci HTTP/1.1): DoT kullan.
        doh_url: "tls://dns.opendns.com",
        bootstrap_v4: &["208.67.222.222", "208.67.220.220"],
        bootstrap_v6: &["2620:119:35::35", "2620:119:53::53"],
        udp_v4: Some(("208.67.222.222", 5353)),
        udp_v6: Some(("2620:119:35::35", 5353)),
    },
    DnsPreset {
        id: "cloudflare-family",
        name: "Cloudflare Aile",
        name_en: "Cloudflare Family",
        description: "Zararlı ve yetişkin siteleri engeller",
        description_en: "Blocks malicious and adult sites",
        doh_url: "https://family.cloudflare-dns.com/dns-query",
        bootstrap_v4: &["1.1.1.3", "1.0.0.3"],
        bootstrap_v6: &["2606:4700:4700::1113", "2606:4700:4700::1003"],
        udp_v4: Some(("1.1.1.3", 53)),
        udp_v6: Some(("2606:4700:4700::1113", 53)),
    },
    DnsPreset {
        id: "cleanbrowsing",
        name: "CleanBrowsing",
        name_en: "CleanBrowsing",
        description: "Zararlı siteleri engeller",
        description_en: "Blocks malicious sites",
        doh_url: "https://doh.cleanbrowsing.org/doh/security-filter/",
        bootstrap_v4: &["185.228.168.9", "185.228.169.9"],
        bootstrap_v6: &["2a0d:2a00:1::2", "2a0d:2a00:2::2"],
        udp_v4: Some(("185.228.168.9", 53)),
        udp_v6: Some(("2a0d:2a00:1::2", 53)),
    },
    DnsPreset {
        id: "controld",
        name: "Control D",
        name_en: "Control D",
        description: "Filtresiz, kayıt tutmaz",
        description_en: "Unfiltered, no logs",
        doh_url: "https://freedns.controld.com/p0",
        // Control D bootstrap IP'leri (.11) duz UDP adreslerinden (.0) ayridir.
        bootstrap_v4: &["76.76.2.11", "76.76.10.11"],
        bootstrap_v6: &["2606:1a40::11", "2606:1a40:1::11"],
        udp_v4: Some(("76.76.2.0", 53)),
        udp_v6: Some(("2606:1a40::0", 53)),
    },
    DnsPreset {
        id: "dnssb",
        name: "DNS.SB",
        name_en: "DNS.SB",
        description: "Filtresiz, gizlilik odaklı",
        description_en: "Unfiltered, privacy-focused",
        doh_url: "https://doh.dns.sb/dns-query",
        bootstrap_v4: &["185.222.222.222", "45.11.45.11"],
        bootstrap_v6: &["2a09::", "2a11::"],
        udp_v4: Some(("185.222.222.222", 53)),
        udp_v6: Some(("2a09::", 53)),
    },
];

impl DnsPreset {
    /// Sifreli sunucunun baslangic IP'leri (once IPv4).
    pub fn bootstrap(&self) -> Vec<std::net::IpAddr> {
        self.bootstrap_v4.iter().chain(self.bootstrap_v6).filter_map(|s| s.parse().ok()).collect()
    }
}

pub fn preset(id: &str) -> Option<&'static DnsPreset> {
    PRESETS.iter().find(|p| p.id.eq_ignore_ascii_case(id))
}

/// Secili sifreli sunucu yanit vermezse denenecek yedek: Google icin Cloudflare, digerleri icin
/// Google. Aile filtreli sunucuda yedek yok (filtre atlanmasin).
pub fn backup_for(primary_url: &str) -> Option<&'static DnsPreset> {
    let host = url_host(primary_url).unwrap_or("").to_ascii_lowercase();
    if host == preset("cloudflare-family")?.doh_host() {
        return None;
    }
    let google = preset("google")?;
    if host == google.doh_host() { preset("cloudflare") } else { Some(google) }
}

/// Bagliyken ana ekranda gosterilen uyari. `intercepted`: ag sertifikayi degistiriyor;
/// `fallback`: "sistem DNS'ine dus" acik.
pub fn trouble_message(intercepted: bool, fallback: bool) -> String {
    match (intercepted, fallback) {
        (true, true) => t!(
            "Bu ağ şifreli bağlantıları denetliyor (okul ya da iş yeri ağı olabilir). Sistem DNS'i kullanılıyor; bazı siteler açılmayabilir ya da sertifika hatası verebilir.",
            "This network inspects encrypted connections (it may be a school or work network). Using the system DNS; some sites may not open or may show certificate errors."
        ),
        (true, false) => t!(
            "Bu ağ şifreli bağlantıları denetliyor (okul ya da iş yeri ağı olabilir). Şifreli DNS kullanılamıyor; siteler açılmayabilir.",
            "This network inspects encrypted connections (it may be a school or work network). Encrypted DNS can't be used; sites may not open."
        ),
        (false, true) => t!(
            "Şifreli DNS'e ulaşılamıyor; geçici olarak sistem DNS'i kullanılıyor.",
            "Can't reach encrypted DNS; using the system DNS for now."
        ),
        (false, false) => t!(
            "Şifreli DNS'e ulaşılamıyor; siteler açılmayabilir.",
            "Can't reach encrypted DNS; sites may not open."
        ),
    }
}

/// `https://host[:port]/yol` ya da `tls://host[:port]` icinden host'u cikarir.
pub fn url_host(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("tls://"))?;
    let authority = rest.split('/').next()?;
    let host = authority.rsplit_once(':').map_or(authority, |(h, p)| if p.bytes().all(|b| b.is_ascii_digit()) { h } else { authority });
    (!host.is_empty()).then_some(host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_host_reads_doh_and_dot() {
        assert_eq!(url_host("https://dns.google/dns-query"), Some("dns.google"));
        assert_eq!(url_host("tls://dns.quad9.net"), Some("dns.quad9.net"));
        assert_eq!(url_host("tls://dns.opendns.com:853"), Some("dns.opendns.com"));
        assert_eq!(url_host("https://freedns.controld.com/p0"), Some("freedns.controld.com"));
        assert_eq!(preset("controld").unwrap().doh_host(), "freedns.controld.com");
        assert!(preset("mullvad").is_none());
    }
}
