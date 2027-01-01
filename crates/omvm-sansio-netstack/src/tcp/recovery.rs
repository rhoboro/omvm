//! Retransmission timeout (RFC 6298) and congestion control (RFC 5681, with the
//! NewReno partial-ACK rule of RFC 6582) for data sent to the guest.

use super::Seq;
use std::time::Duration;

const INITIAL_RTO: Duration = Duration::from_secs(1);
// RFC 6298 suggests 1 s; the guest is on the same host, so a shorter floor is safe.
const MIN_RTO: Duration = Duration::from_millis(200);
const MAX_RTO: Duration = Duration::from_secs(60);
const GRANULARITY: Duration = Duration::from_millis(1);

pub(super) struct Rto {
    srtt: Option<Duration>,
    rttvar: Duration,
    pub(super) value: Duration,
}

impl Default for Rto {
    fn default() -> Self {
        Self {
            srtt: None,
            rttvar: Duration::ZERO,
            value: INITIAL_RTO,
        }
    }
}

impl Rto {
    pub(super) fn sample(&mut self, rtt: Duration) {
        let srtt = match self.srtt {
            None => {
                self.rttvar = rtt / 2;
                rtt
            }
            Some(srtt) => {
                self.rttvar = (self.rttvar * 3 + srtt.abs_diff(rtt)) / 4;
                (srtt * 7 + rtt) / 8
            }
        };
        self.srtt = Some(srtt);
        self.value = (srtt + GRANULARITY.max(self.rttvar * 4)).clamp(MIN_RTO, MAX_RTO);
    }

    pub(super) fn back_off(&mut self) {
        self.value = (self.value * 2).min(MAX_RTO);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Loss {
    DuplicateAcks,
    Timeout,
}

pub(super) struct Congestion {
    pub(super) cwnd: usize,
    ssthresh: usize,
    dup_acks: u8,
    // Highest sequence sent when loss was detected.
    recover: Option<(Seq, Loss)>,
}

impl Congestion {
    pub(super) fn new(mss: usize) -> Self {
        let segments = match mss {
            2191.. => 2,
            1096.. => 3,
            _ => 4,
        };
        Self {
            cwnd: segments * mss,
            ssthresh: usize::MAX,
            dup_acks: 0,
            recover: None,
        }
    }

    /// Returns whether a partial ACK after a loss calls for retransmitting the next segment.
    pub(super) fn on_ack(&mut self, acked: usize, ack: Seq, flight: usize, mss: usize) -> bool {
        self.dup_acks = 0;
        if let Some((recover, loss)) = self.recover {
            let fast = loss == Loss::DuplicateAcks;
            if !recover.after(ack) {
                self.recover = None;
                if fast {
                    self.cwnd = self.ssthresh.min(flight + mss);
                }
                return false;
            }
            if fast {
                self.cwnd = self.cwnd.saturating_sub(acked) + mss;
                return true;
            }
        }
        self.cwnd += if self.cwnd < self.ssthresh {
            acked.min(mss)
        } else {
            (mss * mss / self.cwnd).max(1)
        };
        self.recover.is_some()
    }

    /// Returns whether the third duplicate ACK calls for a fast retransmit.
    pub(super) fn on_duplicate_ack(&mut self, flight: usize, snd_nxt: Seq, mss: usize) -> bool {
        self.dup_acks = self.dup_acks.saturating_add(1);
        match self.recover {
            Some((_, Loss::DuplicateAcks)) => self.cwnd += mss,
            Some((_, Loss::Timeout)) => {}
            None if self.dup_acks == 3 => {
                self.ssthresh = (flight / 2).max(2 * mss);
                self.cwnd = self.ssthresh + 3 * mss;
                self.recover = Some((snd_nxt, Loss::DuplicateAcks));
                return true;
            }
            None => {}
        }
        false
    }

    /// `first` is false for later timeouts of the same segment, which keep `ssthresh`.
    pub(super) fn on_timeout(&mut self, flight: usize, snd_nxt: Seq, mss: usize, first: bool) {
        if first {
            self.ssthresh = (flight / 2).max(2 * mss);
        }
        self.cwnd = mss;
        self.dup_acks = 0;
        self.recover = Some((snd_nxt, Loss::Timeout));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rto_follows_rfc_6298_and_backs_off() {
        let mut rto = Rto::default();
        assert_eq!(rto.value, INITIAL_RTO);
        rto.sample(Duration::from_millis(100));
        assert_eq!(rto.value, Duration::from_millis(300));
        rto.sample(Duration::from_millis(100));
        assert_eq!(rto.value, Duration::from_millis(250));
        rto.sample(Duration::from_micros(50));
        assert_eq!(rto.value, MIN_RTO.max(rto.value));
        for _ in 0..20 {
            rto.back_off();
        }
        assert_eq!(rto.value, MAX_RTO);
    }

    #[test]
    fn congestion_window_grows_and_recovers_from_loss() {
        let mss = 1000;
        let mut cc = Congestion::new(mss);
        assert_eq!(cc.cwnd, 4 * mss);
        assert!(!cc.on_ack(mss, Seq(1000), 0, mss));
        assert_eq!(cc.cwnd, 5 * mss);

        let flight = 10 * mss;
        assert!(!cc.on_duplicate_ack(flight, Seq(20_000), mss));
        assert!(!cc.on_duplicate_ack(flight, Seq(20_000), mss));
        assert!(cc.on_duplicate_ack(flight, Seq(20_000), mss));
        assert_eq!(cc.cwnd, 8 * mss);
        assert!(!cc.on_duplicate_ack(flight, Seq(20_000), mss));
        assert_eq!(cc.cwnd, 9 * mss);
        // A partial ACK retransmits the next hole; a full ACK deflates the window.
        assert!(cc.on_ack(2 * mss, Seq(12_000), 8 * mss, mss));
        assert!(!cc.on_ack(8 * mss, Seq(20_000), 0, mss));
        assert_eq!(cc.cwnd, mss);

        cc.on_timeout(flight, Seq(30_000), mss, true);
        assert_eq!(cc.cwnd, mss);
        assert_eq!(cc.ssthresh, 5 * mss);
        cc.on_timeout(2 * mss, Seq(30_000), mss, false);
        assert_eq!(cc.ssthresh, 5 * mss);
        // After a timeout, partial ACKs retransmit while the window slow-starts.
        assert!(cc.on_ack(mss, Seq(25_000), flight, mss));
        assert_eq!(cc.cwnd, 2 * mss);
        assert!(!cc.on_duplicate_ack(flight, Seq(30_000), mss));
    }
}
