//! The guest's UDP: one host socket per guest port, the gateway's DNS, and datagrams of
//! forwarded host ports.

use crate::icmp::host_error;
use crate::wire::{self, Packet};
use crate::{BATCH, Flow, MAX_FLOWS, Nat, UDP, UDP_IDLE, allocate, external_ip, sys};
use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::os::fd::AsRawFd;
use std::time::Instant;

/// The host socket of a guest UDP port for every destination (RFC 4787 REQ-1). It accepts
/// datagrams only from the endpoints that the port sent to (REQ-8 allows this
/// address and port-dependent filtering).
pub(crate) struct Udp {
    pub(crate) socket: UdpSocket,
    pub(crate) expires: Instant,
    path: Option<(u8, bool)>,
    /// Expiry of the mapping for each remote endpoint.
    peers: HashMap<SocketAddrV4, Instant>,
}

impl Udp {
    pub(crate) fn open(now: Instant) -> io::Result<Self> {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        sys::prepare_udp(&socket)?;
        host_error::watch(socket.as_raw_fd(), true)?;
        Ok(Self {
            socket,
            expires: now + UDP_IDLE,
            path: None,
            peers: HashMap::new(),
        })
    }

    fn refresh(&mut self, peer: SocketAddrV4, now: Instant) {
        if self.peers.len() >= MAX_FLOWS && !self.peers.contains_key(&peer) {
            self.peers.retain(|_, expires| now < *expires);
            if self.peers.len() >= MAX_FLOWS
                && let Some(oldest) = self.peers.iter().min_by_key(|(_, expires)| **expires)
            {
                let oldest = *oldest.0;
                self.peers.remove(&oldest);
            }
        }
        self.expires = now + UDP_IDLE;
        self.peers.insert(peer, self.expires);
    }

    fn allows(&self, peer: SocketAddrV4, now: Instant) -> bool {
        self.peers.get(&peer).is_some_and(|expires| now < *expires)
    }
}

/// A host peer of a forwarded UDP port, seen by the guest from a gateway port.
pub(crate) struct UdpForward {
    index: usize,
    peer: SocketAddr,
    pub(crate) expires: Instant,
}

impl Nat {
    pub(crate) fn udp_datagram(&mut self, packet: &Packet<'_>, now: Instant) {
        let Some((guest, port, data)) = wire::udp(self.net.guest, packet.dst, packet.payload)
        else {
            return;
        };
        let flow = Flow {
            peer: SocketAddrV4::new(packet.dst, port),
            guest,
        };
        let mut to = flow.peer;
        if packet.dst == self.net.gateway {
            if self.net.is_dns(flow) {
                if let Some(response) = self.dns_udp.submit(guest, data, now, crate::dns::resolvers)
                {
                    self.out.udp(flow, &response);
                }
                return;
            }
            if let Some(fwd) = self.udp_forwards.get_mut(&flow) {
                fwd.expires = now + UDP_IDLE;
                let _ = self.udp_listeners[fwd.index].socket.send_to(data, fwd.peer);
                return;
            }
            if !self.host_udp.contains(&port) {
                return self.reject(packet, [3, 3], [0; 4]);
            }
            if packet.ttl <= 1 {
                return self.reject(packet, [11, 0], [0; 4]);
            }
            to.set_ip(Ipv4Addr::LOCALHOST);
        } else if !external_ip(packet.dst) || port == 0 {
            return;
        } else if !self.udp.get(&guest).is_some_and(|udp| udp.allows(to, now))
            && !self.net.allowed(packet.dst)
        {
            return self.reject(packet, [3, 13], [0; 4]);
        }
        let udp = if let Some(udp) = self.udp.get_mut(&guest) {
            udp
        } else {
            let Ok(udp) = Udp::open(now) else {
                return self.reject(packet, [3, 13], [0; 4]);
            };
            // UDP has no close signal. Only scan for the oldest mapping under pressure.
            if self.udp.len() >= self.flow_limit
                && let Some((&oldest, _)) = self.udp.iter().min_by_key(|(_, u)| u.expires)
            {
                self.udp.remove(&oldest);
            }
            self.udp.entry(guest).or_insert(udp)
        };
        udp.refresh(to, now);
        if let Err(error) = sys::set_path(
            udp.socket.as_raw_fd(),
            &mut udp.path,
            packet.ttl - 1,
            packet.df,
        ) {
            return self.send_failed(packet, &error);
        }
        let mut sent = udp.socket.send_to(data, to);
        // Linux can return a previous peer's ICMP refusal before POLLERR is handled.
        // Report it against the original datagram and retry the unsent one once.
        if let Err(error) = &sent
            && error.kind() == io::ErrorKind::ConnectionRefused
            && self.report_udp_errors(guest)
        {
            sent = self.udp[&guest].socket.send_to(data, to);
        }
        if let Err(error) = sent {
            self.send_failed(packet, &error);
        }
    }

    pub(crate) fn receive_dns_reply(&mut self, key: u32, now: Instant, buf: &mut [u8]) {
        if let Some((guest, n)) = self.dns_udp.ready(key, now, buf) {
            let flow = Flow {
                peer: self.net.dns(),
                guest,
            };
            self.out.udp(flow, &buf[..n]);
        }
    }

    fn report_udp_errors(&mut self, port: u16) -> bool {
        let Some(udp) = self.udp.get(&port) else {
            return false;
        };
        self.report_host_errors(udp.socket.as_raw_fd(), UDP, |header| {
            header[..2].copy_from_slice(&port.to_be_bytes())
        })
    }

    pub(crate) fn receive_udp(
        &mut self,
        port: u16,
        events: libc::c_short,
        now: Instant,
        buf: &mut [u8],
    ) {
        if events & libc::POLLERR != 0 {
            self.report_udp_errors(port);
        }
        let Some(udp) = self.udp.get_mut(&port) else {
            return;
        };
        for _ in 0..BATCH {
            if self.out.backlogged() {
                break;
            }
            let Ok((n, SocketAddr::V4(peer))) = udp.socket.recv_from(buf) else {
                break;
            };
            if udp.allows(peer, now) {
                udp.refresh(peer, now);
                let peer = SocketAddrV4::new(self.net.seen(*peer.ip()), peer.port());
                self.out.udp(Flow { peer, guest: port }, &buf[..n]);
            }
        }
    }

    pub(crate) fn forward_udp(&mut self, index: usize, now: Instant, buf: &mut [u8]) {
        for _ in 0..BATCH {
            if self.out.backlogged() {
                break;
            }
            let fwd = &self.udp_listeners[index];
            let Ok((n, peer)) = fwd.socket.recv_from(buf) else {
                break;
            };
            let existing = self
                .udp_forwards
                .iter()
                .find_map(|(&flow, fwd)| (fwd.index == index && fwd.peer == peer).then_some(flow));
            let flow = if let Some(flow) = existing {
                flow
            } else if self.udp_forwards.len() < MAX_FLOWS
                && let Some(flow) = allocate(
                    &mut self.next_port,
                    self.net.gateway,
                    fwd.port,
                    &self.udp_forwards,
                    &self.host_udp,
                )
            {
                flow
            } else {
                continue;
            };
            self.udp_forwards.insert(
                flow,
                UdpForward {
                    index,
                    peer,
                    expires: now + UDP_IDLE,
                },
            );
            self.out.udp(flow, &buf[..n]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refreshing_a_udp_port_does_not_extend_other_peers() {
        let now = Instant::now();
        let first = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1000);
        let second = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1001);
        let mut udp = Udp::open(now).unwrap();
        udp.refresh(first, now);
        udp.refresh(second, now + UDP_IDLE / 2);
        assert!(!udp.allows(first, now + UDP_IDLE));
        assert!(udp.allows(second, now + UDP_IDLE));
        assert!(!udp.allows(second, udp.expires));
    }
}
