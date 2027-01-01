//! poll(2) for the modules that wait on several descriptors, buffer sizes for datagram
//! sockets, socket calls that tolerate a closed peer on macOS, passing a descriptor to one
//! child only, output to stdout, and running commands and their exit statuses.
use crate::{Result, err};
use std::fmt;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, ExitStatus};
use std::time::Duration;

/// Keep worker services available after transient accept errors. Back off if
/// the process is out of descriptors rather than spinning on the listener.
pub fn incoming(listener: &UnixListener) -> impl Iterator<Item = UnixStream> {
    listener.incoming().filter_map(|result| match result {
        Ok(stream) => Some(stream),
        Err(e) if e.kind() == io::ErrorKind::Interrupted => None,
        Err(e) => {
            let _ = writeln!(
                io::stderr(),
                "{}: accept: {e}",
                std::thread::current().name().unwrap_or("omvm")
            );
            std::thread::sleep(Duration::from_millis(100));
            None
        }
    })
}

/// Writes to stdout. One whose reader has gone, as after `| head`, takes no more output
/// but does not stop the command.
pub fn write_stdout(text: fmt::Arguments) -> io::Result<()> {
    match io::stdout().write_fmt(text) {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}

/// A process's exit status as a shell reports it: 128 plus the signal that ended it.
pub fn status_code(status: ExitStatus) -> i32 {
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

pub fn status(cmd: &mut Command) -> Result<ExitStatus> {
    cmd.status().map_err(|e| err(format!("start {cmd:?}: {e}")))
}

pub fn check_command(cmd: &mut Command) -> Result<()> {
    let status = status(cmd)?;
    successful(&cmd.get_program().to_string_lossy(), status)
}

pub fn successful(action: &str, status: ExitStatus) -> Result<()> {
    status
        .success()
        .then_some(())
        .ok_or_else(|| err(format!("{action} exited with {status}")))
}

/// Passes `fd`, which this process keeps closed on exec, to the child that `command`
/// spawns, and to no other child. This process's copy closes with `command`.
pub fn inherit_fd(command: &mut Command, fd: OwnedFd) {
    // SAFETY: fcntl is async-signal-safe and changes only the child's copy of `fd`.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

pub fn pollfd(fd: RawFd, events: libc::c_short) -> libc::pollfd {
    libc::pollfd {
        fd,
        events,
        revents: 0,
    }
}

/// Waits until one of `fds` is ready, or until `timeout` unless it is None, and returns
/// whether one is. A signal counts as nothing ready, so callers loop as on a timeout.
pub fn poll(fds: &mut [libc::pollfd], timeout: Option<Duration>) -> io::Result<bool> {
    let ms = timeout.map_or(-1, |d| {
        d.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32
    });
    // SAFETY: the slice holds as many initialized pollfd entries as passed.
    let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) };
    if ready >= 0 {
        return Ok(ready > 0);
    }
    let e = io::Error::last_os_error();
    if e.kind() != io::ErrorKind::Interrupted {
        return Err(e);
    }
    fds.iter_mut().for_each(|fd| fd.revents = 0);
    Ok(false)
}

/// The libkrun NIC and its peer both carry jumbo Ethernet frames.
pub fn datagram_pair() -> io::Result<(UnixDatagram, UnixDatagram)> {
    let (a, b) = UnixDatagram::pair()?;
    set_datagram_buffers(&a)?;
    set_datagram_buffers(&b)?;
    Ok((a, b))
}

/// Room for bursts of frames on a datagram socket. macOS defaults to a 4 KiB receive
/// buffer, which drops TCP bursts, and its send buffer limits the size of a datagram.
pub fn set_datagram_buffers(socket: &impl AsRawFd) -> io::Result<()> {
    set_buffer(socket, libc::SO_SNDBUF, 1 << 20)?;
    set_buffer(socket, libc::SO_RCVBUF, 4 << 20)
}

/// Enlarges a Unix stream socket's buffers; macOS defaults to 8 KiB.
pub fn set_stream_buffers(socket: &impl AsRawFd) {
    for option in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
        for size in [1 << 20, 512 << 10, 256 << 10] {
            if set_buffer(socket, option, size).is_ok() {
                break;
            }
        }
    }
}

/// Sets the socket buffer `option` to `size` bytes.
fn set_buffer(socket: &impl AsRawFd, option: libc::c_int, size: libc::c_int) -> io::Result<()> {
    // SAFETY: the socket fd is live and the option value is a c_int.
    let rc = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            option,
            (&size as *const libc::c_int).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// macOS fails with EINVAL once both directions have closed, when reads and writes no
/// longer block.
pub fn set_read_timeout(stream: &UnixStream, timeout: Duration) -> io::Result<()> {
    except_on_macos(libc::EINVAL, stream.set_read_timeout(Some(timeout)))
}

/// Fails as [`set_read_timeout`] does.
pub fn set_write_timeout(stream: &UnixStream, timeout: Option<Duration>) -> io::Result<()> {
    except_on_macos(libc::EINVAL, stream.set_write_timeout(timeout))
}

/// Whether `expected` is the next thing to arrive, with each read waiting up to `timeout`.
pub fn receives<const N: usize>(
    mut stream: &UnixStream,
    expected: &[u8; N],
    timeout: Duration,
) -> bool {
    let mut received = [0; N];
    set_read_timeout(stream, timeout).is_ok()
        && stream.read_exact(&mut received).is_ok()
        && &received == expected
}

/// macOS fails with ENOTCONN once writing has been shut down or the peer has closed, when
/// the peer has already seen the end or is gone.
pub fn shutdown_write(stream: &UnixStream) -> io::Result<()> {
    except_on_macos(libc::ENOTCONN, stream.shutdown(Shutdown::Write))
}

fn except_on_macos(errno: libc::c_int, result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(e) if cfg!(target_os = "macos") && e.raw_os_error() == Some(errno) => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_pass_through_and_signals_add_128() {
        assert_eq!(status_code(ExitStatus::from_raw(3 << 8)), 3);
        assert_eq!(status_code(ExitStatus::from_raw(libc::SIGKILL)), 137);
    }

    #[test]
    fn only_a_closed_socket_fails_to_set_a_timeout_silently() {
        let (ours, peer) = UnixStream::pair().unwrap();
        drop(peer);
        set_read_timeout(&ours, Duration::from_secs(1)).unwrap();
        set_write_timeout(&ours, None).unwrap();
        assert!(set_read_timeout(&ours, Duration::ZERO).is_err());
    }

    #[test]
    fn writing_can_be_shut_down_again_and_after_the_peer_has_closed() {
        let (ours, peer) = UnixStream::pair().unwrap();
        shutdown_write(&ours).unwrap();
        shutdown_write(&ours).unwrap();
        drop(peer);
        shutdown_write(&ours).unwrap();
    }
}
