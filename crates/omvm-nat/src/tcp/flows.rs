//! The guest's TCP flows: host connections for its SYNs and for forwarded ports.

use super::TimeWait;
use crate::icmp::{quote, transport_header, unreachable_code};
use crate::tcp::{self, ACK, PSH, RST, SYN, Tcp};
use crate::wire::{self, Packet, Quote};
use crate::{DNS_TCP_FLOWS, Flow, Nat, TCP, allocate, dns, external_ip};
use std::collections::{
    HashMap,
    hash_map::{Entry, OccupiedEntry},
};
use std::hash::{BuildHasher, RandomState};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::os::fd::AsRawFd;
use std::time::Instant;

enum Rejection {
    Reset,
    Unreachable(u8),
}

/// Flows to the gateway's DNS port have their own table, so they never take an ordinary
/// flow's slot.
#[derive(Default)]
pub(crate) struct TcpFlows {
    pub(crate) ordinary: HashMap<Flow, Tcp>,
    dns: HashMap<Flow, Tcp>,
}

impl TcpFlows {
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&Flow, &Tcp)> {
        self.ordinary.iter().chain(&self.dns)
    }

    fn table(&mut self, is_dns: bool) -> &mut HashMap<Flow, Tcp> {
        if is_dns {
            &mut self.dns
        } else {
            &mut self.ordinary
        }
    }
}

impl Nat {
    pub(crate) fn tcp_segment(&mut self, packet: &Packet<'_>, now: Instant) {
        let dest = packet.dst;
        let Some((src, dst, segment)) = wire::tcp(self.net.guest, dest, packet.payload) else {
            return;
        };
        let flow = Flow {
            peer: SocketAddrV4::new(dest, dst),
            guest: src,
        };
        let out = &mut self.out;
        let is_dns = self.net.is_dns(flow);
        let table = self.tcp.table(is_dns);
        if let Entry::Occupied(mut entry) = table.entry(flow) {
            let batch_ack = !is_dns && !segment.payload.is_empty() && segment.flags & !PSH == ACK;
            let open = entry
                .get_mut()
                .input(segment, now, |reply| out.batch_ack(flow, reply, batch_ack));
            retire(entry, &mut self.time_wait, open);
            return;
        }
        if let Some(tcp) = self.time_wait.get_mut(&flow)
            && (segment.flags & (SYN | ACK) != SYN || !tcp.accepts_reopen(segment.seq))
        {
            out.flush_ack();
            if !tcp.input(segment, now, |reply| out.tcp(flow, reply)) {
                self.time_wait.remove(&flow);
            }
            return;
        }
        if segment.flags & RST != 0 {
            return;
        }
        out.flush_ack();
        let isn = isn(&self.isn_key, self.started, &self.time_wait, flow);
        let host_port = dest == self.net.gateway && self.host_tcp.contains(&dst);
        use Rejection::{Reset, Unreachable};
        let started = if segment.flags & (SYN | ACK) != SYN {
            Err(Reset)
        } else if is_dns {
            if table.len() < DNS_TCP_FLOWS {
                Ok(Tcp::outbound_dns(
                    dns::resolvers(),
                    self.net.gateway,
                    segment,
                    isn,
                    self.net.mtu,
                    now,
                ))
            } else {
                Err(Reset)
            }
        } else if dst == 0 || (dest == self.net.gateway && !host_port) {
            Err(Reset)
        } else if !external_ip(dest) {
            return;
        } else if table.len() >= self.flow_limit || (!host_port && !self.net.allowed(dest)) {
            Err(Unreachable(13))
        } else {
            let (target, local) = if host_port {
                (SocketAddrV4::new(Ipv4Addr::LOCALHOST, dst), 0)
            } else {
                (flow.peer, tcp_port(table, self.net.gateway, src))
            };
            Tcp::outbound(target.into(), local, segment, isn, self.net.mtu, now).map_err(|error| {
                match error.raw_os_error() {
                    Some(libc::ECONNREFUSED) => Reset,
                    code => Unreachable(code.and_then(unreachable_code).unwrap_or(13)),
                }
            })
        };
        match started {
            Ok(mut tcp) => {
                // A new SYN reuses the ports of a flow in TIME_WAIT.
                self.time_wait.remove(&flow);
                if tcp.poll(0, &mut [], now, |reply| out.tcp(flow, reply)) {
                    table.insert(flow, tcp);
                }
            }
            Err(Unreachable(code)) => {
                out.icmp_error(None, [3, code], [0; 4], &Quote::of(self.net.guest, packet))
            }
            Err(Reset) => out.tcp(flow, tcp::reset(&segment)),
        }
    }

    pub(crate) fn poll_tcp(
        &mut self,
        flow: Flow,
        events: libc::c_short,
        buf: &mut [u8],
        now: Instant,
    ) {
        let out = &mut self.out;
        let table = self.tcp.table(self.net.is_dns(flow));
        let Entry::Occupied(mut entry) = table.entry(flow) else {
            return;
        };
        let tcp = entry.get_mut();
        let open = tcp.poll(events, buf, now, |reply| out.tcp(flow, reply));
        if !open && let Some((error, syn)) = tcp.connect_error() {
            let failed = entry.remove();
            self.connect_failed(flow, &failed, error, syn);
        } else {
            retire(entry, &mut self.time_wait, open);
        }
    }

    /// Tells the guest why the host connection for its SYN at `syn` failed: with the host's
    /// ICMP error, an RST for a refusal, or a Destination Unreachable for a broken path.
    fn connect_failed(&mut self, flow: Flow, tcp: &Tcp, error: i32, syn: u32) {
        let header = transport_header(flow.guest, flow.peer.port(), syn.to_be_bytes());
        // On Linux, the ICMP error that failed the connection is in the error queue.
        if self.report_host_errors(tcp.as_raw_fd(), TCP, |quoted| *quoted = header) {
            return;
        }
        if error == libc::ECONNREFUSED {
            tcp.reset_reply(&mut |reply| self.out.tcp(flow, reply));
        } else if let Some(code) = unreachable_code(error) {
            let quote = quote(self.net.guest, flow.peer, TCP, &header);
            self.out.icmp_error(None, [3, code], [0; 4], &quote);
        }
    }

    /// Acts on the guest's Destination Unreachable for a TCP segment that the NAT sent.
    pub(crate) fn guest_unreachable(&mut self, code: u8, src: Ipv4Addr, header: [u8; 8]) {
        let flow = Flow {
            peer: SocketAddrV4::new(src, u16::from_be_bytes([header[0], header[1]])),
            guest: u16::from_be_bytes([header[2], header[3]]),
        };
        let seq = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
        let table = self.tcp.table(self.net.is_dns(flow));
        if table
            .get_mut(&flow)
            .is_some_and(|tcp| !tcp.guest_unreachable(code, seq))
        {
            table.remove(&flow);
        }
    }

    pub(crate) fn accept_tcp(&mut self, index: usize, now: Instant) {
        let flows = &mut self.tcp.ordinary;
        for _ in 0..crate::BATCH {
            let fwd = &self.tcp_listeners[index];
            let Ok((socket, _)) = fwd.socket.accept() else {
                break;
            };
            if flows.len() >= self.flow_limit {
                continue;
            }
            let Some(flow) = allocate(
                &mut self.next_port,
                self.net.gateway,
                fwd.port,
                flows,
                &self.host_tcp,
            ) else {
                continue;
            };
            let isn = isn(&self.isn_key, self.started, &self.time_wait, flow);
            let Ok(mut tcp) = Tcp::inbound(socket, isn, self.net.mtu) else {
                continue;
            };
            let out = &mut self.out;
            if tcp.poll(0, &mut [], now, |reply| out.tcp(flow, reply)) {
                self.time_wait.remove(&flow);
                flows.insert(flow, tcp);
            }
        }
    }
}

/// The host port of a guest port's outbound TCP connections, or 0 for a new one (RFC 5382
/// REQ-1).
fn tcp_port(tcp: &HashMap<Flow, Tcp>, gateway: Ipv4Addr, guest: u16) -> u16 {
    tcp.iter()
        .filter(|(flow, _)| flow.guest == guest && *flow.peer.ip() != gateway)
        .find_map(|(_, tcp)| tcp.local_port())
        .unwrap_or(0)
}

/// An RFC 6528 initial sequence number, above every sequence number of a connection that
/// this flow reopens from TIME_WAIT (RFC 1122 section 4.2.2.13).
fn isn(key: &RandomState, started: Instant, time_wait: &TimeWait, flow: Flow) -> u32 {
    let clock = (started.elapsed().as_micros() / 4) as u32;
    let isn = clock.wrapping_add(key.hash_one(flow) as u32);
    time_wait
        .get(&flow)
        .map_or(isn, |previous| previous.reopen_isn(isn))
}

/// Drops a closed flow, or moves one entering TIME_WAIT out of the polled table.
fn retire(entry: OccupiedEntry<'_, Flow, Tcp>, time_wait: &mut TimeWait, open: bool) {
    if !open {
        entry.remove();
    } else if entry.get().is_time_wait() {
        time_wait.insert(*entry.key(), entry.remove());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{SocketAddr, TcpListener};

    #[test]
    fn outbound_tcp_from_one_guest_port_shares_its_host_port() {
        let gateway = Ipv4Addr::new(10, 0, 2, 2);
        let listeners: Vec<_> = (0..2)
            .map(|_| TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap())
            .collect();
        let syn = crate::tests::segment(1, 0, SYN, &[]);
        let mut flows = HashMap::new();
        let now = Instant::now();
        for listener in &listeners {
            let target = listener.local_addr().unwrap();
            let local = tcp_port(&flows, gateway, 5000);
            let tcp = Tcp::outbound(target, local, syn, 1, 65520, now).unwrap();
            let SocketAddr::V4(peer) = target else {
                unreachable!()
            };
            flows.insert(Flow { peer, guest: 5000 }, tcp);
        }
        let ports: Vec<_> = listeners
            .iter()
            .map(|listener| listener.accept().unwrap().1.port())
            .collect();
        assert_eq!(ports[0], ports[1]);
        assert_eq!(tcp_port(&flows, gateway, 5001), 0);
    }
}
