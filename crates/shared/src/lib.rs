//! Servis ve arayuzun ortak dili.

pub mod config;
pub mod dns;
pub mod i18n;
pub mod ipc;
pub mod migrate;
pub mod paths;
pub mod sites;
#[cfg(windows)]
pub mod pipeio;
pub mod update;

pub const PRODUCT_NAME: &str = "DPI UI";
/// Hizmetin Windows'taki kimligi (ekranda "DPI UI Motoru" gorunur). Uygulamanin eski adi bilerek
/// durur: hizmet adi, veri klasoru (`paths`), pipe adi (`ipc`) ve oturum acilisi degeri yuklu
/// surumlerin guncellenmesini ve ayarlarin korunmasini saglar; kullaniciya gosterilmezler.
pub const SERVICE_NAME: &str = "GoodbyeDPI3";
/// Arayuz (pencere ve tepsi) exe'si; servisle ayni klasordedir.
pub const UI_EXE: &str = "DPI-UI.exe";
/// Arayuz exe'sinin 3.1.8 ve oncesindeki adi. Guncellenen bilgisayarlarda bu ad yeni exe'ye
/// yonlenir (eski oturum acilisi kaydi ve sabitlenmis kisayollar calismaya devam etsin).
pub const LEGACY_UI_EXE: &str = "GoodbyeDPI3.exe";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
