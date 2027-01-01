//! Per-query, nonblocking UDP DNS forwarding.

use super::{hosts, wire};
use omvm_sansio_netstack::dns::{DnsCache, wire::OwnedQuery};
use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    os::fd::{AsFd, BorrowedFd},
    time::{Duration, Instant},
};

/// Maximum number of outstanding queries, with one socket each.
pub(crate) const MAX_DNS_UDP_FDS: usize = 32;
/// When to try the next resolver.
const SWITCH_TIMEOUT: Duration = Duration::from_secs(1);
/// When to give up on the last resolver, which may itself wait on slower servers.
const LAST_TIMEOUT: Duration = Duration::from_secs(5);

/// The guest's source port and DNS ID. Each pair has one outstanding query.
pub(crate) type QueryKey = (u16, u16);

pub(crate) struct DnsUdp {
    gateway: Ipv4Addr,
    queries: HashMap<QueryKey, Pending>,
    cache: DnsCache,
}

struct Pending {
    query: OwnedQuery,
    socket: UdpSocket,
    sent: Instant,
    fallback: Fallback,
}

enum Fallback {
    Untried(std::vec::IntoIter<SocketAddr>),
    /// `socket` is the last one: only now may a timeout drop the query.
    Exhausted,
}

impl Pending {
    fn deadline(&self) -> Instant {
        self.sent
            + match self.fallback {
                Fallback::Untried(_) => SWITCH_TIMEOUT,
                Fallback::Exhausted => LAST_TIMEOUT,
            }
    }

    /// Sends the query to the next resolver; false if none is left.
    fn switch(&mut self, now: Instant) -> bool {
        let Fallback::Untried(resolvers) = &mut self.fallback else {
            return false;
        };
        let Some(socket) = open_next(resolvers, self.query.bytes()) else {
            self.fallback = Fallback::Exhausted;
            return false;
        };
        self.socket = socket;
        self.sent = now;
        true
    }
}

impl DnsUdp {
    pub(crate) fn new(gateway: Ipv4Addr) -> Self {
        Self {
            gateway,
            queries: HashMap::new(),
            cache: DnsCache::default(),
        }
    }

    /// Returns an answer from /etc/hosts or the cache, or forwards the query.
    pub(crate) fn submit(
        &mut self,
        source_port: u16,
        bytes: &[u8],
        now: Instant,
        resolvers: impl FnOnce() -> Vec<SocketAddr>,
    ) -> Option<Vec<u8>> {
        let query = wire::Query::parse(bytes)?;
        if let Some(response) = hosts::answer(query, self.gateway, query.udp_limit()) {
            return Some(response);
        }
        if let Some(response) = self.cache.get(query, now) {
            return Some(response);
        }
        if self.queries.len() >= MAX_DNS_UDP_FDS || bytes.len() > crate::wire::MAX_UDP_PAYLOAD {
            return None;
        }
        let key = (source_port, query.id());
        if self.queries.contains_key(&key) {
            return None;
        }
        let mut resolvers = resolvers().into_iter();
        let socket = open_next(&mut resolvers, query.bytes())?;
        self.queries.insert(
            key,
            Pending {
                query: query.to_owned(),
                socket,
                sent: now,
                fallback: Fallback::Untried(resolvers),
            },
        );
        None
    }

    pub(crate) fn sockets(&self) -> impl Iterator<Item = (QueryKey, BorrowedFd<'_>)> + '_ {
        self.queries
            .iter()
            .map(|(&key, query)| (key, query.socket.as_fd()))
    }

    pub(crate) fn ready(
        &mut self,
        key: QueryKey,
        now: Instant,
        buf: &mut [u8],
    ) -> Option<(u16, usize)> {
        let pending = self.queries.get_mut(&key)?;
        let query = pending.query.as_query();
        match pending.socket.recv(buf) {
            Ok(length) if self.cache.accept(query, &buf[..length], now) => {
                self.queries.remove(&key);
                Some((key.0, length))
            }
            Ok(_) => None,
            Err(error) if crate::sys::retryable(&error) => None,
            Err(_) => {
                if !pending.switch(now) {
                    self.queries.remove(&key);
                }
                None
            }
        }
    }

    pub(crate) fn tick(&mut self, now: Instant) {
        // Without another resolver, `switch` moves the deadline to that of the last one.
        self.queries.retain(|_, query| {
            now < query.deadline() || query.switch(now) || now < query.deadline()
        });
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.queries.values().map(Pending::deadline).min()
    }
}

fn open_next(resolvers: &mut impl Iterator<Item = SocketAddr>, bytes: &[u8]) -> Option<UdpSocket> {
    resolvers.find_map(|resolver| {
        let local = if resolver.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        };
        let socket = UdpSocket::bind(local).ok()?;
        crate::sys::prepare_udp(&socket).ok()?;
        socket.connect(resolver).ok()?;
        socket.send(bytes).ok()?;
        Some(socket)
    })
}

#[cfg(test)]
mod tests {
    use super::{DnsUdp, LAST_TIMEOUT, SWITCH_TIMEOUT};
    use std::{
        net::{Ipv4Addr, SocketAddr, UdpSocket},
        time::{Duration, Instant},
    };

    fn query() -> Vec<u8> {
        let mut bytes = vec![0x12, 0x34, 0x01, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        bytes.extend_from_slice(&[1, b'a', 0, 0, 1, 0, 1]);
        bytes
    }

    fn resolver() -> (UdpSocket, SocketAddr) {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let addr = socket.local_addr().unwrap();
        (socket, addr)
    }

    fn check_response(relay: &mut DnsUdp, resolver: UdpSocket, port: u16, now: Instant) {
        let mut buffer = [0; 65535];
        let (length, peer) = resolver.recv_from(&mut buffer).unwrap();
        assert_eq!(&buffer[..length], query());
        let mut response = buffer[..length].to_vec();
        response[2] |= 0x80;
        resolver.send_to(&response, peer).unwrap();

        let (key, fd) = relay.sockets().next().unwrap();
        crate::tests::wait_readable(fd);
        let (guest, length) = relay.ready(key, now, &mut buffer).unwrap();
        assert_eq!(guest, port);
        assert_eq!(&buffer[..length], response);
        assert_eq!(relay.deadline(), None);
    }

    #[test]
    fn submits_once_for_identical_retransmit_and_delivers_response() {
        let (resolver, address) = resolver();
        let now = Instant::now();
        let request = query();
        let mut relay = DnsUdp::new(Ipv4Addr::new(10, 0, 2, 2));
        relay.submit(53000, &request, now, || vec![address]);
        relay.submit(53000, &request, now + SWITCH_TIMEOUT, || vec![address]);
        assert_eq!(relay.sockets().count(), 1);

        check_response(&mut relay, resolver, 53000, now);
    }

    #[test]
    fn timeout_falls_back_and_returns_actual_secondary_response() {
        let (dead_primary, primary_addr) = resolver();
        drop(dead_primary);
        let (secondary, secondary_addr) = resolver();
        let now = Instant::now();
        let request = query();
        let mut relay = DnsUdp::new(Ipv4Addr::new(10, 0, 2, 2));
        relay.submit(53001, &request, now, || vec![primary_addr, secondary_addr]);
        let (key, _) = relay.sockets().next().unwrap();
        relay.tick(now + SWITCH_TIMEOUT);
        assert_eq!(relay.sockets().next().unwrap().0, key);
        check_response(&mut relay, secondary, 53001, now + SWITCH_TIMEOUT);
    }

    #[test]
    fn the_last_resolver_may_answer_after_the_switch_timeout() {
        let (resolver, address) = resolver();
        let now = Instant::now();
        let mut relay = DnsUdp::new(Ipv4Addr::new(10, 0, 2, 2));
        relay.submit(53002, &query(), now, || vec![address]);
        relay.tick(now + SWITCH_TIMEOUT);
        assert_eq!(relay.deadline(), Some(now + LAST_TIMEOUT));
        check_response(&mut relay, resolver, 53002, now + SWITCH_TIMEOUT);
    }

    #[test]
    fn the_last_resolver_times_out() {
        let (_resolver, address) = resolver();
        let now = Instant::now();
        let mut relay = DnsUdp::new(Ipv4Addr::new(10, 0, 2, 2));
        relay.submit(53003, &query(), now, || vec![address]);
        relay.tick(now + SWITCH_TIMEOUT);
        relay.tick(now + LAST_TIMEOUT);
        assert_eq!(relay.deadline(), None);
    }
}
