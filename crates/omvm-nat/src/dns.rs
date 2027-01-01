//! Gateway DNS. Both transports consult the host's hosts file before forwarding.
mod hosts;
#[cfg(target_os = "macos")]
mod system;
mod tcp;
mod udp;

pub(crate) use omvm_sansio_netstack::dns::wire;
use std::net::SocketAddr;
#[cfg(target_os = "macos")]
pub(crate) use system::DESCRIPTORS;
pub(crate) use tcp::DnsTcp;
pub(crate) use udp::{DnsUdp, MAX_DNS_UDP_FDS, QueryKey};

const A: u16 = 1;
const AAAA: u16 = 28;
const IN: u16 = 1;

/// The macOS system resolver, which follows the host's per-domain DNS settings.
#[cfg(target_os = "macos")]
pub(crate) fn resolvers() -> Vec<SocketAddr> {
    system::address().into_iter().collect()
}

/// Gets up to eight unique DNS servers from the host's resolv.conf, in file order.
#[cfg(not(target_os = "macos"))]
pub(crate) fn resolvers() -> Vec<SocketAddr> {
    use std::net::IpAddr;
    const DNS_PORT: u16 = 53;
    const MAX_RESOLVERS: usize = 8;
    let Ok(config) = std::fs::read_to_string("/etc/resolv.conf") else {
        return Vec::new();
    };

    let mut result = Vec::new();
    for line in config.lines() {
        let line = line.split(['#', ';']).next().unwrap_or_default();
        let mut fields = line.split_whitespace();
        if fields.next() != Some("nameserver") {
            continue;
        }
        let Some(address) = fields.next().and_then(|value| value.parse::<IpAddr>().ok()) else {
            continue;
        };
        let resolver = SocketAddr::new(address, DNS_PORT);
        if !result.contains(&resolver) {
            result.push(resolver);
            if result.len() == MAX_RESOLVERS {
                break;
            }
        }
    }
    result
}
