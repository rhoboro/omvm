//! `flows` routes connections; `Tcp` tracks one guest-facing connection.
//! `input` (receive.rs) handles guest segments; `poll` handles host readiness and timers.
//! The gateway can answer DNS questions before it needs a host socket.

mod flows;
mod receive;
mod recovery;
mod send;
mod socket;
#[cfg(test)]
mod tests;
mod time_wait;

use crate::dns::DnsTcp;
pub(crate) use flows::TcpFlows;
use recovery::{Congestion, Rto};
use socket::{HostSocket, prepare_stream};
use std::{
    cell::Cell,
    collections::VecDeque,
    io,
    net::{SocketAddr, TcpStream},
    os::fd::{AsRawFd, RawFd},
    time::{Duration, Instant},
};
pub(crate) use time_wait::TimeWait;

pub(crate) const FIN: u8 = 0x01;
pub(crate) const SYN: u8 = 0x02;
pub(crate) const RST: u8 = 0x04;
pub(crate) const PSH: u8 = 0x08;
pub(crate) const ACK: u8 = 0x10;
pub(crate) const URG: u8 = 0x20;

const MAX_BUFFER: usize = 256 * 1024;
// With the jumbo MTU, an unscaled window holds only one full segment.
const MAX_RECV_BUFFER: usize = 1024 * 1024;
const WINDOW_SCALE: u8 = 4;
// RFC 9293 section 3.8.3: give up after at least 100 s of retransmission, 3 min for a SYN.
const DATA_GIVE_UP: Duration = Duration::from_secs(100);
const SYN_GIVE_UP: Duration = Duration::from_secs(180);
const DNS_CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const TIME_WAIT: Duration = Duration::from_secs(60);
const INITIAL_PERSIST: Duration = Duration::from_secs(1);

#[derive(Clone, Copy)]
pub(crate) struct Segment<'a> {
    pub(crate) seq: u32,
    pub(crate) ack: u32,
    pub(crate) flags: u8,
    pub(crate) window: u16,
    pub(crate) mss: Option<u16>,
    pub(crate) window_scale: Option<u8>,
    /// With URG, the offset from `seq` of the octet after the urgent data (RFC 9293).
    pub(crate) urgent: u16,
    pub(crate) payload: &'a [u8],
}

pub(crate) type Reply<'a> = Segment<'a>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    AwaitHost,
    SynSent,
    AckWait,
    Established,
    Closing,
    TimeWait(Instant),
    Closed,
}

struct Flight {
    seq: u32,
    flags: u8,
    data: Vec<u8>,
    sent_at: Instant,
    // Karn's algorithm: retransmitted segments give no RTT sample.
    retransmitted: bool,
}

pub(crate) struct Tcp {
    host: Option<HostSocket>,
    phase: Phase,
    mtu: u16,
    mss: usize,
    iss: u32,
    snd_una: u32,
    snd_nxt: u32,
    rcv_nxt: u32,
    // Right edge of the window last advertised to the guest.
    rcv_adv: Cell<u32>,
    peer_window: usize,
    max_peer_window: usize,
    peer_scale: Option<u8>,
    snd_wl1: u32,
    snd_wl2: u32,
    persist_at: Option<Instant>,
    persist_interval: Duration,
    rto: Rto,
    rto_at: Option<Instant>,
    retransmitting_since: Option<Instant>,
    congestion: Congestion,
    // Host → guest: bytes awaiting a window, then segments awaiting an ACK.
    tx: VecDeque<u8>,
    flights: VecDeque<Flight>,
    // Guest → host: bytes not yet written to the host stream.
    rx: VecDeque<u8>,
    ahead: Option<(u32, Vec<u8>)>,
    socket_eof: bool,
    rx_fin: bool,
    peer_fin: bool,
    // The guest closed first, so our FIN leads to CLOSED instead of TIME_WAIT.
    passive_close: bool,
    // Last urgent octet of each direction not yet delivered (RFC 9293 section 3.8.5).
    rx_urgent: Option<u32>,
    tx_urgent: Option<u32>,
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
        Ok(Self::from_syn(syn, isn, mtu, Some(host), Phase::AwaitHost))
    }

    pub(crate) fn outbound_dns(
        targets: Vec<SocketAddr>,
        syn: Segment<'_>,
        isn: u32,
        mtu: u16,
        now: Instant,
    ) -> Self {
        // The gateway terminates TCP locally. Only non-local questions need a resolver.
        let mut tcp = Self::from_syn(syn, isn, mtu, None, Phase::AckWait);
        tcp.dns = Some(DnsTcp::new(targets, now));
        tcp
    }

    fn from_syn(
        syn: Segment<'_>,
        isn: u32,
        mtu: u16,
        host: Option<HostSocket>,
        phase: Phase,
    ) -> Self {
        let mut tcp = Self::new(host, isn, mtu, phase);
        tcp.mss = segment_mss(mtu, syn.mss);
        tcp.rcv_nxt = syn.seq.wrapping_add(1);
        tcp.rcv_adv.set(tcp.rcv_nxt);
        tcp.peer_window = syn.window as usize;
        tcp.peer_scale = syn.window_scale;
        tcp.snd_wl1 = syn.seq;
        tcp.snd_wl2 = syn.ack;
        tcp
    }

    pub(crate) fn inbound(stream: TcpStream, isn: u32, mtu: u16) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        stream.set_nodelay(true)?;
        prepare_stream(stream.as_raw_fd())?;
        Ok(Self::new(
            Some(HostSocket::connected(stream)),
            isn,
            mtu,
            Phase::SynSent,
        ))
    }

    fn new(host: Option<HostSocket>, isn: u32, mtu: u16, phase: Phase) -> Self {
        Self {
            host,
            phase,
            mtu,
            mss: receive_mss(mtu),
            iss: isn,
            snd_una: isn,
            snd_nxt: isn,
            rcv_nxt: 0,
            rcv_adv: Cell::new(0),
            peer_window: 0,
            max_peer_window: 0,
            peer_scale: None,
            snd_wl1: 0,
            snd_wl2: 0,
            persist_at: None,
            persist_interval: INITIAL_PERSIST,
            rto: Rto::default(),
            rto_at: None,
            retransmitting_since: None,
            congestion: Congestion::new(receive_mss(mtu)),
            tx: VecDeque::new(),
            flights: VecDeque::new(),
            rx: VecDeque::new(),
            ahead: None,
            socket_eof: false,
            rx_fin: false,
            peer_fin: false,
            passive_close: false,
            rx_urgent: None,
            tx_urgent: None,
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
        if !matches!(self.phase, Phase::Established | Phase::Closing) {
            return 0;
        }
        // poll reports ERR/HUP unconditionally. Omit the socket when neither
        // direction can progress, or a closed peer can keep waking the NAT.
        let mut events = 0;
        if !self.socket_eof && self.tx_room() != 0 {
            events |= libc::POLLIN | libc::POLLPRI;
        }
        if !self.rx.is_empty() {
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
        Some((self.connect_error?, self.rcv_nxt.wrapping_sub(1)))
    }

    /// Acts on a Destination Unreachable from the guest for the segment at `seq`: protocol
    /// and port unreachable are hard errors that abort a connection being opened (RFC 1122
    /// section 4.2.3.9). Returns whether the connection remains.
    pub(crate) fn guest_unreachable(&mut self, code: u8, seq: u32) -> bool {
        if self.phase == Phase::SynSent && seq == self.iss && matches!(code, 2 | 3) {
            self.phase = Phase::Closed;
        }
        self.phase != Phase::Closed
    }

    pub(crate) fn is_time_wait(&self) -> bool {
        matches!(self.phase, Phase::TimeWait(_))
    }

    /// RFC 1122 section 4.2.2.13: only a SYN beyond the old connection reopens it from TIME_WAIT.
    pub(crate) fn accepts_reopen(&self, seq: u32) -> bool {
        seq_after(seq, self.rcv_nxt)
    }

    /// Raises `isn` above every sequence number this connection used.
    pub(crate) fn reopen_isn(&self, isn: u32) -> u32 {
        if seq_after(isn, self.snd_nxt) {
            isn
        } else {
            self.snd_nxt.wrapping_add(1)
        }
    }

    fn connect_deadline(&self) -> Option<Instant> {
        self.host.as_ref()?.deadline
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        if let Phase::TimeWait(until) = self.phase {
            return Some(until);
        }
        [
            self.connect_deadline(),
            self.dns.as_ref().map(|dns| dns.idle_deadline),
            self.rto_at,
            self.persist_at,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub(crate) fn poll(
        &mut self,
        events: libc::c_short,
        bytes: &mut [u8],
        now: Instant,
        mut send: impl FnMut(Reply<'_>),
    ) -> bool {
        if self.phase == Phase::Closed {
            return false;
        }
        if let Phase::TimeWait(until) = self.phase {
            return now < until;
        }
        if self
            .dns
            .as_ref()
            .is_some_and(|dns| now >= dns.idle_deadline)
        {
            self.reset_and_close(&mut send);
            return false;
        }
        if let Some(host) = &mut self.host
            && let Err(error) = host.poll_connect(events, now)
        {
            if self.dns.is_none() {
                self.connect_error = Some(error);
                self.phase = Phase::Closed;
                return false;
            }
            self.host = None;
        }
        if self.phase == Phase::AwaitHost {
            if self.connect_deadline().is_some() {
                return true;
            }
            let _ = crate::icmp::host_error::watch(self.fd(), false);
            self.phase = Phase::AckWait;
        }
        if self.phase == Phase::AckWait && self.snd_nxt == self.iss {
            self.send_flight(SYN | ACK, Vec::new(), now, &mut send);
        } else if self.phase == Phase::SynSent && self.snd_nxt == self.iss {
            self.send_flight(SYN, Vec::new(), now, &mut send);
        }

        if self.rto_at.is_some_and(|at| now >= at) && !self.retransmission_timeout(now, &mut send) {
            self.phase = Phase::Closed;
            return false;
        }
        self.flush_guest_data(false, now, &mut send);
        if self.phase == Phase::Closed {
            return false;
        }
        self.oob_pending |= events & libc::POLLPRI != 0;
        if self.connect_deadline().is_none()
            && events & (libc::POLLIN | libc::POLLPRI | libc::POLLHUP | libc::POLLERR) != 0
            && matches!(self.phase, Phase::Established | Phase::Closing)
        {
            self.read_socket(bytes, now, &mut send);
            if self.phase == Phase::Closed {
                return false;
            }
            self.send_data(now, &mut send);
        }
        self.send_persist_probe(now, &mut send);
        self.finish_close(now);
        self.phase != Phase::Closed
    }

    /// For DNS, only complete, non-local questions enter `rx`. On connect
    /// failure the same bytes are still queued for the next resolver.
    fn flush_guest_data(
        &mut self,
        ack_needed: bool,
        now: Instant,
        send: &mut impl FnMut(Reply<'_>),
    ) {
        if self.host.is_none()
            && !self.rx.is_empty()
            && let Some(dns) = &mut self.dns
        {
            let Some(host) = dns.resolvers.find_map(|target| {
                HostSocket::connect(target, None, now + DNS_CONNECT_TIMEOUT).ok()
            }) else {
                self.reset_and_close(send);
                return;
            };
            self.host = Some(host);
        }
        self.flush_socket(ack_needed, send);
    }

    fn reset_and_close(&mut self, send: &mut impl FnMut(Reply<'_>)) {
        self.reset_reply(send);
        self.phase = Phase::Closed;
    }

    fn finish_close(&mut self, now: Instant) {
        if self.phase == Phase::Closing && self.flights.is_empty() && self.rx_fin {
            self.phase = if self.passive_close {
                Phase::Closed
            } else {
                Phase::TimeWait(now + TIME_WAIT)
            };
            self.host = None;
            self.rx = VecDeque::new();
            self.tx = VecDeque::new();
        }
    }

    fn tx_room(&self) -> usize {
        MAX_BUFFER
            .saturating_sub(self.tx.len() + self.dns.as_ref().map_or(0, |dns| dns.responses.len()))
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

/// The largest segment the guest can send us, announced in our SYN.
fn receive_mss(mtu: u16) -> usize {
    usize::from(mtu).saturating_sub(40).max(1)
}

/// The send MSS: 536 when the guest's SYN has no MSS option (RFC 9293 section 3.7.1).
fn segment_mss(mtu: u16, offered: Option<u16>) -> usize {
    receive_mss(mtu).min(usize::from(offered.unwrap_or(536)).max(1))
}

/// The RST for a segment that no connection takes, which must not carry RST itself
/// (RFC 9293 section 3.10.7.1).
pub(crate) fn reset(segment: &Segment<'_>) -> Reply<'static> {
    let (seq, ack, flags) = if segment.flags & ACK != 0 {
        (segment.ack, 0, RST)
    } else {
        let len = sequence_len(segment.flags, segment.payload.len());
        (0, segment.seq.wrapping_add(len), RST | ACK)
    };
    Reply {
        seq,
        ack,
        flags,
        window: 0,
        mss: None,
        window_scale: None,
        urgent: 0,
        payload: &[],
    }
}

fn sequence_len(flags: u8, payload_len: usize) -> u32 {
    payload_len as u32 + u32::from(flags & SYN != 0) + u32::from(flags & FIN != 0)
}

fn scale_window(window: u16, scale: Option<u8>) -> usize {
    usize::from(window) << scale.unwrap_or(0)
}

pub(crate) fn seq_after(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}
