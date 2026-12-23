//! Sifreli DNS istemcisi. Isletim sistemine bagli degil: Windows servisi yakalanan
//! sorgulari, Mac motoru proxy'nin acacagi adlari bununla cozer.

pub mod cache;
pub mod doh;
pub mod failover;
pub mod message;
pub mod ping;
