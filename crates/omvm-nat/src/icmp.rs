//! The guest's ICMP: echo through ping sockets, the guest's errors for TCP flows, and the
//! ICMP errors that the gateway and the host return to the guest.

pub(crate) mod host_error;
mod ping;
pub(crate) use ping::Ping;

use crate::output::Output;
use crate::wire::{self, IcmpError, Packet, Quote};
use crate::{BATCH, ICMP, Nat, PING_FLOWS, PING_IDLE, UDP, external_ip};
use std::collections::hash_map::Entry;
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::os::fd::{AsFd, BorrowedFd};
use std::time::Instant;

/// Host errors quote the guest's datagram with this TTL; the original is not kept.
const QUOTED_TTL: u8 = 64;

impl Nat {
    pub(crate) fn icmp(&mut self, packet: &Packet<'_>, now: Instant) {
        if let Some((code, src, header)) = wire::tcp_unreachable(packet.payload) {
            self.guest_unreachable(code, src, header);
        } else if packet.dst == self.net.gateway {
            self.out.gateway_echo(packet.payload);
        } else if external_ip(packet.dst)
            && let Some(id) = wire::echo_request(packet.payload)
        {
            if self.net.allowed(packet.dst) {
                self.send_ping(packet, id, now);
            } else {
                self.reject(packet, IcmpError::PROHIBITED);
            }
        }
    }

    fn send_ping(&mut self, packet: &Packet<'_>, id: u16, now: Instant) {
        let expires = now + PING_IDLE;
        let full = self.pings.len() >= PING_FLOWS;
        let ping = match self.pings.entry(id) {
            Entry::Occupied(entry) => {
                let ping = entry.into_mut();
                ping.expires = expires;
                ping
            }
            Entry::Vacant(entry) => {
                let Some(Ok(ping)) = (!full).then(|| Ping::open(expires)) else {
                    return self.reject(packet, IcmpError::PROHIBITED);
                };
                entry.insert(ping)
            }
        };
        let result = ping.send(packet.dst, packet.payload, packet.ttl - 1, packet.df);
        self.track_idle(expires);
        if let Err(error) = result {
            self.send_failed(packet, &error);
        }
    }

    pub(crate) fn receive_ping(&mut self, id: u16, events: libc::c_short, buf: &mut [u8]) {
        let Some(ping) = self.pings.get(&id) else {
            return;
        };
        if events & libc::POLLERR != 0 {
            self.out
                .report_host_errors(ping.socket.as_fd(), ICMP, |header| {
                    header[4..6].copy_from_slice(&id.to_be_bytes())
                });
        }
        for _ in 0..BATCH {
            if self.out.backlogged() {
                break;
            }
            match ping.receive(id, buf) {
                Ok(Some((from, reply))) => self.out.echo_reply(from, reply),
                Ok(None) => {}
                Err(_) => break,
            }
        }
    }

    /// Answers a guest datagram with an ICMP error from the gateway, except for an ICMP
    /// error or a later fragment (RFC 1812 section 4.3.2.7).
    pub(crate) fn reject(&mut self, packet: &Packet<'_>, error: IcmpError) {
        if packet.offset == 0 && (packet.protocol != ICMP || packet.payload.first() == Some(&8)) {
            let quote = Quote::of(self.net.guest, packet);
            self.out.icmp_error(None, error, &quote);
        }
    }

    /// Reports a failed send of a guest datagram whose path the host knows to be broken.
    pub(crate) fn send_failed(&mut self, packet: &Packet<'_>, error: &io::Error) {
        let Some(code) = error.raw_os_error() else {
            return;
        };
        if let Some(error) = path_error(code) {
            self.reject(packet, error);
        }
        // Linux reports a datagram too big for the path through the error queue instead.
        #[cfg(target_os = "macos")]
        if code == libc::EMSGSIZE
            && let Some(mtu) = crate::sys::interface_mtu(packet.dst)
        {
            self.reject(packet, IcmpError::fragmentation_needed(mtu));
        }
    }
}

impl Output {
    /// Reports the host's queued ICMP errors for a socket's datagrams to the guest
    /// (RFC 5508 REQ-4), with `restore` putting the guest's port or identifier back into the
    /// quoted header. Returns whether there were any.
    pub(crate) fn report_host_errors(
        &mut self,
        fd: BorrowedFd<'_>,
        protocol: u8,
        restore: impl Fn(&mut [u8; 8]),
    ) -> bool {
        let net = self.net;
        let mut reported = false;
        host_error::drain(fd, protocol, |mut error| {
            restore(&mut error.header);
            let remote = SocketAddrV4::new(net.seen(*error.remote.ip()), error.remote.port());
            let quote = quote(net.guest, remote, protocol, &error.header);
            self.icmp_error(error.from.map(|ip| net.seen(ip)), error.icmp, &quote);
            reported = true;
        });
        reported
    }
}

/// The ICMP error for a host error that shows the path to be broken.
pub(crate) fn path_error(error: i32) -> Option<IcmpError> {
    match error {
        libc::ENETUNREACH => Some(IcmpError::NET_UNREACHABLE),
        libc::EHOSTUNREACH => Some(IcmpError::HOST_UNREACHABLE),
        libc::EACCES | libc::EPERM => Some(IcmpError::PROHIBITED),
        _ => None,
    }
}

/// The guest's datagram to `remote` as far as its first 8 transport bytes.
pub(crate) fn quote(
    guest: Ipv4Addr,
    remote: SocketAddrV4,
    protocol: u8,
    header: &[u8; 8],
) -> Quote<'_> {
    let len = if protocol == UDP {
        usize::from(u16::from_be_bytes([header[4], header[5]]))
    } else {
        header.len()
    };
    Quote {
        src: guest,
        dst: *remote.ip(),
        protocol,
        id: 0,
        ttl: QUOTED_TTL,
        len,
        data: header,
    }
}

pub(crate) fn transport_header(src: u16, dst: u16, rest: [u8; 4]) -> [u8; 8] {
    let [s0, s1] = src.to_be_bytes();
    let [d0, d1] = dst.to_be_bytes();
    [s0, s1, d0, d1, rest[0], rest[1], rest[2], rest[3]]
}
