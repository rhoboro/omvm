//! Socket-based IPv4 NAT for one guest. The VM worker supplies an Ethernet socket.
//!
//! [`Nat::new`] binds the forwarded ports. [`Nat::run`] in `poll.rs` drives both directions:
//! - Guest frames enter `Nat::input` here. `omvm_sansio_netstack::wire` decodes them, then `dispatch_ipv4`
//!   routes each packet to `tcp/flows.rs`, `udp.rs` or `icmp.rs`.
//! - `tcp.rs` drives `omvm_sansio_netstack::tcp` with guest segments, host bytes and timers.
//!   `output` builds replies,
//!   coalesces TCP acknowledgments and queues frames when the guest NIC is full.
//!
//! The gateway handles DNS locally. `dns` shares parsing, hosts lookup and resolver
//! selection between transports; only UDP caches answers.
mod dns;
mod icmp;
mod output;
mod poll;
mod sys;
mod tcp;
#[cfg(test)]
mod tests;
mod udp;
use omvm_sansio_netstack::{ICMP, TCP, UDP, wire};

use dns::DnsUdp;
use icmp::Ping;
use output::Output;
use std::collections::{HashMap, HashSet};
use std::hash::RandomState;
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, UdpSocket};
use std::os::unix::net::UnixDatagram;
use std::time::{Duration, Instant};
use tcp::{TcpFlows, TimeWait};
use udp::{Udp, UdpForwards};
use wire::{IcmpError, Packet, Reassembler};

pub(crate) const MAX_FLOWS: usize = 1024;
const DNS_TCP_FLOWS: usize = 16;
const PING_FLOWS: usize = 64;
/// RFC 4787 REQ-5 recommends at least five minutes.
const UDP_IDLE: Duration = Duration::from_secs(300);
/// RFC 5508 REQ-2 requires at least 60 seconds.
const PING_IDLE: Duration = Duration::from_secs(60);
const BATCH: usize = 32;

pub use omvm_sansio_model::ports::{HostPort, PortMapping, Protocol};

/// Guest addresses are static: no DHCP, router advertisements, or control API.
#[derive(Clone, Copy)]
pub struct Network {
    pub guest: Ipv4Addr,
    pub gateway: Ipv4Addr,
    pub mac: [u8; 6],
    pub mtu: u16,
}

impl Network {
    fn dns(&self) -> SocketAddrV4 {
        SocketAddrV4::new(self.gateway, 53)
    }

    fn is_dns(&self, flow: Flow) -> bool {
        flow.peer == self.dns()
    }

    /// Whether a new flow may go to external `ip`: not the host's or the guest's own address.
    fn allowed(&self, ip: Ipv4Addr) -> bool {
        ip != self.guest && !sys::is_host_address(ip)
    }

    /// The address of host peer `ip` in the guest: the host's loopback is the gateway.
    fn seen(&self, ip: Ipv4Addr) -> Ipv4Addr {
        if ip.is_loopback() { self.gateway } else { ip }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct Flow {
    peer: SocketAddrV4,
    guest: u16,
}

struct Forward<T> {
    socket: T,
    port: u16,
}

pub struct Nat {
    out: Output,
    net: Network,
    tcp_listeners: Vec<Forward<TcpListener>>,
    udp_listeners: Vec<Forward<UdpSocket>>,
    /// Ports of the host's 127.0.0.1 that the guest reaches at the gateway.
    host_tcp: HashSet<u16>,
    host_udp: HashSet<u16>,
    tcp: TcpFlows,
    time_wait: TimeWait,
    // Keyed by guest port.
    udp: HashMap<u16, Udp>,
    udp_forwards: UdpForwards,
    idle_deadline: Option<Instant>,
    dns_udp: DnsUdp,
    flow_limit: usize,
    // Keyed by guest echo identifier.
    pings: HashMap<u16, Ping>,
    fragments: Reassembler,
    // RFC 6528 ISN generation: a secret hash of the flow plus a 4 us clock.
    isn_key: RandomState,
    started: Instant,
    next_port: u16,
}

impl Nat {
    /// Bind all forwards before announcing readiness. A failed bind rolls back all earlier binds.
    pub fn new(
        frames: UnixDatagram,
        net: Network,
        mappings: &[PortMapping],
        host_ports: &[HostPort],
    ) -> io::Result<Self> {
        frames.set_nonblocking(true)?;
        let flow_limit = flow_limit(mappings.len())?;
        let mut tcp_listeners = Vec::new();
        let mut udp_listeners = Vec::new();
        for &PortMapping { host, guest } in mappings {
            let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, host.number);
            if host.protocol == Protocol::Udp {
                let socket = UdpSocket::bind(addr).map_err(|e| bind_error(addr, "UDP", e))?;
                sys::prepare_udp(&socket)?;
                udp_listeners.push(Forward {
                    socket,
                    port: guest,
                });
            } else {
                let socket = TcpListener::bind(addr).map_err(|e| bind_error(addr, "TCP", e))?;
                socket.set_nonblocking(true)?;
                tcp_listeners.push(Forward {
                    socket,
                    port: guest,
                });
            }
        }
        let host_ports = |protocol| {
            let ports = host_ports.iter().filter(|port| port.protocol == protocol);
            ports.map(|port| port.number).collect()
        };
        Ok(Self {
            out: Output::new(frames, net),
            net,
            tcp_listeners,
            udp_listeners,
            host_tcp: host_ports(Protocol::Tcp),
            host_udp: host_ports(Protocol::Udp),
            tcp: TcpFlows::default(),
            time_wait: TimeWait::default(),
            udp: HashMap::new(),
            udp_forwards: UdpForwards::default(),
            idle_deadline: None,
            dns_udp: DnsUdp::new(net.gateway),
            flow_limit,
            pings: HashMap::new(),
            fragments: Reassembler::default(),
            isn_key: RandomState::new(),
            started: Instant::now(),
            next_port: 49152,
        })
    }

    fn input(&mut self, bytes: &[u8], now: Instant) {
        if bytes.get(6..12) != Some(&self.net.mac) {
            return;
        }
        if let Some(reply) = wire::arp(bytes, self.net.guest) {
            self.out.arp(&reply);
            return;
        }
        let Some(packet) = wire::parse(bytes, self.net.guest) else {
            return;
        };
        // Forwarding takes one hop (RFC 1812 section 5.3.1).
        if packet.ttl <= 1 && packet.dst != self.net.gateway && external_ip(packet.dst) {
            self.reject(&packet, IcmpError::TTL_EXCEEDED);
            return;
        }
        if packet.offset != 0 || packet.more {
            if let Some(whole) = self.fragments.push(packet, now) {
                self.dispatch_ipv4(&whole.packet(), now);
            }
        } else {
            self.dispatch_ipv4(&packet, now);
        }
    }

    fn dispatch_ipv4(&mut self, packet: &Packet<'_>, now: Instant) {
        let dest = packet.dst;
        match packet.protocol {
            TCP => self.tcp_segment(packet, now),
            UDP => self.udp_datagram(packet, now),
            ICMP => self.icmp(packet, now),
            _ if dest == self.net.gateway => self.reject(packet, IcmpError::PROTOCOL_UNREACHABLE),
            _ if external_ip(dest) => self.reject(packet, IcmpError::PROHIBITED),
            _ => {}
        }
    }
}

fn bind_error(addr: SocketAddrV4, protocol: &str, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("listen {protocol} {addr}: {error}"))
}

/// A free gateway port for a forwarded flow, apart from `host_ports`.
fn allocate<T>(
    next: &mut u16,
    gateway: Ipv4Addr,
    guest: u16,
    flows: &HashMap<Flow, T>,
    host_ports: &HashSet<u16>,
) -> Option<Flow> {
    (49152..=u16::MAX).find_map(|_| {
        let port = *next;
        *next = next.checked_add(1).unwrap_or(49152);
        let flow = Flow {
            peer: SocketAddrV4::new(gateway, port),
            guest,
        };
        (!flows.contains_key(&flow) && !host_ports.contains(&port)).then_some(flow)
    })
}

/// Leave separate room for ordinary TCP/UDP, DNS, ping, and the forwarded listeners.
fn flow_limit(listeners: usize) -> io::Result<usize> {
    let reserved = listeners + dns::MAX_DNS_UDP_FDS + DNS_TCP_FLOWS + PING_FLOWS + 16;
    #[cfg(target_os = "macos")]
    let reserved = reserved + dns::DESCRIPTORS;
    let wanted = (reserved + 2 * MAX_FLOWS) as libc::rlim_t;
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes one rlimit.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let candidate = libc::rlimit {
        rlim_cur: wanted.min(limit.rlim_max),
        rlim_max: limit.rlim_max,
    };
    if limit.rlim_cur < candidate.rlim_cur
        // SAFETY: setrlimit only reads `candidate`.
        && unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &candidate) } == 0
    {
        limit = candidate;
    }
    let available = limit.rlim_cur.min(wanted) as usize;
    let flows = available.saturating_sub(reserved) / 2;
    if flows == 0 {
        return Err(io::Error::other("not enough host descriptors for NAT"));
    }
    Ok(flows)
}

fn external_ip(ip: Ipv4Addr) -> bool {
    !(ip.is_loopback()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.octets()[0] == 0
        || ip.is_broadcast())
}
