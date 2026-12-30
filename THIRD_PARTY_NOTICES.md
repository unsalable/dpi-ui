# Üçüncü taraf bileşenler

DPI UI'ın kendi kodu [MIT lisanslıdır](LICENSE). Uygulamayla birlikte dağıtılan ya da
derlenirken içine giren bileşenler ve lisansları:

| Bileşen | Kullanım | Lisans |
| --- | --- | --- |
| [WinDivert 2.2](https://github.com/basil00/WinDivert) (basil00) | Paket yakalama sürücüsü (`WinDivert.dll`, `WinDivert64.sys`), değiştirilmeden, dinamik bağlanır | LGPL-3.0 (GPL-2.0 ile çift lisans); metni `licenses\WinDivert-LICENSE.txt` |
| [Slint](https://slint.dev) | Arayüz kütüphanesi | Slint Royalty-free Desktop, Mobile, and Web Applications License 2.0; metni `licenses\Slint-Royalty-free-2.0.md` (atıf: README'deki "Made with Slint" rozeti) |
| [rustls](https://github.com/rustls/rustls), [ring](https://github.com/briansmith/ring) | Şifreli DNS (DoH/DoT) | Apache-2.0 / MIT / ISC |
| [webpki-roots](https://github.com/rustls/webpki-roots) | Kök sertifikalar | CDLA-Permissive-2.0 |
| [tun2proxy](https://github.com/tun2proxy/tun2proxy), [ipstack](https://github.com/narrowlink/ipstack) | Android: VPN arayüzündeki paketleri yerel proxy'ye aktarır | MIT / Apache-2.0 |
| [Skia](https://skia.org) ([rust-skia](https://github.com/rust-skia/rust-skia) üzerinden) | Android: Slint'in çizicisi | BSD-3-Clause / MIT |
| [jni](https://github.com/jni-rs/jni-rs), [android-activity](https://github.com/rust-mobile/android-activity) | Android: Java ile köprü, uygulama yaşam döngüsü | MIT ve/veya Apache-2.0 |
| [flate2](https://github.com/rust-lang/flate2-rs) | Mac ve Android: sıkıştırılmış filtre listesini açar | MIT / Apache-2.0 |
| serde, serde_json, windows-sys, windows-service, winit ve diğer Rust kütüphaneleri | Çeşitli | MIT ve/veya Apache-2.0 (ayrıntı: her paketin kendi `Cargo.toml` dosyası) |

## Cihazın indirdiği filtre listeleri (Android)

Bu listeler uygulamayla **dağıtılmaz**; reklam engelleyici açılınca telefon onları projelerin kendi
adreslerinden indirir. Listeler ayrı eserlerdir ve kendi lisanslarıyla kalır:

| Liste | Kullanım | Lisans |
| --- | --- | --- |
| [AdGuard DNS filter](https://github.com/AdguardTeam/AdGuardSDNSFilter) | Reklam ve izleme sunucuları | GPL-3.0 |
| [HaGeZi DNS Blocklists](https://github.com/hagezi/dns-blocklists) (popupads, native.*, tif.mini, pro.plus) | Açılır pencere ve telefon üreticisi reklamları, zararlı siteler, sıkı liste | GPL-3.0 |
| [EasyList Cookie](https://github.com/easylist/easylist) | Çerez onay hizmetleri (yalnızca en yüksek seviyede) | GPL-3.0 / CC BY-SA 3.0 |
| [uBlock filters – Badware risks](https://github.com/uBlockOrigin/uAssets) | Dolandırıcı ve zararlı siteler | GPL-3.0 |

Kuralları okuyan ve uygulayan kod (`crates/adblock`) ile gömülü temel liste bu projeye aittir;
bu projelerin kaynak kodu kullanılmamıştır. DPI UI bu projelerle bağlantılı değildir.

## Fikirler ve teknikler

Motor kendi kodumuzdur; DPI atlatma teknikleri açık kaynak topluluğunun yıllar içinde yayımladığı
yöntemlere dayanır: [GoodbyeDPI](https://github.com/ValdikSS/GoodbyeDPI) (Apache-2.0) ve
[zapret](https://github.com/bol-van/zapret) (MIT). Bu projelerin kaynak kodu uygulamaya
kopyalanmamıştır.
