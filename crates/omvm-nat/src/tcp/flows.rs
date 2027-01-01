//! The guest's TCP flows: host connections for its SYNs and for forwarded ports.

use super::{Segment, TimeWait};
use crate::icmp::{path_error, quote, transport_header};
use crate::output::Output;
use crate::tcp::{self, ACK, Closed, PSH, RST, SYN, Seq, Tcp};
use crate::wire::{self, IcmpError, Packet, Quote};
use crate::{DNS_TCP_FLOWS, Flow, Nat, TCP, allocate, dns, external_ip};
use std::collections::{
    HashMap,
    hash_map::{Entry, OccupiedEntry},
};
use std::hash::{BuildHasher, RandomState};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Instant;

enum Event<'a> {
    Guest(Segment<'a>),
    Host {
        ready: libc::c_short,
        buffer: &'a mut [u8],
    },
}

impl Event<'_> {
    fn start() -> Self {
        Self::Host {
            ready: 0,
            buffer: &mut [],
        }
    }
}

enum Delivery {
    Direct,
    FlushAck,
    BatchAck,
}

impl Tcp {
    /// Drain even a closing flow: its final ACK or reset must reach the guest.
    fn drive(
        &mut self,
        event: Event<'_>,
        now: Instant,
        flow: Flow,
        out: &mut Output,
    ) -> Result<(), Closed> {
        let mut delivery = Delivery::Direct;
        let result = match event {
            Event::Guest(segment) => {
                if !self.endpoint.is_time_wait() {
                    delivery = if self.upstream.dns().is_none()
                        && !segment.payload.is_empty()
                        && segment.flags & !PSH == ACK
                    {
                        Delivery::BatchAck
                    } else {
                        Delivery::FlushAck
                    };
                }
                self.input(segment, now)
            }
            Event::Host { ready, buffer } => self.poll(ready, buffer, now),
        };
        self.drain(flow, out, delivery);
        result
    }

    fn drain(&mut self, flow: Flow, out: &mut Output, delivery: Delivery) {
        while let Some(reply) = self.endpoint.poll_transmit() {
            match delivery {
                Delivery::Direct => out.tcp(flow, reply),
                Delivery::FlushAck => out.batch_ack(flow, reply, false),
                Delivery::BatchAck => out.batch_ack(flow, reply, true),
            }
        }
    }
}

enum Rejection {
    Reset,
    Unreachable(IcmpError),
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
        let host_port = dest == self.net.gateway && self.host_tcp.contains(&dst);
        if host_port && packet.ttl <= 1 {
            return self.reject(packet, IcmpError::TTL_EXCEEDED);
        }
        let out = &mut self.out;
        let is_dns = self.net.is_dns(flow);
        let table = self.tcp.table(is_dns);
        if let Entry::Occupied(mut entry) = table.entry(flow) {
            let result = entry.get_mut().drive(Event::Guest(segment), now, flow, out);
            retire(entry, &mut self.time_wait, result);
            return;
        }
        if let Some(tcp) = self.time_wait.get_mut(&flow)
            && (segment.flags & (SYN | ACK) != SYN || !tcp.endpoint.accepts_reopen(segment.seq))
        {
            out.flush_ack();
            if tcp.drive(Event::Guest(segment), now, flow, out).is_err() {
                self.time_wait.remove(&flow);
            }
            return;
        }
        if segment.flags & RST != 0 {
            return;
        }
        out.flush_ack();
        let isn = isn(&self.isn_key, self.started, &self.time_wait, flow);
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
            Err(Unreachable(IcmpError::PROHIBITED))
        } else {
            let (target, local) = if host_port {
                (SocketAddrV4::new(Ipv4Addr::LOCALHOST, dst), 0)
            } else {
                (flow.peer, tcp_port(table, self.net.gateway, src))
            };
            Tcp::outbound(target.into(), local, segment, isn, self.net.mtu, now).map_err(|error| {
                match error.raw_os_error() {
                    Some(libc::ECONNREFUSED) => Reset,
                    code => Unreachable(code.and_then(path_error).unwrap_or(IcmpError::PROHIBITED)),
                }
            })
        };
        match started {
            Ok(mut tcp) => {
                // A new SYN reuses the ports of a flow in TIME_WAIT.
                self.time_wait.remove(&flow);
                if tcp.drive(Event::start(), now, flow, out).is_ok() {
                    table.insert(flow, tcp);
                }
            }
            Err(Unreachable(error)) => {
                out.icmp_error(None, error, &Quote::of(self.net.guest, packet))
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
        let result = tcp.drive(
            Event::Host {
                ready: events,
                buffer: buf,
            },
            now,
            flow,
            out,
        );
        if result.is_err()
            && let Some((error, syn)) = tcp.connect_error()
        {
            let mut failed = entry.remove();
            self.connect_failed(flow, &mut failed, error, syn);
        } else {
            retire(entry, &mut self.time_wait, result);
        }
    }

    /// Tells the guest why the host connection for its SYN at `syn` failed: with the host's
    /// ICMP error, an RST for a refusal, or a Destination Unreachable for a broken path.
    fn connect_failed(&mut self, flow: Flow, tcp: &mut Tcp, error: i32, syn: Seq) {
        let header = transport_header(flow.guest, flow.peer.port(), syn.0.to_be_bytes());
        // On Linux, the ICMP error that failed the connection is in the error queue.
        if let Some(fd) = tcp.host_fd()
            && self
                .out
                .report_host_errors(fd, TCP, |quoted| *quoted = header)
        {
            return;
        }
        if error == libc::ECONNREFUSED {
            tcp.endpoint.reset_and_close();
            tcp.drain(flow, &mut self.out, Delivery::Direct);
        } else if let Some(error) = path_error(error) {
            let quote = quote(self.net.guest, flow.peer, TCP, &header);
            self.out.icmp_error(None, error, &quote);
        }
    }

    /// Acts on the guest's Destination Unreachable for a TCP segment that the NAT sent.
    pub(crate) fn guest_unreachable(&mut self, code: u8, src: Ipv4Addr, header: [u8; 8]) {
        let flow = Flow {
            peer: SocketAddrV4::new(src, u16::from_be_bytes([header[0], header[1]])),
            guest: u16::from_be_bytes([header[2], header[3]]),
        };
        let seq = Seq(u32::from_be_bytes([
            header[4], header[5], header[6], header[7],
        ]));
        let table = self.tcp.table(self.net.is_dns(flow));
        if table
            .get_mut(&flow)
            .is_some_and(|tcp| tcp.endpoint.guest_unreachable(code, seq).is_err())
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
            if tcp.drive(Event::start(), now, flow, out).is_ok() {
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
fn isn(key: &RandomState, started: Instant, time_wait: &TimeWait, flow: Flow) -> Seq {
    let clock = (started.elapsed().as_micros() / 4) as u32;
    let isn = Seq(clock.wrapping_add(key.hash_one(flow) as u32));
    time_wait
        .get(&flow)
        .map_or(isn, |previous| previous.endpoint.reopen_isn(isn))
}

/// Drops a closed flow, or moves one entering TIME_WAIT out of the polled table.
fn retire(
    entry: OccupiedEntry<'_, Flow, Tcp>,
    time_wait: &mut TimeWait,
    result: Result<(), Closed>,
) {
    if result.is_err() {
        entry.remove();
    } else if entry.get().endpoint.is_time_wait() {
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
            let tcp = Tcp::outbound(target, local, syn, Seq(1), 65520, now).unwrap();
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
