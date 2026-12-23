//! Sifreli DNS'i engelleyen aglar (okul/is yeri guvenlik duvari) gercek soketlerle, yalnizca
//! 127.0.0.1'de.

use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, TcpListener};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use dnsclient::doh::DohClient;
use dnsclient::message;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};

fn client(scheme: &str, port: u16) -> DohClient {
    DohClient::new(&format!("{scheme}://dns.google:{port}"), &[IpAddr::V4(Ipv4Addr::LOCALHOST)]).unwrap()
}

/// Baglantiyi kabul edip hic yanit vermeyen ag: butun denemeler tek butceye sigar.
#[test]
fn silent_network_is_given_up_within_the_budget() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        let _open: Vec<_> = listener.incoming().collect();
    });
    let t = Instant::now();
    let e = client("https", port).try_resolve(&message::build_query("discord.com", 1)).unwrap_err();
    assert!(!e.intercepted, "{e:?}");
    assert!(t.elapsed() < Duration::from_secs(8), "{:?}", t.elapsed());
}

/// Sunucunun adina kendi sertifikasini ureten ag: baglanti reddedilir, nedeni bilinir ve
/// yeniden denenmez.
#[test]
fn replaced_certificate_is_refused_and_recognised() {
    let key = rcgen::generate_simple_self_signed(vec!["dns.google".to_owned()]).unwrap();
    let der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.signing_key.serialize_der()));
    let config = ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![key.cert.der().clone()], der)
        .unwrap();
    let config = Arc::new(config);
    for scheme in ["https", "tls"] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let cfg = config.clone();
        let server = thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut tls = StreamOwned::new(ServerConnection::new(cfg).unwrap(), sock);
            let mut got = Vec::new();
            let _ = tls.read_to_end(&mut got);
            listener.set_nonblocking(true).unwrap();
            (got, listener.accept().is_ok())
        });
        let e = client(scheme, port).try_resolve(&message::build_query("discord.com", 1)).unwrap_err();
        assert!(e.intercepted, "{scheme}: {e:?}");
        let (got, retried) = server.join().unwrap();
        assert!(got.is_empty(), "sorgu yabanciya gitmemeli");
        assert!(!retried);
    }
}
