//! Surum imzalama araci. Uygulamayla dagitilmaz; yalnizca surum yayinlayan bilgisayarda calisir.
//!
//!   release-tool keygen <anahtar.pk8>
//!       Yeni ML-DSA-87 (FIPS 204) anahtari uretir. Ozel anahtar dosyaya yazilir (depoya KOYMAYIN, yedekleyin),
//!       acik anahtar `shared::update::PUBLIC_KEY` icine yapistirilacak bicimde yazdirilir.
//!   release-tool sign <anahtar.pk8> <kurulum.exe> <surum> <cikti-klasoru> [--legacy]
//!       update.json (surum, boyut, SHA-256) ve update.json.sig uretir. --legacy: manifest
//!       paketi eski adla (GoodbyeDPI-UI-3-Setup.exe) gosterir; 3.0.0-alpha.1 de guncellenebilsin.
//!   release-tool verify <klasor>
//!       Klasordeki update.json + imza + kurulum dosyasini uygulamanin gomulu anahtariyla dogrular.
//!   release-tool sign-mac <anahtar.pk8> <DPI-UI-Mac.zip> <surum> <cikti-klasoru>
//!       Mac paketi icin update-mac.json ve update-mac.json.sig (ayni anahtar, ayni bicim).
//!   release-tool verify-mac <klasor>
//!   release-tool sign-android <anahtar.pk8> <DPI-UI-Android.apk> <surum> <cikti-klasoru>
//!       Android paketi icin update-android.json ve update-android.json.sig.
//!   release-tool verify-android <klasor>

use std::path::{Path, PathBuf};

use shared::update::{self, Manifest, Version};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("keygen") if args.len() == 2 => keygen(Path::new(&args[1])),
        Some("sign") if args.len() == 5 || (args.len() == 6 && args[5] == "--legacy") => {
            sign(Path::new(&args[1]), Path::new(&args[2]), &args[3], Path::new(&args[4]), args.len() == 6)
        }
        Some("verify") if args.len() == 2 => verify(Path::new(&args[1]), &update::PUBLIC_KEY),
        Some("sign-mac") if args.len() == 5 => sign_package(&MAC, Path::new(&args[1]), Path::new(&args[2]), &args[3], Path::new(&args[4])),
        Some("verify-mac") if args.len() == 2 => verify_package(&MAC, Path::new(&args[1]), &update::PUBLIC_KEY),
        Some("sign-android") if args.len() == 5 => sign_package(&ANDROID, Path::new(&args[1]), Path::new(&args[2]), &args[3], Path::new(&args[4])),
        Some("verify-android") if args.len() == 2 => verify_package(&ANDROID, Path::new(&args[1]), &update::PUBLIC_KEY),
        _ => Err("kullanım: release-tool keygen <anahtar> | sign <anahtar> <kurulum.exe> <sürüm> <klasör> | verify <klasör> | sign-mac <anahtar> <DPI-UI-Mac.zip> <sürüm> <klasör> | verify-mac <klasör> | sign-android <anahtar> <DPI-UI-Android.apk> <sürüm> <klasör> | verify-android <klasör>".into()),
    };
    if let Err(e) = result {
        eprintln!("hata: {e}");
        std::process::exit(1);
    }
}

fn format_public_key(pk: &[u8; update::PUBLIC_KEY_LEN]) -> String {
    let mut out = String::from("[\n");
    for chunk in pk.chunks(16) {
        out.push_str("    ");
        out.push_str(&chunk.iter().map(|b| format!("0x{b:02x}")).collect::<Vec<_>>().join(", "));
        out.push_str(",\n");
    }
    out.push(']');
    out
}

fn wipe(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

fn write_new_secret(path: &Path, sk: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path).map_err(|e| e.to_string())?;
    file.write_all(sk).map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    #[cfg(windows)]
    restrict_windows_key(path);
    Ok(())
}

/// Kullaniciya ozel, korumali DACL. icacls yoksa veya basarisizsa uyari basilir.
#[cfg(windows)]
fn restrict_windows_key(path: &Path) {
    let user = std::env::var("USERNAME").unwrap_or_default();
    let ok = !user.is_empty()
        && std::process::Command::new("icacls")
            .arg(path)
            .args(["/inheritance:r", "/grant:r"])
            .arg(format!("{user}:(F)"))
            .status()
            .is_ok_and(|s| s.success());
    if !ok {
        eprintln!("uyarı: {} için kullanıcıya özel DACL uygulanamadı; dosya izinlerini kısıtlayın", path.display());
    }
}

fn keygen(out: &Path) -> Result<(), String> {
    if out.exists() {
        return Err(format!("{} zaten var; üzerine yazılmaz", out.display()));
    }
    let (pk, mut sk) = update::generate_keypair()?;
    if let Some(dir) = out.parent()
        && !dir.as_os_str().is_empty()
        && let Err(e) = std::fs::create_dir_all(dir)
    {
        wipe(&mut sk);
        return Err(e.to_string());
    }
    let written = write_new_secret(out, &sk);
    wipe(&mut sk);
    written?;
    println!("Özel anahtar: {}", out.display());
    println!("Açık anahtar (shared/src/update.rs PUBLIC_KEY):");
    println!("{}", format_public_key(&pk));
    Ok(())
}

fn sha256_file(path: &Path) -> Result<(String, u64), String> {
    let data = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok((update::to_hex(ring::digest::digest(&ring::digest::SHA256, &data).as_ref()), data.len() as u64))
}

fn load_signing_key(key: &Path) -> Result<Vec<u8>, String> {
    let mut sk = std::fs::read(key).map_err(|e| format!("{}: {e}", key.display()))?;
    match update::public_key_from_private(&sk) {
        Ok(pk) if pk == update::PUBLIC_KEY => Ok(sk),
        Ok(_) => {
            wipe(&mut sk);
            Err("bu anahtar uygulamaya gömülü açık anahtarla eşleşmiyor".into())
        }
        Err(e) => {
            wipe(&mut sk);
            Err(e)
        }
    }
}

fn sign(key: &Path, installer: &Path, version: &str, out: &Path, legacy: bool) -> Result<(), String> {
    let v = Version::parse(version).ok_or("sürüm biçimi geçersiz (örn. 3.0.0-alpha.2)")?;
    let mut sk = load_signing_key(key)?;
    let result = (|| {
        let (sha256, size) = sha256_file(installer)?;
        let file = if legacy { update::LEGACY_INSTALLER_NAME } else { update::INSTALLER_NAME };
        let manifest = Manifest { version: v.to_string(), file: file.into(), size, sha256 };
        manifest.check(&v)?;
        let json = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
        let sig = update::sign_message(&sk, &json)?;
        std::fs::create_dir_all(out).map_err(|e| e.to_string())?;
        std::fs::write(out.join(update::MANIFEST_NAME), &json).map_err(|e| e.to_string())?;
        std::fs::write(out.join(update::SIGNATURE_NAME), update::to_hex(&sig)).map_err(|e| e.to_string())?;
        println!("İmzalandı: {} {} bayt, SHA-256 {}", manifest.version, manifest.size, manifest.sha256);
        verify(out, &update::PUBLIC_KEY)
    })();
    wipe(&mut sk);
    result
}

/// Mac ve Android paketleri: Windows'takiyle ayni anahtar ve manifest bicimi, kendi dosya adlari.
struct Kind {
    label: &'static str,
    package: &'static str,
    manifest: &'static str,
    signature: &'static str,
    check: fn(&Manifest, &Version) -> Result<(), String>,
}

const MAC: Kind = Kind {
    label: "Mac",
    package: update::MAC_PACKAGE_NAME,
    manifest: update::MAC_MANIFEST_NAME,
    signature: update::MAC_SIGNATURE_NAME,
    check: Manifest::check_mac,
};

const ANDROID: Kind = Kind {
    label: "Android",
    package: update::ANDROID_PACKAGE_NAME,
    manifest: update::ANDROID_MANIFEST_NAME,
    signature: update::ANDROID_SIGNATURE_NAME,
    check: Manifest::check_android,
};

fn sign_package(kind: &Kind, key: &Path, package: &Path, version: &str, out: &Path) -> Result<(), String> {
    let v = Version::parse(version).ok_or("sürüm biçimi geçersiz (örn. 3.2.0)")?;
    let mut sk = load_signing_key(key)?;
    let result = (|| {
        let (sha256, size) = sha256_file(package)?;
        let manifest = Manifest { version: v.to_string(), file: kind.package.into(), size, sha256 };
        (kind.check)(&manifest, &v)?;
        let json = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
        let sig = update::sign_message(&sk, &json)?;
        std::fs::create_dir_all(out).map_err(|e| e.to_string())?;
        std::fs::write(out.join(kind.manifest), &json).map_err(|e| e.to_string())?;
        std::fs::write(out.join(kind.signature), update::to_hex(&sig)).map_err(|e| e.to_string())?;
        println!("{} paketi imzalandı: {} {} bayt, SHA-256 {}", kind.label, manifest.version, manifest.size, manifest.sha256);
        verify_package(kind, out, &update::PUBLIC_KEY)
    })();
    wipe(&mut sk);
    result
}

/// Uygulamanin (Mac/Android) yapacagi dogrulamanin aynisi.
fn verify_package(kind: &Kind, dir: &Path, public_key: &[u8; update::PUBLIC_KEY_LEN]) -> Result<(), String> {
    let read = |name: &str| -> Result<Vec<u8>, String> {
        let p: PathBuf = dir.join(name);
        std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))
    };
    let json = read(kind.manifest)?;
    update::verify_signature(&json, &read(kind.signature)?, public_key).map_err(|_| "imza geçersiz")?;
    let m: Manifest = serde_json::from_slice(&json).map_err(|e| e.to_string())?;
    let v = Version::parse(&m.version).ok_or("manifest sürümü geçersiz")?;
    (kind.check)(&m, &v)?;
    let package = dir.join(&m.file);
    if package.exists() {
        let (sha, size) = sha256_file(&package)?;
        if sha != m.sha256 || size != m.size {
            return Err(format!("{} paketi manifestle eşleşmiyor", kind.label));
        }
    }
    println!("Doğrulandı ({}): {} ({})", kind.label, m.version, if package.exists() { "paket eşleşti" } else { "paket klasörde yok" });
    Ok(())
}

/// Uygulamanin yapacagi dogrulamanin aynisi (yayindan once son kontrol).
fn verify(dir: &Path, public_key: &[u8; update::PUBLIC_KEY_LEN]) -> Result<(), String> {
    let read = |name: &str| -> Result<Vec<u8>, String> {
        let p: PathBuf = dir.join(name);
        std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))
    };
    let json = read(update::MANIFEST_NAME)?;
    update::verify_signature(&json, &read(update::SIGNATURE_NAME)?, public_key).map_err(|_| "imza geçersiz")?;
    let m: Manifest = serde_json::from_slice(&json).map_err(|e| e.to_string())?;
    let v = Version::parse(&m.version).ok_or("manifest sürümü geçersiz")?;
    m.check(&v)?;
    let installer = dir.join(&m.file);
    if installer.exists() {
        let (sha, size) = sha256_file(&installer)?;
        if sha != m.sha256 || size != m.size {
            return Err("kurulum dosyası manifestle eşleşmiyor".into());
        }
    }
    println!("Doğrulandı: {} ({})", m.version, if installer.exists() { "kurulum dosyası eşleşti" } else { "kurulum dosyası klasörde yok" });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keygen_sign_verify_roundtrip() {
        struct TempDir(std::path::PathBuf);
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let (pk, sk) = update::generate_keypair().unwrap();
        let dir = TempDir(std::env::temp_dir().join(format!("dpi-ui-release-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir.0);
        std::fs::create_dir_all(&dir.0).unwrap();
        let key_path = dir.0.join("release-signing.pk8");
        std::fs::write(&key_path, &sk).unwrap();
        let loaded = std::fs::read(&key_path).unwrap();
        assert_eq!(update::public_key_from_private(&loaded).unwrap(), pk);

        let message = br#"{"version":"3.1.9","file":"DPI-UI-Setup.exe","size":10,"sha256":"00"}"#;
        let sig = update::sign_message(&loaded, message).unwrap();
        let hex = update::to_hex(&sig);
        update::verify_signature(message, hex.as_bytes(), &pk).unwrap();
        assert!(update::verify_signature(b"tampered", hex.as_bytes(), &pk).is_err());
        let printed = format_public_key(&pk);
        assert!(printed.starts_with('['));
        assert!(printed.contains("0x"));
    }
}
