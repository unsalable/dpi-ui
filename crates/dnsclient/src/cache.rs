//! Sinirli DNS onbellegi. En fazla `max` kayit; doluysa once suresi dolanlar, sonra
//! en eski kullanilanlarin onda biri atilir. Bellek ust siniri ~0.5 MB.

use std::collections::HashMap;
use std::time::{Duration, Instant};

pub const MIN_TTL: u32 = 30;
pub const MAX_TTL: u32 = 3600;
pub const NEGATIVE_TTL: u32 = 30;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct QueryFlags {
    pub checking_disabled: bool,
    pub authentic_data: bool,
    pub recursion_desired: bool,
    pub has_edns: bool,
    pub dnssec_ok: bool,
}

impl QueryFlags {
    pub fn recursive() -> Self {
        Self { recursion_desired: true, ..Self::default() }
    }

    /// EDNS secenekleri (ornegin ECS) istemciye ozgu yanit uretebilir.
    pub fn cacheable(q: &crate::message::Query) -> Option<Self> {
        if q.checking_disabled || q.has_edns_options || q.has_extra_additional || (q.has_edns && q.edns_version != 0) {
            return None;
        }
        Some(Self {
            checking_disabled: q.checking_disabled,
            authentic_data: q.authentic_data,
            recursion_desired: q.recursion_desired,
            has_edns: q.has_edns,
            dnssec_ok: q.dnssec_ok,
        })
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    name: Box<str>,
    qtype: u16,
    qclass: u16,
    flags: QueryFlags,
}

struct Entry {
    response: Box<[u8]>,
    expires: Instant,
    used: Instant,
}

pub struct Cache {
    map: HashMap<Key, Entry>,
    max: usize,
}

impl Cache {
    pub fn new(max: usize) -> Self {
        Self { map: HashMap::with_capacity(max.min(256)), max }
    }

    pub fn get(&mut self, name: &str, qtype: u16, qclass: u16, flags: QueryFlags, now: Instant) -> Option<Vec<u8>> {
        if flags.checking_disabled {
            return None;
        }
        let key = Key { name: name.into(), qtype, qclass, flags };
        match self.map.get_mut(&key) {
            Some(e) if e.expires > now => {
                e.used = now;
                Some(e.response.to_vec())
            }
            Some(_) => {
                self.map.remove(&key);
                None
            }
            None => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn put(&mut self, name: &str, qtype: u16, qclass: u16, flags: QueryFlags, response: &[u8], ttl: u32, now: Instant) {
        if flags.checking_disabled || response.len() > 4096 {
            return; // nadir buyuk yanitlar onbellegi sisirmesin
        }
        if self.map.len() >= self.max {
            self.map.retain(|_, e| e.expires > now);
        }
        if self.map.len() >= self.max {
            let mut by_age: Vec<(Instant, Key)> = self.map.iter().map(|(k, e)| (e.used, k.clone())).collect();
            by_age.sort_by_key(|(t, _)| *t);
            for (_, k) in by_age.into_iter().take((self.max / 10).max(1)) {
                self.map.remove(&k);
            }
        }
        let ttl = ttl.clamp(MIN_TTL, MAX_TTL);
        self.map.insert(
            Key { name: name.into(), qtype, qclass, flags },
            Entry { response: response.into(), expires: now + Duration::from_secs(ttl as u64), used: now },
        );
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn clear(&mut self) {
        self.map.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_checking_never_reads_or_writes_in_either_order() {
        let now = Instant::now();
        let normal = QueryFlags::recursive();
        let cd = QueryFlags { checking_disabled: true, ..normal };
        for cd_first in [false, true] {
            let mut cache = Cache::new(1);
            if cd_first {
                cache.put("a.example", 1, 1, cd, b"unchecked", 60, now);
                assert_eq!(cache.len(), 0);
                assert!(cache.get("a.example", 1, 1, normal, now).is_none());
            }
            cache.put("a.example", 1, 1, normal, b"checked", 60, now);
            assert!(cache.get("a.example", 1, 1, cd, now).is_none());
            cache.put("a.example", 1, 1, cd, b"unchecked", 60, now);
            assert_eq!(cache.get("a.example", 1, 1, normal, now).unwrap(), b"checked");
        }
    }

    #[test]
    fn isolates_ad_rd_edns_and_do_and_bypasses_options() {
        let now = Instant::now();
        let mut cache = Cache::new(10);
        let rd = QueryFlags::recursive();
        let edns = QueryFlags { has_edns: true, ..rd };
        let variants = [rd, QueryFlags::default(), QueryFlags { authentic_data: true, ..rd }, edns, QueryFlags { dnssec_ok: true, ..edns }];
        for (i, flags) in variants.into_iter().enumerate() {
            assert!(cache.get("a.example", 1, 1, flags, now).is_none());
            cache.put("a.example", 1, 1, flags, &[i as u8], 60, now);
        }
        for (i, flags) in variants.into_iter().enumerate() {
            assert_eq!(cache.get("a.example", 1, 1, flags, now).unwrap(), [i as u8]);
        }
        let mut q = crate::message::parse_query(&crate::message::tests::query("a.example", 1, Some(1232))).unwrap();
        assert_eq!(QueryFlags::cacheable(&q), Some(edns));
        q.has_edns_options = true;
        assert_eq!(QueryFlags::cacheable(&q), None);
        q.has_edns_options = false;
        q.checking_disabled = true;
        assert_eq!(QueryFlags::cacheable(&q), None);
    }

    #[test]
    fn bypasses_unknown_edns_versions_and_extra_records() {
        use crate::message::{parse_query, tests::query};

        let mut wire = query("a.example", 1, Some(1232));
        let version = wire.len() - 5;
        wire[version] = 1;
        let q = parse_query(&wire).unwrap();
        assert_eq!(q.edns_version, 1);
        assert_eq!(QueryFlags::cacheable(&q), None);

        for edns in [None, Some(1232)] {
            let mut wire = query("a.example", 1, edns);
            wire[11] += 1;
            wire.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 1, 1, 1, 1]);
            let q = parse_query(&wire).unwrap();
            assert!(q.has_extra_additional);
            assert_eq!(QueryFlags::cacheable(&q), None);
        }
    }

    #[test]
    fn expires_and_stays_bounded() {
        let flags = QueryFlags::recursive();
        let mut c = Cache::new(20);
        let t0 = Instant::now();
        c.put("a.example", 1, 1, flags, b"resp", 60, t0);
        assert_eq!(c.get("a.example", 1, 1, flags, t0 + Duration::from_secs(10)).as_deref(), Some(&b"resp"[..]));
        assert!(c.get("a.example", 28, 1, flags, t0).is_none());
        assert!(c.get("a.example", 1, 1, flags, t0 + Duration::from_secs(61)).is_none(), "suresi doldu");
        c.put("b.example", 1, 1, flags, b"x", 1, t0);
        assert!(c.get("b.example", 1, 1, flags, t0 + Duration::from_secs(20)).is_some(), "TTL en az 30 sn");
        for i in 0..100 {
            c.put(&format!("h{i}.example"), 1, 1, flags, b"x", 300, t0 + Duration::from_millis(i));
        }
        assert!(c.len() <= 20);
        assert!(c.get("h99.example", 1, 1, flags, t0 + Duration::from_secs(1)).is_some(), "en yeni kalir");
    }
}
