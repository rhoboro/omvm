//! Bridges the guest TCP state machine to nonblocking host streams and gateway DNS.
mod flows;
mod socket;
#[cfg(test)]
mod tests;
mod time_wait;

use crate::dns::DnsTcp;
pub(crate) use flows::TcpFlows;
pub(crate) use omvm_sansio_netstack::tcp::{
    ACK, MAX_BUFFER, PSH, RST, Reply, SYN, Segment, reset, seq_after,
};
use omvm_sansio_netstack::tcp::{Input, Tcp as Endpoint};
use socket::{HostSocket, prepare_stream};
use std::{
    io,
    net::{Ipv4Addr, SocketAddr, TcpStream},
    os::fd::{AsRawFd, RawFd},
    time::{Duration, Instant},
};
pub(crate) use time_wait::TimeWait;

const DNS_CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) struct Tcp {
    endpoint: Endpoint,
    host: Option<HostSocket>,
    // The host signalled urgent data that has not been located in its stream yet.
    oob_pending: bool,
    // Why the host connection attempt failed.
    connect_error: Option<i32>,
    dns: Option<DnsTcp>,
}

impl Tcp {
    /// Connects from host port `local`, or a new one if it is 0.
    pub(crate) fn outbound(
        target: SocketAddr,
        local: u16,
        syn: Segment<'_>,
        isn: u32,
        mtu: u16,
        now: Instant,
    ) -> io::Result<Self> {
        let host = HostSocket::connect(target, Some(local), now + CONNECT_TIMEOUT)?;
        Ok(Self::new(Some(host), Endpoint::passive(syn, isn, mtu)))
    }

    pub(crate) fn outbound_dns(
        targets: Vec<SocketAddr>,
        gateway: Ipv4Addr,
        syn: Segment<'_>,
        isn: u32,
        mtu: u16,
        now: Instant,
    ) -> Self {
        // The gateway terminates TCP locally. Only non-local questions need a resolver.
        let mut tcp = Self::new(None, Endpoint::framed(syn, isn, mtu));
        tcp.dns = Some(DnsTcp::new(targets, gateway, now));
        tcp
    }

    pub(crate) fn inbound(stream: TcpStream, isn: u32, mtu: u16) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        stream.set_nodelay(true)?;
        prepare_stream(stream.as_raw_fd())?;
        Ok(Self::new(
            Some(HostSocket::connected(stream)),
            Endpoint::active(isn, mtu),
        ))
    }

    fn new(host: Option<HostSocket>, endpoint: Endpoint) -> Self {
        Self {
            endpoint,
            host,
            oob_pending: false,
            connect_error: None,
            dns: None,
        }
    }

    pub(crate) fn events(&self) -> libc::c_short {
        let Some(host) = &self.host else { return 0 };
        if host.deadline.is_some() {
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
        Some(self.host.as_ref()?.stream.local_addr().ok()?.port())
    }

    /// The error of a failed host connection attempt and the sequence number of the
    /// guest's SYN.
    pub(crate) fn connect_error(&self) -> Option<(i32, u32)> {
        Some((
            self.connect_error?,
            self.endpoint.next_receive().wrapping_sub(1),
        ))
    }

    fn connect_deadline(&self) -> Option<Instant> {
        self.host.as_ref()?.deadline
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        if self.endpoint.is_time_wait() {
            return self.endpoint.deadline();
        }
        [
            self.connect_deadline(),
            self.dns.as_ref().map(|dns| dns.idle_deadline),
            self.endpoint.deadline(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub(crate) fn input(&mut self, segment: Segment<'_>, now: Instant) -> bool {
        match self.endpoint.input(segment, now) {
            Input::Closed => return false,
            Input::Handled => return true,
            Input::Flush { framed } => {
                if let Some(dns) = &mut self.dns {
                    if segment.has_data_or_fin() {
                        dns.refresh(now);
                    }
                    let (rx, tx) = self.endpoint.framed_buffers();
                    if !dns.receive_requests(framed, rx, tx)
                        || (self.endpoint.peer_finished() && !dns.requests.is_empty())
                    {
                        self.endpoint.reset_and_close();
                        return false;
                    }
                    self.endpoint.reserve_received(dns.requests.len());
                }
                if !self.flush_guest_data(now) {
                    return false;
                }
            }
        }
        self.finish(now, true)
    }

    pub(crate) fn poll(&mut self, events: libc::c_short, bytes: &mut [u8], now: Instant) -> bool {
        if self.endpoint.is_time_wait() {
            return self.deadline().is_some_and(|until| now < until);
        }
        if self
            .dns
            .as_ref()
            .is_some_and(|dns| now >= dns.idle_deadline)
        {
            self.endpoint.reset_and_close();
            return false;
        }
        let connecting = self.connect_deadline().is_some();
        if let Some(host) = &mut self.host
            && let Err(error) = host.poll_connect(events, now)
        {
            if self.dns.is_none() {
                self.connect_error = Some(error);
                return false;
            }
            self.host = None;
        }
        if self.dns.is_none() && self.connect_deadline().is_none() && connecting {
            let _ = crate::icmp::host_error::watch(self.fd(), false);
            self.endpoint.connected();
        }
        match self.endpoint.poll(now) {
            Input::Closed => return false,
            Input::Handled => return true,
            Input::Flush { .. } => {}
        }
        if !self.flush_guest_data(now) {
            return false;
        }
        self.oob_pending |= events & libc::POLLPRI != 0;
        let read = self.connect_deadline().is_none()
            && events & (libc::POLLIN | libc::POLLPRI | libc::POLLHUP | libc::POLLERR) != 0
            && self.endpoint.can_transfer();
        if read && !self.read_socket(bytes, now) {
            return false;
        }
        self.finish(now, read)
    }

    fn finish(&mut self, now: Instant, send_data: bool) -> bool {
        let open = self.endpoint.finish(now, send_data);
        if self.endpoint.is_time_wait() {
            self.host = None;
        }
        open
    }

    /// For DNS, only complete, non-local questions enter `rx`. On connect
    /// failure the same bytes are still queued for the next resolver.
    fn flush_guest_data(&mut self, now: Instant) -> bool {
        if self.host.is_none()
            && !self.endpoint.received().0.is_empty()
            && let Some(dns) = &mut self.dns
        {
            let Some(host) = dns.resolvers.find_map(|target| {
                HostSocket::connect(target, None, now + DNS_CONNECT_TIMEOUT).ok()
            }) else {
                self.endpoint.reset_and_close();
                return false;
            };
            self.host = Some(host);
        }
        self.flush_socket()
    }

    fn tx_room(&self) -> usize {
        self.endpoint
            .tx_room()
            .saturating_sub(self.dns.as_ref().map_or(0, |dns| dns.responses.len()))
    }

    fn fd(&self) -> RawFd {
        self.host
            .as_ref()
            .expect("socket I/O needs a host connection")
            .stream
            .as_raw_fd()
    }
}

impl AsRawFd for Tcp {
    fn as_raw_fd(&self) -> RawFd {
        self.host
            .as_ref()
            .map_or(-1, |host| host.stream.as_raw_fd())
    }
}
