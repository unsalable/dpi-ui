//! Yerel named pipe sunucusu (`\\.\pipe\GoodbyeDPI3`).
//!
//! - Ag uzerinden baglanan istemciler reddedilir. Her istekte SYSTEM, yukseltilmis yonetici veya
//!   o an etkin oturumun (konsol ya da Uzak Masaustu) kullanicisi yetkilidir. Ilk ornek bayragi pipe adini korur.
//! - Tutamaclar overlapped acilir: okuyucu ve yazici is parcaciklari birbirini
//!   beklemez (senkron pipe'ta okuma beklerken yazma da bekler ve kilitlenir).
//! - Yazici sinirli kuyrukla beslenir; yavas istemci servisi bekletmez. En fazla 8 istemci.

use std::io::BufReader;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, OnceLock};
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
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientSessionId, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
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

mod auth {
    use std::ptr::null_mut;

    use shared::pipeio::PipeHandle;
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, ERROR_PRIVILEGE_NOT_HELD, GetLastError, HANDLE};
    use windows_sys::Win32::Security::{
        CheckTokenMembership, CreateWellKnownSid, EqualSid, GetTokenInformation, IsWellKnownSid, RevertToSelf,
        SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER, TokenSessionId, TokenUser, WinBuiltinAdministratorsSid, WinLocalSystemSid,
    };
    use windows_sys::Win32::System::Pipes::ImpersonateNamedPipeClient;
    use windows_sys::Win32::System::RemoteDesktop::{
        WTS_CURRENT_SERVER_HANDLE, WTSActive, WTSConnectState, WTSFreeMemory, WTSQuerySessionInformationW, WTSQueryUserToken,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentThread, OpenProcessToken, OpenThreadToken};

    #[derive(Default)]
    struct CallerIdentity {
        system: bool,
        admin_enabled: bool,
        pipe_session: Option<u32>,
        token_session: Option<u32>,
    }

    /// Ekrani acik oturum. Kullanici degistirilince geride kalan oturum etkin sayilmaz.
    struct ActiveSession {
        session: u32,
        same_user: bool,
    }

    impl CallerIdentity {
        fn in_session(&self, session: u32) -> bool {
            session != 0 && session != u32::MAX && self.pipe_session == Some(session) && self.token_session == Some(session)
        }
    }

    fn authorize_caller(identity: &CallerIdentity, active: Option<&ActiveSession>) -> bool {
        identity.system || identity.admin_enabled || active.is_some_and(|a| a.same_user && identity.in_session(a.session))
    }

    struct Revert;
    impl Drop for Revert {
        fn drop(&mut self) {
            if unsafe { RevertToSelf() } == 0 {
                // Istemci kimligiyle servis koduna donmek guvenli degil.
                std::process::abort();
            }
        }
    }

    struct Token(HANDLE);
    impl Drop for Token {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }

    fn caller_token(pipe: &PipeHandle) -> Option<Token> {
        unsafe {
            if ImpersonateNamedPipeClient(pipe.raw()) == 0 {
                return None;
            }
            let _revert = Revert;
            let mut token = null_mut();
            if OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token) == 0 {
                return None;
            }
            Some(Token(token))
        }
    }

    pub(super) fn session_active(session: u32) -> bool {
        let mut state: *mut i32 = null_mut();
        let mut len = 0;
        unsafe {
            if WTSQuerySessionInformationW(WTS_CURRENT_SERVER_HANDLE, session, WTSConnectState, (&raw mut state).cast(), &mut len) == 0 || state.is_null() {
                return false;
            }
            let active = len as usize >= size_of::<i32>() && *state == WTSActive;
            WTSFreeMemory(state.cast());
            active
        }
    }

    fn session_token(session: u32, as_service: bool) -> Option<Token> {
        unsafe {
            let mut token = null_mut();
            if WTSQueryUserToken(session, &mut token) == 0 {
                // Yalnizca yerel konsol/test kipinde SE_TCB_NAME eksik olabilir.
                if as_service || !matches!(GetLastError(), ERROR_PRIVILEGE_NOT_HELD | ERROR_ACCESS_DENIED)
                    || OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0
                {
                    return None;
                }
            }
            Some(Token(token))
        }
    }

    // TOKEN_USER.User.Sid, ayni tamponun devamini gosterir. Tamponu yerinde doldur.
    #[repr(C)]
    struct UserInfo {
        user: TOKEN_USER,
        sid: [u8; SECURITY_MAX_SID_SIZE as usize],
    }

    impl Token {
        fn user(&self) -> Option<Box<UserInfo>> {
            let mut info = Box::new(UserInfo { user: TOKEN_USER::default(), sid: [0; SECURITY_MAX_SID_SIZE as usize] });
            let mut len = 0;
            let ok = unsafe {
                GetTokenInformation(self.0, TokenUser, (&raw mut *info).cast(), size_of::<UserInfo>() as u32, &mut len)
            };
            (ok != 0).then_some(info)
        }

        fn session(&self) -> Option<u32> {
            let mut session = 0u32;
            let mut len = 0;
            let ok = unsafe {
                GetTokenInformation(self.0, TokenSessionId, (&raw mut session).cast(), size_of::<u32>() as u32, &mut len)
            };
            (ok != 0).then_some(session)
        }

        fn admin_enabled(&self) -> Option<bool> {
            let mut sid = [0u32; SECURITY_MAX_SID_SIZE as usize / 4];
            let mut size = SECURITY_MAX_SID_SIZE;
            let mut member = 0;
            unsafe {
                if CreateWellKnownSid(WinBuiltinAdministratorsSid, null_mut(), sid.as_mut_ptr().cast(), &mut size) == 0
                    || CheckTokenMembership(self.0, sid.as_mut_ptr().cast(), &mut member) == 0
                {
                    return None;
                }
            }
            Some(member != 0)
        }
    }

    pub(super) fn authorized(pipe: &PipeHandle, pipe_session: Option<u32>, as_service: bool) -> bool {
        // WTS sorgusu, istemci kimliginden ciktiktan sonra yapilmali.
        let Some(token) = caller_token(pipe) else { return false };
        let Some(user) = token.user() else { return false };
        let system = unsafe { IsWellKnownSid(user.user.User.Sid, WinLocalSystemSid) } != 0;
        let Some(admin_enabled) = token.admin_enabled() else { return false };
        let identity = CallerIdentity { system, admin_enabled, pipe_session, token_session: token.session() };
        if authorize_caller(&identity, None) {
            return true;
        }
        let Some(session) = identity.token_session else { return false };
        if !identity.in_session(session) || !session_active(session) {
            return false;
        }
        let Some(active) = session_token(session, as_service).and_then(|t| t.user()) else { return false };
        let same_user = unsafe { EqualSid(user.user.User.Sid, active.user.User.Sid) } != 0;
        authorize_caller(&identity, Some(&ActiveSession { session, same_user }))
    }

    #[test]
    fn only_privileged_tokens_or_the_active_session_user_are_authorized() {
        let mut caller = CallerIdentity { system: true, ..Default::default() };
        assert!(authorize_caller(&caller, None));
        caller.system = false;
        caller.admin_enabled = true;
        assert!(authorize_caller(&caller, None));
        // UAC ile filtrelenmis (deny-only) uyelik CheckTokenMembership icin false.
        caller.admin_enabled = false;
        let mut active = ActiveSession { session: 2, same_user: true };
        for (pipe, token) in [(None, Some(2)), (Some(2), None), (Some(1), Some(2)), (Some(2), Some(1)), (Some(1), Some(1))] {
            caller.pipe_session = pipe;
            caller.token_session = token;
            assert!(!authorize_caller(&caller, Some(&active)));
        }
        caller.pipe_session = Some(2);
        caller.token_session = Some(2);
        assert!(authorize_caller(&caller, Some(&active)));
        assert!(!authorize_caller(&caller, None));
        active.same_user = false;
        assert!(!authorize_caller(&caller, Some(&active)));
        for session in [0, u32::MAX] {
            caller.pipe_session = Some(session);
            caller.token_session = Some(session);
            assert!(!authorize_caller(&caller, Some(&ActiveSession { session, same_user: true })));
        }
    }
}

fn warn_denied() {
    use windows_sys::Win32::System::SystemInformation::GetTickCount64;
    static NEXT_WARNING: AtomicU64 = AtomicU64::new(0);
    let now = unsafe { GetTickCount64() };
    let next = NEXT_WARNING.load(Ordering::Relaxed);
    if now >= next && NEXT_WARNING.compare_exchange(next, now + 30_000, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        warn!("Yetkisiz istemci isteği reddedildi.");
    }
}

fn client_session(pipe: &PipeHandle) -> Option<u32> {
    let mut session = 0;
    (unsafe { GetNamedPipeClientSessionId(pipe.raw(), &mut session) } != 0).then_some(session)
}

fn serve(ctrl: Arc<Controller>, pipe: PipeHandle) {
    serve_with_auth(ctrl, pipe, auth::authorized);
}

fn serve_with_auth(
    ctrl: Arc<Controller>,
    pipe: PipeHandle,
    authorized: impl Fn(&PipeHandle, Option<u32>, bool) -> bool + Clone + Send + 'static,
) {
    let id = NEXT_CLIENT.fetch_add(1, Ordering::Relaxed);
    let Ok((reader, mut writer)) = pipe.split() else { return };
    let (tx, rx) = sync_channel::<ServerMessage>(64);
    let as_service = ctrl.is_service();
    let event_authorized = authorized.clone();
    let denied = Arc::new(OnceLock::<ServerMessage>::new());
    let final_reply = denied.clone();
    let spawned = std::thread::Builder::new().name("istemci-yazici".into()).stack_size(128 * 1024).spawn(move || {
        for msg in rx {
            // Yetki kalktiysa kuyruktaki olaylari ve bekleyen olcum yanitlarini atla.
            if let Some(reply) = final_reply.get() {
                let _ = ipc::write_message(&mut writer, reply);
                break;
            }
            if matches!(msg, ServerMessage::Event { .. }) {
                let pipe = writer.pipe();
                if !event_authorized(pipe, client_session(pipe), as_service) {
                    // Yeni istek gelmese de bekleyen okumayi sonlandir ve aboneligi kaldir.
                    unsafe { DisconnectNamedPipe(pipe.raw()) };
                    break;
                }
            }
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
    let mut had_access = false;
    loop {
        match ipc::read_message::<ClientMessage>(&mut reader, &mut buf) {
            Ok(Some(msg)) => {
                let pipe = reader.get_ref().pipe();
                let session = client_session(pipe);
                if !authorized(pipe, session, as_service) {
                    if had_access {
                        ctrl.unsubscribe(id);
                        had_access = false;
                    }
                    warn_denied();
                    let response = Response::Error { message: shared::t!("Bu işlem için yetkiniz yok.", "You aren't authorized for this action.") };
                    let reply = ServerMessage::Reply { id: msg.id, response };
                    let _ = denied.set(reply.clone());
                    // Kuyruk doluysa yazici zaten bir sonraki iletide ret yanitini gorecek.
                    let _ = tx.try_send(reply);
                    break;
                }
                had_access = true;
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
    if had_access {
        ctrl.unsubscribe(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn revoked_subscriber_gets_no_more_events_even_when_idle() {
        use shared::update::UpdateState;

        for idle in [true, false] {
            let name = format!(r"\\.\pipe\gdpi3-revoke-{}-{idle}", std::process::id());
            let handle = create_named(&name, true);
            assert_ne!(handle, INVALID_HANDLE_VALUE);
            let server = unsafe { PipeHandle::from_raw(handle) };
            let client = PipeHandle::connect(&name, 2000).unwrap();
            assert!(wait_for_client(server.raw()));
            let (ctrl, _rx) = Controller::new(std::env::temp_dir(), false);
            let allowed = Arc::new(AtomicBool::new(true));
            let worker = std::thread::spawn({
                let ctrl = ctrl.clone();
                let allowed = allowed.clone();
                move || serve_with_auth(ctrl, server, move |_, _, _| allowed.load(Ordering::SeqCst))
            });
            let (reader, mut writer) = client.split().unwrap();
            let mut reader = BufReader::new(reader);
            let mut read = || ipc::read_message::<ServerMessage>(&mut reader, &mut Vec::new()).unwrap();
            let hello = Request::Hello { client: "pencere".into(), protocol: ipc::PROTOCOL_VERSION };
            for (id, request) in [(1, hello), (2, Request::Subscribe)] {
                ipc::write_message(&mut writer, &ClientMessage { id, request }).unwrap();
                assert!(matches!(read(), Some(ServerMessage::Reply { id: reply, .. }) if reply == id));
            }
            assert_eq!(ctrl.ui_sessions().len(), 1);
            ctrl.set_update(UpdateState::Checking, false);
            assert!(matches!(read(), Some(ServerMessage::Event { .. })));
            allowed.store(false, Ordering::SeqCst);
            if idle {
                ctrl.set_update(UpdateState::Idle, false);
            } else {
                ipc::write_message(&mut writer, &ClientMessage { id: 3, request: Request::GetStats }).unwrap();
                assert!(matches!(read(), Some(ServerMessage::Reply { id: 3, response: Response::Error { .. } })));
                assert!(ctrl.ui_sessions().is_empty());
            }
            assert!(read().is_none());
            worker.join().unwrap();
            assert!(ctrl.ui_sessions().is_empty());
        }
    }

    #[test]
    fn ipc_roundtrip_authorizes_each_message_before_dispatch() {
        use windows_sys::Win32::Storage::FileSystem::{CreateFileW, OPEN_EXISTING, SECURITY_ANONYMOUS, SECURITY_SQOS_PRESENT};

        for anonymous in [false, true] {
            let name = format!(r"\\.\pipe\gdpi3-auth-{}-{anonymous}", std::process::id());
            let handle = create_named(&name, true);
            assert_ne!(handle, INVALID_HANDLE_VALUE);
            let server = unsafe { PipeHandle::from_raw(handle) };
            let client = if anonymous {
                let h = unsafe {
                    CreateFileW(
                        wide(&name).as_ptr(), shared::pipeio::CLIENT_ACCESS, 0, std::ptr::null(), OPEN_EXISTING,
                        FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS, std::ptr::null_mut(),
                    )
                };
                assert_ne!(h, INVALID_HANDLE_VALUE);
                unsafe { PipeHandle::from_raw(h) }
            } else {
                PipeHandle::connect(&name, 2000).unwrap()
            };
            assert!(wait_for_client(server.raw()));
            let mut session = 0;
            assert_ne!(unsafe { GetNamedPipeClientSessionId(server.raw(), &mut session) }, 0);
            let allowed = !anonymous && (crate::store::tests::elevated() || (session != 0 && auth::session_active(session)));
            let (ctrl, _rx) = Controller::new(std::env::temp_dir(), false);
            let worker = std::thread::spawn({
                let ctrl = ctrl.clone();
                move || serve(ctrl, server)
            });
            {
                let (reader, mut writer) = client.split().unwrap();
                let mut reader = BufReader::new(reader);
                let hello = Request::Hello { client: "pencere".into(), protocol: ipc::PROTOCOL_VERSION };
                for (id, request) in [(1, hello), (2, Request::GetStats)] {
                    ipc::write_message(&mut writer, &ClientMessage { id, request }).unwrap();
                    let reply = ipc::read_message::<ServerMessage>(&mut reader, &mut Vec::new()).unwrap().unwrap();
                    let ServerMessage::Reply { id: reply_id, response } = reply else { panic!("yanıt bekleniyor") };
                    assert_eq!(reply_id, id);
                    if allowed {
                        assert!(matches!((id, &response), (1, Response::Hello { .. }) | (2, Response::Stats { .. })), "{response:?}");
                    } else {
                        assert!(matches!(&response, Response::Error { message }
                            if matches!(message.as_str(), "Bu işlem için yetkiniz yok." | "You aren't authorized for this action.")));
                    }
                    assert_eq!(ctrl.ui_sessions().len(), usize::from(allowed));
                    if !allowed {
                        assert!(ipc::read_message::<ServerMessage>(&mut reader, &mut Vec::new()).unwrap().is_none());
                        break;
                    }
                }
            }
            worker.join().unwrap();
            assert!(ctrl.ui_sessions().is_empty());
        }
    }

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
