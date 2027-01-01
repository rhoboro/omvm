//! Closed TCP flows that still acknowledge retransmitted FINs, kept out of the
//! per-poll scan of active flows and expired in arrival order.

use crate::{Flow, MAX_FLOWS, tcp::Tcp};
use std::{
    collections::{HashMap, VecDeque},
    time::Instant,
};

#[derive(Default)]
pub(crate) struct TimeWait {
    flows: HashMap<Flow, Tcp>,
    // Every TIME_WAIT lasts equally long, so arrival order is expiry order.
    expiry: VecDeque<(Instant, Flow)>,
}

impl TimeWait {
    pub(crate) fn insert(&mut self, flow: Flow, tcp: Tcp) {
        let Some(until) = tcp.deadline() else {
            return;
        };
        while self.flows.len() >= MAX_FLOWS {
            self.pop_oldest();
        }
        // Reopening a flow leaves its old deadline behind. Compact in batches
        // rather than scanning the queue on every new connection.
        if self.expiry.len() >= 2 * MAX_FLOWS {
            self.expiry.retain(|&(until, flow)| {
                self.flows.get(&flow).and_then(Tcp::deadline) == Some(until)
            });
        }
        self.expiry.push_back((until, flow));
        self.flows.insert(flow, tcp);
    }

    pub(crate) fn get(&self, flow: &Flow) -> Option<&Tcp> {
        self.flows.get(flow)
    }

    pub(crate) fn get_mut(&mut self, flow: &Flow) -> Option<&mut Tcp> {
        self.flows.get_mut(flow)
    }

    pub(crate) fn remove(&mut self, flow: &Flow) {
        self.flows.remove(flow);
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.expiry.front().map(|&(until, _)| until)
    }

    pub(crate) fn expire(&mut self, now: Instant) {
        while self.deadline().is_some_and(|until| until <= now) {
            self.pop_oldest();
        }
    }

    fn pop_oldest(&mut self) {
        let (until, flow) = self.expiry.pop_front().expect("each flow has an expiry");
        if self.flows.get(&flow).and_then(Tcp::deadline) == Some(until) {
            self.flows.remove(&flow);
        }
    }
}
