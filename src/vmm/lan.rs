//! The guest's NICs on private networks (see `network`): one per network, and the
//! "omvm-lan" thread that forwards frames between them and the workers of the other VMs
//! on those networks.
//!
//! Workers send each other the frames as Unix datagrams from and to their `net.sock`.
//! The peers are the VMs on this VM's networks whose lease is held. A starting worker
//! sends each of them an empty datagram, after which they read the peers again. In case
//! that datagram is lost, a worker also reads them again, at most once a second, on a
//! frame from an unknown worker and on a broadcast or unknown destination from its
//! guest. A peer that refuses a frame is dropped once its lease shows that its worker
//! is gone; one that restarts keeps its socket path, so nothing changes.
use crate::guest::{self, Variables};
use crate::network::{self, Networks};
use crate::vmm::libkrun::Context;
use crate::{Result, sys, vm::Vm};
use std::collections::HashMap;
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
        let (ours, guest) = UnixDatagram::pair()?;
        for socket in [&ours, &guest] {
            sys::set_datagram_buffers(socket)?;
        }
        ours.set_nonblocking(true)?;
        ctx.add_net(guest.into(), mac)?;
        let prefix = networks.subnets[&m.net].prefix;
        ifaces.push_str(&format!("{} {}/{prefix}\n", network::mac_text(mac), m.ip));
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
            peers: HashMap::new(),
            reloaded: Instant::now(),
        };
        router.reload(&ports);
        for peer in router.peers.values() {
            // Lost if the peer is not taking frames yet; then it reads the peers itself.
            let _ = router.socket.send_to(&[], &peer.socket);
        }
        std::thread::Builder::new()
            .name("omvm-lan".into())
            .spawn(move || {
                if let Err(e) = router.run(&ports) {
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
    variables.set(guest::HOSTS_SCRIPT, guest::HOSTS);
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
    peers: HashMap<Mac, Peer>,
    reloaded: Instant,
}

impl Router {
    /// Returns once libkrun closes a NIC, as the VM exits.
    fn run(&mut self, ports: &[Port]) -> io::Result<()> {
        let mut buf = vec![0; MAX_FRAME];
        let mut fds: Vec<_> = [&self.socket]
            .into_iter()
            .chain(ports.iter().map(|p| &p.socket))
            .map(|s| sys::pollfd(s.as_raw_fd(), libc::POLLIN))
            .collect();
        loop {
            sys::poll(&mut fds, None)?;
            if fds[0].revents != 0 {
                for _ in 0..MAX_DATAGRAMS {
                    match self.socket.recv_from(&mut buf) {
                        Ok((0, _)) => self.reload(ports),
                        Ok((n, from)) => self.forward_peer_frame(&buf[..n], &from, ports),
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
                    match ports[i].socket.recv(&mut buf) {
                        Ok(n) => self.forward_guest_frame(i, &buf[..n], ports),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => return Err(e),
                    }
                }
            }
        }
    }

    /// Rereads which VMs share this VM's networks and which of them run. Keeps the
    /// current peers if the settings cannot be read.
    fn reload(&mut self, ports: &[Port]) {
        let networks = match Networks::load(&self.state) {
            Ok(networks) => networks,
            Err(e) => return eprintln!("private network: {e}"),
        };
        self.reloaded = Instant::now();
        self.peers.clear();
        for (port, p) in ports.iter().enumerate() {
            for m in networks.members.iter().filter(|m| m.net == p.net) {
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
    fn refresh(&mut self, ports: &[Port]) {
        if self.reloaded.elapsed() >= RELOAD_INTERVAL {
            self.reload(ports);
        }
    }

    /// Forwards a frame from the guest's NIC on `port` to the peers on its network that
    /// it is for.
    fn forward_guest_frame(&mut self, port: usize, frame: &[u8], ports: &[Port]) {
        if frame.len() < ETHERNET_HEADER || frame[6..12] != ports[port].mac {
            return;
        }
        let destination: Mac = frame[..6].try_into().expect("six bytes");
        let broadcast = destination[0] & 1 == 1;
        if broadcast || self.peers.get(&destination).is_none_or(|p| p.port != port) {
            self.refresh(ports);
        }
        let mut gone = vec![];
        let mut send = |key: &Mac, peer: &Peer| {
            // Busy or stopped peers lose the frame.
            if let Err(e) = self.socket.send_to(frame, &peer.socket)
                && !busy(&e)
                && !Vm::load(&self.state, &peer.vm).is_ok_and(|vm| vm.running().unwrap_or(true))
            {
                gone.push(*key);
            }
        };
        if broadcast {
            for (key, peer) in self.peers.iter().filter(|(_, p)| p.port == port) {
                send(key, peer);
            }
        } else if let Some(peer) = self.peers.get(&destination).filter(|p| p.port == port) {
            send(&destination, peer);
        }
        for key in gone {
            self.peers.remove(&key);
        }
    }

    /// Passes a frame to the guest if it comes from the worker of the peer with its source
    /// address.
    fn forward_peer_frame(&mut self, frame: &[u8], from: &SocketAddr, ports: &[Port]) {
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
        if sender(&self.peers).is_none() {
            self.refresh(ports);
        }
        if let Some(port) = sender(&self.peers) {
            // A guest that is not reading loses the frame.
            let _ = ports[port].socket.send(frame);
        }
    }
}

/// Whether sending failed only because the receiver is busy.
fn busy(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::WouldBlock || e.raw_os_error() == Some(libc::ENOBUFS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variables_are_what_init_reads_on_networks() {
        let names = variables(1, String::new(), vec![]).names();
        assert_eq!(names, guest::reads::names(&[guest::reads::INIT_NETWORKS]));
    }
}
