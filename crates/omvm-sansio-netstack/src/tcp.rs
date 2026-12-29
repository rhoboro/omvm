//! Guest TCP endpoint. Supply a segment with `input` or advance timers with `poll`.
//! On `Flush`, drain `received` with `consume`, then call `acknowledge_received`.
//! Queue application bytes and call `finish` to advance the send and close state.
//! Drain `poll_transmit` after each turn, including resets and early returns,
//! before supplying another segment or timer. Payloads borrow the retransmission queue.
mod receive;
mod recovery;
mod send;
#[cfg(test)]
mod tests;

use recovery::{Congestion, Rto};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

pub const FIN: u8 = 0x01;
pub const SYN: u8 = 0x02;
pub const RST: u8 = 0x04;
pub const PSH: u8 = 0x08;
pub const ACK: u8 = 0x10;
pub const URG: u8 = 0x20;

pub const MAX_BUFFER: usize = 256 * 1024;
// With the jumbo MTU, an unscaled window holds only one full segment.
const MAX_RECV_BUFFER: usize = 1024 * 1024;
const WINDOW_SCALE: u8 = 4;
// RFC 9293 section 3.8.3: give up after at least 100 s of retransmission, 3 min for a SYN.
const DATA_GIVE_UP: Duration = Duration::from_secs(100);
const SYN_GIVE_UP: Duration = Duration::from_secs(180);
pub const TIME_WAIT: Duration = Duration::from_secs(60);
const INITIAL_PERSIST: Duration = Duration::from_secs(1);

#[derive(Clone, Copy)]
pub struct Segment<'a> {
    pub seq: u32,
    pub ack: u32,
    pub flags: u8,
    pub window: u16,
    pub mss: Option<u16>,
    pub window_scale: Option<u8>,
    /// With URG, the offset from `seq` of the octet after the urgent data (RFC 9293).
    pub urgent: u16,
    pub payload: &'a [u8],
}

impl Segment<'_> {
    pub fn has_data_or_fin(&self) -> bool {
        !self.payload.is_empty() || self.flags & FIN != 0
    }
}

pub type Reply<'a> = Segment<'a>;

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

#[must_use]
pub enum Input<'a> {
    Closed,
    Handled,
    /// The application must process these bytes before the ACK. For ordinary
    /// streams they are already queued and `framed` is empty.
    Flush {
        framed: &'a [u8],
    },
}

pub struct Tcp {
    // A framed service handles in-order bytes itself, without urgent data or gap buffering.
    framed: bool,
    reserved: usize,
    phase: Phase,
    mtu: u16,
    mss: usize,
    iss: u32,
    snd_una: u32,
    snd_nxt: u32,
    rcv_nxt: u32,
    // Right edge of the window last advertised to the guest.
    rcv_adv: u32,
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
    pending: VecDeque<send::Pending>,
    // Guest → host: bytes not yet written to the host stream.
    rx: VecDeque<u8>,
    ahead: Option<(u32, Vec<u8>)>,
    socket_eof: bool,
    ack_pending: bool,
    rx_fin: bool,
    peer_fin: bool,
    // The guest closed first, so our FIN leads to CLOSED instead of TIME_WAIT.
    passive_close: bool,
    // Last urgent octet of each direction not yet delivered (RFC 9293 section 3.8.5).
    rx_urgent: Option<u32>,
    tx_urgent: Option<u32>,
}

impl Tcp {
    /// Start a connection to the guest.
    pub fn active(isn: u32, mtu: u16) -> Self {
        Self::new(isn, mtu, Phase::SynSent)
    }

    /// Hold the SYN until the application calls `connected`.
    pub fn passive(syn: Segment<'_>, isn: u32, mtu: u16) -> Self {
        let mut tcp = Self::new(isn, mtu, Phase::AwaitHost);
        tcp.receive_syn(syn);
        tcp
    }

    /// Accept a SYN for a local service that processes complete frames before
    /// forwarding. Its receive window accounts for partial frames as well.
    pub fn framed(syn: Segment<'_>, isn: u32, mtu: u16) -> Self {
        let mut tcp = Self::passive(syn, isn, mtu);
        tcp.framed = true;
        tcp.connected();
        tcp
    }

    pub fn connected(&mut self) {
        if self.phase == Phase::AwaitHost {
            self.phase = Phase::AckWait;
        }
    }

    pub fn can_transfer(&self) -> bool {
        matches!(self.phase, Phase::Established | Phase::Closing)
    }

    pub fn next_receive(&self) -> u32 {
        self.rcv_nxt
    }

    pub fn peer_finished(&self) -> bool {
        self.peer_fin
    }

    fn receive_syn(&mut self, syn: Segment<'_>) {
        self.mss = segment_mss(self.mtu, syn.mss);
        self.rcv_nxt = syn.seq.wrapping_add(1);
        self.rcv_adv = self.rcv_nxt;
        self.peer_window = usize::from(syn.window);
        self.peer_scale = syn.window_scale;
        self.snd_wl1 = syn.seq;
        self.snd_wl2 = syn.ack;
    }

    fn new(isn: u32, mtu: u16, phase: Phase) -> Self {
        Self {
            framed: false,
            reserved: 0,
            phase,
            mtu,
            mss: receive_mss(mtu),
            iss: isn,
            snd_una: isn,
            snd_nxt: isn,
            rcv_nxt: 0,
            rcv_adv: 0,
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
            pending: VecDeque::new(),
            rx: VecDeque::new(),
            ahead: None,
            socket_eof: false,
            ack_pending: false,
            rx_fin: false,
            peer_fin: false,
            passive_close: false,
            rx_urgent: None,
            tx_urgent: None,
        }
    }

    /// Acts on a Destination Unreachable from the guest for the segment at `seq`: protocol
    /// and port unreachable are hard errors that abort a connection being opened (RFC 1122
    /// section 4.2.3.9). Returns whether the connection remains.
    pub fn guest_unreachable(&mut self, code: u8, seq: u32) -> bool {
        if self.phase == Phase::SynSent && seq == self.iss && matches!(code, 2 | 3) {
            self.phase = Phase::Closed;
        }
        self.phase != Phase::Closed
    }

    pub fn is_time_wait(&self) -> bool {
        matches!(self.phase, Phase::TimeWait(_))
    }

    /// RFC 1122 section 4.2.2.13: only a SYN beyond the old connection reopens it from TIME_WAIT.
    pub fn accepts_reopen(&self, seq: u32) -> bool {
        seq_after(seq, self.rcv_nxt)
    }

    /// Raises `isn` above every sequence number this connection used.
    pub fn reopen_isn(&self, isn: u32) -> u32 {
        if seq_after(isn, self.snd_nxt) {
            isn
        } else {
            self.snd_nxt.wrapping_add(1)
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        if let Phase::TimeWait(until) = self.phase {
            return Some(until);
        }
        self.rto_at.into_iter().chain(self.persist_at).min()
    }

    fn assert_output_drained(&self) {
        assert!(
            self.pending.is_empty(),
            "drain TCP output before the next event"
        );
    }

    pub fn poll(&mut self, now: Instant) -> Input<'static> {
        self.assert_output_drained();
        match self.phase {
            Phase::Closed => return Input::Closed,
            Phase::AwaitHost => return Input::Handled,
            Phase::TimeWait(until) => {
                return if now < until {
                    Input::Handled
                } else {
                    Input::Closed
                };
            }
            _ => {}
        }
        if self.phase == Phase::AckWait && self.snd_nxt == self.iss {
            self.send_flight(SYN | ACK, Vec::new(), now);
        } else if self.phase == Phase::SynSent && self.snd_nxt == self.iss {
            self.send_flight(SYN, Vec::new(), now);
        }

        if self.rto_at.is_some_and(|at| now >= at) && !self.retransmission_timeout(now) {
            self.phase = Phase::Closed;
            return Input::Closed;
        }
        Input::Flush { framed: &[] }
    }

    /// After guest input or application reads, set `send_data` to use the available
    /// window. A timer-only turn just checks persist probes and close state.
    pub fn finish(&mut self, now: Instant, send_data: bool) -> bool {
        if send_data {
            self.send_data(now);
        }
        self.send_persist_probe(now);
        self.finish_close(now);
        self.phase != Phase::Closed
    }

    pub fn reset_and_close(&mut self) {
        self.emit(self.snd_nxt, RST | ACK);
        self.phase = Phase::Closed;
    }

    fn finish_close(&mut self, now: Instant) {
        if self.phase == Phase::Closing && self.flights.is_empty() && self.rx_fin {
            self.phase = if self.passive_close {
                Phase::Closed
            } else {
                Phase::TimeWait(now + TIME_WAIT)
            };

            self.rx = VecDeque::new();
            self.tx = VecDeque::new();
        }
    }

    /// Bytes ready for delivery, stopping at an urgent octet (returned alone).
    pub fn received(&self) -> (&[u8], bool) {
        let (first, second) = self.rx.as_slices();
        let mut bytes = if first.is_empty() { second } else { first };
        let mut urgent_byte = false;
        if !bytes.is_empty()
            && let Some(urgent) = self.rx_urgent
        {
            let front = self.rcv_nxt.wrapping_sub(self.rx.len() as u32);
            match urgent.wrapping_sub(front) as usize {
                0 => {
                    bytes = &bytes[..1];
                    urgent_byte = true;
                }
                offset if offset < bytes.len() => bytes = &bytes[..offset],
                _ => {}
            }
        }
        (bytes, urgent_byte)
    }

    /// Report how much of the last `received` slice the application accepted.
    pub fn consume(&mut self, count: usize) {
        let (bytes, urgent) = self.received();
        assert!(count <= bytes.len());
        if urgent && count != 0 {
            self.rx_urgent = None;
        }
        self.rx.drain(..count);
        // Coalesce the window update with the ACK for the incoming segment.
        self.ack_pending |= count != 0 && self.window_to_offer() > self.receive_window();
    }

    /// Returns true once, when the application should close its write half.
    pub fn acknowledge_received(&mut self) -> bool {
        let shutdown = self.peer_fin && self.rx.is_empty() && !self.rx_fin;
        if shutdown {
            self.rcv_nxt = self.rcv_nxt.wrapping_add(1);
            self.rx_fin = true;
        }
        if self.ack_pending || shutdown {
            self.ack_pending = false;
            self.emit_ack();
        }
        shutdown
    }

    pub fn eof(&mut self) {
        self.socket_eof = true;
    }

    pub fn mark_urgent(&mut self) {
        self.tx_urgent = Some(self.snd_nxt.wrapping_add(self.tx.len() as u32));
    }

    pub fn tx_room(&self) -> usize {
        if self.socket_eof {
            0
        } else {
            MAX_BUFFER.saturating_sub(self.tx.len())
        }
    }

    pub fn transmit(&mut self, bytes: &[u8]) {
        assert!(bytes.len() <= self.tx_room());
        self.tx.extend(bytes);
    }

    /// Queues for a framing layer that may forward a request or reply directly.
    pub fn framed_buffers(&mut self) -> (&mut VecDeque<u8>, &mut VecDeque<u8>) {
        assert!(self.framed);
        (&mut self.rx, &mut self.tx)
    }

    /// Count incomplete frames against the advertised receive window.
    pub fn reserve_received(&mut self, len: usize) {
        self.reserved = len;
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
pub fn reset(segment: &Segment<'_>) -> Reply<'static> {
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

pub fn seq_after(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}
