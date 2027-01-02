//! Motor hizmetine IPC istemcisi. Arka plan is parcacigi baglantiyi kurar, kopunca
//! saniyede bir yeniden dener; istekler herhangi bir is parcacigindan gonderilebilir.
//! Geri cagrilar IPC is parcaciginda calisir (arayuze `invoke_from_event_loop` ile gecilir).

use std::collections::HashMap;
use std::io::BufReader;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use shared::ipc::{self, ClientMessage, Event, Request, Response, ServerMessage, StateSnapshot};
#[cfg(windows)]
use shared::pipeio::{PipeHandle, PipeWriter};

#[cfg(windows)]
type Writer = PipeWriter;
#[cfg(unix)]
type Writer = std::os::unix::net::UnixStream;

/// Servise baglanir: (okuyucu, yazici).
#[cfg(windows)]
fn connect() -> std::io::Result<(impl std::io::Read, Writer)> {
    PipeHandle::connect(&pipe_name(), 1000)?.split()
}

/// Mac ve Android: uygulamanin icindeki hizmetin Unix soketi.
#[cfg(unix)]
fn connect() -> std::io::Result<(std::os::unix::net::UnixStream, Writer)> {
    let s = std::os::unix::net::UnixStream::connect(macservice::socket_path())?;
    Ok((s.try_clone()?, s))
}

/// Servisin pipe adi. Testler (`GDPI3_TEST`) `GDPI3_PIPE` ile kendi sahte servislerine baglanir.
#[cfg(windows)]
fn pipe_name() -> String {
    std::env::var_os("GDPI3_TEST")
        .and_then(|_| std::env::var("GDPI3_PIPE").ok())
        .filter(|p| p.starts_with(r"\\.\pipe\"))
        .unwrap_or_else(|| ipc::PIPE_NAME.to_owned())
}

pub enum Incoming {
    Connected(Box<StateSnapshot>),
    Disconnected,
    Event(Event),
}

type Callback = Box<dyn FnOnce(Response) + Send>;

struct Inner {
    writer: Mutex<Option<Writer>>,
    next: AtomicU64,
    pending: Mutex<HashMap<u64, Callback>>,
    /// `stop` cagrildi: baglanti kapanir, yeniden denenmez.
    stopped: AtomicBool,
    /// Hello yanitindaki hizmet protokolu; bagli degilse 0.
    protocol: AtomicU32,
}

#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

impl Client {
    pub fn start(name: &'static str, on: impl Fn(Incoming) + Send + Sync + 'static) -> Self {
        let inner = Arc::new(Inner {
            writer: Mutex::new(None),
            next: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            stopped: AtomicBool::new(false),
            protocol: AtomicU32::new(0),
        });
        let client = Client { inner };
        let c = client.clone();
        std::thread::Builder::new()
            .name("ipc".into())
            .stack_size(256 * 1024)
            .spawn(move || c.run(name, on))
            .expect("ipc is parcacigi");
        client
    }

    /// Testler: gercek hizmete ve kurulu GoodbyeDPI3 borusuna baglanmaz.
    #[cfg(test)]
    pub fn disconnected_for_test() -> Self {
        Self {
            inner: Arc::new(Inner {
                writer: Mutex::new(None),
                next: AtomicU64::new(1),
                pending: Mutex::new(HashMap::new()),
                stopped: AtomicBool::new(true),
                protocol: AtomicU32::new(0),
            }),
        }
    }

    pub fn request(&self, request: Request, cb: impl FnOnce(Response) + Send + 'static) {
        let id = self.inner.next.fetch_add(1, Ordering::Relaxed);
        self.inner.pending.lock().unwrap().insert(id, Box::new(cb));
        let sent = {
            let mut w = self.inner.writer.lock().unwrap();
            match w.as_mut() {
                Some(w) => ipc::write_message(w, &ClientMessage { id, request }).is_ok(),
                None => false,
            }
        };
        if !sent {
            // Kilit geri cagridan once birakilir: geri cagri yeni istek gonderirse kilitlenmesin.
            let cb = self.inner.pending.lock().unwrap().remove(&id);
            if let Some(cb) = cb {
                cb(Response::Error { message: shared::t!("Motor hizmetine bağlanılamadı.", "Couldn't connect to the engine service.") });
            }
        }
    }

    pub fn send(&self, request: Request) {
        self.request(request, |_| {});
    }

    /// Hizmetin Hello ile bildirdigi protokol. Baglanti yoksa 0.
    pub fn protocol(&self) -> u32 {
        self.inner.protocol.load(Ordering::SeqCst)
    }

    /// Baglantiyi kapatir ve is parcacigini bitirir (Android: pencere kapanir, surec yasar).
    #[cfg(target_os = "android")]
    pub fn stop(&self) {
        self.inner.stopped.store(true, Ordering::SeqCst);
        if let Some(w) = self.inner.writer.lock().unwrap().as_ref() {
            let _ = w.shutdown(std::net::Shutdown::Both);
        }
    }

    fn run(&self, name: &str, on: impl Fn(Incoming)) {
        let mut announced_down = false;
        loop {
            if self.inner.stopped.load(Ordering::SeqCst) {
                return;
            }
            let (reader, writer) = match connect() {
                Ok(p) => p,
                Err(_) => {
                    if !announced_down {
                        on(Incoming::Disconnected);
                        announced_down = true;
                    }
                    std::thread::sleep(Duration::from_millis(1000));
                    continue;
                }
            };
            {
                // `stop` ile yarisma: bayrak yazici kilidinin altinda bakilir; durdurulduysa
                // baglanti (okuyucu ve yazici) burada kapanir.
                let mut w = self.inner.writer.lock().unwrap();
                if self.inner.stopped.load(Ordering::SeqCst) {
                    return;
                }
                *w = Some(writer);
            }

            self.inner.protocol.store(0, Ordering::SeqCst);
            let inner = Arc::clone(&self.inner);
            self.request(Request::Hello { client: name.into(), protocol: ipc::PROTOCOL_VERSION }, move |r| {
                if let Response::Hello { protocol, .. } = r {
                    inner.protocol.store(protocol, Ordering::SeqCst);
                }
            });
            self.send(Request::Subscribe);
            let (tx, rx) = std::sync::mpsc::channel();
            self.request(Request::GetState, move |r| {
                let _ = tx.send(r);
            });

            let mut reader = BufReader::with_capacity(16 * 1024, reader);
            let mut buf = Vec::with_capacity(4096);
            let mut first_state_sent = false;
            loop {
                match ipc::read_message::<ServerMessage>(&mut reader, &mut buf) {
                    Ok(Some(ServerMessage::Reply { id, response })) => {
                        let cb = self.inner.pending.lock().unwrap().remove(&id);
                        if let Some(cb) = cb {
                            cb(response);
                        }
                        if !first_state_sent {
                            if let Ok(Response::State { state }) = rx.try_recv() {
                                on(Incoming::Connected(state));
                                first_state_sent = true;
                            }
                        }
                    }
                    Ok(Some(ServerMessage::Event { event })) => on(Incoming::Event(event)),
                    Ok(None) | Err(_) => break,
                }
            }

            *self.inner.writer.lock().unwrap() = None;
            // Hello kabul edilmediyse (oturum arka planda) hizmet baglantiyi hep keser: seyrek dene.
            let accepted = self.inner.protocol.swap(0, Ordering::SeqCst) != 0;
            let waiting: Vec<Callback> = self.inner.pending.lock().unwrap().drain().map(|(_, cb)| cb).collect();
            for cb in waiting {
                cb(Response::Error { message: shared::t!("Motor hizmetiyle bağlantı koptu.", "Lost the connection to the engine service.") });
            }
            if self.inner.stopped.load(Ordering::SeqCst) {
                return;
            }
            if accepted || !announced_down {
                on(Incoming::Disconnected);
            }
            announced_down = true;
            std::thread::sleep(Duration::from_millis(if accepted { 500 } else { 3000 }));
        }
    }
}
