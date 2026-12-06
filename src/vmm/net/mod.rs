//! The guest's IP network over virtio-net.
mod gvproxy;

use crate::{Result, err};
pub use gvproxy::{remove_files, start, wait_for_exit};

use std::env;
use std::net::Ipv4Addr;
use std::str::FromStr;

const NAT_SUBNET_ENV: &str = "OMVM_NAT_SUBNET";

#[derive(Clone, Copy)]
pub struct NatSubnet(Ipv4Addr);

impl NatSubnet {
    pub const DEFAULT: Self = Self(Ipv4Addr::new(10, 0, 2, 0));
    pub const PREFIX_LEN: u8 = 24;

    pub fn from_env() -> Result<Self> {
        match env::var(NAT_SUBNET_ENV) {
            Ok(value) => value.parse().map_err(err),
            Err(env::VarError::NotPresent) => Ok(Self::DEFAULT),
            Err(env::VarError::NotUnicode(_)) => Err(err("OMVM_NAT_SUBNET must be UTF-8")),
        }
    }

    pub fn network(self) -> Ipv4Addr {
        self.0
    }

    fn host(self, last: u8) -> Ipv4Addr {
        let [a, b, c, _] = self.0.octets();
        Ipv4Addr::new(a, b, c, last)
    }

    pub fn guest(self) -> Ipv4Addr {
        self.host(15)
    }

    pub fn gateway(self) -> Ipv4Addr {
        self.host(2)
    }
}

impl FromStr for NatSubnet {
    type Err = &'static str;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        let invalid = "OMVM_NAT_SUBNET must be an IPv4 /24 network address (e.g. 192.168.240.0/24)";
        let (ip, prefix) = value.split_once('/').ok_or(invalid)?;
        if prefix.parse() != Ok(Self::PREFIX_LEN) {
            return Err(invalid);
        }
        ip.parse::<Ipv4Addr>()
            .ok()
            .filter(|ip| ip.octets()[3] == 0)
            .map(Self)
            .ok_or(invalid)
    }
}

/// Jumbo MTU reduces the per-frame cost on the NAT and private networks.
pub const MTU: u16 = 65520;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nat_subnet_keeps_static_host_offsets() {
        for (subnet, guest, gateway) in [
            (NatSubnet::DEFAULT, "10.0.2.15", "10.0.2.2"),
            (
                "192.168.240.0/24".parse().unwrap(),
                "192.168.240.15",
                "192.168.240.2",
            ),
        ] {
            assert_eq!(subnet.guest().to_string(), guest);
            assert_eq!(subnet.gateway().to_string(), gateway);
        }
    }

    #[test]
    fn nat_subnet_requires_an_ipv4_24_network_address() {
        for value in [
            "",
            "192.168.240.0",
            "192.168.240.0/25",
            "192.168.240.15/24",
            "::/24",
        ] {
            assert!(value.parse::<NatSubnet>().is_err(), "{value}");
        }
    }
}
