//! Bridges the guest TCP state machine to nonblocking host streams and gateway DNS.
mod flows;
mod socket;
#[cfg(test)]
mod tests;
mod time_wait;

use crate::dns::DnsTcp;
pub(crate) use flows::TcpFlows;
pub(crate) use omvm_sansio_netstack::tcp::{
    ACK, Closed, MAX_BUFFER, PSH, RST, SYN, Segment, Seq, reset,
};
use omvm_sansio_netstack::tcp::{Input, Tcp as Endpoint};
use socket::{Connect, HostSocket, prepare_stream};
use std::{
    io,
    net::{Ipv4Addr, SocketAddr, TcpStream},
    os::fd::{AsFd, BorrowedFd},
    time::{Duration, Instant},
};
pub(crate) use time_wait::TimeWait;

const DNS_CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) struct Tcp {
    endpoint: Endpoint,
    upstream: Upstream,
    // The host signalled urgent data that has not been located in its stream yet.
    oob_pending: bool,
}

/// Where the guest's data goes.
enum Upstream {
    Host(HostSocket),
    /// The gateway terminates TCP. Only non-local questions need a resolver.
    Dns {
        dns: DnsTcp,
        resolver: Option<HostSocket>,
    },
    /// TIME_WAIT holds no host resources.
    Released,
}

impl Upstream {
    fn host(&self) -> Option<&HostSocket> {
        match self {
            Self::Host(host) => Some(host),
            Self::Dns { resolver, .. } => resolver.as_ref(),
            Self::Released => None,
        }
    }

    fn dns(&self) -> Option<&DnsTcp> {
        match self {
            Self::Dns { dns, .. } => Some(dns),
            Self::Host(_) | Self::Released => None,
        }
    }
}

impl Tcp {
    /// Connects from host port `local`, or a new one if it is 0.
    pub(crate) fn outbound(
        target: SocketAddr,
        local: u16,
        syn: Segment<'_>,
        isn: Seq,
        mtu: u16,
        now: Instant,
    ) -> io::Result<Self> {
        let host = HostSocket::connect(target, Some(local), now + CONNECT_TIMEOUT)?;
        Ok(Self::new(
            Upstream::Host(host),
            Endpoint::passive(syn, isn, mtu),
        ))
    }

    pub(crate) fn outbound_dns(
        targets: Vec<SocketAddr>,
        gateway: Ipv4Addr,
        syn: Segment<'_>,
        isn: Seq,
        mtu: u16,
        now: Instant,
    ) -> Self {
        let upstream = Upstream::Dns {
            dns: DnsTcp::new(targets, gateway, now),
            resolver: None,
        };
        Self::new(upstream, Endpoint::framed(syn, isn, mtu))
    }

    pub(crate) fn inbound(stream: TcpStream, isn: Seq, mtu: u16) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        stream.set_nodelay(true)?;
        prepare_stream(stream.as_fd())?;
        Ok(Self::new(
            Upstream::Host(HostSocket::connected(stream)),
            Endpoint::active(isn, mtu),
        ))
    }

    fn new(upstream: Upstream, endpoint: Endpoint) -> Self {
        Self {
            endpoint,
            upstream,
            oob_pending: false,
        }
    }

    pub(crate) fn events(&self) -> libc::c_short {
        let Some(host) = self.upstream.host() else {
            return 0;
        };
        if host.connect_deadline().is_some() {
            return libc::POLLOUT;
        }
        if !self.endpoint.can_transfer() {
            return 0;
        }
        // poll reports ERR/HUP unconditionally. Omit the socket when neither
        // direction can progress, or a closed peer can keep waking the NAT.
        let mut events = 0;
        if self.tx_room() != 0 {
            events |= libc::POLLIN | libc::POLLPRI;
        }
        if !self.endpoint.received().0.is_empty() {
            events |= libc::POLLOUT;
        }
        events
    }

    pub(crate) fn local_port(&self) -> Option<u16> {
        Some(self.upstream.host()?.stream.local_addr().ok()?.port())
    }

    /// The error of a failed host connection attempt and the sequence number of the
    /// guest's SYN.
    pub(crate) fn connect_error(&self) -> Option<(i32, Seq)> {
        match self.upstream.host()?.connect {
            Connect::Failed { errno } => Some((errno, self.endpoint.next_receive() - 1)),
            Connect::Pending { .. } | Connect::Done => None,
        }
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        if self.endpoint.is_time_wait() {
            return self.endpoint.deadline();
        }
        [
            self.upstream.host().and_then(HostSocket::connect_deadline),
            self.upstream.dns().map(|dns| dns.idle_deadline),
            self.endpoint.deadline(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub(crate) fn input(&mut self, segment: Segment<'_>, now: Instant) -> Result<(), Closed> {
        match self.endpoint.input(segment, now)? {
            Input::Handled => return Ok(()),
            Input::Flush { framed } => {
                if let Upstream::Dns { dns, .. } = &mut self.upstream {
                    if segment.has_data_or_fin() {
                        dns.refresh(now);
                    }
                    let (rx, tx) = self.endpoint.framed_buffers();
                    if !dns.receive_requests(framed, rx, tx)
                        || (self.endpoint.peer_finished() && !dns.requests.is_empty())
                    {
                        self.endpoint.reset_and_close();
                        return Err(Closed);
                    }
                    self.endpoint.reserve_received(dns.requests.len());
                }
                self.flush_guest_data(now)?;
            }
        }
        self.finish(now, true)
    }

    pub(crate) fn poll(
        &mut self,
        events: libc::c_short,
        bytes: &mut [u8],
        now: Instant,
    ) -> Result<(), Closed> {
        if self.endpoint.is_time_wait() {
            return match self.deadline() {
                Some(until) if now < until => Ok(()),
                _ => Err(Closed),
            };
        }
        if self
            .upstream
            .dns()
            .is_some_and(|dns| now >= dns.idle_deadline)
        {
            self.endpoint.reset_and_close();
            return Err(Closed);
        }
        match &mut self.upstream {
            Upstream::Host(host) if host.connect_deadline().is_some() => {
                match host.poll_connect(events, now) {
                    Connect::Pending { .. } => {}
                    Connect::Done => {
                        let _ = crate::icmp::host_error::watch(host.stream.as_fd(), false);
                        self.endpoint.connected();
                    }
                    Connect::Failed { .. } => return Err(Closed),
                }
            }
            Upstream::Dns { resolver, .. } => {
                if let Some(host) = resolver
                    && let Connect::Failed { .. } = host.poll_connect(events, now)
                {
                    *resolver = None;
                }
            }
            Upstream::Host(_) | Upstream::Released => {}
        }
        match self.endpoint.poll(now)? {
            Input::Handled => return Ok(()),
            Input::Flush { .. } => {}
        }
        self.flush_guest_data(now)?;
        self.oob_pending |= events & libc::POLLPRI != 0;
        let read = self.upstream.host().is_some_and(HostSocket::is_connected)
            && events & (libc::POLLIN | libc::POLLPRI | libc::POLLHUP | libc::POLLERR) != 0
            && self.endpoint.can_transfer();
        if read {
            self.read_socket(bytes, now)?;
        }
        self.finish(now, read)
    }

    fn finish(&mut self, now: Instant, send_data: bool) -> Result<(), Closed> {
        self.endpoint.finish(now, send_data)?;
        if self.endpoint.is_time_wait() {
            self.upstream = Upstream::Released;
        }
        Ok(())
    }

    /// For DNS, only complete, non-local questions enter `rx`. On connect
    /// failure the same bytes are still queued for the next resolver.
    fn flush_guest_data(&mut self, now: Instant) -> Result<(), Closed> {
        if let Upstream::Dns {
            dns,
            resolver: resolver @ None,
        } = &mut self.upstream
            && !self.endpoint.received().0.is_empty()
        {
            let Some(host) = dns.resolvers.find_map(|target| {
                HostSocket::connect(target, None, now + DNS_CONNECT_TIMEOUT).ok()
            }) else {
                self.endpoint.reset_and_close();
                return Err(Closed);
            };
            *resolver = Some(host);
        }
        self.flush_socket()
    }

    fn tx_room(&self) -> usize {
        self.endpoint
            .tx_room()
            .saturating_sub(self.upstream.dns().map_or(0, |dns| dns.responses.len()))
    }

    pub(crate) fn host_fd(&self) -> Option<BorrowedFd<'_>> {
        Some(self.upstream.host()?.stream.as_fd())
    }
}
