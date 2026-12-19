//! Per-query, nonblocking UDP DNS forwarding.

use super::{cache::DnsCache, hosts, wire};
use std::{
    collections::HashMap,
    io,
    net::{SocketAddr, UdpSocket},
    os::fd::{AsRawFd, RawFd},
    time::{Duration, Instant},
};

/// Maximum number of outstanding queries, with one socket each.
pub(crate) const MAX_DNS_UDP_FDS: usize = 32;
// The macOS system resolver may wait on slower servers, as for a VPN.
const RESOLVER_TIMEOUT: Duration =
    Duration::from_secs(if cfg!(target_os = "macos") { 5 } else { 1 });

#[derive(Default)]
pub(crate) struct DnsUdp {
    queries: HashMap<u32, Query>,
    cache: DnsCache,
}

struct Query {
    bytes: Vec<u8>,
    question_end: usize,
    resolvers: std::vec::IntoIter<SocketAddr>,
    socket: UdpSocket,
    deadline: Instant,
}

impl DnsUdp {
    /// Returns an answer from /etc/hosts or the cache, or forwards the query.
    pub(crate) fn submit(
        &mut self,
        source_port: u16,
        bytes: &[u8],
        now: Instant,
    ) -> Option<Vec<u8>> {
        self.submit_with_resolvers(source_port, bytes, now, super::resolvers)
    }

    fn submit_with_resolvers(
        &mut self,
        source_port: u16,
        bytes: &[u8],
        now: Instant,
        resolvers: impl FnOnce() -> Vec<SocketAddr>,
    ) -> Option<Vec<u8>> {
        let question = wire::question(bytes)?;
        if let Some(response) = hosts::answer(question) {
            return Some(response);
        }
        if let Some(response) = self.cache.get(bytes, question.len(), now) {
            return Some(response);
        }
        if self.queries.len() >= MAX_DNS_UDP_FDS || bytes.len() > crate::wire::MAX_UDP_PAYLOAD {
            return None;
        }
        // One outstanding DNS transaction per guest source port and DNS ID.
        let key =
            (u32::from(source_port) << 16) | u32::from(u16::from_be_bytes([bytes[0], bytes[1]]));
        if self.queries.contains_key(&key) {
            return None;
        }
        let mut resolvers = resolvers().into_iter();
        let socket = open_next(&mut resolvers, bytes)?;
        self.queries.insert(
            key,
            Query {
                bytes: bytes.to_vec(),
                question_end: question.len(),
                resolvers,
                socket,
                deadline: now + RESOLVER_TIMEOUT,
            },
        );
        None
    }

    pub(crate) fn sockets(&self) -> impl Iterator<Item = (u32, RawFd)> + '_ {
        self.queries
            .iter()
            .map(|(&key, query)| (key, query.socket.as_raw_fd()))
    }

    pub(crate) fn ready(&mut self, key: u32, now: Instant, buf: &mut [u8]) -> Option<(u16, usize)> {
        let query = self.queries.get_mut(&key)?;
        match query.socket.recv(buf) {
            Ok(length)
                if wire::response_matches(&query.bytes[..query.question_end], &buf[..length]) =>
            {
                self.cache
                    .insert(&query.bytes, query.question_end, &buf[..length], now);
                self.queries.remove(&key);
                Some(((key >> 16) as u16, length))
            }
            Ok(_) => None,
            Err(error) if crate::sys::retryable(&error) => None,
            Err(_) => {
                if !retry(query, now) {
                    self.queries.remove(&key);
                }
                None
            }
        }
    }

    pub(crate) fn tick(&mut self, now: Instant) {
        self.queries
            .retain(|_, query| now < query.deadline || retry(query, now));
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.queries.values().map(|query| query.deadline).min()
    }
}

fn open_next(resolvers: &mut impl Iterator<Item = SocketAddr>, bytes: &[u8]) -> Option<UdpSocket> {
    resolvers.find_map(|resolver| {
        let socket = open_udp(resolver).ok()?;
        socket.send(bytes).ok()?;
        Some(socket)
    })
}

fn open_udp(target: SocketAddr) -> io::Result<UdpSocket> {
    let local = if target.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = UdpSocket::bind(local)?;
    crate::sys::prepare_udp(&socket)?;
    socket.connect(target)?;
    Ok(socket)
}

fn retry(query: &mut Query, now: Instant) -> bool {
    let Some(socket) = open_next(&mut query.resolvers, &query.bytes) else {
        return false;
    };
    query.socket = socket;
    query.deadline = now + RESOLVER_TIMEOUT;
    true
}

#[cfg(test)]
mod tests {
    use super::{DnsUdp, RESOLVER_TIMEOUT};
    use std::{
        net::{Ipv4Addr, SocketAddr, UdpSocket},
        thread,
        time::{Duration, Instant},
    };

    fn query() -> Vec<u8> {
        let mut bytes = vec![0x12, 0x34, 0x01, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        bytes.extend_from_slice(&[1, b'a', 0, 0, 1, 0, 1]);
        bytes
    }

    fn answer(mut bytes: Vec<u8>) -> Vec<u8> {
        bytes[2] |= 0x80;
        bytes
    }

    fn local_addr(socket: &UdpSocket) -> SocketAddr {
        socket.local_addr().unwrap()
    }

    #[test]
    fn submits_once_for_identical_retransmit_and_delivers_response() {
        let resolver = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        resolver
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let address = local_addr(&resolver);
        let responder = thread::spawn(move || {
            let mut buf = [0; 512];
            let (length, peer) = resolver.recv_from(&mut buf).unwrap();
            resolver
                .send_to(&answer(buf[..length].to_vec()), peer)
                .unwrap();
        });

        let now = Instant::now();
        let request = query();
        let mut relay = DnsUdp::default();
        relay.submit_with_resolvers(53000, &request, now, || vec![address]);
        relay.submit_with_resolvers(53000, &request, now + RESOLVER_TIMEOUT, || vec![address]);
        assert_eq!(relay.sockets().count(), 1);

        let (key, _) = relay.sockets().next().unwrap();
        let mut buffer = [0; 65535];
        let result = (0..100).find_map(|_| {
            let result = relay.ready(key, now, &mut buffer);
            if result.is_none() {
                thread::sleep(Duration::from_millis(2));
            }
            result
        });
        let (port, length) = result.unwrap();
        assert_eq!(port, 53000);
        assert_eq!(&buffer[..length], answer(request).as_slice());
        assert_eq!(relay.deadline(), None);
        responder.join().unwrap();
    }

    #[test]
    fn timeout_falls_back_and_returns_actual_secondary_response() {
        let dead_primary = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let primary_addr = local_addr(&dead_primary);
        drop(dead_primary);

        let secondary = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        secondary
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let secondary_addr = local_addr(&secondary);
        let responder = thread::spawn(move || {
            let mut buf = [0; 512];
            let (length, peer) = secondary.recv_from(&mut buf).unwrap();
            let response = answer(buf[..length].to_vec());
            secondary.send_to(&response, peer).unwrap();
            response
        });

        let now = Instant::now();
        let request = query();
        let mut relay = DnsUdp::default();
        relay.submit_with_resolvers(53001, &request, now, || vec![primary_addr, secondary_addr]);
        let (key, _) = relay.sockets().next().unwrap();
        relay.tick(now + RESOLVER_TIMEOUT);

        let mut buffer = [0; 65535];
        let result = (0..100).find_map(|_| {
            let result = relay.ready(key, now + RESOLVER_TIMEOUT, &mut buffer);
            if result.is_none() {
                thread::sleep(Duration::from_millis(2));
            }
            result
        });
        let (port, length) = result.unwrap();
        assert_eq!(port, 53001);
        assert_eq!(&buffer[..length], responder.join().unwrap().as_slice());
        assert_eq!(relay.deadline(), None);
    }
}
