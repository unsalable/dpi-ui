//! Ayar ve ogrenilen alan adlarinin diske kaydi. Yazma atomiktir (gecici dosya +
//! yeniden adlandirma): elektrik kesilse bile yarim dosya kalmaz. Bozuk dosya
//! `.bad` uzantisiyla saklanip varsayilanlara donulur.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use shared::config::AppConfig;
use shared::ipc::LearnedHost;
use windows_sys::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
use windows_sys::Win32::Security::{
    DACL_SECURITY_INFORMATION, GetFileSecurityW, GetSecurityDescriptorOwner, IsWellKnownSid, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, PSID, SECURITY_ATTRIBUTES, SetFileSecurityW, WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;

use crate::{info, warn};

const MAX_LEARNED: usize = 4000;

/// SYSTEM ve Yoneticiler: tam; Kullanicilar: okuma.
const DATA_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FR;;;BU)";
/// Guncelleme klasoru ve paketi: Kullanicilar okur ve CALISTIRIR ama yazamaz. Paketi
/// kullanicinin oturumundaki arayuz baslatir; okuma izni tek basina yetmez (Windows
/// "erisim engellendi" der). 0x1200a9 = okuma + calistirma.
const UPDATE_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)";
const UPDATE_FILE_SDDL: &str = "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;0x1200a9;;;BU)";

/// Veri klasoru guvenli mi (sahibi SYSTEM/Yoneticiler, baglanti degil)? Degilse servis oraya
/// hicbir sey yazmaz ve guncelleme kurmaz; motor yine calisir.
static DATA_DIR_SAFE: AtomicBool = AtomicBool::new(true);

pub fn data_dir_safe() -> bool {
    DATA_DIR_SAFE.load(Ordering::SeqCst)
}

fn unsafe_dir_error() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::PermissionDenied, "veri klasörü güvenli değil")
}

/// Veri klasorunu yalnizca SYSTEM ve Yoneticilerin yazabilecegi izinlerle hazirlar.
///
/// `C:\ProgramData` altinda her kullanici klasor acabilir. Standart bir kullanici klasoru
/// kurulumdan once kendisi olusturursa sahibi o olur: izinleri istedigi an degistirip SYSTEM'in
/// calistiracagi guncelleme paketini degistirebilir ya da klasorun yerine baglanti (junction)
/// koyup SYSTEM'e baska yere yazdirabilirdi. Bu yuzden var olan klasorun sahibine bakilir;
/// guvenilmeyen klasor ve icindekiler silinmez, yeniden adlandirilip kenara alinir.
/// Doner: gunluge yazilacak uyarilar (gunluk dosyasi bu klasorde, henuz acilmadi).
pub fn ensure_data_dir() -> Vec<String> {
    let dir = shared::paths::service_data_dir();
    // Gelistirme/test klasoru kullanicinindir. Hizmet ve kurulum bu degiskeni acilista siler.
    if std::env::var_os("GDPI3_DATA_DIR").is_some() {
        let _ = std::fs::create_dir_all(&dir);
        return Vec::new();
    }
    match secure_data_dir(&dir, DATA_SDDL, &owned_by_admins) {
        Ok(notes) => {
            DATA_DIR_SAFE.store(true, Ordering::SeqCst);
            notes
        }
        Err(e) => {
            DATA_DIR_SAFE.store(false, Ordering::SeqCst);
            vec![format!("veri klasörü güvenli hâle getirilemedi ({e}); ayarlar kaydedilmeyecek, güncelleme kurulmayacak.")]
        }
    }
}

/// Guncelleme klasorunu olusturur ya da izinlerini duzeltir (eski surumler klasoru
/// calistirma izni olmadan olusturuyordu).
pub fn ensure_update_dir(dir: &Path) -> std::io::Result<()> {
    if std::env::var_os("GDPI3_DATA_DIR").is_some() {
        return std::fs::create_dir_all(dir);
    }
    if !data_dir_safe() {
        return Err(unsafe_dir_error());
    }
    if let Some(moved) = secure_dir(dir, UPDATE_SDDL, &owned_by_admins)? {
        warn!("Güvenlik: güvenilmeyen güncelleme klasörü kenara alındı: {}", moved.display());
    }
    Ok(())
}

/// Kok klasoru ve icindekileri guvenli hale getirir. Doner: yapilanlar (gunluk icin).
fn secure_data_dir(root: &Path, sddl: &str, trusted: &dyn Fn(&Path) -> bool) -> std::io::Result<Vec<String>> {
    let mut notes = Vec::new();
    // Ayarlar kaybolmasin: iceriklerini yalnizca veri olarak okuruz, bicimi tutmayan atilir.
    let salvage = |dir: &Path| (read_plain(&dir.join("config.json")), read_plain(&dir.join("learned.json")));
    let mut saved = (None, None);
    if let Some(moved) = secure_dir(root, sddl, trusted)? {
        notes.push(format!("güvenilmeyen veri klasörü kenara alındı: {}", moved.display()));
        if !is_reparse_point(&moved) {
            saved = salvage(&moved);
        }
    }
    // Klasor eskiden gevsek izinlerle durmus olabilir: baskasinin biraktigi ogeler de ayiklanir.
    for entry in std::fs::read_dir(root)?.flatten() {
        let path = entry.path();
        if entry.file_name().to_string_lossy().contains(ASIDE) {
            continue; // onceki acilista kenara alinmis; kullanan yok
        }
        if is_reparse_point(&path) || !trusted(&path) {
            let plain = read_plain(&path);
            let moved = move_aside(&path)?;
            notes.push(format!("güvenilmeyen öge kenara alındı: {}", moved.display()));
            match entry.file_name().to_str() {
                Some("config.json") => saved.0 = plain,
                Some("learned.json") => saved.1 = plain,
                _ => {}
            }
        }
    }
    if let Some(cfg) = saved.0.and_then(|t| serde_json::from_str::<AppConfig>(&t).ok()) {
        write_file(&root.join("config.json"), &serde_json::to_vec_pretty(&cfg.sanitized())?)?;
    }
    if let Some(list) = saved.1.and_then(|t| serde_json::from_str::<Vec<LearnedHost>>(&t).ok()) {
        write_file(&root.join("learned.json"), &serde_json::to_vec_pretty(&list)?)?;
    }
    Ok(notes)
}

/// `dir` guvenilir bir sahibin gercek klasoru olsun ve izinleri `sddl` olsun. Guvenilmeyen ya da
/// klasor olmayan bir sey varsa kenara alinir (yeni yolu doner) ve klasor yeniden olusturulur.
fn secure_dir(dir: &Path, sddl: &str, trusted: &dyn Fn(&Path) -> bool) -> std::io::Result<Option<PathBuf>> {
    let mut moved = None;
    // Bir baskasi arada yeniden olusturabilir; birkac kez denenir.
    for _ in 0..4 {
        match std::fs::symlink_metadata(dir) {
            Ok(m) if m.is_dir() && !is_reparse_point(dir) && trusted(dir) => {
                return if apply_sddl(dir, sddl) { Ok(moved) } else { Err(std::io::Error::last_os_error()) };
            }
            Ok(_) => moved = Some(move_aside(dir)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        if create_dir_with(dir, sddl)? {
            return Ok(moved);
        }
    }
    Err(unsafe_dir_error())
}

/// Kenara alinan ogelerin adina eklenen ek.
const ASIDE: &str = ".guvenilmez-";

/// Ogeyi ayni yerde yeni bir adla saklar (baglantiysa yalnizca baglantinin kendisi tasinir).
fn move_aside(path: &Path) -> std::io::Result<PathBuf> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
    let to = path.with_file_name(format!("{name}{ASIDE}{stamp}"));
    std::fs::rename(path, &to)?;
    Ok(to)
}

fn is_reparse_point(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
}

/// Kucuk, siradan bir dosyanin metni; baglanti ya da buyuk dosya okunmaz.
fn read_plain(path: &Path) -> Option<String> {
    let m = std::fs::symlink_metadata(path).ok()?;
    (m.is_file() && !is_reparse_point(path) && m.len() <= 4 << 20).then(|| std::fs::read_to_string(path).ok())?
}

/// Sahibi SYSTEM ya da Yoneticiler mi? Sahip, izin listesinde yazmasa da izinleri degistirebilir.
pub fn owned_by_admins(path: &Path) -> bool {
    let p: Vec<u16> = path.as_os_str().encode_wide_null();
    unsafe {
        let mut need = 0u32;
        GetFileSecurityW(p.as_ptr(), OWNER_SECURITY_INFORMATION, std::ptr::null_mut(), 0, &mut need);
        if need == 0 {
            return false;
        }
        // u64: guvenlik tanimlayicisi hizali bellek ister.
        let mut buf = vec![0u64; (need as usize).div_ceil(8)];
        let sd = buf.as_mut_ptr().cast();
        if GetFileSecurityW(p.as_ptr(), OWNER_SECURITY_INFORMATION, sd, need, &mut need) == 0 {
            return false;
        }
        let mut owner: PSID = std::ptr::null_mut();
        let mut defaulted = 0;
        if GetSecurityDescriptorOwner(sd, &mut owner, &mut defaulted) == 0 || owner.is_null() {
            return false;
        }
        IsWellKnownSid(owner, WinLocalSystemSid) != 0 || IsWellKnownSid(owner, WinBuiltinAdministratorsSid) != 0
    }
}

/// Indirilen paketin izinleri: kullanicilar calistirabilir, degistiremez.
pub fn secure_update_file(path: &Path) -> bool {
    apply_sddl(path, UPDATE_FILE_SDDL)
}

/// Klasoru verilen izinlerle olusturur. `false`: klasor zaten var (baskasi olusturmus olabilir).
fn create_dir_with(dir: &Path, sddl: &str) -> std::io::Result<bool> {
    let sddl: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
    let path: Vec<u16> = dir.as_os_str().encode_wide_null();
    unsafe {
        let mut sd = std::ptr::null_mut();
        let ok = ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut sd, std::ptr::null_mut());
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let sa = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd, bInheritHandle: 0 };
        let created = CreateDirectoryW(path.as_ptr(), &sa) != 0;
        let error = std::io::Error::last_os_error();
        windows_sys::Win32::Foundation::LocalFree(sd as _);
        match error.kind() {
            _ if created => Ok(true),
            std::io::ErrorKind::AlreadyExists => Ok(false),
            _ => Err(error),
        }
    }
}

/// Var olan dosya/klasorun DACL'ini korumali (ust klasorden miras almayan) olarak degistirir.
pub fn apply_sddl(path: &Path, sddl: &str) -> bool {
    let sddl: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
    let p: Vec<u16> = path.as_os_str().encode_wide_null();
    unsafe {
        let mut sd = std::ptr::null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut sd, std::ptr::null_mut()) == 0 {
            return false;
        }
        let ok = SetFileSecurityW(p.as_ptr(), DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION, sd) != 0;
        windows_sys::Win32::Foundation::LocalFree(sd as _);
        ok
    }
}

trait EncodeWideNull {
    fn encode_wide_null(&self) -> Vec<u16>;
}

impl EncodeWideNull for std::ffi::OsStr {
    fn encode_wide_null(&self) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        self.encode_wide().chain(Some(0)).collect()
    }
}

pub fn load_config() -> AppConfig {
    let path = shared::paths::config_file();
    match std::fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str::<AppConfig>(&text) {
            Ok(c) => c.sanitized(),
            Err(e) => {
                warn!("Ayar dosyası bozuk ({e}); varsayılanlar kullanılıyor, eski dosya .bad olarak saklandı.");
                if data_dir_safe() {
                    let _ = std::fs::rename(&path, path.with_extension("json.bad"));
                }
                AppConfig::default()
            }
        },
        Err(_) => {
            info!("Ayar dosyası yok; varsayılanlar kullanılıyor.");
            AppConfig::default()
        }
    }
}

pub fn save_config(cfg: &AppConfig) -> std::io::Result<()> {
    write_atomic(&shared::paths::config_file(), &serde_json::to_vec_pretty(cfg).map_err(std::io::Error::other)?)
}

pub fn load_learned() -> Vec<LearnedHost> {
    std::fs::read_to_string(shared::paths::learned_file())
        .ok()
        .and_then(|t| serde_json::from_str::<Vec<LearnedHost>>(&t).ok())
        .map(|mut v| {
            v.retain(|h| engine::scope::normalize(&h.host).is_some());
            v.truncate(MAX_LEARNED);
            v
        })
        .unwrap_or_default()
}

pub fn save_learned(list: &[LearnedHost]) -> std::io::Result<()> {
    let list = &list[..list.len().min(MAX_LEARNED)];
    write_atomic(&shared::paths::learned_file(), &serde_json::to_vec_pretty(list).map_err(std::io::Error::other)?)
}

fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if !data_dir_safe() {
        return Err(unsafe_dir_error());
    }
    write_file(path, data)
}

fn write_file(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn elevated() -> bool {
        use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
        unsafe {
            let mut token = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return true;
            }
            let mut e = TOKEN_ELEVATION { TokenIsElevated: 0 };
            let mut len = 0u32;
            let ok = GetTokenInformation(token, TokenElevation, &mut e as *mut _ as *mut _, size_of::<TOKEN_ELEVATION>() as u32, &mut len);
            windows_sys::Win32::Foundation::CloseHandle(token);
            ok == 0 || e.TokenIsElevated != 0
        }
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("gdpi3-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Test yonetici olmadan da calisir: gercek izinler (yalnizca SYSTEM/Yoneticiler) testin
    /// kendisini de disarida birakirdi. Gercek izinleri `data_folder_is_closed_to_users` dener.
    const TEST_SDDL: &str = "D:P(A;OICI;FA;;;WD)";

    #[test]
    fn data_folder_is_closed_to_users() {
        let base = temp("closed");
        let root = base.join("GoodbyeDPI3");
        assert!(create_dir_with(&root, DATA_SDDL).unwrap());
        assert!(!create_dir_with(&root, DATA_SDDL).unwrap(), "var olan klasor yeni sayilmaz");
        assert_eq!(std::fs::write(root.join("x"), "x").is_ok(), elevated(), "standart kullanici yazamaz");
        clean(&base);
    }

    /// Testte olusturulanlari silinebilir yapar.
    fn clean(dir: &Path) {
        fn open(p: &Path) {
            if is_reparse_point(p) {
                return;
            }
            apply_sddl(p, "D:(A;OICI;FA;;;WD)");
            for e in std::fs::read_dir(p).into_iter().flatten().flatten() {
                open(&e.path());
            }
        }
        open(dir);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn junction(link: &Path, target: &Path) {
        let ok = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(link).arg(target).output().unwrap();
        assert!(ok.status.success(), "{ok:?}");
    }

    #[test]
    fn owner_check_tells_system_folders_from_user_folders() {
        assert!(owned_by_admins(Path::new(r"C:\ProgramData")));
        assert!(!owned_by_admins(Path::new(r"C:\boyle-bir-yol-yok")));
        let dir = temp("owner");
        // Yonetici olarak calisan surecin (CI) olusturdugu klasorun sahibi zaten Yoneticiler.
        if !elevated() {
            assert!(!owned_by_admins(&dir), "kullanicinin klasorune guvenilmez");
        }
        clean(&dir);
    }

    /// Kurulumdan once bir kullanicinin olusturdugu klasor (icinde baska yere giden baglantiyla):
    /// kenara alinir, yenisi olusturulur, ayarlar korunur, baglantinin hedefine dokunulmaz.
    #[test]
    fn folder_planted_before_install_is_replaced() {
        let base = temp("planted");
        let (root, outside) = (base.join("GoodbyeDPI3"), base.join("hedef"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("onemli.txt"), "dokunma").unwrap();
        junction(&root.join("update"), &outside);
        std::fs::write(root.join("config.json"), r#"{"method":"fixedttl","autoConnect":false}"#).unwrap();
        std::fs::write(root.join("learned.json"), "bozuk").unwrap();

        // Once var olan her sey guvenilmez; kenara alindiktan sonra olusturulanlar guvenilir.
        let planted = std::cell::Cell::new(true);
        let notes = secure_data_dir(&root, TEST_SDDL, &|_| !planted.replace(false)).unwrap();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(!root.join("update").exists(), "yeni klasorde baglanti olmamali");
        let cfg: AppConfig = serde_json::from_str(&std::fs::read_to_string(root.join("config.json")).unwrap()).unwrap();
        assert_eq!((cfg.method.as_str(), cfg.auto_connect), ("fixedttl", false), "ayarlar korunur");
        assert!(!root.join("learned.json").exists(), "bozuk dosya tasinmaz");
        assert_eq!(std::fs::read_to_string(outside.join("onemli.txt")).unwrap(), "dokunma");
        clean(&base);
    }

    /// Klasor bizim ama icine baskasi baglanti birakmis: yalnizca o oge ayiklanir.
    #[test]
    fn planted_links_inside_our_folder_are_moved_aside() {
        let base = temp("links");
        let (root, outside) = (base.join("GoodbyeDPI3"), base.join("hedef"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        junction(&root.join("logs"), &outside);
        std::fs::write(root.join("config.json"), r#"{"method":"fixedttl"}"#).unwrap();

        let notes = secure_data_dir(&root, TEST_SDDL, &|_| true).unwrap();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(!root.join("logs").exists());
        assert!(std::fs::read_to_string(root.join("config.json")).unwrap().contains("fixedttl"), "guvenilir dosyaya dokunulmaz");
        assert!(outside.exists());
        assert!(secure_data_dir(&root, TEST_SDDL, &|_| true).unwrap().is_empty(), "kenara alinan oge ikinci acilista yeniden tasinmaz");
        clean(&base);
    }

    /// Klasorun yerinde baglanti varsa hedefinin izinleri degismez, yerine gercek klasor gelir.
    #[test]
    fn a_link_in_place_of_the_folder_is_not_followed() {
        let base = temp("rootlink");
        let (root, outside) = (base.join("GoodbyeDPI3"), base.join("hedef"));
        std::fs::create_dir_all(&outside).unwrap();
        junction(&root, &outside);
        assert!(secure_dir(&root, UPDATE_SDDL, &|_| true).unwrap().is_some());
        assert!(root.is_dir() && !is_reparse_point(&root));
        std::fs::write(outside.join("yaz.txt"), "x").expect("hedef klasorun izinleri degismemeli");
        clean(&base);
    }

    /// Klasoru acik tutan surec tasimayi engellerse guvenli sayilmaz: hata doner.
    #[test]
    fn a_folder_that_cannot_be_moved_is_an_error() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        let base = temp("held");
        let root = base.join("GoodbyeDPI3");
        std::fs::create_dir_all(&root).unwrap();
        let held = std::fs::OpenOptions::new().read(true).share_mode(1).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(&root).unwrap();
        assert!(secure_dir(&root, UPDATE_SDDL, &|_| false).is_err());
        drop(held);
        assert!(secure_dir(&root, UPDATE_SDDL, &|_| false).unwrap().is_some(), "birakilinca kenara alinir");
        clean(&base);
    }

    /// Guncelleme paketi standart kullanici yetkisiyle calistirilabilmeli (3.0.0'a kadar
    /// klasor yalnizca okuma izni veriyordu ve Windows "erisim engellendi" diyordu).
    #[test]
    fn users_can_run_the_update_package() {
        let root = std::env::temp_dir().join(format!("gdpi3-acl-{}", std::process::id()));
        let dir = root.join("update");
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("probe.exe");
        std::fs::copy(r"C:\Windows\System32\whoami.exe", &exe).unwrap();

        assert!(apply_sddl(&dir, UPDATE_SDDL));
        assert!(secure_update_file(&exe));
        let run = || std::process::Command::new(&exe).output();
        assert!(run().is_ok_and(|o| o.status.success()), "yeni izinlerle paket calismali");

        // Eski izin (yalnizca okuma): standart kullanici calistiramaz. Yonetici olarak
        // calisan testte (CI) bu karsilastirma anlamsiz oldugu icin atlanir.
        assert!(apply_sddl(&exe, "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FR;;;BU)"));
        if !elevated() {
            let err = run().expect_err("eski izinle calismamali");
            assert_eq!(err.raw_os_error(), Some(5), "{err}");
        }

        // Temizlik: sahip olarak izni acip sil.
        let open = "D:(A;OICI;FA;;;WD)";
        apply_sddl(&exe, open);
        apply_sddl(&dir, open);
        let _ = std::fs::remove_dir_all(&root);
    }
}
