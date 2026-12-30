//! Windows kaynaklari (simge ve surum bilgisi: Gorev Yoneticisi hizmeti "DPI UI Motoru" diye
//! gosterir) ve gelistirmede WinDivert dosyalarini derlenen exe'nin yanina kopyalama (kurulumda
//! bunu Inno Setup yapar).

#[path = "../ui/src/iconart.rs"]
#[allow(dead_code)]
mod iconart;

use std::path::{Path, PathBuf};

fn main() {
    embed_resources();
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let src = manifest.join("../../third_party/windivert/2.2");
    println!("cargo:rerun-if-changed={}", src.display());

    // OUT_DIR = target/<profil>/build/<paket>-<hash>/out -> uc ust klasor exe'nin yeri.
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let Some(target) = out.ancestors().nth(3) else { return };
    for name in ["WinDivert.dll", "WinDivert64.sys"] {
        copy_if_changed(&src.join(name), &target.join(name));
    }
}

fn embed_resources() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../ui/src/iconart.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let ico = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("app.ico");
    std::fs::write(&ico, iconart::build_ico(&[16, 20, 24, 32, 48], iconart::Mark::App)).unwrap();
    let mut res = winresource::WindowsResource::new();
    res.set_language(0x0409);
    res.set_icon(ico.to_str().unwrap());
    res.set("ProductName", "DPI UI");
    res.set("FileDescription", "DPI UI Motoru");
    res.set("CompanyName", "DPI UI");
    res.set("LegalCopyright", "MIT");
    res.set("OriginalFilename", "DPI-UI-Service.exe");
    if let Err(e) = res.compile() {
        println!("cargo:warning=Windows kaynaklari derlenemedi: {e}");
    }
}

fn copy_if_changed(from: &Path, to: &Path) {
    let Ok(data) = std::fs::read(from) else { return };
    if std::fs::read(to).ok().as_deref() != Some(&data[..]) {
        let _ = std::fs::write(to, data);
    }
}
