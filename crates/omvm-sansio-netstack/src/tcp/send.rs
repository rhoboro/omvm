//! Guest-facing send window, acknowledgments, persist probes and retransmission queue.

use super::{
    ACK, Congestion, DATA_GIVE_UP, FIN, Flight, INITIAL_PERSIST, PSH, Phase, RST, Reply, SYN,
    SYN_GIVE_UP, Segment, Tcp, URG, WINDOW_SCALE, receive_mss, scale_window, seq_after,
    sequence_len,
};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

const MAX_IN_FLIGHT: usize = 1024 * 1024;
const MAX_PERSIST: Duration = Duration::from_secs(60);

// Snapshot the header when TCP emits it. Only the next incoming ACK can
// trim or remove flights, so the driver can borrow payloads until then.
pub(super) struct Pending {
    header: Reply<'static>,
    payload: Payload,
}

enum Payload {
    Empty,
    Flight(usize),
    Probe,
}

impl Tcp {
    /// Returns the next outgoing segment in wire order, without copying its data.
    pub fn poll_transmit(&mut self) -> Option<Reply<'_>> {
        let Pending { header, payload } = self.pending.pop_front()?;
        let payload = match payload {
            Payload::Empty => &[][..],
            Payload::Flight(index) => &self.flights[index].data,
            Payload::Probe => std::slice::from_ref(self.tx.front().expect("persist byte")),
        };
        Some(Reply { payload, ..header })
    }

    /// Enters ESTABLISHED once the guest acknowledges our SYN.
    pub(super) fn establish(&mut self, ack: u32, now: Instant) {
        self.phase = Phase::Established;
        self.congestion = Congestion::new(self.mss);
        self.max_peer_window = self.peer_window;
        self.acknowledge(ack, now);
    }

    pub(super) fn acknowledge(&mut self, ack: u32, now: Instant) {
        if seq_after(ack, self.snd_nxt) || !seq_after(ack, self.snd_una) {
            return;
        }
        let acked = ack.wrapping_sub(self.snd_una) as usize;
        self.snd_una = ack;
        if self.tx_urgent.is_some_and(|last| seq_after(ack, last)) {
            self.tx_urgent = None;
        }
        let mut rtt = None;
        while let Some(flight) = self.flights.front_mut() {
            let end = flight
                .seq
                .wrapping_add(sequence_len(flight.flags, flight.data.len()));
            if !seq_after(end, ack) {
                if !flight.retransmitted {
                    rtt = Some(now - flight.sent_at);
                }
                self.flights.pop_front();
            } else if seq_after(ack, flight.seq) {
                let consumed = ack.wrapping_sub(flight.seq) as usize;
                let syn_consumed = usize::from(flight.flags & SYN != 0);
                let data_consumed = consumed.saturating_sub(syn_consumed).min(flight.data.len());
                if syn_consumed != 0 {
                    flight.flags &= !SYN;
                }
                if data_consumed != 0 {
                    flight.data.drain(..data_consumed);
                }
                flight.seq = ack;
                break;
            } else {
                break;
            }
        }
        if let Some(rtt) = rtt {
            self.rto.sample(rtt);
        }
        // RFC 6298 section 5.2-5.3: restart the timer for the remaining data.
        self.retransmitting_since = None;
        self.rto_at = (!self.flights.is_empty()).then(|| now + self.rto.value);
        if self
            .congestion
            .on_ack(acked, ack, self.flight_size(), self.mss)
        {
            self.retransmit_front();
        }
    }

    pub(super) fn duplicate_ack(&mut self, now: Instant) {
        if self
            .congestion
            .on_duplicate_ack(self.flight_size(), self.snd_nxt, self.mss)
        {
            self.retransmit_front();
        }
        self.send_data(now);
    }

    /// Returns false once retransmission has gone on for longer than RFC 9293 allows.
    pub(super) fn retransmission_timeout(&mut self, now: Instant) -> bool {
        let since = *self.retransmitting_since.get_or_insert(now);
        let syn = self.flights.front().is_some_and(|f| f.flags & SYN != 0);
        if now - since >= if syn { SYN_GIVE_UP } else { DATA_GIVE_UP } {
            return false;
        }
        self.congestion
            .on_timeout(self.flight_size(), self.snd_nxt, self.mss, since == now);
        self.rto.back_off();
        self.retransmit_front();
        self.rto_at = Some(now + self.rto.value);
        true
    }

    fn retransmit_front(&mut self) {
        if let Some(flight) = self.flights.front_mut() {
            flight.retransmitted = true;
            let (seq, flags) = (flight.seq, flight.flags);
            self.queue(seq, flags, Payload::Flight(0));
        }
    }

    fn flight_size(&self) -> usize {
        self.snd_nxt.wrapping_sub(self.snd_una) as usize
    }

    pub(super) fn update_window(&mut self, segment: Segment<'_>) {
        let fresh = seq_after(segment.seq, self.snd_wl1)
            || (segment.seq == self.snd_wl1 && !seq_after(self.snd_wl2, segment.ack));
        let ack_valid =
            !seq_after(segment.ack, self.snd_nxt) && !seq_after(self.snd_una, segment.ack);
        if fresh && ack_valid {
            let scale = self.peer_scale.filter(|_| segment.flags & SYN == 0);
            self.peer_window = scale_window(segment.window, scale);
            self.max_peer_window = self.max_peer_window.max(self.peer_window);
            self.snd_wl1 = segment.seq;
            self.snd_wl2 = segment.ack;
            if self.peer_window != 0 {
                self.persist_at = None;
                self.persist_interval = INITIAL_PERSIST;
            }
        }
    }

    pub(super) fn send_persist_probe(&mut self, now: Instant) {
        if self.peer_window != 0 || self.tx.is_empty() || self.phase != Phase::Established {
            self.persist_at = None;
            return;
        }
        let deadline = *self.persist_at.get_or_insert(now + self.persist_interval);
        if now < deadline {
            return;
        }
        // Probe with an old sequence so a newly opened window cannot accept
        // a byte that isn't tracked in our send queue.
        self.queue(self.snd_una.wrapping_sub(1), ACK, Payload::Probe);
        self.persist_interval = self.persist_interval.saturating_mul(2).min(MAX_PERSIST);
        self.persist_at = Some(now + self.persist_interval);
    }

    pub(super) fn send_data(&mut self, now: Instant) {
        while !self.tx.is_empty() && self.flights.len() < 32 {
            let usable = self
                .peer_window
                .min(self.congestion.cwnd)
                .min(MAX_IN_FLIGHT)
                .saturating_sub(self.flight_size());
            let size = self.tx.len().min(self.mss).min(usable);
            // Sender SWS avoidance (RFC 9293 section 3.8.6.2.1).
            if size == 0
                || (size < self.mss
                    && size < self.tx.len()
                    && !self.flights.is_empty()
                    && usable < self.max_peer_window / 2)
            {
                break;
            }
            let data = take_front(&mut self.tx, size);
            self.send_flight(ACK | PSH, data, now);
        }
        if self.socket_eof
            && self.phase == Phase::Established
            && self.tx.is_empty()
            && self.flights.len() < 32
        {
            self.send_flight(FIN | ACK, Vec::new(), now);
            self.phase = Phase::Closing;
            self.passive_close = self.peer_fin;
        }
    }

    pub(super) fn send_flight(&mut self, flags: u8, data: Vec<u8>, now: Instant) {
        let seq = self.snd_nxt;
        self.snd_nxt = self.snd_nxt.wrapping_add(sequence_len(flags, data.len()));
        self.rto_at.get_or_insert(now + self.rto.value);
        self.queue(seq, flags, Payload::Flight(self.flights.len()));
        self.flights.push_back(Flight {
            seq,
            flags,
            data,
            sent_at: now,
            retransmitted: false,
        });
    }

    pub(super) fn emit_ack(&mut self) {
        self.emit(self.snd_nxt, ACK);
    }

    pub(super) fn emit(&mut self, seq: u32, flags: u8) {
        self.queue(seq, flags, Payload::Empty);
    }

    fn queue(&mut self, seq: u32, flags: u8, payload: Payload) {
        // Mark every segment up to the urgent octet.
        let (flags, urgent) = match self.tx_urgent {
            Some(last) if flags & (SYN | RST) == 0 && !seq_after(seq, last) => (
                flags | URG,
                last.wrapping_add(1)
                    .wrapping_sub(seq)
                    .min(u32::from(u16::MAX)) as u16,
            ),
            _ => (flags, 0),
        };
        let header = Reply {
            seq,
            ack: self.rcv_nxt,
            flags,
            urgent,
            window: self.advertised_window(flags),
            mss: if flags & SYN != 0 {
                Some(receive_mss(self.mtu).min(usize::from(u16::MAX)) as u16)
            } else {
                None
            },
            window_scale: if flags & SYN == 0 {
                None
            } else if flags & ACK != 0 {
                self.peer_scale.map(|_| WINDOW_SCALE)
            } else {
                Some(WINDOW_SCALE)
            },
            payload: &[],
        };
        self.pending.push_back(Pending { header, payload });
    }
}

/// Moves the first `len` bytes out of `queue`. Draining a `VecDeque<u8>` through its
/// iterator copies one byte at a time, which bounded host-to-guest throughput.
fn take_front(queue: &mut VecDeque<u8>, len: usize) -> Vec<u8> {
    let (first, second) = queue.as_slices();
    let head = first.len().min(len);
    let mut data = Vec::with_capacity(len);
    data.extend_from_slice(&first[..head]);
    data.extend_from_slice(&second[..len - head]);
    queue.drain(..len);
    data
}

#[cfg(test)]
#[test]
fn take_front_copies_across_the_ring_boundary() {
    let mut queue = VecDeque::with_capacity(8);
    queue.extend([0, 0, 0, 0, 0, 1, 2]);
    queue.drain(..5);
    queue.extend([3, 4, 5]);
    assert!(!queue.as_slices().1.is_empty());
    assert_eq!(take_front(&mut queue, 4), [1, 2, 3, 4]);
    assert_eq!(queue, [5]);
}
