//! The macOS system resolver, served on loopback as the resolver of the NAT's DNS
//! forwarding, so that guest queries follow the host's per-domain DNS settings, such as a
//! VPN's, as other macOS programs do.

use super::wire::{self, Record};
use super::{A, AAAA, IN};
use std::ffi::{CStr, CString, c_char, c_void};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(4);
const STREAM_IDLE: Duration = Duration::from_secs(20);
// Other local processes can reach the server too, so it serves only as many queries and
// streams at once as the NAT sends.
const MAX_THREADS: usize = super::MAX_DNS_UDP_FDS + crate::DNS_TCP_FLOWS;
/// The server's sockets: its own two and one per thread.
pub(crate) const DESCRIPTORS: usize = 2 + MAX_THREADS;
const RETURN_INTERMEDIATES: u32 = 0x1000;
const MORE_COMING: u32 = 0x1;
const ADD: u32 = 0x2;
const NO_SUCH_RECORD: i32 = -65554;

type ServiceRef = *mut c_void;
type QueryReply = extern "C" fn(
    ServiceRef,
    u32,
    u32,
    i32,
    *const c_char,
    u16,
    u16,
    u16,
    *const c_void,
    u32,
    *mut c_void,
);

// dns_sd.h, in libSystem.
unsafe extern "C" {
    fn DNSServiceQueryRecord(
        service: *mut ServiceRef,
        flags: u32,
        interface: u32,
        fullname: *const c_char,
        rrtype: u16,
        rrclass: u16,
        reply: QueryReply,
        context: *mut c_void,
    ) -> i32;
    fn DNSServiceRefSockFD(service: ServiceRef) -> i32;
    fn DNSServiceProcessResult(service: ServiceRef) -> i32;
    fn DNSServiceRefDeallocate(service: ServiceRef);
}

/// The server's address, the same for UDP and TCP, starting it on first use.
pub(super) fn address() -> Option<SocketAddr> {
    static ADDRESS: OnceLock<Option<SocketAddr>> = OnceLock::new();
    *ADDRESS.get_or_init(|| start().ok())
}

fn start() -> io::Result<SocketAddr> {
    for _ in 0..16 {
        let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        let address = udp.local_addr()?;
        let Ok(tcp) = TcpListener::bind(address) else {
            continue;
        };
        thread::spawn(move || serve_udp(udp));
        thread::spawn(move || {
            for stream in tcp.incoming().flatten() {
                spawn(move || {
                    let _ = serve_stream(stream);
                });
            }
        });
        return Ok(address);
    }
    Err(io::Error::other(
        "no loopback port free for both UDP and TCP",
    ))
}

/// Runs `f` on a new thread unless MAX_THREADS are running.
fn spawn(f: impl FnOnce() + Send + 'static) {
    static RUNNING: AtomicUsize = AtomicUsize::new(0);
    if RUNNING.fetch_add(1, Ordering::Relaxed) >= MAX_THREADS {
        RUNNING.fetch_sub(1, Ordering::Relaxed);
        return;
    }
    let spawned = thread::Builder::new().spawn(move || {
        f();
        RUNNING.fetch_sub(1, Ordering::Relaxed);
    });
    if spawned.is_err() {
        RUNNING.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Answers each datagram on its own thread.
fn serve_udp(socket: UdpSocket) {
    let mut buf = vec![0; 65535];
    while let Ok((n, peer)) = socket.recv_from(&mut buf) {
        let (Ok(socket), query) = (socket.try_clone(), buf[..n].to_vec()) else {
            continue;
        };
        spawn(move || {
            if let Some(question) = wire::question(&query) {
                let limit = wire::udp_limit(&query, question.len());
                let _ = socket.send_to(&respond(question, limit), peer);
            }
        });
    }
}

fn serve_stream(mut stream: TcpStream) -> io::Result<()> {
    stream.set_read_timeout(Some(STREAM_IDLE))?;
    loop {
        let mut len = [0; 2];
        stream.read_exact(&mut len)?;
        let mut query = vec![0; usize::from(u16::from_be_bytes(len))];
        stream.read_exact(&mut query)?;
        let Some(question) = wire::question(&query) else {
            return Ok(());
        };
        let response = respond(question, usize::from(u16::MAX));
        let mut frame = (response.len() as u16).to_be_bytes().to_vec();
        frame.extend_from_slice(&response);
        stream.write_all(&frame)?;
    }
}

/// A name without records of the asked type is NXDOMAIN only if it has no address
/// either, and a failed lookup is SERVFAIL. A response over `limit` is truncated.
fn respond(question: &[u8], limit: usize) -> Vec<u8> {
    let (name, kind, class) = wire::query_name(question);
    let deadline = Instant::now() + LOOKUP_TIMEOUT;
    let (rcode, answers) = match lookup(name, kind, class, deadline) {
        Some(Answer::Records(records)) => (0, records),
        Some(Answer::Missing) => match has_address(name, deadline) {
            Some(true) => (0, Vec::new()),
            Some(false) => (3, Vec::new()),
            None => (2, Vec::new()),
        },
        None => (2, Vec::new()),
    };
    let response = wire::response(question, rcode, &answers);
    if response.len() <= limit {
        return response;
    }
    let mut truncated = wire::response(question, rcode, &[]);
    truncated[2] |= 0x02;
    truncated
}

fn has_address(name: &[u8], deadline: Instant) -> Option<bool> {
    let mut failed = false;
    for kind in [A, AAAA] {
        match lookup(name, kind, IN, deadline) {
            Some(Answer::Records(records)) if records.iter().any(|r| r.kind == kind) => {
                return Some(true);
            }
            Some(Answer::Records(_)) | Some(Answer::Missing) => {}
            None => failed = true,
        }
    }
    (!failed).then_some(false)
}

enum Answer {
    Records(Vec<Record>),
    Missing,
}

#[derive(Default)]
struct Lookup {
    records: Vec<Record>,
    missing: bool,
    failed: bool,
    done: bool,
}

/// The first answer from mDNSResponder by `deadline`, or None for a failure.
fn lookup(name: &[u8], kind: u16, class: u16, deadline: Instant) -> Option<Answer> {
    let fullname = CString::new(wire::presentation(name)).ok()?;
    let mut state = Lookup::default();
    let mut service: ServiceRef = std::ptr::null_mut();
    // SAFETY: `state` outlives `service`, which is deallocated below.
    let error = unsafe {
        DNSServiceQueryRecord(
            &mut service,
            RETURN_INTERMEDIATES,
            0,
            fullname.as_ptr(),
            kind,
            class,
            reply,
            (&raw mut state).cast(),
        )
    };
    if error != 0 {
        return None;
    }
    // SAFETY: `service` is valid until deallocated.
    let fd = unsafe { DNSServiceRefSockFD(service) };
    while !state.done && !state.failed {
        let left = deadline.saturating_duration_since(Instant::now());
        let mut pollfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll reads and updates one initialized entry; the reply callback gets
        // `state` through its context.
        let ready = unsafe { libc::poll(&mut pollfd, 1, left.as_millis().max(1) as i32) };
        if left.is_zero() || ready <= 0 || unsafe { DNSServiceProcessResult(service) } != 0 {
            state.failed = true;
        }
    }
    // SAFETY: `service` came from DNSServiceQueryRecord and is not used afterwards.
    unsafe { DNSServiceRefDeallocate(service) };
    if state.failed {
        None
    } else if !state.records.is_empty() {
        Some(Answer::Records(state.records))
    } else {
        state.missing.then_some(Answer::Missing)
    }
}

extern "C" fn reply(
    _: ServiceRef,
    flags: u32,
    _: u32,
    error: i32,
    fullname: *const c_char,
    kind: u16,
    class: u16,
    len: u16,
    data: *const c_void,
    ttl: u32,
    context: *mut c_void,
) {
    // SAFETY: `context` is the Lookup that `lookup` passed and keeps alive.
    let state = unsafe { &mut *context.cast::<Lookup>() };
    match error {
        0 if flags & ADD != 0 => {
            // SAFETY: dns_sd passes a NUL-terminated name and `len` bytes of record data.
            let name = unsafe { CStr::from_ptr(fullname) }
                .to_str()
                .ok()
                .and_then(wire::wire_name);
            let data = if len == 0 {
                Vec::new()
            } else {
                unsafe { std::slice::from_raw_parts(data.cast::<u8>(), usize::from(len)) }.to_vec()
            };
            match name {
                Some(name) => state.records.push(Record {
                    name,
                    kind,
                    class,
                    ttl,
                    data,
                }),
                None => state.failed = true,
            }
        }
        0 => {}
        NO_SUCH_RECORD => state.missing = true,
        _ => state.failed = true,
    }
    if flags & MORE_COMING == 0 {
        state.done = true;
    }
}
