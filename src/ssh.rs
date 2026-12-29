//! The host's SSH access to a guest: the generated client config, the OpenSSH commands
//! that use it, and the proxy to the VM's socket.
use crate::vm::{self, Vm};
use crate::{Result, base, err, file, lock, sys};
use std::convert::Infallible;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::num::NonZeroU16;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

/// A connection to the guest's sshd and the first data it sent.
pub struct Ready {
    stream: UnixStream,
    first: Vec<u8>,
}

/// Connects to `socket` and waits for the guest's sshd to send something. None if the
/// socket refuses or the connection ends first: the VM is stopped or still booting.
/// Waits for as long as the guest's relay retries sshd.
pub fn connect_ready(socket: &Path) -> Option<Ready> {
    let mut stream = UnixStream::connect(socket).ok()?;
    let mut first = vec![0; RELAY_CHUNK];
    let n = stream.read(&mut first).ok().filter(|&n| n > 0)?;
    first.truncate(n);
    Some(Ready { stream, first })
}

/// Relays stdio to the guest's sshd.
pub fn relay_guest(socket: &Path) -> Result<()> {
    relay_ready(connect(socket)?)
}

/// `relay_guest` that connects only while `worker` runs the VM.
pub fn relay_worker(socket: &Path, worker: libc::pid_t) -> Result<()> {
    let dir = socket.parent().ok_or_else(|| err("missing VM directory"))?;
    let vm = Vm::load_dir(dir)?;
    // Check and connect under the same lock, so a different boot cannot take over the socket.
    let guard = lock::lifecycle(vm.state(), vm.name())?;
    if !vm.running()? || vm.worker_pid()? != worker {
        return Err(err("VM stopped or restarted during guest setup"));
    }
    let ready = connect(socket)?;
    drop(guard);
    relay_ready(ready)
}

fn connect(socket: &Path) -> Result<Ready> {
    let stream = UnixStream::connect(socket).map_err(|e| {
        err(format!(
            "connect {}: {e}; is the VM running?",
            socket.display()
        ))
    })?;
    Ok(Ready {
        stream,
        first: Vec::new(),
    })
}

/// Relays stdio over `ready`, starting with what the guest sent first.
pub fn relay_ready(ready: Ready) -> Result<()> {
    let Ready { stream, first } = ready;
    sys::set_stream_buffers(&stream);
    // libkrun 1.x, which workers started by omvm 0.6.0 or earlier keep, stalls every vsock
    // connection of the VM while one host socket is full.
    // Out of SSH's process group, a stopped SSH (Ctrl-Z) does not stop this relay.
    // SAFETY: setpgid takes plain integers and has no memory-safety preconditions.
    unsafe { libc::setpgid(0, 0) };
    let upstream = stream.try_clone()?;
    // Unbuffered handles: SSH must see each chunk as soon as it arrives.
    let stdin = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    thread::spawn(move || {
        let _ = relay(stdin, &upstream);
        let _ = upstream.shutdown(Shutdown::Write);
    });
    let mut stdout = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    let result = stdout
        .write_all(&first)
        .and_then(|()| relay_buffered(&stream, stdout));
    match result {
        // SSH closes the pipe once its session ends.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => Ok(result?),
    }
}

const RELAY_CHUNK: usize = 256 * 1024;
/// OpenSSH's window is 2 MiB per channel.
const MAX_PENDING: usize = 64 << 20;

/// A plain read/write loop. On Linux, io::copy splices between pipes and sockets,
/// which stalled SSH's handshake through this proxy.
fn relay(mut from: impl Read, mut to: impl Write) -> io::Result<()> {
    let mut buf = vec![0; RELAY_CHUNK];
    loop {
        match from.read(&mut buf)? {
            0 => return Ok(()),
            n => to.write_all(&buf[..n])?,
        }
    }
}

/// `relay` that keeps reading `from` while `to` is full, holding what it read in memory.
/// A guest that keeps to SSH's channel windows stays far below `MAX_PENDING`. Until `to`
/// fills, it makes the same calls as `relay`; a reader thread instead slowed bulk transfers.
fn relay_buffered(mut from: &UnixStream, mut to: impl Write + AsRawFd) -> io::Result<()> {
    set_nonblocking(&to)?;
    let mut buf = vec![0; RELAY_CHUNK];
    let mut pending = Vec::new();
    let mut sent = 0;
    let mut open = true;
    while open || !pending.is_empty() {
        let (readable, writable) = if pending.is_empty() {
            (true, false)
        } else {
            // poll(2) skips a negative descriptor.
            let fd = if open { from.as_raw_fd() } else { -1 };
            let mut fds = [
                sys::pollfd(fd, libc::POLLIN),
                sys::pollfd(to.as_raw_fd(), libc::POLLOUT),
            ];
            sys::poll(&mut fds, None)?;
            (fds[0].revents != 0, fds[1].revents != 0)
        };
        if writable {
            sent += write_some(&mut to, &pending[sent..])?;
            if sent == pending.len() || (sent >= RELAY_CHUNK && sent * 2 >= pending.len()) {
                pending.drain(..sent);
                sent = 0;
            }
        }
        if readable {
            let n = from.read(&mut buf)?;
            open = n > 0;
            let written = if pending.is_empty() && open {
                write_some(&mut to, &buf[..n])?
            } else {
                0
            };
            if written < n {
                pending.extend_from_slice(&buf[written..n]);
                if pending.len() - sent > MAX_PENDING {
                    return Err(io::Error::other("the guest sent too much unread data"));
                }
            }
        }
    }
    Ok(())
}

/// Writes what `to` takes now.
fn write_some(to: &mut impl Write, data: &[u8]) -> io::Result<usize> {
    match to.write(data) {
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(0),
        result => result,
    }
}

fn set_nonblocking(fd: &impl AsRawFd) -> io::Result<()> {
    let fd = fd.as_raw_fd();
    // SAFETY: fcntl on a live descriptor with integer arguments.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Guest processes using the host agent need a loaded key.
pub fn require_agent_keys() -> Result<()> {
    let fail = |detail: &str| {
        err(format!(
            "SSH agent has no usable keys; check SSH_AUTH_SOCK and load a key with ssh-add ({detail}), or disable the agent with --no-ssh-agent on create or update"
        ))
    };
    let socket = std::env::var_os("SSH_AUTH_SOCK")
        .filter(|v| !v.is_empty())
        .ok_or_else(|| fail("SSH_AUTH_SOCK is not set"))?;
    agent_has_keys(Path::new(&socket)).map_err(|e| fail(&e.to_string()))
}

/// Queries an SSH agent socket directly with `SSH_AGENTC_REQUEST_IDENTITIES`.
fn agent_has_keys(socket: &Path) -> Result<()> {
    const REQUEST_IDENTITIES: [u8; 5] = [0, 0, 0, 1, 11];
    const IDENTITIES_ANSWER: u8 = 12;
    const TIMEOUT: Duration = Duration::from_secs(5);
    let mut stream = UnixStream::connect(socket)?;
    let _ = sys::set_read_timeout(&stream, TIMEOUT);
    let _ = sys::set_write_timeout(&stream, Some(TIMEOUT));
    stream.write_all(&REQUEST_IDENTITIES)?;
    let mut prefix = [0u8; 5];
    stream.read_exact(&mut prefix)?;
    let len = u32::from_be_bytes(prefix[0..4].try_into().unwrap());
    let mut count = [0u8; 4];
    if prefix[4] == IDENTITIES_ANSWER && len >= 5 {
        stream.read_exact(&mut count)?;
    }
    if u32::from_be_bytes(count) == 0 {
        return Err(err("the agent has no identities"));
    }
    Ok(())
}

fn ssh_path(path: &Path) -> Result<String> {
    let text = path
        .to_str()
        .ok_or_else(|| err(format!("{} must be UTF-8 to invoke SSH", path.display())))?;
    // OpenSSH expands tokens in paths and runs ProxyCommand through the shell.
    if text.contains(['\n', '\r', '%', '$', '"', '\\', '`']) {
        return Err(err(format!(
            "{} contains characters unsupported in SSH configuration",
            path.display()
        )));
    }
    Ok(text.to_owned())
}

/// `ProxyCommand` passes `config_dir` to the VMs it starts. `dir` is the VM's directory or
/// its staging directory.
pub fn write_config(vm: &Vm, dir: &Path, config_dir: &Path) -> Result<()> {
    Ok(file::replace(&config_path(dir), &config(vm, config_dir)?)?)
}

fn config_path(dir: &Path) -> PathBuf {
    dir.join("ssh_config")
}

/// This binary by the path it was invoked with. Linux resolves `current_exe` to the
/// target of a package manager's link, a versioned path that an upgrade removes.
fn invoked_executable() -> Result<PathBuf> {
    let arg0 = std::env::args_os().next().unwrap_or_default();
    match invoked(&arg0, &std::env::var_os("PATH").unwrap_or_default()) {
        Some(path) => Ok(std::path::absolute(path)?),
        None => Ok(std::env::current_exe()?),
    }
}

/// `arg0` as a shell finds it, without resolving links.
fn invoked(arg0: &OsStr, path: &OsStr) -> Option<PathBuf> {
    if arg0.as_bytes().contains(&b'/') {
        return Some(arg0.into());
    }
    std::env::split_paths(path)
        .map(|dir| dir.join(arg0))
        .find(|candidate| candidate.is_file())
}

/// The VM's only SSH client settings: omvm and external clients both use this host block.
/// It is rewritten only on start, so later releases must accept its `__proxy` call.
/// AES-GCM comes first: with AES instructions, it moves data faster than ChaCha20.
/// macOS's /etc/ssh/crypto.conf puts ecdh-sha2-nistp256 first; removing it restores
/// OpenSSH's post-quantum default without naming algorithms older clients lack.
fn config(vm: &Vm, config_dir: &Path) -> Result<String> {
    let alias = vm.ssh_alias();
    let executable = ssh_path(&invoked_executable()?)?;
    let state = ssh_path(vm.state())?;
    let config_dir = ssh_path(config_dir)?;
    let name = vm.name();
    let known = ssh_path(&vm.dir().join("known_hosts"))?;
    let key = ssh_path(&vm.client_key())?;
    let user = base::USER;
    Ok(format!(
        "Host {alias}
    User {user}
    ProxyCommand \"{executable}\" __proxy \"{state}\" \"{config_dir}\" {name}
    IdentityFile \"{key}\"
    IdentitiesOnly yes
    PreferredAuthentications publickey
    Ciphers ^aes128-gcm@openssh.com,aes256-gcm@openssh.com
    KexAlgorithms -ecdh-sha2-nistp256
    ForwardAgent no
    StrictHostKeyChecking yes
    HostKeyAlias {alias}
    UserKnownHostsFile \"{known}\"
    GlobalKnownHostsFile /dev/null
"
    ))
}

pub fn command(vm: &Vm, tty: bool) -> Command {
    let mut cmd = session(vm, tty);
    cmd.arg(vm.ssh_alias());
    cmd
}

fn session(vm: &Vm, tty: bool) -> Command {
    let mut cmd = client("ssh", vm);
    if tty {
        // Keeps "Connection to ... closed." out of stderr after a TTY session.
        cmd.args(["-o", "RequestTTY=force", "-o", "LogLevel=error"]);
    } else {
        cmd.args(["-o", "RequestTTY=no"]);
    }
    cmd
}

/// `command` that connects only while the VM runs: its `ProxyCommand` starts nothing.
pub fn command_running(vm: &Vm, worker: Option<libc::pid_t>, tty: bool) -> Result<Command> {
    let executable = ssh_path(&invoked_executable()?)?;
    let socket = ssh_path(&vm.ssh_socket())?;
    let mut cmd = session(vm, tty);
    let worker = worker.map_or(String::new(), |pid| format!(" {pid}"));
    let proxy = format!("ProxyCommand=\"{executable}\" __ssh_relay \"{socket}\"{worker}");
    // The first value of an option wins, so this overrides the config's ProxyCommand.
    cmd.arg("-o").arg(proxy).arg(vm.ssh_alias());
    Ok(cmd)
}

pub fn forward(vm: &Vm, port: NonZeroU16) -> Result<Infallible> {
    // Replace omvm so the SSH listener shares the foreground command's lifetime.
    exec(
        client("ssh", vm)
            .args(["-nNT", "-o", "ExitOnForwardFailure=yes", "-L"])
            // A server in the guest may listen only on ::1.
            .arg(format!("127.0.0.1:{port}:localhost:{port}"))
            .arg(vm.ssh_alias()),
    )
}

/// Replaces omvm with the OpenSSH client `cmd`. Returns only if it could not run.
pub fn exec(cmd: &mut Command) -> Result<Infallible> {
    let error = cmd.exec();
    Err(err(format!(
        "could not run {}: {error}",
        cmd.get_program().display()
    )))
}

/// Recursive scp between a host path and a guest path.
pub fn scp(vm: &Vm, host: &str, guest: &str, upload: bool) -> Command {
    let mut cmd = client("scp", vm);
    let guest = format!("{}:{guest}", vm.ssh_alias());
    let (from, to) = if upload {
        (host, &*guest)
    } else {
        (&*guest, host)
    };
    if scp_has_sftp_options() {
        cmd.args(["-X", "buffer=261120", "-X", "nrequests=128"]);
    }
    cmd.args(["-r", "--", from, to]);
    cmd
}

/// Whether scp has `-X`, which older OpenSSH, such as Ubuntu 22.04's, rejects.
fn scp_has_sftp_options() -> bool {
    // Without arguments, scp prints its usage.
    Command::new("scp")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stderr).contains("[-X "))
}

/// An OpenSSH client that reads only the VM's generated config.
fn client(program: &str, vm: &Vm) -> Command {
    let mut cmd = Command::new(program);
    // OpenSSH runs ProxyCommand through $SHELL -c; avoid user login shells such as zsh.
    cmd.env("SHELL", "/bin/sh");
    cmd.arg("-F").arg(config_path(&vm.dir()));
    // With ProxyCommand, ConnectTimeout lasts until the banner, so it covers starting the VM.
    let connect_timeout = format!("ConnectTimeout={}", vm::START_TIMEOUT.as_secs() + 5);
    for opt in [
        "BatchMode=yes",
        &connect_timeout,
        "ServerAliveInterval=5",
        "ServerAliveCountMax=2",
    ] {
        cmd.args(["-o", opt]);
    }
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::net::UnixListener;

    #[test]
    fn ready_only_once_the_guest_sends() {
        let dir = crate::scratch("connect-ready");
        let socket = dir.join("ssh.sock");
        assert!(connect_ready(&socket).is_none());
        let listener = UnixListener::bind(&socket).unwrap();
        let guest = thread::spawn(move || {
            drop(listener.accept().unwrap());
            listener.accept().unwrap().0.write_all(b"SSH-").unwrap();
        });
        assert!(connect_ready(&socket).is_none());
        assert_eq!(connect_ready(&socket).unwrap().first, b"SSH-");
        guest.join().unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_invoked_link_is_kept() {
        let dir = crate::scratch("invoked");
        let real = dir.join("Cellar/omvm/1.0/bin/omvm");
        fs::create_dir_all(real.parent().unwrap()).unwrap();
        fs::write(&real, "").unwrap();
        fs::create_dir(dir.join("bin")).unwrap();
        let link = dir.join("bin/omvm");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let path = std::env::join_paths([&dir.join("empty"), &dir.join("bin")]).unwrap();
        assert_eq!(invoked(OsStr::new("omvm"), &path), Some(link.clone()));
        assert_eq!(invoked(link.as_os_str(), OsStr::new("")), Some(link));
        assert_eq!(invoked(OsStr::new("omvm"), OsStr::new("")), None);
        assert_eq!(invoked(OsStr::new(""), &path), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_guest_is_read_while_ssh_is_not() {
        let data: Vec<u8> = (0..4 << 20).map(|i| i as u8).collect();
        let (mut guest, host) = UnixStream::pair().unwrap();
        let (mut ssh, proxy) = UnixStream::pair().unwrap();
        let relay = thread::spawn(move || relay_buffered(&host, proxy));
        // Far more than the sockets hold, written before SSH reads any of it.
        guest.write_all(&data).unwrap();
        drop(guest);
        let mut received = vec![];
        ssh.read_to_end(&mut received).unwrap();
        relay.join().unwrap().unwrap();
        assert!(received == data);
    }

    #[test]
    fn a_guest_that_ignores_ssh_windows_is_cut_off() {
        let (mut guest, host) = UnixStream::pair().unwrap();
        let (_ssh, proxy) = UnixStream::pair().unwrap();
        let relay = thread::spawn(move || relay_buffered(&host, proxy));
        let chunk = vec![0; 1 << 20];
        assert!((0..2 * MAX_PENDING / chunk.len()).any(|_| guest.write_all(&chunk).is_err()));
        assert!(relay.join().unwrap().is_err());
    }

    #[test]
    fn ssh_command_reads_only_the_vm_config() {
        let vm = crate::vm::scratch("ssh command");
        let cmd = command(&vm, true);
        let args: Vec<_> = cmd.get_args().collect();
        let config = vm.dir().join("ssh_config");
        assert_eq!(args[..2], ["-F".as_ref(), config.as_os_str()]);
        assert!(args.contains(&"RequestTTY=force".as_ref()));
        assert!(args.contains(&"LogLevel=error".as_ref()));
        assert_eq!(args.last().unwrap(), &"vm.omvm");
        fs::remove_dir_all(vm.state()).unwrap();
    }

    #[test]
    fn ssh_config_proxies_to_the_vm_and_pins_its_host_key() {
        let vm = crate::vm::scratch("ssh home");
        let config = config(&vm, Path::new("/tmp/omvm config")).unwrap();
        let dir = vm.dir();
        let (state, dir) = (vm.state().display(), dir.display());
        for line in [
            "Host vm.omvm\n".to_owned(),
            format!(" __proxy \"{state}\" \"/tmp/omvm config\" vm\n"),
            format!("    IdentityFile \"{dir}/id_ed25519\"\n"),
            "    KexAlgorithms -ecdh-sha2-nistp256\n".to_owned(),
            "    StrictHostKeyChecking yes\n".to_owned(),
            "    HostKeyAlias vm.omvm\n".to_owned(),
            format!("    UserKnownHostsFile \"{dir}/known_hosts\"\n"),
        ] {
            assert!(config.contains(&line), "missing {line:?}");
        }
        fs::remove_dir_all(vm.state()).unwrap();
    }

    #[test]
    fn agent_probe_checks_identity_count() {
        let dir = crate::scratch("agent-probe");
        for (name, reply, expected) in [
            ("one", &[0, 0, 0, 5, 12, 0, 0, 0, 1][..], true),
            ("zero", &[0, 0, 0, 5, 12, 0, 0, 0, 0][..], false),
            ("failure", &[0, 0, 0, 1, 5][..], false),
        ] {
            let path = dir.join(name);
            let listener = UnixListener::bind(&path).unwrap();
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req = [0u8; 5];
                stream.read_exact(&mut req).unwrap();
                assert_eq!(req, [0, 0, 0, 1, 11]);
                stream.write_all(reply).unwrap();
            });
            assert_eq!(agent_has_keys(&path).is_ok(), expected, "{name}");
            server.join().unwrap();
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
