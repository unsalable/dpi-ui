//! Reklam engelleyicinin kural motoru.
//!
//! Uygulamalarin trafigi sifreli oldugu icin sayfanin icine bakilamaz; karar baglanilan alan adina
//! gore verilir (reklam ve izleme sunuculari kendi adlarindan hizmet verir). Reklami icerikle ayni
//! sunucudan veren uygulamalarda (YouTube, Instagram) bu yontem reklami ayiramaz.
//!
//! Okunan bicimler: `||alan^` turu alan kurallari (`@@` istisna, `*` joker, `|` tam ad), hosts
//! dosyasi (`0.0.0.0 alan`) ve satir basina tek ad. Sayfa icine ya da adresin yoluna bakan kurallar
//! atlanir. Kod bu uygulama icin yazildi; listeler pakette gelmez, cihaz onlari kaynagindan indirir.
//! Yalnizca kisa bir temel liste (`builtin.txt`) gomuludur: liste inene kadar da is gorsun.
//!
//! Adlar saklanmaz: her kural 64 bitlik ozet olarak sirali dizide durur. 200 binden fazla kural 2 MB'tan
//! az yer tutar, sorgu mikrosaniyeler surer.

use std::net::IpAddr;

use engine::HostSet;

/// Gomulu temel liste (bizim yazdigimiz; bilinen reklam ve izleme aglari).
const BUILTIN: &str = include_str!("builtin.txt");
/// Bozuk ya da ele gecirilmis bir liste telefonu internetsiz birakamasin: bu adlarin tamamini
/// engelleyen kural kabul edilmez (alt adlari, orn. `adservice.google.com`, engellenebilir).
const PROTECTED: &[&str] = &[
    "google.com", "google.com.tr", "googleapis.com", "gstatic.com", "googleusercontent.com", "googlevideo.com", "youtube.com", "ytimg.com",
    "android.com", "whatsapp.com", "whatsapp.net", "instagram.com", "cdninstagram.com", "facebook.com", "fbcdn.net", "apple.com", "icloud.com",
    "microsoft.com", "github.com", "cloudflare.com", "akamaiedge.net", "akamaized.net", "amazonaws.com", "cloudfront.net", "com.tr", "gov.tr",
    "edu.tr", "org.tr", "net.tr", "co.uk", "turkiye.gov.tr", "telegram.org", "discord.com", "x.com", "twitter.com", "tiktok.com",
];
const MAGIC: &[u8; 8] = b"DPIRULE3";
const MAX_LINE: usize = 512;

const FNV_START: u64 = 0xcbf2_9ce4_8422_2325;

fn step(hash: u64, byte: u8) -> u64 {
    (hash ^ byte as u64).wrapping_mul(0x0000_0100_0000_01b3)
}

/// Adin sondan basa ozeti: tek geciste butun ust alan adlarinin ozeti de cikar.
fn suffix_key(name: &str) -> u64 {
    name.bytes().rev().fold(FNV_START, step)
}

/// Yalnizca adin kendisi (alt adlari degil).
fn exact_key(name: &str) -> u64 {
    step(suffix_key(name), b'|')
}

/// Jokerli kural: `ads*.ornek.com`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Glob {
    pattern: Box<str>,
    /// Yalnizca adin basindan (yoksa her etiketin basindan) aranir.
    from_start: bool,
    /// Desen adin sonuna kadar uymali (yoksa on ek yeterli).
    to_end: bool,
}

impl Glob {
    fn matches(&self, host: &str) -> bool {
        if self.from_start {
            return glob(self.pattern.as_bytes(), host.as_bytes(), self.to_end);
        }
        let mut rest = host;
        loop {
            if glob(self.pattern.as_bytes(), rest.as_bytes(), self.to_end) {
                return true;
            }
            match rest.split_once('.') {
                Some((_, r)) => rest = r,
                None => return false,
            }
        }
    }
}

fn glob(p: &[u8], t: &[u8], to_end: bool) -> bool {
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    loop {
        if pi == p.len() && (!to_end || ti == t.len()) {
            return true;
        }
        if pi < p.len() && p[pi] == b'*' {
            star = Some((pi, ti));
            pi += 1;
            continue;
        }
        if pi < p.len() && ti < t.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
            continue;
        }
        match star {
            // Yildiz bir karakter daha yutar.
            Some((sp, st)) if st < t.len() => {
                star = Some((sp, st + 1));
                pi = sp + 1;
                ti = st + 1;
            }
            _ => return false,
        }
    }
}

/// Ayni yondeki (engelle ya da izin ver) kurallar.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Side {
    /// Sirali ozetler: alan (`suffix_key`) ve tam ad (`exact_key`) kurallari birlikte.
    keys: Vec<u64>,
    globs: Vec<Glob>,
}

impl Side {
    fn matches(&self, host: &str) -> bool {
        if !self.keys.is_empty() {
            let b = host.as_bytes();
            let mut hash = FNV_START;
            for i in (0..b.len()).rev() {
                hash = step(hash, b[i]);
                if (i == 0 || b[i - 1] == b'.') && self.keys.binary_search(&hash).is_ok() {
                    return true;
                }
            }
            if self.keys.binary_search(&step(hash, b'|')).is_ok() {
                return true;
            }
        }
        self.globs.iter().any(|g| g.matches(host))
    }

    fn finish(&mut self) {
        self.keys.sort_unstable();
        self.keys.dedup();
        self.keys.shrink_to_fit();
        self.globs.shrink_to_fit();
    }
}

enum Rule {
    Key(u64),
    Glob(Glob),
}

/// Kuralin turu; koruma seviyesi hangilerinin gecerli oldugunu belirler.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Category {
    Ads,
    Trackers,
    Harmful,
    /// Yalnizca en yuksek seviyede: siki listeler ve cerez onay pencerelerini gosteren hizmetler.
    Strict,
}

impl Category {
    /// Birlesik listelerde bolum basligi ("! Source name: EasyPrivacy ...") turu belirler.
    fn of_section(name: &str, list: Category) -> Category {
        let name = name.to_ascii_lowercase();
        let has = |words: &[&str]| words.iter().any(|w| name.contains(w));
        if list != Category::Ads {
            list
        } else if has(&["track", "privacy"]) {
            Category::Trackers
        } else if has(&["threat", "cryptominer"]) {
            Category::Harmful
        } else if has(&["strict"]) {
            Category::Strict
        } else {
            Category::Ads
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Rules {
    block: Side,
    allow: Side,
}

/// Derlenmis filtre listeleri, turlerine gore.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filters {
    ads: Rules,
    trackers: Rules,
    harmful: Rules,
    strict: Rules,
}

impl Filters {
    /// Bir ya da birden cok listeyi birlestirir.
    pub fn parse<'a>(lists: impl IntoIterator<Item = (Category, &'a str)>) -> Filters {
        let mut filters = Filters::default();
        let mut disabled: Vec<u64> = Vec::new();
        for (list, text) in lists {
            let mut category = list;
            for line in text.lines().map(str::trim) {
                if let Some(section) = line.strip_prefix("! Source name:") {
                    category = Category::of_section(section, list);
                    continue;
                }
                let rules = match category {
                    Category::Ads => &mut filters.ads,
                    Category::Trackers => &mut filters.trackers,
                    Category::Harmful => &mut filters.harmful,
                    Category::Strict => &mut filters.strict,
                };
                rules.add(line, category == Category::Strict, &mut disabled);
            }
        }
        for rules in [&mut filters.ads, &mut filters.trackers, &mut filters.harmful, &mut filters.strict] {
            // `$badfilter`: listenin kendi icinde iptal ettigi kural.
            if !disabled.is_empty() {
                rules.block.keys.retain(|k| !disabled.contains(k));
            }
            rules.block.finish();
            rules.allow.finish();
        }
        filters
    }

    pub fn builtin() -> Filters {
        Filters::parse([(Category::Ads, BUILTIN)])
    }

    fn sides(&self) -> [&Side; 8] {
        let (a, t, h, s) = (&self.ads, &self.trackers, &self.harmful, &self.strict);
        [&a.block, &a.allow, &t.block, &t.allow, &h.block, &h.allow, &s.block, &s.allow]
    }

    fn sides_mut(&mut self) -> [&mut Side; 8] {
        let (a, t, h, s) = (&mut self.ads, &mut self.trackers, &mut self.harmful, &mut self.strict);
        [&mut a.block, &mut a.allow, &mut t.block, &mut t.allow, &mut h.block, &mut h.allow, &mut s.block, &mut s.allow]
    }

    pub fn len(&self) -> usize {
        self.sides().iter().map(|s| s.keys.len() + s.globs.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn allows(&self, host: &str) -> bool {
        [&self.ads, &self.trackers, &self.harmful, &self.strict].iter().any(|r| r.allow.matches(host))
    }

    /// Zararli once: dolandirici sitelerin cogu reklam listelerinde de var, neden dogru soylensin.
    fn category(&self, host: &str, o: &Options) -> Option<Category> {
        [(o.harmful, &self.harmful, Category::Harmful), (true, &self.ads, Category::Ads), (o.trackers, &self.trackers, Category::Trackers), (o.strict, &self.strict, Category::Strict)]
            .into_iter()
            .find(|(on, rules, _)| *on && rules.block.matches(host))
            .map(|(_, _, category)| category)
    }

    /// Diske yazilan bicim: yeniden okumak metni cozumlemekten cok daha hizli. Sonundaki ozet
    /// yarim ya da bozuk dosyayi ele verir.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        for side in self.sides() {
            out.extend((side.keys.len() as u32).to_le_bytes());
            out.extend(side.keys.iter().flat_map(|k| k.to_le_bytes()));
            out.extend((side.globs.len() as u32).to_le_bytes());
            for g in &side.globs {
                out.extend([g.from_start as u8 | (g.to_end as u8) << 1]);
                out.extend((g.pattern.len() as u16).to_le_bytes());
                out.extend(g.pattern.as_bytes());
            }
        }
        let sum = out.iter().copied().fold(FNV_START, step);
        out.extend(sum.to_le_bytes());
        out
    }

    pub fn from_bytes(data: &[u8]) -> Option<Filters> {
        let (body, sum) = data.split_at_checked(data.len().checked_sub(8)?)?;
        if body.iter().copied().fold(FNV_START, step).to_le_bytes() != sum {
            return None;
        }
        let mut r = body.strip_prefix(MAGIC)?;
        let mut take = |n: usize| -> Option<&[u8]> {
            let (head, rest) = r.split_at_checked(n)?;
            r = rest;
            Some(head)
        };
        let mut filters = Filters::default();
        for side in filters.sides_mut() {
            let keys = u32::from_le_bytes(take(4)?.try_into().ok()?) as usize;
            side.keys = take(keys.checked_mul(8)?)?.chunks_exact(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect();
            for _ in 0..u32::from_le_bytes(take(4)?.try_into().ok()?) {
                let flags = take(1)?[0];
                let len = u16::from_le_bytes(take(2)?.try_into().ok()?) as usize;
                let pattern = std::str::from_utf8(take(len)?).ok()?.into();
                side.globs.push(Glob { pattern, from_start: flags & 1 != 0, to_end: flags & 2 != 0 });
            }
        }
        r.is_empty().then_some(filters)
    }
}

impl Rules {
    /// `third_party`: "yalnizca baska siteden cagrilinca" kosullu alan kurallari da alinsin mi
    /// (cerez onay hizmetleri; kendi sitelerine zaten kimse gitmez).
    fn add(&mut self, line: &str, third_party: bool, disabled: &mut Vec<u64>) {
        if line.is_empty() || line.len() > MAX_LINE || line.starts_with(['!', '#', '[', '/']) {
            return;
        }
        // hosts satiri: "0.0.0.0 alan [alan...] # not".
        if let Some((ip, names)) = line.split_once([' ', '\t']) {
            if ip.parse::<IpAddr>().is_ok_and(|ip| ip.is_unspecified() || ip.is_loopback()) {
                let names = names.split('#').next().unwrap_or("");
                self.block.keys.extend(names.split_whitespace().filter_map(plain_name).map(|n| exact_key(&n)));
            }
            return;
        }
        let (allow, line) = match line.strip_prefix("@@") {
            Some(rest) => (true, rest),
            None => (false, line),
        };
        let (pattern, options) = line.split_once('$').unwrap_or((line, ""));
        let mut bad = false;
        for option in options.split(',').filter(|o| !o.is_empty()) {
            match option {
                // Butun istek turleri: alan adi duzeyinde de ayni anlama gelir.
                "all" | "document" | "doc" | "important" => {}
                "third-party" | "3p" | "script" if third_party => {}
                "badfilter" => bad = true,
                // Belirli bir siteye, istek turune ya da istemciye ozel: burada ayirt edilemez.
                _ => return,
            }
        }
        match (parse_pattern(pattern), bad) {
            (Some(Rule::Key(k)), true) => disabled.push(k),
            (Some(rule), false) => {
                let side = if allow { &mut self.allow } else { &mut self.block };
                match rule {
                    Rule::Key(k) => side.keys.push(k),
                    Rule::Glob(g) => side.globs.push(g),
                }
            }
            _ => {}
        }
    }

}

/// Alan kuralinin deseni. Alan adina bagli olmayanlar (yol, IP, duzenli ifade) `None`.
fn parse_pattern(p: &str) -> Option<Rule> {
    let (p, anchored, from_start) = if let Some(rest) = p.strip_prefix("||") {
        (rest, true, false)
    } else if let Some(rest) = p.strip_prefix('|') {
        (rest, true, true)
    } else {
        (p, false, true)
    };
    let (p, to_end) = match p.strip_suffix("^|").or_else(|| p.strip_suffix('^')).or_else(|| p.strip_suffix('|')) {
        Some(rest) => (rest, true),
        // Isaretsiz tek ad ("alan.com") tam ad demektir; "||on.ek" ise on ektir.
        None => (p, !anchored),
    };
    let lower = p.to_ascii_lowercase();
    if lower.contains('*') || !to_end {
        // En az bir sabit etiket olmali: "*" ya da "ads*" gibi bir desen her seyi keserdi.
        let fixed = lower.bytes().filter(|b| b.is_ascii_alphanumeric()).count();
        let valid = anchored && lower.contains('.') && fixed >= 5 && lower.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.*".contains(&b));
        return valid.then(|| Rule::Glob(Glob { pattern: lower.into(), from_start, to_end }));
    }
    let name = plain_name(&lower)?;
    if from_start {
        return Some(Rule::Key(exact_key(&name)));
    }
    (!PROTECTED.contains(&name.as_str())).then(|| Rule::Key(suffix_key(&name)))
}

/// Gecerli, en az iki etiketli alan adi (IP degil).
fn plain_name(name: &str) -> Option<String> {
    if name.starts_with(['.', '*']) || name.parse::<IpAddr>().is_ok() {
        return None;
    }
    engine::scope::normalize(name)
}

/// Kullanicinin secimleri.
#[derive(Clone, Debug)]
pub struct Options {
    pub trackers: bool,
    pub harmful: bool,
    pub strict: bool,
    /// Listede olsa da engellenmeyecek alan adlari (alt adlariyla).
    pub allowed: HostSet,
}

impl Default for Options {
    fn default() -> Self {
        Self { trackers: true, harmful: true, strict: false, allowed: HostSet::default() }
    }
}

/// Bu ada gidilmeyecekse nedeni. Sira: kullanicinin izni, listenin istisnasi, liste ve temel liste.
pub fn blocked_as(host: &str, options: &Options, list: &Filters, builtin: &Filters) -> Option<Category> {
    let lowered;
    let mut host = host.trim_end_matches('.');
    if host.bytes().any(|b| b.is_ascii_uppercase()) {
        lowered = host.to_ascii_lowercase();
        host = &lowered;
    }
    if host.is_empty() || host.parse::<IpAddr>().is_ok() || options.allowed.matches(host) || list.allows(host) || builtin.allows(host) {
        return None;
    }
    list.category(host, options).or_else(|| builtin.category(host, options))
}

pub fn blocks(host: &str, options: &Options, list: &Filters, builtin: &Filters) -> bool {
    blocked_as(host, options, list, builtin).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ads(list: &str) -> Filters {
        Filters::parse([(Category::Ads, list)])
    }

    fn check(list: &str, host: &str) -> bool {
        blocks(host, &Options::default(), &ads(list), &Filters::default())
    }

    #[test]
    fn domain_rules_cover_subdomains_only() {
        let l = "||reklam.example^";
        assert!(check(l, "reklam.example"));
        assert!(check(l, "a.b.Reklam.Example."));
        assert!(!check(l, "benimreklam.example"));
        assert!(!check(l, "example"));
        assert!(!check(l, "reklam.example.com"));
    }

    #[test]
    fn exact_rules_and_hosts_lines_skip_subdomains() {
        for l in ["|tam.example.com^|", "tam.example.com", "0.0.0.0 tam.example.com", "127.0.0.1\ttam.example.com # not", "::1 baska.example.com tam.example.com"] {
            assert!(check(l, "tam.example.com"), "{l}");
            assert!(!check(l, "alt.tam.example.com"), "{l}");
            assert!(!check(l, "example.com"), "{l}");
        }
    }

    #[test]
    fn wildcards_match_at_label_starts() {
        let l = "||ads*.example.net^\n||clk.*.example.org^\n||izle.partner.";
        assert!(check(l, "ads1.example.net") && check(l, "x.ads-tr.example.net") && check(l, "ads.example.net"));
        assert!(!check(l, "roads1.example.net"));
        assert!(!check(l, "ads1.example.net.tr"));
        assert!(check(l, "clk.a.b.example.org") && !check(l, "clk.example.org"));
        // Sonu acik desen: ad boyle baslar.
        assert!(check(l, "izle.partner.example") && !check(l, "izle.partnerx.example"));
    }

    #[test]
    fn exceptions_win_over_blocks() {
        let l = "||reklam.example^\n@@||iyi.reklam.example^\n@@|tek.reklam.example^|";
        assert!(check(l, "reklam.example"));
        assert!(!check(l, "iyi.reklam.example") && !check(l, "a.iyi.reklam.example"));
        assert!(!check(l, "tek.reklam.example") && check(l, "a.tek.reklam.example"));
    }

    #[test]
    fn rules_that_need_the_page_are_ignored() {
        let l = "||a.example^$third-party\n||b.example/ads/*\nc.example##.banner\n/reklam[0-9]/\n||d.example^$domain=x.com\n! not\n[Adblock]\n||1.2.3.4^\n||*^\n||com^\n*";
        assert!(ads(l).is_empty(), "{:?}", ads(l));
        assert_eq!(ads("||e.example^$all\n||f.example^$important\n||g.example^$doc").len(), 3);
    }

    #[test]
    fn badfilter_cancels_a_rule() {
        let l = "||x.example^\ny.example\n||x.example^$badfilter\ny.example$badfilter\n||z.example^";
        assert!(!check(l, "x.example") && !check(l, "y.example") && check(l, "z.example"));
    }

    /// Bozuk bir liste butun Google'i ya da ".com.tr"yi kapatamaz; alt adlar yine engellenir.
    #[test]
    fn a_bad_list_cannot_cut_essential_sites() {
        let l = "||google.com^\n||com.tr^\n||adservice.google.com^";
        assert!(!check(l, "www.google.com") && !check(l, "banka.com.tr"));
        assert!(check(l, "adservice.google.com"));
    }

    #[test]
    fn the_user_can_allow_a_site() {
        let list = ads("||reklam.example^");
        let options = Options { allowed: HostSet::new(["izinli.reklam.example"]), ..Options::default() };
        let b = |h| blocks(h, &options, &list, &Filters::default());
        assert!(b("reklam.example") && !b("izinli.reklam.example") && !b("x.izinli.reklam.example"));
        assert!(!b("93.184.216.34") && !b("example.com"));
    }

    /// Birlesik listede bolum basligi, ayri listede listenin kendisi turu belirler; istisnalar hep gecerli.
    #[test]
    fn categories_can_be_switched_off() {
        let mixed = "! Source name: EasyList ad servers\n||reklam.example^\n||tek.example^\n! Source name: EasyPrivacy tracking servers\n||izle.example^\n! Source name: hostsVN Threat\n||tehdit.example^\n! Source name: Exception rules\n@@||iyi.izle.example^";
        let list = Filters::parse([(Category::Ads, mixed), (Category::Harmful, "||sahte.example^\n! Source name: EasyPrivacy\n||tuzak.example^")]);
        let hit = |trackers, harmful| {
            let o = Options { trackers, harmful, ..Options::default() };
            ["reklam.example", "izle.example", "iyi.izle.example", "tehdit.example", "sahte.example", "tuzak.example"].map(|h| blocks(h, &o, &list, &Filters::default()))
        };
        assert_eq!(hit(true, true), [true, true, false, true, true, true]);
        assert_eq!(hit(false, true), [true, false, false, true, true, true]);
        assert_eq!(hit(true, false), [true, true, false, false, false, false]);
        assert_eq!(hit(false, false), [true, false, false, false, false, false]);
    }

    #[test]
    fn strict_rules_apply_only_on_the_highest_level() {
        let list = Filters::parse([
            (Category::Strict, "||siki.example^\n||cerez.example^$third-party\n||kod.example^$script,third-party\n||yol.example/consent.js\n||site.example^$domain=a.com"),
            (Category::Ads, "||reklam.example^$third-party\n||tehlike.example^"),
            (Category::Harmful, "||tehlike.example^"),
        ]);
        let b = Filters::builtin();
        let max = Options { strict: true, ..Options::default() };
        let at = |h: &str, o: &Options| blocked_as(h, o, &list, &b);
        for h in ["siki.example", "cerez.example", "kod.example", "consent.cookiebot.com"] {
            assert_eq!((at(h, &max), at(h, &Options::default())), (Some(Category::Strict), None), "{h}");
        }
        assert!(["yol.example", "site.example", "reklam.example"].iter().all(|h| at(h, &max).is_none()));
        assert_eq!(at("tehlike.example", &max), Some(Category::Harmful), "uyari icin neden korunmali");
        // Siki liste Instagram'in kendi sunucusunu da kesiyordu.
        let strict = Filters::parse([(Category::Strict, "||graph.instagram.com^")]);
        assert_eq!(blocked_as("graph.instagram.com", &max, &strict, &b), None);
    }

    #[test]
    fn saved_form_round_trips_and_detects_damage() {
        let r = ads("||a.example^\nb.example\n||c*.example^\n@@||d.example^\n@@|e*.example^");
        let bytes = r.to_bytes();
        assert_eq!(Filters::from_bytes(&bytes), Some(r));
        assert!(Filters::from_bytes(&bytes[..bytes.len() - 1]).is_none());
        let mut broken = bytes.clone();
        broken[20] ^= 1;
        assert!(Filters::from_bytes(&broken).is_none());
        assert!(Filters::from_bytes(b"").is_none());
    }

    #[test]
    fn builtin_list_blocks_ad_networks_but_not_sites() {
        let b = Filters::builtin();
        let lines = BUILTIN.lines().filter(|l| !l.is_empty() && !l.starts_with('!')).count();
        assert_eq!(b.len(), lines, "gecersiz ya da yinelenen satir var");
        let hit = |h| blocks(h, &Options::default(), &Filters::default(), &b);
        for h in ["googleads.g.doubleclick.net", "pagead2.googlesyndication.com", "an.facebook.com", "config.unityads.unity3d.com", "ms.applovin.com", "an.yandex.ru", "ad.reklm.com"] {
            assert!(hit(h), "{h}");
        }
        for h in ["www.google.com", "graph.facebook.com", "www.youtube.com", "discord.com", "yandex.com.tr", "unity3d.com", "www.hepsiburada.com", "e-devlet.gov.tr", "play.googleapis.com", "www.instagram.com"] {
            assert!(!hit(h), "{h}");
        }
    }

    /// Gercek listelerle olcum: `ADBLOCK_LISTS=<dosya;dosya> cargo test --release -p adblock real_lists -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn real_lists() {
        let texts: Vec<String> = std::env::var("ADBLOCK_LISTS").unwrap().split(';').map(|f| std::fs::read_to_string(f).unwrap()).collect();
        let t = std::time::Instant::now();
        // Dosya adinda "strict" gecenler siki liste sayilir.
        let names = std::env::var("ADBLOCK_LISTS").unwrap();
        let categories = names.split(';').map(|n| if n.contains("strict") { Category::Strict } else { Category::Ads });
        let r = Filters::parse(categories.zip(texts.iter().map(String::as_str)));
        println!("{} kural, cozumleme {:?}", r.len(), t.elapsed());
        let bytes = r.to_bytes();
        let t = std::time::Instant::now();
        assert_eq!(Filters::from_bytes(&bytes).as_ref(), Some(&r));
        println!("dosya {} KB, okuma {:?}", bytes.len() / 1024, t.elapsed());
        let (user, builtin) = (Options { strict: true, ..Options::default() }, Filters::builtin());
        let t = std::time::Instant::now();
        for i in 0..10_000 {
            std::hint::black_box(blocks(if i % 2 == 0 { "a.b.www.ornek-site.com.tr" } else { "x.doubleclick.net" }, &user, &r, &builtin));
        }
        println!("sorgu basina {:?}", t.elapsed() / 10_000);
        // Gomulu listenin her adi buyuk listede de engelli olmali (yanlis ad yazilmasin).
        let none = Filters::default();
        let alone: Vec<&str> = BUILTIN.lines().filter_map(|l| l.strip_prefix("||")?.strip_suffix('^')).filter(|h| !blocks(h, &user, &r, &none)).collect();
        println!("yalnizca gomulu listede: {alone:?}");
        for h in "www.google.com www.youtube.com i.ytimg.com graph.facebook.com www.instagram.com i.instagram.com web.whatsapp.com discord.com www.roblox.com open.spotify.com www.netflix.com api.twitter.com x.com www.tiktok.com store.steampowered.com www.trendyol.com www.hepsiburada.com www.sahibinden.com getir.com www.yemeksepeti.com www.garantibbva.com.tr www.isbank.com.tr ziraatbank.com.tr www.turkiye.gov.tr enabiz.gov.tr www.hurriyet.com.tr eksisozluk.com connectivitycheck.gstatic.com play.googleapis.com android.clients.google.com firebaseinstallations.googleapis.com fcm.googleapis.com mtalk.google.com account.xiaomi.com api.io.mi.com weather.intl.xiaomi.com account.samsung.com api.samsungcloud.com id.heytap.com id.vivo.com id1.cloud.huawei.com api.github.com update.googleapis.com".split(' ') {
            assert!(!blocks(h, &user, &r, &builtin), "{h} engellenmemeli");
        }
    }
}
