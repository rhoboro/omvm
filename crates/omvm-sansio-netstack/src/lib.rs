//! IPv4 protocol machinery. The caller supplies packets, stream data and time.
#![forbid(unsafe_code)]

pub mod dns;
pub mod lan;
pub mod tcp;
pub mod wire;

pub const ICMP: u8 = 1;
pub const TCP: u8 = 6;
pub const UDP: u8 = 17;
