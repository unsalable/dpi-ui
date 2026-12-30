//! Proxy'nin gercek soketlerle uctan uca testleri (yalnizca 127.0.0.1).

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use proxy::{Desync, Event, Options, Proxy, Resolve, presets};

const NAME: &str = "test.example";

struct MapResolver(HashMap<String, Vec<IpAddr>>);

impl Resolve for MapResolver {
    fn resolve(&self, host: &str) -> io::Result<Vec<IpAddr>> {
        self.0.get(host).cloned().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, host.to_owned()))
    }
}

fn resolver() -> Arc<dyn Resolve> {
    let local = vec![IpAddr::V4(Ipv4Addr::LOCALHOST)];
    Arc::new(MapResolver(HashMap::from([
        (NAME.to_owned(), local.clone()),
        (format!("cdn.{NAME}"), local.clone()),
        ("haric.test.example".to_owned(), local),
    ])))
}

fn start(desync: Desync) -> (Proxy, Arc<Mutex<Vec<Event>>>) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let mut opts = Options::new(0, desync, resolver());
    opts.events = Some(Arc::new(move |e| sink.lock().unwrap().push(e)));
    (Proxy::start(opts).unwrap(), events)
}

/// Her baglantida istemcinin yazdiklarini sonuna kadar okur, kanala ve geri istemciye yollar.
fn echo_server() -> (u16, Receiver<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut c) = conn else { return };
            let tx = tx.clone();
            thread::spawn(move || {
                c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut got = Vec::new();
                let _ = c.read_to_end(&mut got);
                let _ = c.write_all(&got);
                let _ = c.shutdown(Shutdown::Write);
                let _ = tx.send(got);
            });
        }
    });
    (port, rx)
}

fn client(proxy: &Proxy) -> TcpStream {
    let c = TcpStream::connect(proxy.local_addr()).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    c
}

/// Bos satira kadar okur (HTTP yanit basligi).
fn read_head(c: &mut TcpStream) -> String {
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        assert_eq!(c.read(&mut b).unwrap(), 1, "yanit yarim: {:?}", String::from_utf8_lossy(&head));
        head.push(b[0]);
    }
    String::from_utf8(head).unwrap()
}

/// TLS kayitlarini birlestirir: sunucunun TLS katmaninin gordugu tek kayitlik ClientHello.
fn merge_records(data: &[u8]) -> Vec<u8> {
    if data.first() != Some(&0x16) {
        return data.to_vec();
    }
    let mut payload = Vec::new();
    let mut pos = 0;
    while pos + 5 <= data.len() && data[pos] == 0x16 {
        let len = u16::from_be_bytes([data[pos + 3], data[pos + 4]]) as usize;
        payload.extend_from_slice(&data[pos + 5..pos + 5 + len]);
        pos += 5 + len;
    }
    let mut out = data[..3].to_vec();
    out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    out.extend_from_slice(&payload);
    out.extend_from_slice(&data[pos..]);
    out
}

fn hello() -> Vec<u8> {
    engine::fakes::build_client_hello(NAME, 517, false)
}

#[test]
fn connect_tunnel_delivers_every_method_intact() {
    let (port, rx) = echo_server();
    let mut cases: Vec<(&str, Desync)> = presets::METHODS.iter().map(|m| (m.id, m.desync())).collect();
    cases.push(("none", Desync::default()));
    for (id, desync) in cases {
        let (proxy, events) = start(desync.clone());
        let mut c = client(&proxy);
        write!(c, "CONNECT {NAME}:{port} HTTP/1.1\r\nHost: {NAME}:{port}\r\n\r\n").unwrap();
        assert!(read_head(&mut c).starts_with("HTTP/1.1 200"), "{id}");

        let mut sent = hello();
        sent.extend_from_slice(b"ve sonrasi: uygulama verisi");
        c.write_all(&sent).unwrap();
        c.shutdown(Shutdown::Write).unwrap();
        let mut back = Vec::new();
        c.read_to_end(&mut back).unwrap();

        let got = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(merge_records(&got), sent, "{id}: sunucu ayni baytlari okumali");
        assert_eq!(back, got, "{id}: sunucudan istemciye yon");
        let desynced = events.lock().unwrap().iter().any(|e| matches!(e, Event::Desynced { .. }));
        assert_eq!(desynced, !desync.is_noop(), "{id}");
        assert_eq!(proxy.stats().desynced, u64::from(!desync.is_noop()), "{id}");
        proxy.stop();
    }
}

#[test]
fn scope_limits_reshaping_to_listed_sites() {
    let (port, rx) = echo_server();
    let (proxy, events) = start(presets::TLS_RECORD.desync());
    let mut scope = engine::Scope::default();
    scope.targets.insert(NAME);
    scope.excluded.insert("haric.test.example");
    proxy.set_scope(Some(scope));
    let send_hello = |host: &str, hello: &[u8]| {
        let mut c = client(&proxy);
        write!(c, "CONNECT {host}:{port} HTTP/1.1\r\n\r\n").unwrap();
        assert!(read_head(&mut c).starts_with("HTTP/1.1 200"));
        c.write_all(hello).unwrap();
        c.shutdown(Shutdown::Write).unwrap();
        rx.recv_timeout(Duration::from_secs(5)).unwrap()
    };
    let send = |host: &str| send_hello(host, &hello());
    // Listede (alt alan adi da): bolunur. Listede degil ya da istisna: oldugu gibi.
    assert_eq!(send(NAME).len(), hello().len() + 5);
    assert_eq!(send(&format!("cdn.{NAME}")).len(), hello().len() + 5);
    assert_eq!(send("haric.test.example"), hello(), "istisna");
    // Hedef IP ise site adi ClientHello'dan okunur (Android: uygulama adi kendi cozdu).
    assert_eq!(send("127.0.0.1").len(), hello().len() + 5, "IP ile gelen listedeki site");
    let other = engine::fakes::build_client_hello("baska.example", 517, false);
    assert_eq!(send_hello("127.0.0.1", &other), other, "IP ile gelen listede olmayan site");
    assert_eq!(events.lock().unwrap().iter().filter(|e| matches!(e, Event::Desynced { .. })).count(), 3);
}

#[test]
fn hello_written_in_pieces_is_collected_before_splitting() {
    let (port, rx) = echo_server();
    let (proxy, _) = start(presets::TLS_RECORD.desync());
    let mut c = client(&proxy);
    write!(c, "CONNECT 127.0.0.1:{port} HTTP/1.1\r\n\r\n").unwrap();
    assert!(read_head(&mut c).starts_with("HTTP/1.1 200"));
    let h = hello();
    c.write_all(&h[..20]).unwrap();
    thread::sleep(Duration::from_millis(30));
    c.write_all(&h[20..]).unwrap();
    c.shutdown(Shutdown::Write).unwrap();
    let got = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(got.len(), h.len() + 5, "kayit bolunmus olmali (iki basin tek mesaj sayildi)");
    assert_eq!(merge_records(&got), h);
}

#[test]
fn socks5_with_domain_and_ipv4() {
    let (port, rx) = echo_server();
    let (proxy, _) = start(presets::DISORDER.desync());
    for target in [None, Some([127u8, 0, 0, 1])] {
        let mut c = client(&proxy);
        c.write_all(&[5, 1, 0]).unwrap();
        let mut r = [0u8; 2];
        c.read_exact(&mut r).unwrap();
        assert_eq!(r, [5, 0]);
        let mut req = vec![5, 1, 0];
        match target {
            None => {
                req.extend_from_slice(&[3, NAME.len() as u8]);
                req.extend_from_slice(NAME.as_bytes());
            }
            Some(ip) => {
                req.push(1);
                req.extend_from_slice(&ip);
            }
        }
        req.extend_from_slice(&port.to_be_bytes());
        c.write_all(&req).unwrap();
        let mut reply = [0u8; 10];
        c.read_exact(&mut reply).unwrap();
        assert_eq!(reply[..2], [5, 0]);
        c.write_all(&hello()).unwrap();
        c.shutdown(Shutdown::Write).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), hello());
    }

    // Bilinmeyen ad: "host unreachable".
    let mut c = client(&proxy);
    c.write_all(&[5, 1, 0]).unwrap();
    let mut r = [0u8; 2];
    c.read_exact(&mut r).unwrap();
    let mut req = vec![5, 1, 0, 3, 7];
    req.extend_from_slice(b"yok.yok");
    req.extend_from_slice(&443u16.to_be_bytes());
    c.write_all(&req).unwrap();
    let mut reply = [0u8; 10];
    c.read_exact(&mut reply).unwrap();
    assert_eq!(reply[1], 4);
}

#[test]
fn plain_http_request_is_rewritten() {
    let (port, rx) = echo_server();
    let (proxy, _) = start(presets::DISORDER_SNI.desync());
    let mut c = client(&proxy);
    write!(
        c,
        "GET http://{NAME}:{port}/a?b=1 HTTP/1.1\r\nHost: {NAME}:{port}\r\nProxy-Connection: keep-alive\r\nConnection: keep-alive\r\nAccept: */*\r\n\r\n"
    )
    .unwrap();
    c.shutdown(Shutdown::Write).unwrap();
    let got = String::from_utf8(rx.recv_timeout(Duration::from_secs(5)).unwrap()).unwrap();
    assert!(got.starts_with("GET /a?b=1 HTTP/1.1\r\n"), "{got}");
    assert!(got.contains(&format!("\r\nhoSt: {NAME}:{port}\r\n")), "{got}");
    assert!(got.contains("\r\nAccept: */*\r\n") && got.ends_with("Connection: close\r\n\r\n"), "{got}");
    assert!(!got.to_ascii_lowercase().contains("keep-alive"), "{got}");
}

#[test]
fn server_that_speaks_first_reaches_the_client() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        s.write_all(b"220 hazir\r\n").unwrap();
        thread::sleep(Duration::from_millis(300));
    });
    let (proxy, _) = start(presets::DISORDER.desync());
    let mut c = client(&proxy);
    write!(c, "CONNECT {NAME}:{port} HTTP/1.1\r\n\r\n").unwrap();
    assert!(read_head(&mut c).starts_with("HTTP/1.1 200"));
    let mut banner = [0u8; 11];
    c.read_exact(&mut banner).unwrap();
    assert_eq!(&banner, b"220 hazir\r\n");
}

#[test]
fn serves_pac_and_refuses_bad_targets() {
    let (proxy, _) = start(Desync::default());
    let get = |req: &str| {
        let mut c = client(&proxy);
        c.write_all(req.as_bytes()).unwrap();
        let mut out = String::new();
        let _ = c.read_to_string(&mut out);
        out
    };
    assert!(get("GET /proxy.pac HTTP/1.1\r\nHost: x\r\n\r\n").starts_with("HTTP/1.1 404"));
    proxy.set_pac(Some(proxy::pac::direct()));
    let pac = get("GET /proxy.pac?t=1 HTTP/1.1\r\nHost: x\r\n\r\n");
    assert!(pac.starts_with("HTTP/1.1 200") && pac.contains("application/x-ns-proxy-autoconfig") && pac.ends_with(&proxy::pac::direct()), "{pac}");

    let me = proxy.local_addr();
    assert!(get(&format!("CONNECT {me} HTTP/1.1\r\n\r\n")).starts_with("HTTP/1.1 502"), "kendine baglanmaz");
    assert!(get("CONNECT yok.yok:443 HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 502"));
    assert!(get("CONNECT :443 HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 400"));
    assert!(get("FOO\r\n\r\n").starts_with("HTTP/1.1 400"));
    assert_eq!(proxy.stats().failed, 2);
}

#[test]
fn listens_only_on_loopback_and_stop_closes_the_port() {
    let mut opts = Options::new(0, Desync::default(), resolver());
    opts.listen = SocketAddr::from(([0, 0, 0, 0], 0));
    assert!(Proxy::start(opts).is_err(), "agdaki baska cihazlara acik proxy olmaz");

    let (proxy, _) = start(Desync::default());
    let addr = proxy.local_addr();
    assert!(addr.ip().is_loopback());
    proxy.stop();
    assert!(TcpStream::connect_timeout(&addr, Duration::from_secs(1)).is_err());
}

/// SOCKS5 el sikismasi ve istek; yanit (10 bayt, IPv4 adresli) doner.
fn socks_request(c: &mut TcpStream, cmd: u8, addr: &[u8], port: u16) -> [u8; 10] {
    c.write_all(&[5, 1, 0]).unwrap();
    let mut r = [0u8; 2];
    c.read_exact(&mut r).unwrap();
    assert_eq!(r, [5, 0]);
    let mut req = vec![5, cmd, 0];
    req.extend_from_slice(addr);
    req.extend_from_slice(&port.to_be_bytes());
    c.write_all(&req).unwrap();
    let mut reply = [0u8; 10];
    c.read_exact(&mut reply).unwrap();
    reply
}

#[test]
fn socks5_udp_associate_relays_datagrams_untouched() {
    // Gelen her datagrami basina "yanit:" ekleyip geri yollayan sunucu.
    let server = UdpSocket::bind("127.0.0.1:0").unwrap();
    let server_port = server.local_addr().unwrap().port();
    thread::spawn(move || {
        let mut buf = [0u8; 2048];
        while let Ok((n, from)) = server.recv_from(&mut buf) {
            let mut out = b"yanit:".to_vec();
            out.extend_from_slice(&buf[..n]);
            let _ = server.send_to(&out, from);
        }
    });

    let (proxy, _) = start(presets::TLS_RECORD.desync());
    let mut control = client(&proxy);
    let reply = socks_request(&mut control, 3, &[1, 0, 0, 0, 0], 0);
    assert_eq!(reply[..2], [5, 0]);
    let relay = SocketAddr::from(([reply[4], reply[5], reply[6], reply[7]], u16::from_be_bytes([reply[8], reply[9]])));
    assert!(relay.ip().is_loopback(), "aktarma soketi yalnizca 127.0.0.1'de");

    let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    udp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut by_ip = vec![0, 0, 0, 1, 127, 0, 0, 1];
    by_ip.extend_from_slice(&server_port.to_be_bytes());
    let mut by_name = vec![0, 0, 0, 3, NAME.len() as u8];
    by_name.extend_from_slice(NAME.as_bytes());
    by_name.extend_from_slice(&server_port.to_be_bytes());
    // Gecersiz basliklar (parcali, bilinmeyen adres turu) sessizce atilir.
    udp.send_to(&[0, 0, 1, 1, 127, 0, 0, 1, 0, 1, b'x'], relay).unwrap();
    udp.send_to(&[0, 0, 0, 9, b'x'], relay).unwrap();
    let tls_like: &[u8] = &[0x16, 0x03, 0x01, b' ', b'o', b'y', b'u', b'n'];
    for (head, body) in [(&by_ip, tls_like), (&by_name, &b"ses paketi"[..])] {
        let mut d = head.clone();
        d.extend_from_slice(body);
        udp.send_to(&d, relay).unwrap();
        let mut buf = [0u8; 2048];
        let (n, from) = udp.recv_from(&mut buf).unwrap();
        assert_eq!(from, relay);
        // Yanit basligi kaynagi gosterir; veri parcalanmadan ve degismeden gelir.
        assert_eq!(&buf[..4], &[0, 0, 0, 1]);
        assert_eq!(&buf[4..8], &[127, 0, 0, 1]);
        assert_eq!(u16::from_be_bytes([buf[8], buf[9]]), server_port);
        let mut want = b"yanit:".to_vec();
        want.extend_from_slice(body);
        assert_eq!(&buf[10..n], &want[..]);
    }

    // Baska bir yerel porttan gelen datagram ilk istemciye ait iliskiye karismaz.
    let stranger = UdpSocket::bind("127.0.0.1:0").unwrap();
    stranger.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
    let mut d = by_ip.clone();
    d.extend_from_slice(b"yabanci");
    stranger.send_to(&d, relay).unwrap();
    assert!(stranger.recv_from(&mut [0u8; 64]).is_err());

    // Denetim baglantisi kapaninca iliski biter (is parcaciklari doner, sayac duser).
    assert_eq!(proxy.stats().active, 1);
    drop(control);
    for _ in 0..50 {
        if proxy.stats().active == 0 {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(proxy.stats().active, 0, "iliski kapanmali");
}

/// Reklam engelleyici: engellenen ada hangi yoldan gelinirse gelinsin sunucuya baglanilmaz;
/// digerleri (ve suzgec kalkinca hepsi) gecer.
#[test]
fn filtered_hosts_are_refused_on_every_path() {
    let (port, rx) = echo_server();
    let (proxy, events) = start(Desync::default());
    let ad = format!("cdn.{NAME}");
    let blocked = ad.clone();
    proxy.set_filter(Some(Arc::new(move |h: &str, _: u16| h == blocked)));

    let mut c = client(&proxy);
    write!(c, "CONNECT {ad}:{port} HTTP/1.1\r\n\r\n").unwrap();
    assert!(read_head(&mut c).starts_with("HTTP/1.1 403"));
    let mut c = client(&proxy);
    write!(c, "GET http://{ad}:{port}/reklam.js HTTP/1.1\r\nHost: {ad}\r\n\r\n").unwrap();
    assert!(read_head(&mut c).starts_with("HTTP/1.1 403"));
    let by_name = |name: &str| {
        let mut a = vec![3, name.len() as u8];
        a.extend_from_slice(name.as_bytes());
        a
    };
    assert_eq!(socks_request(&mut client(&proxy), 1, &by_name(&ad), port)[1], 2);
    assert_eq!(proxy.stats().blocked, 3);
    assert!(events.lock().unwrap().iter().all(|e| matches!(e, Event::Blocked { host } if *host == ad)), "hedefe baglanilmamali");

    // IP ile gelen baglantida ad ilk mesajdan okunur; mesaj sunucuya gitmez.
    let mut c = client(&proxy);
    assert_eq!(socks_request(&mut c, 1, &[1, 127, 0, 0, 1], port)[1], 0);
    c.write_all(&engine::fakes::build_client_hello(&ad, 517, false)).unwrap();
    assert!(matches!(c.read(&mut [0u8; 16]), Ok(0) | Err(_)), "baglanti hemen kapanmali");
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), b"", "reklam sunucusuna veri gitmemeli");
    assert_eq!(proxy.stats().blocked, 4);

    // Engellenmeyen ad gecer; suzgec kalkinca reklam adi da.
    assert_eq!(socks_request(&mut client(&proxy), 1, &by_name(NAME), port)[1], 0);
    proxy.set_filter(None);
    assert_eq!(socks_request(&mut client(&proxy), 1, &by_name(&ad), port)[1], 0);
}

/// UDP (QUIC): engellenen ada giden datagram dusurulur, digerleri degismeden gecer.
#[test]
fn filtered_names_are_dropped_over_udp() {
    let server = UdpSocket::bind("127.0.0.1:0").unwrap();
    server.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let port = server.local_addr().unwrap().port();
    let (proxy, _) = start(Desync::default());
    let asked = Arc::new(Mutex::new(0));
    let n = asked.clone();
    proxy.set_filter(Some(Arc::new(move |h: &str, _: u16| {
        *n.lock().unwrap() += 1;
        h.starts_with("cdn.")
    })));
    let mut control = client(&proxy);
    let reply = socks_request(&mut control, 3, &[1, 0, 0, 0, 0], 0);
    let relay = SocketAddr::from(([127, 0, 0, 1], u16::from_be_bytes([reply[8], reply[9]])));
    let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    let send = |name: &str, body: &[u8]| {
        let mut d = vec![0, 0, 0, 3, name.len() as u8];
        d.extend_from_slice(name.as_bytes());
        d.extend_from_slice(&port.to_be_bytes());
        d.extend_from_slice(body);
        udp.send_to(&d, relay).unwrap();
    };
    for _ in 0..5 {
        send(&format!("cdn.{NAME}"), b"reklam");
    }
    send(NAME, b"oyun");
    let mut buf = [0u8; 64];
    let (len, _) = server.recv_from(&mut buf).unwrap();
    assert_eq!(&buf[..len], b"oyun", "ilk ulasan paket reklam olmamali");
    assert_eq!(*asked.lock().unwrap(), 2, "karar ad basina bir kez");
}

/// Sifresiz sayfa acilisi korumaya sorulur; uygulama istekleri ve baska protokoller degismeden gecer.
/// (Port 80 yerel olarak acilamayabilir: gecen istekler 127.0.0.1:80'e gider, yanit beklenmez.)
#[test]
fn page_guard_sees_only_browser_navigations() {
    let (proxy, _) = start(Desync::default());
    let ad = format!("cdn.{NAME}");
    let blocked = ad.clone();
    proxy.set_filter(Some(Arc::new(move |h: &str, _: u16| h == blocked)));
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let log = seen.clone();
    proxy.set_guard(Some(Arc::new(move |r: &proxy::PageRequest<'_>| {
        log.lock().unwrap().push(format!("{} {} {}", r.host, r.path, r.blocked));
        Some(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 5\r\n\r\nuyari".to_vec())
    })));
    let ask = |addr: Vec<u8>, request: &[&[u8]]| {
        let mut c = client(&proxy);
        assert_eq!(socks_request(&mut c, 1, &addr, 80)[1], 0);
        for part in request {
            c.write_all(part).unwrap();
            thread::sleep(Duration::from_millis(30));
        }
        let _ = c.shutdown(Shutdown::Write);
        let mut out = Vec::new();
        let _ = c.read_to_end(&mut out);
        String::from_utf8_lossy(&out).into_owned()
    };
    let name = |n: &str| [&[3, n.len() as u8][..], n.as_bytes()].concat();
    const NAV: &[u8] = b"\r\nHost: test.example\r\nUpgrade-Insecure-Requests: 1\r\n\r\n";
    // Istek parca parca gelse de.
    assert!(ask(name(NAME), &[b"GE", b"T /a?b=1 HTTP/1.1", NAV]).ends_with("uyari"));
    // Adi IP olarak cozen tarayici: ad istekten okunur.
    assert!(ask(vec![1, 127, 0, 0, 1], &[b"GET / HTTP/1.1", NAV]).ends_with("uyari"));
    assert!(ask(name(&ad), &[b"GET /r HTTP/1.1", NAV]).ends_with("uyari"));
    // Sayfa olmayan istekler sorulmaz; engelli ad yine kapanir.
    for other in [&b"GET /api HTTP/1.1\r\nHost: x\r\n\r\n"[..], b"POST / HTTP/1.1\r\nUpgrade-Insecure-Requests: 1\r\n\r\n", b"\xef\xef\xef\xef rastgele protokol"] {
        assert_eq!(ask(name(&ad), &[other]), "");
        assert!(!ask(name(NAME), &[other]).ends_with("uyari"));
    }
    assert_eq!(*seen.lock().unwrap(), [format!("{NAME} /a?b=1 false"), format!("{NAME} / false"), format!("{ad} /r true")]);
}
