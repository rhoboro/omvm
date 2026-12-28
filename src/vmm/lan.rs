//! The guest's NICs on private networks (see `network`): one per network, and the
//! "omvm-lan" thread that forwards frames between them and the workers of the other VMs
//! on those networks. docs/network.md#private-networks describes how frames travel and
//! how workers find their peers.
use crate::guest::{self, Variables};
use crate::network::{self, Networks};
use crate::{Result, sys, vm::Vm};
use omvm_libkrun::Context;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// The largest frame passed on: what fits a 16-bit length, which no MTU exceeds.
const MAX_FRAME: usize = 1 << 16;
const ETHERNET_HEADER: usize = 14;
/// Datagrams read from one socket per poll, so the others are not starved.
const MAX_DATAGRAMS: usize = 64;
/// How often frames to or from unknown VMs make the peers be read again.
const RELOAD_INTERVAL: Duration = Duration::from_secs(1);

type Mac = [u8; 6];

/// Attaches a NIC for each of the VM's networks and starts forwarding. Returns the
/// variables that tell `/omvm-init` the NICs and names.
pub fn start(ctx: &Context, vm: &Vm) -> Result<Variables> {
    let networks = Networks::load(vm.state())?;
    let mut ports = vec![];
    let mut ifaces = String::new();
    for m in networks.of(vm.name()) {
        let mac = network::mac(m.ip);
        let (ours, guest) = sys::datagram_pair()?;
        ours.set_nonblocking(true)?;
        ctx.add_net(guest.into(), mac)?;
        let prefix = networks.subnets[&m.net].prefix;
        let _ = writeln!(ifaces, "{} {}/{prefix}", network::mac_text(mac), m.ip);
        ports.push(Port {
            socket: ours,
            net: m.net.clone(),
            mac,
        });
    }
    if !ports.is_empty() {
        let socket = UnixDatagram::bind(vm.network_socket())?;
        sys::set_datagram_buffers(&socket)?;
        socket.set_nonblocking(true)?;
        let mut router = Router {
            state: vm.state().to_owned(),
            name: vm.name().to_owned(),
            socket,
            ports,
            peers: HashMap::new(),
            reloaded: Instant::now(),
        };
        router.reload();
        for peer in router.peers.values() {
            // Lost if the peer is not taking frames yet; then it reads the peers itself.
            let _ = router.socket.send_to(&[], &peer.socket);
        }
        std::thread::Builder::new()
            .name("omvm-lan".into())
            .spawn(move || {
                if let Err(e) = router.run() {
                    eprintln!("private network: {e}");
                }
            })?;
    }
    Ok(variables(
        networks.generation,
        ifaces,
        networks.hosts(vm.name()),
    ))
}

/// `ifaces` has a line of `MAC ADDRESS/PREFIX` for each NIC.
fn variables(generation: u64, ifaces: String, hosts: Vec<String>) -> Variables {
    let mut variables = Variables::default();
    variables.set(guest::NET_GENERATION, generation);
    variables.set(guest::NET_IFACES, ifaces);
    variables.set(guest::NET_HOSTS, hosts.join("\n"));
    variables.set(guest::HOSTS_SCRIPT, network::hosts_script());
    variables
}

/// The worker's end of a guest NIC, and its network.
struct Port {
    socket: UnixDatagram,
    net: String,
    mac: Mac,
}

/// A NIC of another VM on one of this VM's networks.
struct Peer {
    vm: String,
    /// This VM's port on the network.
    port: usize,
    socket: PathBuf,
}

struct Router {
    state: PathBuf,
    name: String,
    socket: UnixDatagram,
    ports: Vec<Port>,
    peers: HashMap<Mac, Peer>,
    reloaded: Instant,
}

impl Router {
    /// Returns once libkrun closes a NIC, as the VM exits.
    fn run(&mut self) -> io::Result<()> {
        let mut buf = vec![0; MAX_FRAME];
        let mut fds: Vec<_> = [&self.socket]
            .into_iter()
            .chain(self.ports.iter().map(|p| &p.socket))
            .map(|s| sys::pollfd(s.as_raw_fd(), libc::POLLIN))
            .collect();
        loop {
            sys::poll(&mut fds, None)?;
            if fds[0].revents != 0 {
                for _ in 0..MAX_DATAGRAMS {
                    match self.socket.recv_from(&mut buf) {
                        Ok((0, _)) => self.reload(),
                        Ok((n, from)) => self.forward_peer_frame(&buf[..n], &from),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => return Err(e),
                    }
                }
            }
            for (i, fd) in fds[1..].iter().enumerate() {
                if fd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                    return Ok(());
                }
                if fd.revents == 0 {
                    continue;
                }
                for _ in 0..MAX_DATAGRAMS {
                    match self.ports[i].socket.recv(&mut buf) {
                        Ok(n) => self.forward_guest_frame(i, &buf[..n]),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => return Err(e),
                    }
                }
            }
        }
    }

    /// Rereads which VMs share this VM's networks and which of them run. Keeps the
    /// current peers if the settings cannot be read.
    fn reload(&mut self) {
        let networks = match Networks::load(&self.state) {
            Ok(networks) => networks,
            Err(e) => return eprintln!("private network: {e}"),
        };
        self.reloaded = Instant::now();
        self.peers.clear();
        for (port, p) in self.ports.iter().enumerate() {
            for m in networks.members_of(&p.net) {
                let Ok(vm) = Vm::load(&self.state, &m.vm) else {
                    continue;
                };
                if m.vm != self.name && vm.running().unwrap_or(false) {
                    let socket = vm.network_socket();
                    let peer = Peer {
                        vm: m.vm.clone(),
                        port,
                        socket,
                    };
                    self.peers.insert(network::mac(m.ip), peer);
                }
            }
        }
    }

    /// Reads the peers again unless that was done within `RELOAD_INTERVAL`.
    fn refresh(&mut self) {
        if self.reloaded.elapsed() >= RELOAD_INTERVAL {
            self.reload();
        }
    }

    /// Forwards a frame from the guest's NIC on `port` to the peers on its network that
    /// it is for.
    fn forward_guest_frame(&mut self, port: usize, frame: &[u8]) {
        let mac = self.ports[port].mac;
        if frame.len() < ETHERNET_HEADER || frame[6..12] != mac || claims_other_address(frame, mac)
        {
            return;
        }
        let destination: Mac = frame[..6].try_into().expect("six bytes");
        let broadcast = destination[0] & 1 == 1;
        if broadcast || self.peers.get(&destination).is_none_or(|p| p.port != port) {
            self.refresh();
        }
        // Busy or stopped peers lose the frame. Forget only stopped peers.
        let send_and_forget = |peer: &Peer| {
            peer.port == port
                && self.socket.send_to(frame, &peer.socket).is_err_and(|e| {
                    !busy(&e)
                        && !Vm::load(&self.state, &peer.vm)
                            .is_ok_and(|vm| vm.running().unwrap_or(true))
                })
        };
        if broadcast {
            self.peers.retain(|_, peer| !send_and_forget(peer));
        } else if self.peers.get(&destination).is_some_and(send_and_forget) {
            self.peers.remove(&destination);
        }
    }

    /// Passes a frame to the guest if it comes from the worker of the peer with its source
    /// address.
    fn forward_peer_frame(&mut self, frame: &[u8], from: &SocketAddr) {
        if frame.len() < ETHERNET_HEADER {
            return;
        }
        let source: Mac = frame[6..12].try_into().expect("six bytes");
        let sender = |peers: &HashMap<Mac, Peer>| {
            peers
                .get(&source)
                .filter(|p| from.as_pathname() == Some(p.socket.as_path()))
                .map(|p| p.port)
        };
        let port = sender(&self.peers).or_else(|| {
            self.refresh();
            sender(&self.peers)
        });
        if let Some(port) = port {
            // A guest that is not reading loses the frame.
            let _ = self.ports[port].socket.send(frame);
        }
    }
}

/// Whether `frame` is an ARP packet whose sender is not the NIC with `mac` at the address
/// that its MAC address contains. A sender without an address yet, as in a probe for a
/// duplicate, is fine.
fn claims_other_address(frame: &[u8], mac: Mac) -> bool {
    let mut packet = &frame[12..];
    // Linux takes a frame with VLAN tag 0 as untagged.
    while let [0x81, 0x00, _, _, inner @ ..] | [0x88, 0xa8, _, _, inner @ ..] = packet {
        packet = inner;
    }
    let [0x08, 0x06, arp @ ..] = packet else {
        return false;
    };
    let Some(sender) = arp.get(8..18) else {
        return true;
    };
    sender[..6] != mac || (sender[6..] != mac[2..] && sender[6..] != [0; 4])
}

/// Whether sending failed only because the receiver is busy.
fn busy(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::WouldBlock || e.raw_os_error() == Some(libc::ENOBUFS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn arp_may_only_claim_the_nics_own_address() {
        let ip = Ipv4Addr::new(172, 16, 0, 2);
        let mac = network::mac(ip);
        let other = Ipv4Addr::new(172, 16, 0, 3);
        let frame = |ethertype: &[u8], sender: Mac, ip: Ipv4Addr| {
            let mut frame = vec![0xff; 6];
            frame.extend(mac);
            frame.extend(ethertype);
            frame.extend([0, 1, 8, 0, 6, 4, 0, 1]);
            frame.extend(sender);
            frame.extend(ip.octets());
            frame.extend([0; 10]);
            frame
        };
        const ARP: &[u8] = &[8, 6];
        assert!(!claims_other_address(&frame(ARP, mac, ip), mac));
        let probe = frame(ARP, mac, Ipv4Addr::UNSPECIFIED);
        assert!(!claims_other_address(&probe, mac));
        assert!(!claims_other_address(&frame(&[8, 0], mac, other), mac));
        for spoofed in [
            frame(ARP, mac, other),
            frame(ARP, network::mac(other), ip),
            frame(&[0x81, 0, 0, 0, 8, 6], mac, other),
            frame(ARP, mac, ip)[..24].to_vec(),
        ] {
            assert!(claims_other_address(&spoofed, mac));
        }
    }

    #[test]
    fn variables_are_what_init_reads_on_networks() {
        let names = variables(1, String::new(), vec![]).names();
        assert_eq!(names, guest::reads::names(&[guest::reads::INIT_NETWORKS]));
    }
}
