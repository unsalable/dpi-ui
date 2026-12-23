//! Sifreli DNS: yakalanan sorgulari DoH ile cozup yaniti enjekte eder.

pub mod bench;
pub mod flush;
pub mod resolver;
pub mod vpn;

// Istemci, mesaj ve onbellek Mac motoruyla ortak: crates/dnsclient.
pub use dnsclient::{cache, doh, failover, message};
pub use resolver::{DnsJob, DnsStats, Options, Resolver};

/// Secili sifreli sunucu yanit vermezse denenecek yedek (`shared::dns::backup_for`).
pub fn backup_client(primary_url: &str) -> Option<doh::DohClient> {
    let backup = shared::dns::backup_for(primary_url)?;
    doh::DohClient::new(backup.doh_url, &backup.bootstrap()).ok()
}

#[cfg(test)]
mod tests {
    use super::backup_client;

    #[test]
    fn backup_is_another_provider() {
        assert_eq!(backup_client("https://cloudflare-dns.com/dns-query").unwrap().host(), "dns.google");
        assert_eq!(backup_client("https://dns.google/dns-query").unwrap().host(), "cloudflare-dns.com");
        assert_eq!(backup_client("tls://dns.quad9.net").unwrap().host(), "dns.google");
        let family = shared::dns::preset("cloudflare-family").unwrap();
        assert!(backup_client(family.doh_url).is_none(), "aile filtresi yedekle atlanmamali");
    }
}

#[cfg(test)]
mod live_tests {
    /// Ag gerektirir: `cargo test -p goodbyedpi3-service live -- --ignored`.
    #[test]
    #[ignore]
    fn backup_resolves_and_cache_flushes() {
        let c = super::backup_client("https://cloudflare-dns.com/dns-query").unwrap();
        let q = super::message::tests::query("discord.com", 1, None);
        for _ in 0..2 {
            let r = c.resolve(&q).expect("yedek sunucu yanit vermeli");
            assert_eq!(super::message::rcode(&r), Some(0));
        }
        assert!(super::flush::flush_system_cache());
    }
}
