<div align="center">

# DPI UI

**Türkiye için hafif, kararlı ve sade bir DPI atlatma uygulaması.**<br>
Windows, macOS ve Android'de aynı arayüz; sıfırdan Rust ile yazıldı, kendi DPI motorunu kullanır.

[![Son sürüm](https://img.shields.io/github/v/release/unsalable/dpi-ui?label=s%C3%BCr%C3%BCm&color=2ea44f)](https://github.com/unsalable/dpi-ui/releases/latest)
[![İndirme](https://img.shields.io/github/downloads/unsalable/dpi-ui/total?label=indirme)](https://github.com/unsalable/dpi-ui/releases)
[![CI](https://github.com/unsalable/dpi-ui/actions/workflows/ci.yml/badge.svg)](https://github.com/unsalable/dpi-ui/actions/workflows/ci.yml)
[![Mac](https://github.com/unsalable/dpi-ui/actions/workflows/mac.yml/badge.svg)](https://github.com/unsalable/dpi-ui/actions/workflows/mac.yml)
[![Android](https://github.com/unsalable/dpi-ui/actions/workflows/android.yml/badge.svg)](https://github.com/unsalable/dpi-ui/actions/workflows/android.yml)
[![Lisans: MIT](https://img.shields.io/badge/lisans-MIT-blue.svg)](LICENSE)

<a href="https://slint.dev"><img src="https://raw.githubusercontent.com/slint-ui/slint/master/logo/MadeWithSlint-logo-whitebg.png" alt="Made with Slint" height="20"></a>

[İndir](#hızlı-indirme) · [Özellikler](#özellikler) · [Nasıl çalışır](#nasıl-çalışır) · [Güncellemeler](#güncellemeler-nasıl-çalışır) · [Derleme](#derleme) · [English](#english)

</div>

## Hızlı indirme

| Platform | Gereksinim | Dosya |
| --- | --- | --- |
| **Windows** | Windows 10 (1809) ve üstü, 64-bit | [`DPI-UI-Setup.exe`](https://github.com/unsalable/dpi-ui/releases/latest) |
| **macOS** | macOS 11 ve üstü, Apple Silicon ve Intel | [Tek komut](#macos) ya da [`DPI-UI-Mac.dmg`](https://github.com/unsalable/dpi-ui/releases/latest) |
| **Android** | Android 8 ve üstü, 64-bit | [`DPI-UI-Android.apk`](https://github.com/unsalable/dpi-ui/releases/latest) |

Bütün sürümler ve sürüm notları [Releases](https://github.com/unsalable/dpi-ui/releases) sayfasındadır.
Kurulu uygulama sonraki sürümlere kendiliğinden geçer.

## Özellikler

- **Neredeyse sıfır kaynak:** motor hizmeti ~1 MB, tepsi ~2 MB, pencere açıkken ~5 MB bellek;
  boşta işlemci kullanmaz. Pencere kapanınca süreç tamamen bellekten çıkar.
- **Motor bir Windows hizmeti:** arayüz kapalıyken de korur, çökerse kendiliğinden yeniden başlar
  ve trafik hiçbir zaman kesilmez (fail-open).
- **Akıllı liste:** yalnızca engelli sitelere uygulanır; açılmayan siteleri kendiliğinden öğrenir.
  Hazır liste Discord, Roblox, Wattpad, Pastebin, Azar ve VPN sitelerini kapsar; kendi sitelerinizi ekleyebilir,
  hiç dokunulmayacak siteleri (banka gibi) istisna listesine alabilirsiniz. İsterseniz bütün
  HTTPS trafiğine de uygulanır.
- **Sağlayıcıya özel hazır yöntemler:** Türk Telekom, Superonline, Vodafone, TürkNet, Kablonet ve
  mobil hatlar (TT Mobil, Turkcell, Vodafone) için önerilen yöntem seçili gelir. Windows'ta 16,
  Mac ve Android'de 6 hazır yöntem vardır; **En iyi yöntemi bul** engelli siteleri her yöntemle
  dener ve açanı seçer.
- **Şifreli DNS (DoH/DoT):** ağ ayarlarına dokunmadan; ulaşılamazsa sistem DNS'ine döner.
  Cloudflare, Google, Quad9, AdGuard, Yandex, OpenDNS, Cloudflare Aile, CleanBrowsing,
  Control D ve DNS.SB hazırdır, özel sunucu eklenebilir, hız ölçümü hangisinin o hatta en hızlı
  olduğunu gösterir ve durdurulabilir. (Mullvad'ın herkese açık DNS'i Kasım 2026'da kapandığı için kaldırıldı.)
- **Detaylı hız testi:** o anki yöntem ve DNS ile YouTube, Google, Netflix, Prime Video,
  TikTok, Instagram, Steam, Kick, Spotify ve X'e erişim süresi ölçülür.
- **Reklam engelleyici (Android):** kendi anahtarıyla açılır, DPI kapalıyken de çalışır. Reklam ve
  izleme sunucularına giden bağlantıları bütün uygulamalarda keser.
- **Çakışma uyarısı:** aynı anda çalışan GoodbyeDPI ya da zapret'i fark edip bildirir.
- **Otomatik güncelleme:** yeni sürümler bu depodaki [Releases](https://github.com/unsalable/dpi-ui/releases)
  sayfasından gelir; paket yalnızca imzası doğrulanırsa kurulur.
- **Eski sürümden geçiş:** GoodbyeDPI UI 2.x ayarları otomatik aktarılır.
- **Türkçe ve İngilizce, koyu ve açık tema:** varsayılan olarak sistemin dilini ve temasını
  kullanır; Ayarlar → Görünüm'den değiştirilebilir. *Available in English: Settings → Appearance →
  Language.*

## Kurulum

### Windows

[Releases](https://github.com/unsalable/dpi-ui/releases) sayfasından en son
`DPI-UI-Setup.exe` dosyasını indirip çalıştırın. Kurulum yönetici izni ister (WinDivert
sürücüsü ve motor hizmeti için); sonrasında uygulama normal kullanıcı olarak çalışır.

### macOS

Terminal'de tek komut (Apple Silicon ve Intel, macOS 11+):

```bash
curl -fsSL https://raw.githubusercontent.com/unsalable/dpi-ui/main/installer/mac/install.sh | bash
```

En yeni Mac paketini indirir, SHA-256'sını yayındaki manifestle karşılaştırır, Uygulamalar'a kurar
ve açar. Tarayıcıyla indirilmediği için macOS'un "doğrulanamadı" uyarısı çıkmaz (ücretli Apple
geliştirici imzası olmadan uyarıyı kaldırmanın yolu bu).

Alternatif: [Releases](https://github.com/unsalable/dpi-ui/releases) sayfasındaki `DPI-UI-Mac.dmg`;
o zaman ilk açılışta Sistem Ayarları → Gizlilik ve Güvenlik → **Yine de Aç** bir kez gerekir.
Ayrıntılı kurulum notu: [installer/mac/RELEASE_NOTES.md](installer/mac/RELEASE_NOTES.md).

### Android

[Releases](https://github.com/unsalable/dpi-ui/releases) sayfasından `DPI-UI-Android.apk` dosyasını
telefona indirip açın (Android 8 ve üstü, 64-bit). İlk kurulumda Android "bilinmeyen uygulamalar"
iznini bir kez sorar. Arayüz bilgisayardakiyle aynıdır; ilk bağlanışta Android VPN iznini sorar.

Bağlıyken bildirimde yöntem ve DNS görünür, "Kapat" oradadır; bildirim panelindeki
**DPI UI** hızlı ayarı tek dokunuşla bağlar/keser. "Telefon açılınca başlat" açıksa telefon
açılınca kendiliğinden bağlanır.

#### Koruma kendiliğinden kapanıyorsa

Bazı telefonlar pil için arkadaki uygulamaları zorla kapatır; o zaman DPI ve reklam engelleyici de
durur. Bir kez şu ayarı yapın (menü adları sürüme göre biraz değişebilir):

| Telefon | Yapılacak |
| --- | --- |
| **Xiaomi, Redmi, POCO** | Ayarlar → Uygulamalar → Uygulamaları yönet → DPI UI: **Otomatik başlatma**'yı açın, **Pil tasarrufu**'nu **Kısıtlama yok** yapın. Son uygulamalar ekranında uygulamanın kartına basılı tutup **kilit** simgesine dokunun. |
| **Samsung** | Ayarlar → Pil (ve cihaz bakımı) → **Arka plan kullanım sınırları**: DPI UI'yi hiç uyku moduna alınmayan uygulamalara ekleyin. |
| **Oppo, Realme, OnePlus, Vivo, Huawei, Honor** | Uygulamanın pil ayarında **arka planda çalışmaya** ve **otomatik başlatmaya** izin verin. |

Diğer modeller için: [dontkillmyapp.com](https://dontkillmyapp.com).

## Nasıl çalışır

Trafik hiçbir sunucuya gönderilmez: uygulama yalnızca engelli siteye giden ilk mesajın biçimini
değiştirir, böylece aradaki DPI cihazı site adını okuyamaz.

| | Windows | macOS | Android |
| --- | --- | --- | --- |
| **Motor** | Paket düzeyinde ([WinDivert](https://github.com/basil00/WinDivert) sürücüsü) | Yerel proxy | Yerel proxy |
| **Trafik motora nasıl gelir** | Sürücü paketleri yakalar | Sistem proxy ayarı (PAC), yalnızca listedeki siteler | Android'in VPN arayüzü |
| **Teknikler** | Sahte paket (TTL, MD5, sağlama), istek bölme, ters sıra, QUIC engeli | TLS kaydı bölme, ad bölme, ters sıra | TLS kaydı bölme, ad bölme, ters sıra |
| **Yetki** | Kurulumda yönetici izni | Yönetici şifresi gerekmez | VPN izni |
| **Arka planda** | Windows hizmeti | Menü çubuğu | Ön plan hizmeti ve bildirim |

<details>
<summary><b>macOS motoru</b></summary>

Mac'te paket sürücüsü (WinDivert) olmadığı için motor farklıdır: uygulama yerel bir proxy açar,
sistem proxy ayarını (PAC) yalnızca listedeki siteler için ona yönlendirir ve siteye giden ilk
mesajı böler (TLS kaydı bölme, ters sıra). Yönetici şifresi gerekmez; bağlantı kesilince ayar eski
hâline döner. Hangi yöntemin çalıştığı Ayarlar → Bağlantı yöntemi → **En iyi yöntemi bul** ile o
hatta denenir. Paket ve testler GitHub'ın Mac makinelerinde üretilir (`.github/workflows/mac.yml`).

Roblox gibi sistem proxy ayarına bakmayan uygulamalar için proxy adresi oturumun ortam
değişkenlerine de (`HTTPS_PROXY`) yazılır.

</details>

<details>
<summary><b>Android motoru</b></summary>

Telefonda paket sürücüsü olmadığı için motor Mac'tekiyle aynıdır: uygulama bir VPN arayüzü açar,
telefonun trafiği bu arayüzden uygulamanın içindeki yerel proxy'ye gelir; proxy yalnızca listedeki
sitelere giden ilk mesajı böler (TLS kaydı bölme), gerisini olduğu gibi geçirir. Trafik hiçbir
sunucuya gönderilmez; "VPN" yalnızca Android'in trafiği uygulamaya vermesinin yoludur. UDP (oyunlar,
sesli görüşme) dokunulmadan geçer.

</details>

<details>
<summary><b>Android reklam engelleyicisi</b></summary>

Uygulamaların trafiği şifreli olduğu için karar bağlanılan alan adına göre verilir: ad listedeyse
bağlantı telefondan hiç çıkmaz. DPI ile iki ayrı anahtardır; ikisi de aynı VPN arayüzünü kullanır,
biri kapanınca diğeri kesilmeden sürer. Kural motoru (`crates/adblock`) bu uygulama için yazılmıştır;
küçük bir temel liste gömülüdür, tam listeleri (200 binden fazla kural; telefon üreticilerinin kendi
reklamları dahil) telefon ilk açılışta kaynaklarından indirir ve üç günde bir yeniler.

| Seviye | Ne yapar |
| --- | --- |
| **Az** | Reklamları engeller. |
| **Orta** | İzleyicileri ve dolandırıcı/zararlı siteleri de engeller; zararlı bir site engellenince bildirimle haber verir. |
| **Maksimum** | Daha sıkı listeler kullanır, çerez onay pencerelerini gösteren hizmetleri engeller (onay verilmemiş olur). Şifresiz (`http://`) açılan siteyi varsa güvenli sürümüne geçirir, yoksa ya da sertifikası geçersizse uyarı sayfası gösterir. Bazı sitelerde bir özellik bozulabilir. |
Engellenen adresler telefondan çıkmaz ve diske yazılmaz.

Sınırları: şifreli sayfanın içine bakılamaz. YouTube ve Instagram gibi reklamı içerikle aynı sunucudan
veren uygulamalarda reklam ayırt edilemez; sitenin kendi hazırladığı çerez penceresi kapatılamaz; sayfada reklamın yeri boş kalabilir; izleyince ödül veren reklamlar açılmaz. Bir
uygulama bozulursa engellenen adresine **Reklam engelleyici → Son engellenenler**'den izin verilir.

</details>

## Güncellemeler nasıl çalışır

Motor hizmeti Windows açılınca, oturum açılınca, uygulama açılınca ve altı saatte bir bu deponun
sürümlerine bakar (ağ henüz hazır değilse 2, 5, 15, 30 dakika sonra yeniden dener). Yeni sürüm varsa
kurulum paketini indirir ve şu zinciri doğrular:

1. `update.json` (sürüm, boyut, SHA-256) uygulamaya gömülü ML-DSA-87 (FIPS 204) açık anahtarıyla imzalı olmalı,
2. manifestteki sürüm yayın etiketiyle aynı ve yüklü sürümden yeni olmalı,
3. indirilen paketin boyutu ve SHA-256'sı manifestle birebir eşleşmeli.

Paket yalnızca SYSTEM'in yazabildiği bir klasörde durur ve kurulumu motor hizmeti sessizce yapar:
Windows onay (UAC) sormaz, ekranda kurulum penceresi açılmaz. Açık pencere ve tepsi simgesi kurulumdan
önce kapanır; kurulum bitince yeni hizmet onları kullanıcının oturumunda, kullanıcının kendi
yetkisiyle yeniden açar. Kurulum tutmazsa eski hizmet geri gelir ve o sürüm otomatik olarak yeniden
denenmez. Ayarlardan "Güncellemeleri otomatik yükle" kapatılırsa kurulum Hakkında sayfasından elle
başlatılır (yine onay sorulmaz). 3.0.3 ve öncesinden yükseltirken Windows son bir kez onay ister.
3.1.9 ve önceki sürümler Ed25519 doğrulaması kullandığından, ML-DSA-87 imza geçişinde bir kez elle
güncelleme gerekir.

**macOS:** güncellemeler aynı imza zinciriyle gelir. Yayına `DPI-UI-Mac.zip` ve imzalı
`update-mac.json` eklenir; uygulama paketi yalnızca imza ve SHA-256 tutarsa indirir, kendi
kapanınca yeni `DPI UI.app`'i eskisinin yerine koyar ve yeniden açılır (yönetici şifresi gerekmez).

**Android:** uygulama imzalı `update-android.json`'u ve APK'nin SHA-256'sını doğrular, kurulumu
Android'in paket yükleyicisi yapar (Android 12+'da ilk güncellemeden sonra onay sormadan).

## Derleme

Gereksinimler: Rust (MSVC), Visual Studio C++ araçları, Inno Setup 6.

```powershell
cargo test --workspace
powershell -ExecutionPolicy Bypass -File publish.ps1   # -> build\DPI-UI-Setup.exe
```

Android paketi (Android SDK, NDK, JDK 17 ve `cargo install cargo-ndk` gerekir):

```powershell
powershell -ExecutionPolicy Bypass -File build-android.ps1          # -> build\DPI-UI-Android.apk
powershell -ExecutionPolicy Bypass -File build-android.ps1 -Debug   # emülatör için hızlı deneme paketi
```

Mac paketi (Mac'te; Apple Silicon ve Intel hedefleriyle):

```bash
bash installer/mac/package.sh   # -> build/DPI-UI-Mac.dmg ve build/DPI-UI-Mac.zip
```

### Depo yapısı

| Klasör | İçerik |
| --- | --- |
| `apps/ui` | Masaüstü arayüzü (Slint): pencere, tepsi, Mac menü çubuğu |
| `apps/service` | Windows motor hizmeti: denetleyici, şifreli DNS, güncelleyici |
| `apps/mobile`, `apps/android` | Android: Rust kütüphanesi (masaüstü arayüz kodunu ortak kullanır, kök ekran `apps/ui/ui/mobile.slint`) ve Java kabuğu (VPN hizmeti, bildirim, açılış alıcısı, hızlı ayar) |
| `crates/engine` | Windows DPI motoru: paket işleme, hazır yöntemler, site listesi |
| `crates/proxy` | Mac ve Android motoru: yerel proxy, PAC, istek bölme |
| `crates/adblock` | Reklam engelleyicinin kural motoru ve gömülü temel liste |
| `crates/macservice` | Mac ve Android'de motoru yöneten uygulama içi hizmet |
| `crates/dnsclient` | DoH/DoT istemcisi ve önbellek |
| `crates/shared` | Ayarlar, süreçler arası iletişim, çeviri, güncelleme doğrulaması |
| `crates/windivert` | WinDivert bağlayıcısı |
| `installer` | Inno Setup betiği ve Mac paketleme |
| `perf` | Ölçüm ve uçtan uca deneme betikleri |
| `tools/release` | Yayın manifestini imzalayan araç |

### Testler

Telefon arayüzünün testleri de bilgisayarda çalışır: `cargo test -p dpi-ui-mobile`.

Arayüz testleri pencere açmadan bellekte çizer; `GDPI3_SHOTS=<klasör>` verilirse her sayfanın ve
bağlanma animasyonunun ekran görüntülerini PNG olarak yazar.

<details>
<summary>Pencere ve tepsi kapanma senaryoları</summary>

```powershell
powershell -ExecutionPolicy Bypass -File perf\quit-test.ps1 -Exe target\release\DPI-UI.exe
powershell -ExecutionPolicy Bypass -File perf\tray-menu-test.ps1 -Exe target\release\DPI-UI.exe
powershell -ExecutionPolicy Bypass -File perf\repaint-test.ps1 -Exe target\release\DPI-UI.exe
powershell -ExecutionPolicy Bypass -File perf\minimize-test.ps1 -Exe target\release\DPI-UI.exe
powershell -ExecutionPolicy Bypass -File perf\tray-cursor-test.ps1 -Exe target\release\DPI-UI.exe
powershell -ExecutionPolicy Bypass -File perf\update-close-test.ps1 -Exe target\release\DPI-UI.exe -Window
```

</details>

Güncelleme denetimi (yönetici gerekmez; indirir ve doğrular, kurmaz):

```powershell
target\release\DPI-UI-Service.exe --check-update --as-version 3.0.0-rc.1
```

Canlı motor testi (yönetici terminali, uygulamada bağlantı kesikken):

```powershell
& "C:\Program Files\DPI UI\DPI-UI-Service.exe" --probe
& "C:\Program Files\DPI UI\DPI-UI-Service.exe" --dns-bench
```

## Sürüm yayınlama

ML-DSA-87 imza anahtarı depoda değildir; yalnızca yayın yapan bilgisayarda
(`%USERPROFILE%\.dpi-ui\release-signing.pk8`) durur. Android paketinin imza anahtarı da orada
(`android-release.jks` ve şifresi `android-release.pass`); kaybolursa yüklü Android uygulamaları yeni
sürümü kabul etmez.

```powershell
powershell -ExecutionPolicy Bypass -File release.ps1 -Version 3.0.1 -Bump -Notes "Değişiklikler"
```

Sürüm notları `docs/surum-notlari/<sürüm>.md` dosyasından alınır (varsa `-Notes` gerekmez).

`release.ps1` Windows yayınından sonra APK'yi derleyip yayına ekler (`release-android.ps1`,
`-NoAndroid` ile atlanır), ardından GitHub'ın ürettiği Mac paketini bekleyip yerel anahtarla imzalar
(`release-mac.ps1`).

## English

DPI UI is a lightweight DPI circumvention app made for internet providers in Turkey, written from
scratch in Rust with its own engine. It runs on Windows (10 1809+, 64-bit), macOS (11+) and
Android (8+, 64-bit) with the same interface.

- **Windows:** a packet-level engine on the WinDivert driver, running as a Windows service.
- **macOS and Android:** a local proxy that splits the first message to a blocked site; traffic
  reaches it through the system proxy setting (macOS) or Android's VPN interface.
- Applied only to blocked sites, with encrypted DNS (DoH/DoT) and presets per provider.
  Mullvad public DNS was removed after it shut down in November 2026. The DNS speed test
  can be stopped, and Detailed speed test measures YouTube, Google, Netflix, Prime Video,
  TikTok, Instagram, Steam, Kick, Spotify and X with the current DNS.
- Android: a built-in ad blocker with its own switch; it works with the bypass on or off.
- No traffic is sent to any server. Updates install only after an ML-DSA-87 (FIPS 204) signature check.

Download from [Releases](https://github.com/unsalable/dpi-ui/releases/latest). To switch the
interface to English: Settings → Appearance → Language.

## Lisans

[MIT](LICENSE). Üçüncü taraf bileşenler ve lisansları: [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
Paket yakalama: [WinDivert](https://github.com/basil00/WinDivert) (LGPL-3.0). DPI atlatma
teknikleri [GoodbyeDPI](https://github.com/ValdikSS/GoodbyeDPI) ve
[zapret](https://github.com/bol-van/zapret) projelerinin yayımladığı yöntemlere dayanır.
