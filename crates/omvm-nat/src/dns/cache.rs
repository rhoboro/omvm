//! Answers repeated UDP DNS queries from earlier responses until their TTLs expire.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

const MAX_ENTRIES: usize = 256;

#[derive(Default)]
pub(super) struct DnsCache {
    entries: HashMap<Vec<u8>, Entry>,
}

struct Entry {
    response: Vec<u8>,
    ttls: Vec<usize>,
    stored: Instant,
    expires: Instant,
}

impl DnsCache {
    /// Returns a stored response with the query's ID and name case, and TTLs reduced by its age.
    pub(super) fn get(&self, query: &[u8], question_len: usize, now: Instant) -> Option<Vec<u8>> {
        let entry = self.entries.get(&key(query, question_len))?;
        if now >= entry.expires {
            return None;
        }
        let mut response = entry.response.clone();
        response[..2].copy_from_slice(&query[..2]);
        response[12..question_len].copy_from_slice(&query[12..question_len]);
        let age = now.duration_since(entry.stored).as_secs() as u32;
        for &at in &entry.ttls {
            let ttl = u32::from_be_bytes(response[at..at + 4].try_into().unwrap());
            response[at..at + 4].copy_from_slice(&ttl.saturating_sub(age).to_be_bytes());
        }
        Some(response)
    }

    /// Stores a complete NOERROR or NXDOMAIN response that `response_matches` accepted.
    pub(super) fn insert(
        &mut self,
        query: &[u8],
        question_len: usize,
        response: &[u8],
        now: Instant,
    ) {
        let flags = u16::from_be_bytes([response[2], response[3]]);
        if flags & 0x0200 != 0 || !matches!(flags & 0x000f, 0 | 3) {
            return;
        }
        let mut response = response.to_vec();
        let Some((ttls, min)) = crate::dns::wire::record_ttls(question_len, &mut response) else {
            return;
        };
        if min == 0 {
            return;
        }
        if self.entries.len() >= MAX_ENTRIES {
            self.entries.retain(|_, entry| now < entry.expires);
            if self.entries.len() >= MAX_ENTRIES {
                return;
            }
        }
        self.entries.insert(
            key(query, question_len),
            Entry {
                response,
                ttls,
                stored: now,
                expires: now + Duration::from_secs(u64::from(min)),
            },
        );
    }
}

/// The query without its ID, with the name in lowercase.
fn key(query: &[u8], question_len: usize) -> Vec<u8> {
    let mut key = query[2..].to_vec();
    key[10..question_len - 6].make_ascii_lowercase();
    key
}

#[cfg(test)]
mod tests {
    use super::DnsCache;
    use std::time::{Duration, Instant};

    fn query(id: u16, name: &[u8]) -> Vec<u8> {
        let mut msg = id.to_be_bytes().to_vec();
        msg.extend_from_slice(&[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]);
        msg.push(name.len() as u8);
        msg.extend_from_slice(name);
        msg.extend_from_slice(&[0, 0, 1, 0, 1]);
        msg
    }

    fn answer(query: &[u8], flags: u16, ttl: u32) -> Vec<u8> {
        let mut msg = query.to_vec();
        msg[2..4].copy_from_slice(&flags.to_be_bytes());
        msg[6..8].copy_from_slice(&1u16.to_be_bytes());
        msg[10..12].copy_from_slice(&1u16.to_be_bytes());
        msg.extend_from_slice(&[0xc0, 0x0c, 0, 1, 0, 1]);
        msg.extend_from_slice(&ttl.to_be_bytes());
        msg.extend_from_slice(&[0, 4, 192, 0, 2, 1]);
        // OPT: its TTL field holds EDNS flags and stays unchanged.
        msg.extend_from_slice(&[0, 0, 41, 0x04, 0xd0, 0, 0, 0x80, 0, 0, 0]);
        msg
    }

    /// A response with no answer and an SOA record in the authority section.
    fn negative(query: &[u8], flags: u16, ttl: u32, minimum: u32) -> Vec<u8> {
        let mut msg = query.to_vec();
        msg[2..4].copy_from_slice(&flags.to_be_bytes());
        msg[8..10].copy_from_slice(&1u16.to_be_bytes());
        msg.extend_from_slice(&[0xc0, 0x0c, 0, 6, 0, 1]);
        msg.extend_from_slice(&ttl.to_be_bytes());
        msg.extend_from_slice(&[0, 26, 1, b'n', 0, 1, b'h', 0]);
        msg.extend_from_slice(&[0; 16]);
        msg.extend_from_slice(&minimum.to_be_bytes());
        msg
    }

    fn question_len(query: &[u8]) -> usize {
        crate::dns::wire::question(query).unwrap().len()
    }

    #[test]
    fn answers_with_the_query_id_and_case_and_aged_ttls_until_expiry() {
        let now = Instant::now();
        let first = query(1, b"Example");
        let response = answer(&first, 0x8180, 60);
        let mut cache = DnsCache::default();
        cache.insert(&first, question_len(&first), &response, now);

        let second = query(2, b"eXAMPLE");
        let later = now + Duration::from_secs(10);
        let cached = cache.get(&second, question_len(&second), later).unwrap();
        let mut expected = response.clone();
        expected[..question_len(&second)].copy_from_slice(&second);
        expected[2..4].copy_from_slice(&0x8180u16.to_be_bytes());
        expected[6..8].copy_from_slice(&1u16.to_be_bytes());
        expected[10..12].copy_from_slice(&1u16.to_be_bytes());
        let ttl = question_len(&second) + 6;
        expected[ttl..ttl + 4].copy_from_slice(&50u32.to_be_bytes());
        assert_eq!(cached, expected);
        assert!(crate::dns::wire::response_matches(
            crate::dns::wire::question(&second).unwrap(),
            &cached
        ));

        let expired = now + Duration::from_secs(60);
        assert!(cache.get(&second, question_len(&second), expired).is_none());
    }

    #[test]
    fn skips_truncated_failed_and_uncacheable_responses() {
        let now = Instant::now();
        let q = query(1, b"a");
        let mut cache = DnsCache::default();
        for response in [
            answer(&q, 0x8380, 60), // TC
            answer(&q, 0x8182, 60), // SERVFAIL
            answer(&q, 0x8180, 0),
        ] {
            cache.insert(&q, question_len(&q), &response, now);
            assert!(cache.get(&q, question_len(&q), now).is_none());
        }
        let mut nodata = negative(&q, 0x8180, 60, 60);
        nodata[8..10].copy_from_slice(&0u16.to_be_bytes());
        nodata[10..12].copy_from_slice(&1u16.to_be_bytes()); // The SOA outside the authority section.
        cache.insert(&q, question_len(&q), &nodata, now);
        assert!(cache.get(&q, question_len(&q), now).is_none());
        assert!(cache.get(&query(1, b"b"), question_len(&q), now).is_none());
    }

    #[test]
    fn cname_needs_a_target_answer_or_a_negative_ttl() {
        let now = Instant::now();
        let q = query(1, b"a");
        let mut cache = DnsCache::default();
        let mut alias = q.clone();
        alias[2..4].copy_from_slice(&0x8180u16.to_be_bytes());
        alias[7] = 1;
        // a CNAME b, TTL 3600.
        alias.extend_from_slice(b"\xc0\x0c\x00\x05\x00\x01\x00\x00\x0e\x10\x00\x03\x01b\x00");
        cache.insert(&q, q.len(), &alias, now);
        assert!(
            cache
                .get(&q, q.len(), now + Duration::from_secs(3599))
                .is_none()
        );

        let mut nodata = alias.clone();
        nodata[9] = 1;
        nodata.extend_from_slice(&negative(&q, 0x8180, 300, 60)[q.len()..]);
        cache.insert(&q, q.len(), &nodata, now);
        assert!(
            cache
                .get(&q, q.len(), now + Duration::from_secs(59))
                .is_some()
        );
        assert!(
            cache
                .get(&q, q.len(), now + Duration::from_secs(60))
                .is_none()
        );

        let mut positive = alias;
        positive[7] = 2;
        let answer_start = positive.len();
        let target = (answer_start - 3) as u8;
        positive.extend_from_slice(&[0xc0, target]);
        positive.extend_from_slice(&[0, 1, 0, 1, 0, 0, 0, 120, 0, 4, 192, 0, 2, 1]);
        let mut cache = DnsCache::default();
        let mut unrelated = positive.clone();
        unrelated[answer_start + 1] = 12; // A for a, not the CNAME target.
        cache.insert(&q, q.len(), &unrelated, now);
        assert!(cache.get(&q, q.len(), now).is_none());
        cache.insert(&q, q.len(), &positive, now);
        assert_eq!(cache.get(&q, q.len(), now), Some(positive));
    }

    #[test]
    fn negative_responses_live_for_the_smaller_of_soa_ttl_and_minimum() {
        let now = Instant::now();
        let q = query(1, b"a");
        let ttl = question_len(&q) + 6;
        let mut cache = DnsCache::default();
        cache.insert(&q, question_len(&q), &negative(&q, 0x8183, 300, 60), now);
        let later = now + Duration::from_secs(10);
        let cached = cache.get(&q, question_len(&q), later).unwrap();
        assert_eq!(cached[ttl..ttl + 4], 50u32.to_be_bytes());
        assert!(
            cache
                .get(&q, question_len(&q), now + Duration::from_secs(60))
                .is_none()
        );
    }
}
