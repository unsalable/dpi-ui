//! Yerel named pipe sunucusu (`\\.\pipe\GoodbyeDPI3`).
//!
//! - Yalnizca bu bilgisayardaki etkilesimli kullanicilar baglanabilir (SDDL + uzak
//!   istemci reddi). Ilk ornek bayragi baska bir surecin ayni adi kapmasini onler.
//! - Tutamaclar overlapped acilir: okuyucu ve yazici is parcaciklari birbirini
//!   beklemez (senkron pipe'ta okuma beklerken yazma da bekler ve kilitlenir).
//! - Yazici sinirli kuyrukla beslenir; yavas istemci servisi bekletmez. En fazla 8 istemci.

use std::io::BufReader;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use shared::ipc::{self, ClientMessage, Request, Response, ServerMessage};
use shared::pipeio::PipeHandle;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, GetLastError, HANDLE, INVALID_HANDLE_VALUE, LocalFree, SetLastError,
};
use windows_sys::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX};
use windows_sys::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientSessionId, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES,
    PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::CreateEventW;

use crate::controller::Controller;
use crate::{error, warn};

/// Etkilesimli kullanicilar okur ve yazar (0x12019b = [`shared::pipeio::CLIENT_ACCESS`]), ama
/// ayni adla yeni bir sunucu ornegi acamaz (0x4, FILE_CREATE_PIPE_INSTANCE yok): yoksa bir
/// kullanici, bilgisayardaki baska kullanicilarin arayuzune sahte servis olarak yanit verebilirdi.
const PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x12019b;;;IU)";
const MAX_CLIENTS: usize = 8;
static NEXT_CLIENT: AtomicU64 = AtomicU64::new(1);

pub struct PipeServer {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

pub fn start(ctrl: Arc<Controller>) -> PipeServer {
    let stop = Arc::new(AtomicBool::new(false));
    let thread = {
        let stop = stop.clone();
        std::thread::Builder::new()
            .name("pipe".into())
            .stack_size(128 * 1024)
            .spawn(move || accept_loop(ctrl, stop))
            .expect("pipe is parcacigi")
    };
    PipeServer { stop, thread: Some(thread) }
}

impl PipeServer {
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Bekleyen ConnectNamedPipe'i uyandirmak icin kendimize baglaniriz.
        drop(PipeHandle::connect(ipc::PIPE_NAME, 500));
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn create_instance(first: bool) -> HANDLE {
    create_named(ipc::PIPE_NAME, first)
}

fn create_named(name: &str, first: bool) -> HANDLE {
    let sddl = wide(PIPE_SDDL);
    let name = wide(name);
    unsafe {
        let mut sd = std::ptr::null_mut();
        let ok = ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut sd, std::ptr::null_mut());
        if ok == 0 {
            // Izinler kurulamadiysa varsayilan (daha gevsek) izinlerle acma.
            return INVALID_HANDLE_VALUE;
        }
        let sa = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd, bInheritHandle: 0 };
        let h = CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 },
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            64 * 1024,
            64 * 1024,
            0,
            &sa,
        );
        // LocalFree son hata kodunu degistirebilir; cagiran onu gunluge yazar.
        let code = GetLastError();
        LocalFree(sd as _);
        SetLastError(code);
        h
    }
}

/// Bir istemcinin baglanmasini bekler (overlapped ConnectNamedPipe).
fn wait_for_client(h: HANDLE) -> bool {
    unsafe {
        let event = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
        if event.is_null() {
            return false;
        }
        let mut ov: OVERLAPPED = std::mem::zeroed();
        ov.hEvent = event;
        let connected = if ConnectNamedPipe(h, &mut ov) != 0 {
            true
        } else {
            match GetLastError() {
                ERROR_PIPE_CONNECTED => true,
                ERROR_IO_PENDING => {
                    let mut n = 0;
                    GetOverlappedResult(h, &ov, &mut n, 1) != 0
                }
                _ => false,
            }
        };
        CloseHandle(event);
        connected
    }
}

fn accept_loop(ctrl: Arc<Controller>, stop: Arc<AtomicBool>) {
    let active = Arc::new(AtomicUsize::new(0));
    let mut first = true;

    while !stop.load(Ordering::SeqCst) {
        let handle = create_instance(first);
        if handle == INVALID_HANDLE_VALUE {
            let code = unsafe { GetLastError() };
            error!("Pipe oluşturulamadı (Windows hata kodu {code}). Başka bir örnek çalışıyor olabilir.");
            std::thread::sleep(Duration::from_secs(2));
            continue;
        }
        first = false;
        let pipe = unsafe { PipeHandle::from_raw(handle) };

        if !wait_for_client(handle) || stop.load(Ordering::SeqCst) {
            continue; // dusurulunce kapanir
        }
        if active.load(Ordering::SeqCst) >= MAX_CLIENTS {
            warn!("Çok fazla istemci; yeni bağlantı reddedildi.");
            continue;
        }

        let ctrl = ctrl.clone();
        let active = active.clone();
        active.fetch_add(1, Ordering::SeqCst);
        let spawned = std::thread::Builder::new().name("istemci".into()).stack_size(256 * 1024).spawn({
            let active = active.clone();
            move || {
                serve(ctrl, pipe);
                active.fetch_sub(1, Ordering::SeqCst);
            }
        });
        if spawned.is_err() {
            active.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

fn serve(ctrl: Arc<Controller>, pipe: PipeHandle) {
    let id = NEXT_CLIENT.fetch_add(1, Ordering::Relaxed);
    // Istemcinin Windows oturumu: guncellemeden sonra arayuz ayni oturumda yeniden acilir.
    let mut session = 0u32;
    let session = (unsafe { GetNamedPipeClientSessionId(pipe.raw(), &mut session) } != 0).then_some(session);
    let Ok((reader, mut writer)) = pipe.split() else { return };
    let (tx, rx) = sync_channel::<ServerMessage>(64);
    // Yazici, kuyruk kapaninca ya da yazma basarisiz olunca biter.
    let spawned = std::thread::Builder::new().name("istemci-yazici".into()).stack_size(128 * 1024).spawn(move || {
        for msg in rx {
            if ipc::write_message(&mut writer, &msg).is_err() {
                break;
            }
        }
    });
    if spawned.is_err() {
        return;
    }

    let mut reader = BufReader::with_capacity(8 * 1024, reader);
    let mut buf = Vec::with_capacity(1024);
    loop {
        match ipc::read_message::<ClientMessage>(&mut reader, &mut buf) {
            Ok(Some(msg)) => {
                if let Request::Hello { client, .. } = &msg.request {
                    ctrl.register_client(id, session, client);
                }
                // Ayri is parcacigi: iptal ve pencere kapanisi ayni baglantida siraya takilmaz.
                if matches!(msg.request, Request::BenchDns | Request::SitePing | Request::FindMethod) {
                    let job = match ctrl.prepare_measurement(msg.request, id) {
                        Ok(job) => job,
                        Err(message) => {
                            let response = Response::Error { message };
                            if tx.send(ServerMessage::Reply { id: msg.id, response }).is_err() {
                                break;
                            }
                            continue;
                        }
                    };
                    let (ctrl2, tx2, rid) = (ctrl.clone(), tx.clone(), msg.id);
                    let spawned = std::thread::Builder::new()
                        .name("olcum".into())
                        .stack_size(512 * 1024)
                        .spawn(move || {
                            let response = ctrl2.measure(job);
                            let _ = tx2.send(ServerMessage::Reply { id: rid, response });
                        });
                    if spawned.is_ok() {
                        continue;
                    }
                    // Okuyucuyu kilitlememek icin is parcacigi acilamazsa olcumu burada calistirma.
                    let response = Response::Error {
                        message: shared::t!("Ölçüm başlatılamadı.", "Couldn't start the test."),
                    };
                    if tx.send(ServerMessage::Reply { id: msg.id, response }).is_err() {
                        break;
                    }
                    continue;
                }
                let response = ctrl.handle(msg.request, Some((id, &tx)));
                if tx.send(ServerMessage::Reply { id: msg.id, response }).is_err() {
                    break;
                }
            }
            Ok(None) => break,
            Err(e) => {
                warn!("Geçersiz istemci mesajı; bağlantı kapatıldı ({e}).");
                break;
            }
        }
    }
    // Aboneligi hemen sil: kuyrugun son gondericisi de dusunce yazici biter.
    ctrl.unsubscribe(id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    /// Kullanici baglanip konusabilir ama ayni adla ikinci bir sunucu acamaz.
    #[test]
    fn users_can_talk_but_cannot_impersonate_the_service() {
        let name = format!(r"\\.\pipe\gdpi3-test-{}", std::process::id());
        let handle = create_named(&name, true);
        assert_ne!(handle, INVALID_HANDLE_VALUE);
        let server = unsafe { PipeHandle::from_raw(handle) };
        let client = std::thread::spawn({
            let name = name.clone();
            move || {
                let (mut r, mut w) = PipeHandle::connect(&name, 2000).unwrap().split().unwrap();
                w.write_all(b"selam").unwrap();
                let mut buf = [0u8; 5];
                r.read_exact(&mut buf).unwrap();
                buf
            }
        });
        assert!(wait_for_client(server.raw()));
        let (mut r, mut w) = server.split().unwrap();
        let mut buf = [0u8; 5];
        r.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"selam");
        w.write_all(b"tamam").unwrap();
        assert_eq!(&client.join().unwrap(), b"tamam");

        // Yonetici olarak calisan testte (CI) Yoneticiler izni gecerlidir; karsilastirma atlanir.
        if !crate::store::tests::elevated() {
            let second = create_named(&name, false);
            assert_eq!(second, INVALID_HANDLE_VALUE, "standart kullanici ikinci sunucu acamamali");
            assert_eq!(unsafe { GetLastError() }, 5);
        }
    }
}
