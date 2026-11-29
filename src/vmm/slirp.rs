//! macOS guest networking: IPv4 user-mode NAT on an in-process libslirp thread.
//!
//! libkrun sends guest Ethernet frames to one end of a datagram socket pair.
//! The "omvm-slirp" thread reads the other end, feeds frames to libslirp, and
//! writes libslirp's replies back. Host ports reach the guest via `add_hostfwd`.
//!
//! The guest network is the static one in the parent module.
use super::{DNS, GATEWAY, GUEST, MTU, PREFIX_LEN, dl};
use crate::{Result, err};
use libc::{c_char, c_int, c_short, c_void, in_addr, in6_addr, pollfd};
use std::io;
use std::net::Ipv4Addr;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixDatagram;
use std::sync::mpsc::{SyncSender, sync_channel};
use std::time::Instant;

// SlirpConfig version 1. The library reads newer fields only for newer versions.
#[repr(C)]
struct Config {
    version: u32,
    restricted: c_int,
    ipv4: bool,
    network: in_addr,
    mask: in_addr,
    gateway: in_addr,
    ipv6: bool,
    prefix6: in6_addr,
    prefix6_len: u8,
    gateway6: in6_addr,
    hostname: *const c_char,
    tftp_server: *const c_char,
    tftp_path: *const c_char,
    bootfile: *const c_char,
    dhcp_start: in_addr,
    dns: in_addr,
    dns6: in6_addr,
    dns_search: *const *const c_char,
    domain: *const c_char,
    mtu: usize,
    mru: usize,
    disable_host_loopback: bool,
    enable_emu: bool,
}

type Slirp = *mut c_void;
type AddPoll = unsafe extern "C" fn(c_int, c_int, *mut c_void) -> c_int;
type GetEvents = unsafe extern "C" fn(c_int, *mut c_void) -> c_int;
#[repr(C)]
struct Callbacks {
    send_packet: unsafe extern "C" fn(*const u8, usize, *mut c_void) -> isize,
    guest_error: extern "C" fn(*const c_char, *mut c_void),
    clock: unsafe extern "C" fn(*mut c_void) -> i64,
    timer_new:
        Option<extern "C" fn(extern "C" fn(*mut c_void), *mut c_void, *mut c_void) -> *mut c_void>,
    timer_free: Option<extern "C" fn(*mut c_void, *mut c_void)>,
    timer_mod: Option<extern "C" fn(*mut c_void, i64, *mut c_void)>,
    register: extern "C" fn(c_int, *mut c_void),
    unregister: extern "C" fn(c_int, *mut c_void),
    notify: extern "C" fn(*mut c_void),
}

/// Declares libslirp functions as fields of `Api` and loads each `slirp_<name>`.
macro_rules! api {
    ($( $sym:ident : $ty:ty ),+ $(,)?) => {
        struct Api { $( $sym: $ty ),+ }
        impl Api {
            fn load() -> Result<Self> {
                let handle = dl::open(c"libslirp.0.dylib")
                    .map_err(|e| err(format!("load libslirp: {e}; run `brew install libslirp`")))?;
                Ok(Self { $( $sym:
                    // SAFETY: these names and signatures match libslirp.h.
                    unsafe { dl::symbol::<$ty>(handle, concat!("slirp_", stringify!($sym), "\0"),
                        "update libslirp")? },
                )+ })
            }
        }
    };
}
api! {
    new: unsafe extern "C" fn(*const Config, *const Callbacks, *mut c_void) -> Slirp,
    cleanup: unsafe extern "C" fn(Slirp),
    add_hostfwd: unsafe extern "C" fn(Slirp, c_int, in_addr, c_int, in_addr, c_int) -> c_int,
    input: unsafe extern "C" fn(Slirp, *const u8, c_int),
    pollfds_fill: unsafe extern "C" fn(Slirp, *mut u32, AddPoll, *mut c_void),
    pollfds_poll: unsafe extern "C" fn(Slirp, c_int, GetEvents, *mut c_void),
}

/// Data libslirp passes back to the callbacks below as their opaque pointer.
struct State {
    nic: UnixDatagram,
    since: Instant,
}

unsafe extern "C" fn send_packet(packet: *const u8, len: usize, state: *mut c_void) -> isize {
    // SAFETY: slirp supplies a live frame and the State pointer provided to slirp_new.
    let state = unsafe { &*state.cast::<State>() };
    let packet = unsafe { std::slice::from_raw_parts(packet, len) };
    // A nonblocking, full datagram socket drops the frame rather than blocking the gateway.
    state.nic.send(packet).map_or(-1, |n| n as isize)
}

unsafe extern "C" fn clock(state: *mut c_void) -> i64 {
    unsafe { &*state.cast::<State>() }
        .since
        .elapsed()
        .as_nanos() as i64
}

extern "C" fn ignore_fd(_: c_int, _: *mut c_void) {}
extern "C" fn ignore_error(_: *const c_char, _: *mut c_void) {}
extern "C" fn noop(_: *mut c_void) {}

/// SLIRP_POLL_* bit `i` corresponds to `EVENTS[i]`.
const EVENTS: [c_short; 5] = [
    libc::POLLIN,
    libc::POLLOUT,
    libc::POLLPRI,
    libc::POLLERR,
    libc::POLLHUP,
];

/// poll(2) events for libslirp's SLIRP_POLL_* `events`.
fn poll_events(events: c_int) -> c_short {
    EVENTS
        .iter()
        .enumerate()
        .filter(|(i, _)| events & (1 << i) != 0)
        .fold(0, |mask, (_, flag)| mask | flag)
}

/// libslirp's SLIRP_POLL_* events for poll(2) `revents`.
fn slirp_events(revents: c_short) -> c_int {
    EVENTS
        .iter()
        .enumerate()
        .filter(|(_, flag)| revents & **flag != 0)
        .fold(0, |mask, (i, _)| mask | (1 << i))
}

unsafe extern "C" fn add_poll(fd: c_int, events: c_int, fds: *mut c_void) -> c_int {
    let fds = unsafe { &mut *fds.cast::<Vec<pollfd>>() };
    let index = fds.len() as c_int;
    fds.push(pollfd {
        fd,
        events: poll_events(events),
        revents: 0,
    });
    index
}

unsafe extern "C" fn get_events(index: c_int, fds: *mut c_void) -> c_int {
    let fds = unsafe { &*fds.cast::<Vec<pollfd>>() };
    fds.get(index as usize)
        .map_or(0, |fd| slirp_events(fd.revents))
}

fn ipv4(ip: Ipv4Addr) -> in_addr {
    in_addr {
        s_addr: u32::from_ne_bytes(ip.octets()),
    }
}

/// Starts the gateway thread and returns the socket to hand to libkrun's virtio-net.
/// Returns after every port forward is in place.
pub fn start(ports: &[(u16, u16)]) -> Result<UnixDatagram> {
    let (nic, peer) = UnixDatagram::pair()?;
    // macOS defaults to a 4 KiB datagram receive buffer, which drops TCP bursts.
    for socket in [&nic, &peer] {
        set_buffer(socket, libc::SO_SNDBUF, 1 << 20)?;
        set_buffer(socket, libc::SO_RCVBUF, 4 << 20)?;
    }
    nic.set_nonblocking(true)?;
    let ports = ports.to_vec();
    let (ready, result) = sync_channel(1);
    std::thread::Builder::new()
        .name("omvm-slirp".into())
        .spawn(move || {
            if let Err(e) = serve(nic, &ports, &ready) {
                let _ = ready.try_send(Err(e.to_string()));
                eprintln!("network gateway: {e}");
            }
        })?;
    result.recv()?.map_err(err)?;
    Ok(peer)
}

/// Runs libslirp for the worker's lifetime. Sends Ok on `ready` once forwarding works.
fn serve(
    nic: UnixDatagram,
    ports: &[(u16, u16)],
    ready: &SyncSender<std::result::Result<(), String>>,
) -> Result<()> {
    let api = Api::load()?;
    let config = config();
    let state = State {
        nic,
        since: Instant::now(),
    };
    // SAFETY: state/callbacks outlive the Slirp instance and all calls run on this thread.
    let slirp = unsafe {
        (api.new)(
            &config,
            &CALLBACKS,
            (&state as *const State).cast_mut().cast(),
        )
    };
    if slirp.is_null() {
        return Err(err("initialize libslirp"));
    }
    let result = forward_ports(&api, slirp, ports)
        .and_then(|()| Ok(ready.send(Ok(()))?))
        .and_then(|()| Ok(relay(&api, slirp, &state.nic)?));
    unsafe { (api.cleanup)(slirp) };
    result
}

fn config() -> Config {
    // SAFETY: every Config field (integers, booleans, pointers, and addresses) permits zero.
    let mut config: Config = unsafe { std::mem::zeroed() };
    config.version = 1;
    config.ipv4 = true;
    let mask = u32::MAX << (32 - PREFIX_LEN);
    config.network = ipv4(Ipv4Addr::from(u32::from(GUEST) & mask));
    config.mask = ipv4(Ipv4Addr::from(mask));
    config.gateway = ipv4(GATEWAY);
    config.dhcp_start = ipv4(GUEST);
    config.dns = ipv4(DNS);
    // The guest must not reach host services through the gateway address.
    config.disable_host_loopback = true;
    config.mtu = MTU.into();
    config.mru = MTU.into();
    config
}

/// IPv4 needs no external timer callbacks: libslirp includes its deadlines in pollfds_fill.
const CALLBACKS: Callbacks = Callbacks {
    send_packet,
    guest_error: ignore_error,
    clock,
    timer_new: None,
    timer_free: None,
    timer_mod: None,
    register: ignore_fd,
    unregister: ignore_fd,
    notify: noop,
};

fn forward_ports(api: &Api, slirp: Slirp, ports: &[(u16, u16)]) -> Result<()> {
    for &(host, guest) in ports {
        // SAFETY: slirp is live and only used on this thread.
        let rc = unsafe {
            (api.add_hostfwd)(
                slirp,
                0, // TCP
                ipv4(Ipv4Addr::LOCALHOST),
                host.into(),
                ipv4(GUEST),
                guest.into(),
            )
        };
        if rc != 0 {
            return Err(err(format!(
                "cannot forward TCP 127.0.0.1:{host} to guest port {guest}"
            )));
        }
    }
    Ok(())
}

fn set_buffer(socket: &UnixDatagram, option: c_int, size: c_int) -> io::Result<()> {
    // SAFETY: the socket fd is live and the option value is a c_int.
    let rc = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            option,
            (&size as *const c_int).cast(),
            size_of::<c_int>() as libc::socklen_t,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Frames read per poll, so a busy guest does not starve the host sockets.
const MAX_FRAMES: usize = 64;

/// Poll loop: wait on the guest socket and libslirp's sockets, then let libslirp
/// process ready host sockets and feed it frames the guest sent.
fn relay(api: &Api, slirp: Slirp, nic: &UnixDatagram) -> io::Result<()> {
    let mut fds = Vec::new();
    // An MTU-sized IP packet plus the Ethernet header.
    let mut frame = vec![0; usize::from(MTU) + 14];
    loop {
        fds.clear();
        fds.push(pollfd {
            fd: nic.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        let opaque = (&mut fds as *mut Vec<pollfd>).cast();
        let mut timeout = u32::MAX;
        // SAFETY: callbacks use this live vector synchronously, without retaining its pointer.
        unsafe { (api.pollfds_fill)(slirp, &mut timeout, add_poll, opaque) };
        let timeout = if timeout == u32::MAX {
            -1
        } else {
            timeout.min(c_int::MAX as u32) as c_int
        };
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
        if rc < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        unsafe { (api.pollfds_poll)(slirp, 0, get_events, opaque) };
        if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return Ok(());
        }
        if fds[0].revents & libc::POLLIN != 0 {
            for _ in 0..MAX_FRAMES {
                match nic.recv(&mut frame) {
                    Ok(n) => unsafe { (api.input)(slirp, frame.as_ptr(), n as c_int) },
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(e),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poll_events_match_libslirp_bits() {
        // SLIRP_POLL_IN, _OUT, _PRI, _ERR and _HUP in libslirp.h.
        for (slirp, poll) in [
            (1, libc::POLLIN),
            (2, libc::POLLOUT),
            (4, libc::POLLPRI),
            (8, libc::POLLERR),
            (16, libc::POLLHUP),
        ] {
            assert_eq!(poll_events(slirp), poll);
            assert_eq!(slirp_events(poll), slirp);
        }
        assert_eq!(poll_events(1 | 2), libc::POLLIN | libc::POLLOUT);
        // poll(2) reports POLLNVAL, which libslirp has no bit for.
        assert_eq!(slirp_events(libc::POLLIN | libc::POLLNVAL), 1);
    }
}
