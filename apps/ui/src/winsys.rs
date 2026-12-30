//! Windows yardimcilari: tema, tek ornek, hizmeti baslatma, oturum acilisi,
//! kabuk komutlari ve kodla cizilen simgelerden HICON uretimi.

use std::ffi::c_void;
use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND};
use windows_sys::Win32::Graphics::Gdi::{CreateBitmap, CreateDIBSection, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, DeleteObject};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_DWORD, REG_SZ, RRF_RT_REG_DWORD, RegCloseKey, RegDeleteValueW,
    RegEnumKeyExW, RegGetValueW, RegOpenKeyExW, RegSetValueExW,
};
use windows_sys::Win32::System::Services::{CloseServiceHandle, OpenSCManagerW, OpenServiceW, SC_MANAGER_CONNECT, SERVICE_START, StartServiceW};
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Threading::{CreateEventW, CreateMutexW, OpenEventW, ResetEvent, SetEvent, EVENT_MODIFY_STATE};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, HICON, ICONINFO, SW_SHOWNORMAL};

use crate::iconart::{self, Mark};

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Windows uygulama temasi acik mi? (Okunamazsa koyu varsayilir.)
pub fn system_prefers_light() -> bool {
    let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let name = wide("AppsUseLightTheme");
    let mut value: u32 = 0;
    let mut size = 4u32;
    let rc = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), RRF_RT_REG_DWORD, std::ptr::null_mut(), &mut value as *mut _ as *mut c_void, &mut size)
    };
    rc == 0 && value == 1
}

/// Gorev cubugu ve sistem ogeleri acik temada mi? (Okunamazsa koyu varsayilir.)
pub fn system_uses_light_taskbar() -> bool {
    let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let name = wide("SystemUsesLightTheme");
    let mut value: u32 = 0;
    let mut size = 4u32;
    let rc = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), RRF_RT_REG_DWORD, std::ptr::null_mut(), &mut value as *mut _ as *mut c_void, &mut size)
    };
    rc == 0 && value == 1
}

/// Windows'ta "Animasyon efektleri" acik mi?
pub fn animations_enabled() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW};
    let mut on: i32 = 1;
    unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, &mut on as *mut _ as *mut c_void, 0) };
    on != 0
}

/// Ad alanina ek: testler (`GDPI3_TEST` ya da `GDPI3_INSTANCE`) kullanicinin acik
/// uygulamasiyla cakismasin diye ayri adlar kullanir.
pub fn instance_name(base: &str) -> String {
    let suffix = std::env::var("GDPI3_INSTANCE")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var_os("GDPI3_TEST").map(|_| ".test".to_owned()))
        .unwrap_or_default();
    format!("{base}{suffix}")
}

const QUIT_EVENT: &str = "Local\\GoodbyeDPI3.Quit";

/// Pencere ve tepsi sureclerinin ortak "cik" olayi (elle sifirlanan: tetiklenince bekleyen
/// tum surecler uyanir). Acilista sifirlanir; onceki bir cikistan kalmis olabilir.
pub fn quit_event() -> HANDLE {
    let n = wide(&instance_name(QUIT_EVENT));
    unsafe {
        let h = CreateEventW(std::ptr::null(), 1, 0, n.as_ptr());
        if !h.is_null() {
            ResetEvent(h);
        }
        h
    }
}

/// Acik pencereyi ve tepsiyi kapatir (tepsideki "Cik", `--quit`).
pub fn signal_quit() {
    let n = wide(&instance_name(QUIT_EVENT));
    unsafe {
        let h = OpenEventW(EVENT_MODIFY_STATE, 0, n.as_ptr());
        if !h.is_null() {
            SetEvent(h);
            CloseHandle(h);
        }
    }
}

/// Adli olay ile tek ornek: ilk ornekse olayi (bekleme icin) dondurur; degilse
/// mevcut ornegin olayini tetikleyip `None` doner.
pub fn single_instance(name: &str) -> Option<HANDLE> {
    let n = wide(name);
    unsafe {
        let h = CreateEventW(std::ptr::null(), 0, 0, n.as_ptr());
        if h.is_null() {
            return None;
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let other = OpenEventW(EVENT_MODIFY_STATE, 0, n.as_ptr());
            if !other.is_null() {
                SetEvent(other);
            }
            return None;
        }
        Some(h)
    }
}

/// Adli mutex ile tek ornek (tepsi). Sahip olunursa surec boyunca tutulur.
pub fn claim_mutex(name: &str) -> bool {
    let n = wide(name);
    unsafe {
        let h = CreateMutexW(std::ptr::null(), 1, n.as_ptr());
        !h.is_null() && GetLastError() != ERROR_ALREADY_EXISTS
    }
}

/// Motor hizmetini baslatir (kurulum, etkilesimli kullanicilara baslatma izni verir).
pub fn start_service() -> Result<(), String> {
    start_service_with(&[])
}

/// Hizmet yalnizca ayar degisikligini kaydetmek icin baslatilir: "acilista otomatik baglan"
/// bu kez uygulanmaz (hizmet `--no-auto-connect` baslatma argumanini gorur).
pub fn start_service_without_connecting() -> Result<(), String> {
    start_service_with(&[shared::ipc::NO_AUTO_CONNECT_ARG])
}

fn start_service_with(args: &[&str]) -> Result<(), String> {
    let wide_args: Vec<Vec<u16>> = args.iter().map(|a| wide(a)).collect();
    let argv: Vec<*const u16> = wide_args.iter().map(|a| a.as_ptr()).collect();
    unsafe {
        let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return Err(shared::t!("Hizmet yöneticisine bağlanılamadı.", "Couldn't connect to the service manager."));
        }
        let svc = OpenServiceW(scm, wide(shared::SERVICE_NAME).as_ptr(), SERVICE_START);
        let result = if svc.is_null() {
            Err(shared::t!("Motor hizmeti kurulu değil. Uygulamayı yeniden kurmayı dene.", "The engine service isn't installed. Try reinstalling the app."))
        } else if StartServiceW(svc, argv.len() as u32, if argv.is_empty() { std::ptr::null() } else { argv.as_ptr() }) == 0
            && GetLastError() != 1056
        {
            // 1056 = zaten calisiyor.
            Err(shared::t!("Motor hizmeti başlatılamadı (hata {}).", "Couldn't start the engine service (error {}).", GetLastError()))
        } else {
            Ok(())
        };
        if !svc.is_null() {
            CloseServiceHandle(svc);
        }
        CloseServiceHandle(scm);
        result
    }
}

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "GoodbyeDPI3";

/// Oturum acilisinda tepsiyi baslat (HKCU\...\Run; yonetici gerekmez).
pub fn set_autorun(enabled: bool) -> bool {
    unsafe {
        let mut key: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, wide(RUN_KEY).as_ptr(), 0, KEY_SET_VALUE | KEY_READ, &mut key) != 0 {
            return false;
        }
        let ok = if enabled {
            let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
            let cmd = wide(&format!("\"{exe}\" --tray"));
            RegSetValueExW(key, wide(RUN_VALUE).as_ptr(), 0, REG_SZ, cmd.as_ptr().cast(), (cmd.len() * 2) as u32) == 0
        } else {
            let rc = RegDeleteValueW(key, wide(RUN_VALUE).as_ptr());
            rc == 0 || rc == 2
        };
        RegCloseKey(key);
        ok
    }
}

/// Oturum acilisi kaydi istendigi halde yoksa, artik olmayan bir exe'yi ya da bu exe'nin eski
/// adini gosteriyorsa yeniden yazar. Kaldirma kaydi siler ama tercih dosyasi kalir; yeniden
/// kurulumda ya da kurulum klasoru degisince uygulama oturum acilisinda baslamaz olurdu.
pub fn repair_autorun(tray_at_login: bool) {
    let registered = autorun_command().and_then(|c| run_command_exe(&c));
    if tray_at_login && autorun_is_stale(registered.as_deref(), std::env::current_exe().ok().as_deref()) {
        set_autorun(true);
    }
}

fn autorun_is_stale(registered: Option<&Path>, current: Option<&Path>) -> bool {
    let Some(registered) = registered else { return true };
    !registered.exists() || current.is_some_and(|c| c.parent() == registered.parent() && !is_legacy_exe(c) && is_legacy_exe(registered))
}

fn is_legacy_exe(exe: &Path) -> bool {
    exe.file_name().is_some_and(|n| n.eq_ignore_ascii_case(shared::LEGACY_UI_EXE))
}

/// Bu surec eski adla (`GoodbyeDPI3.exe`) acildiysa yanindaki yeni adli exe.
pub fn renamed_exe() -> Option<PathBuf> {
    let current = std::env::current_exe().ok()?;
    let renamed = current.with_file_name(shared::UI_EXE);
    (is_legacy_exe(&current) && renamed.exists()).then_some(renamed)
}

/// Saat yanindaki simgelerin ayari (Windows 11): exe yoluna gore tutulur, her simge bir alt anahtar.
const TRAY_ICONS_KEY: &str = r"Control Panel\NotifyIconSettings";

/// Kullanici simgeyi gorev cubugunda hep gorunur yaptiysa (exe'nin eski adiyla) yeni adla da oyle
/// kalir; yoksa ad degisince simge gizli simgelerin arasina duserdi. Yeni simgenin kaydini Windows
/// Gezgini biraz sonra olusturur, bu yuzden arka planda birkac kez bakilir.
pub fn keep_tray_icon_pinned() {
    if std::env::var_os("GDPI3_TEST").is_some() || std::env::var_os("GDPI3_INSTANCE").is_some() {
        return;
    }
    let _ = std::thread::Builder::new().name("tepsi-simgesi".into()).stack_size(128 * 1024).spawn(|| {
        for _ in 0..5 {
            std::thread::sleep(std::time::Duration::from_secs(1));
            let icons = tray_icon_settings();
            if !icons.iter().any(|i| i.promoted == Some(1) && is_legacy_exe(Path::new(&i.exe))) {
                return;
            }
            if let Some(key) = icon_to_pin(&icons) {
                set_hkcu_dword(&format!("{TRAY_ICONS_KEY}\\{key}"), "IsPromoted", 1);
                return;
            }
        }
    });
}

struct TrayIconSetting {
    key: String,
    exe: String,
    /// Kullanici hic dokunmadiysa yok; 1 = hep gorunur, 0 = gizli.
    promoted: Option<u32>,
}

/// Eski adi hep gorunur yapilmis, yeni adi icin henuz secim yapilmamis simgenin anahtari.
fn icon_to_pin(icons: &[TrayIconSetting]) -> Option<&str> {
    icons
        .iter()
        .find(|new| {
            let exe = Path::new(&new.exe);
            new.promoted.is_none()
                && exe.file_name().is_some_and(|n| n.eq_ignore_ascii_case(shared::UI_EXE))
                && icons.iter().any(|old| old.promoted == Some(1) && is_legacy_exe(Path::new(&old.exe)) && Path::new(&old.exe).parent() == exe.parent())
        })
        .map(|i| i.key.as_str())
}

fn tray_icon_settings() -> Vec<TrayIconSetting> {
    let mut out = Vec::new();
    unsafe {
        let mut key: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, wide(TRAY_ICONS_KEY).as_ptr(), 0, KEY_READ, &mut key) != 0 {
            return out; // Windows 10: bu ayar yok.
        }
        for i in 0.. {
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            if RegEnumKeyExW(key, i, name.as_mut_ptr(), &mut len, std::ptr::null(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) != 0 {
                break;
            }
            let name = String::from_utf16_lossy(&name[..len as usize]);
            let path = format!("{TRAY_ICONS_KEY}\\{name}");
            if let Some(exe) = hkcu_string(&path, "ExecutablePath") {
                out.push(TrayIconSetting { key: name, exe, promoted: hkcu_dword(&path, "IsPromoted") });
            }
        }
        RegCloseKey(key);
    }
    out
}

fn hkcu_dword(key: &str, name: &str) -> Option<u32> {
    let (mut value, mut size) = (0u32, 4u32);
    let rc = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, wide(key).as_ptr(), wide(name).as_ptr(), RRF_RT_REG_DWORD, std::ptr::null_mut(), &mut value as *mut _ as *mut c_void, &mut size)
    };
    (rc == 0).then_some(value)
}

fn set_hkcu_dword(key: &str, name: &str, value: u32) -> bool {
    unsafe {
        let mut h: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, wide(key).as_ptr(), 0, KEY_SET_VALUE, &mut h) != 0 {
            return false;
        }
        let ok = RegSetValueExW(h, wide(name).as_ptr(), 0, REG_DWORD, &value as *const u32 as *const u8, 4) == 0;
        RegCloseKey(h);
        ok
    }
}

fn autorun_command() -> Option<String> {
    hkcu_string(RUN_KEY, RUN_VALUE)
}

fn hkcu_string(key: &str, name: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::RRF_RT_REG_SZ;
    let mut buf = vec![0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            wide(key).as_ptr(),
            wide(name).as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if rc != 0 {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

/// `"C:\...\DPI-UI.exe" --tray` -> exe yolu.
fn run_command_exe(cmd: &str) -> Option<std::path::PathBuf> {
    let cmd = cmd.trim();
    let exe = match cmd.strip_prefix('"') {
        Some(rest) => &rest[..rest.find('"')?],
        None => cmd.split(' ').next()?,
    };
    (!exe.is_empty()).then(|| exe.into())
}

#[allow(dead_code)]
pub fn reg_dword_type() -> u32 {
    REG_DWORD
}

/// Dosya ya da adresi varsayilan uygulamayla acar.
pub fn shell_open(target: &str) {
    let t = wide(target);
    let verb = wide("open");
    unsafe { ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), t.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL) };
}

/// Kodla cizilen isaretten HICON (cagiran DestroyIcon ile birakir ya da surec boyunca tutar).
pub fn make_icon(size: u32, mark: Mark) -> HICON {
    let bgra = iconart::render_bgra(size, mark);
    unsafe {
        let mut bi: BITMAPINFO = std::mem::zeroed();
        bi.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size as i32,
            biHeight: -(size as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..std::mem::zeroed()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let color = CreateDIBSection(std::ptr::null_mut(), &bi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
        if color.is_null() || bits.is_null() {
            return std::ptr::null_mut();
        }
        std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits as *mut u8, bgra.len());
        let mask = CreateBitmap(size as i32, size as i32, 1, 1, std::ptr::null());
        let info = ICONINFO { fIcon: 1, xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
        let icon = CreateIconIndirect(&info);
        DeleteObject(color);
        DeleteObject(mask);
        icon
    }
}

/// Pencereye kodla cizilen simgeyi verir (gorev cubugu ve Alt+Tab).
pub fn set_window_icons(hwnd: HWND) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, ICON_BIG, ICON_SMALL, SM_CXICON, SM_CXSMICON, SendMessageW, WM_SETICON};
    unsafe {
        let small = make_icon(GetSystemMetrics(SM_CXSMICON).max(16) as u32, Mark::App);
        let big = make_icon(GetSystemMetrics(SM_CXICON).max(32) as u32, Mark::App);
        SendMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, small as isize);
        SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, big as isize);
    }
}

/// Sistem cercevesini temaya uydurur: koyu modda koyu golge ve ince koyu kenar cizgisi.
pub fn set_window_theme(hwnd: HWND, dark: bool) {
    use windows_sys::Win32::Graphics::Dwm::{DWMWA_BORDER_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
    let dark_mode: i32 = dark as i32;
    // COLORREF = 0x00BBGGRR: koyu #3A3A3C, acik #D1D1D6.
    let border: u32 = if dark { 0x003C_3A3A } else { 0x00D6_D1D1 };
    unsafe {
        DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE as u32, &dark_mode as *const _ as *const c_void, 4);
        DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR as u32, &border as *const _ as *const c_void, 4);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autorun_moves_to_the_new_exe_name() {
        let dir = std::env::temp_dir().join(format!("dpi-ui-autorun-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (old, new) = (dir.join(shared::LEGACY_UI_EXE), dir.join(shared::UI_EXE));
        for f in [&old, &new] {
            std::fs::write(f, b"").unwrap();
        }
        assert!(autorun_is_stale(None, Some(&new)));
        assert!(autorun_is_stale(Some(&old), Some(&new)), "eski ad yeni ada gecmeli");
        assert!(!autorun_is_stale(Some(&new), Some(&new)));
        // Baska klasordeki (gelistirme) exe kurulu uygulamanin kaydina dokunmaz.
        assert!(!autorun_is_stale(Some(&old), Some(Path::new(r"C:\baska\DPI-UI.exe"))));
        std::fs::remove_file(&old).unwrap();
        assert!(autorun_is_stale(Some(&old), Some(&new)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pinned_tray_icon_stays_pinned_after_rename() {
        let icon = |key: &str, exe: &str, promoted| TrayIconSetting { key: key.into(), exe: format!(r"{{GUID}}\DPI UI\{exe}"), promoted };
        let pin = |old, new| icon_to_pin(&[icon("1", "GoodbyeDPI3.exe", old), icon("2", "DPI-UI.exe", new)]).map(str::to_owned);
        assert_eq!(pin(Some(1), None).as_deref(), Some("2"));
        assert_eq!(pin(None, None), None);
        assert_eq!(pin(Some(0), None), None);
        // Kullanici yeni simge icin secim yaptiysa dokunulmaz.
        assert_eq!(pin(Some(1), Some(0)), None);
        assert_eq!(icon_to_pin(&[icon("1", "GoodbyeDPI3.exe", Some(1))]), None);
    }

    #[test]
    fn reads_exe_from_run_command() {
        let cmd = format!("\"{}\" --tray", r"C:\Program Files\DPI UI\DPI-UI.exe");
        assert_eq!(run_command_exe(&cmd), Some(PathBuf::from(r"C:\Program Files\DPI UI\DPI-UI.exe")));
        assert_eq!(run_command_exe(r"C:\x\a.exe --tray"), Some(PathBuf::from(r"C:\x\a.exe")));
        assert_eq!(run_command_exe("\"yarim"), None);
        assert_eq!(run_command_exe(""), None);
    }
}
