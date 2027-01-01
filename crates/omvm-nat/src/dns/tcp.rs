//! DNS over TCP: resolver fallback, length-prefixed frames and reply matching.

use super::{hosts, wire};
use omvm_sansio_netstack::tcp::MAX_BUFFER;
use std::{
    collections::VecDeque,
    net::{Ipv4Addr, SocketAddr},
    time::{Duration, Instant},
};

const DNS_MAX_QUERIES: usize = 16;

pub(crate) struct DnsTcp {
    gateway: Ipv4Addr,
    pub(crate) resolvers: std::vec::IntoIter<SocketAddr>,
    pub(crate) requests: VecDeque<u8>,
    pub(crate) responses: VecDeque<u8>,
    pub(crate) questions: VecDeque<wire::OwnedQuestion>,
    pub(crate) idle_deadline: Instant,
}

impl DnsTcp {
    pub(crate) const IDLE_TIMEOUT: Duration = Duration::from_secs(15);

    pub(crate) fn new(targets: Vec<SocketAddr>, gateway: Ipv4Addr, now: Instant) -> Self {
        Self {
            gateway,
            resolvers: targets.into_iter(),
            requests: VecDeque::new(),
            responses: VecDeque::new(),
            questions: VecDeque::new(),
            idle_deadline: now + Self::IDLE_TIMEOUT,
        }
    }

    pub(crate) fn refresh(&mut self, now: Instant) {
        self.idle_deadline = now + Self::IDLE_TIMEOUT;
    }

    /// Queues complete requests for the resolver, or answers local names for the guest.
    /// Returns false if the guest breaks the protocol or leaves too many answers unread.
    pub(crate) fn receive_requests(
        &mut self,
        bytes: &[u8],
        output: &mut VecDeque<u8>,
        answers: &mut VecDeque<u8>,
    ) -> bool {
        self.requests.extend(bytes);
        while let Some(len) = dns_frame_len(&self.requests) {
            let request = &self.requests.make_contiguous()[2..len];
            let Some(query) = wire::Query::parse(request) else {
                return false;
            };
            if let Some(response) = hosts::answer(query, self.gateway, usize::from(u16::MAX)) {
                if answers.len() > MAX_BUFFER {
                    return false;
                }
                answers.extend((response.len() as u16).to_be_bytes());
                answers.extend(response);
                self.requests.drain(..len);
                continue;
            }

            if self.questions.len() == DNS_MAX_QUERIES {
                return false;
            }
            self.questions.push_back(query.to_owned_question());
            output.extend(self.requests.drain(..len));
        }
        true
    }

    pub(crate) fn receive_responses(&mut self, bytes: &[u8], output: &mut VecDeque<u8>) {
        self.responses.extend(bytes);
        while let Some(len) = dns_frame_len(&self.responses) {
            let response = &self.responses.make_contiguous()[2..len];
            let matching = self
                .questions
                .iter()
                .position(|q| q.matches_response(response));
            let frame = self.responses.drain(..len);
            if let Some(index) = matching {
                self.questions.remove(index);
                output.extend(frame);
            }
        }
    }
}

fn dns_frame_len(queue: &VecDeque<u8>) -> Option<usize> {
    let len = 2 + usize::from(u16::from_be_bytes([*queue.front()?, *queue.get(1)?]));
    (queue.len() >= len).then_some(len)
}
