//! Windows DNS istemci onbellegini temizler (`ipconfig /flushdns` ile ayni cagri).
//!
//! Sifreli DNS'e ulasilamadigi sirada sistem DNS'inden gelen yanitlar (engelli
//! sitelerde yanlis adres) Windows onbellegine yerlesir; sifreli DNS geri gelince ya
//! da motor acilinca bunlar silinmezse Discord gibi uygulamalar TTL bitene kadar
//! baglanamaz. Hata sessizce yok sayilir.

#[link(name = "dnsapi", kind = "raw-dylib")]
unsafe extern "system" {
    fn DnsFlushResolverCache() -> i32;
}

pub fn flush_system_cache() -> bool {
    // SAFETY: parametresiz, yan etkisi yalnizca onbellegi bosaltmak olan sistem cagrisi.
    unsafe { DnsFlushResolverCache() != 0 }
}
