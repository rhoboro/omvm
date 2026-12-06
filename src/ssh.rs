//! The host's SSH access to a guest: the generated client config, the OpenSSH commands
//! that use it, and the proxy to the VM's socket.
use crate::{Result, base, err, lifecycle, sys, vm::Vm};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::num::NonZeroU16;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::thread;

/// Relays stdio to the guest's sshd.
pub fn relay_guest(socket: &Path) -> Result<()> {
    let stream = UnixStream::connect(socket).map_err(|e| {
        err(format!(
            "connect {}: {e}; is the VM running?",
            socket.display()
        ))
    })?;
    // libkrun stalls every vsock connection of the VM while one host socket is full.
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
    let stdout = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    match relay_buffered(&stream, stdout) {
        // SSH closes the pipe once its session ends.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => Ok(result?),
    }
}

const RELAY_CHUNK: usize = 64 * 1024;

/// A plain read/write loop. On Linux, io::copy splices between pipes and sockets,
/// which stalled SSH's handshake through this proxy.
fn relay(mut from: impl Read, mut to: impl Write) -> io::Result<()> {
    let mut buf = [0; RELAY_CHUNK];
    loop {
        match from.read(&mut buf)? {
            0 => return Ok(()),
            n => to.write_all(&buf[..n])?,
        }
    }
}

/// `relay` that keeps reading `from` while `to` is full, holding what it read in memory.
/// SSH's channel windows bound how much the guest sends unread. Until `to` fills, it
/// makes the same calls as `relay`; a reader thread instead slowed bulk transfers.
fn relay_buffered(mut from: &UnixStream, mut to: impl Write + AsRawFd) -> io::Result<()> {
    set_nonblocking(&to)?;
    let mut buf = [0; RELAY_CHUNK];
    let mut pending = Vec::new();
    let mut open = true;
    while open || !pending.is_empty() {
        let (mut readable, mut writable) = (true, false);
        if !pending.is_empty() {
            // poll(2) skips a negative descriptor.
            let fd = if open { from.as_raw_fd() } else { -1 };
            let mut fds = [
                sys::pollfd(fd, libc::POLLIN),
                sys::pollfd(to.as_raw_fd(), libc::POLLOUT),
            ];
            sys::poll(&mut fds, None)?;
            (readable, writable) = (fds[0].revents != 0, fds[1].revents != 0);
        }
        if writable {
            let n = write_some(&mut to, &pending)?;
            pending.drain(..n);
        }
        if readable {
            let n = from.read(&mut buf)?;
            open = n > 0;
            let written = if pending.is_empty() && open {
                write_some(&mut to, &buf[..n])?
            } else {
                0
            };
            pending.extend_from_slice(&buf[written..n]);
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
    let keys = Command::new("ssh-add")
        .arg("-L")
        .output()
        .map_err(|e| err(format!("run ssh-add -L: {e}")))?;
    if !keys.status.success() || keys.stdout.is_empty() {
        return Err(err(format!(
            "SSH agent has no usable keys; check SSH_AUTH_SOCK and load a key with ssh-add ({}), or disable the agent with --no-ssh-agent on create or update",
            String::from_utf8_lossy(&keys.stderr).trim()
        )));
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

/// `ProxyCommand` passes `config_dir` to the VMs it starts. OpenSSH rejects a config
/// that others can write, so the mode does not follow the umask.
pub fn write_config(vm: &Vm, config_dir: &Path) -> Result<()> {
    let path = config_path(vm);
    fs::write(&path, config(vm, config_dir)?)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).map_err(Into::into)
}

fn config_path(vm: &Vm) -> PathBuf {
    vm.dir().join("ssh_config")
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
    ForwardAgent no
    StrictHostKeyChecking yes
    HostKeyAlias {alias}
    UserKnownHostsFile \"{known}\"
    GlobalKnownHostsFile /dev/null
"
    ))
}

pub fn command(vm: &Vm, tty: bool) -> Command {
    let mut cmd = client("ssh", vm);
    let tty = if tty { "force" } else { "no" };
    cmd.args(["-o", &format!("RequestTTY={tty}")]);
    cmd.arg(vm.ssh_alias());
    cmd
}

/// `command` that connects only while the VM runs: its `ProxyCommand` starts nothing.
pub fn command_running(vm: &Vm) -> Result<Command> {
    let executable = ssh_path(&std::env::current_exe()?)?;
    let socket = ssh_path(&vm.ssh_socket())?;
    let mut cmd = client("ssh", vm);
    // The first value of an option wins, so this overrides the config's ProxyCommand.
    cmd.args(["-o", "RequestTTY=no", "-o"])
        .arg(format!(
            "ProxyCommand=\"{executable}\" __ssh_relay \"{socket}\""
        ))
        .arg(vm.ssh_alias());
    Ok(cmd)
}

pub fn forward(vm: &Vm, port: NonZeroU16) -> Result<i32> {
    // Replace omvm so the SSH listener shares the foreground command's lifetime.
    let error = client("ssh", vm)
        .args(["-nNT", "-o", "ExitOnForwardFailure=yes", "-L"])
        .arg(format!("127.0.0.1:{port}:127.0.0.1:{port}"))
        .arg(vm.ssh_alias())
        .exec();
    Err(err(format!("could not run ssh: {error}")))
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
    cmd.args(["-r", "--", from, to]);
    cmd
}

/// An OpenSSH client that reads only the VM's generated config.
fn client(program: &str, vm: &Vm) -> Command {
    let mut cmd = Command::new(program);
    cmd.arg("-F").arg(config_path(vm));
    // With ProxyCommand, ConnectTimeout lasts until the banner, so it covers starting the VM.
    let connect_timeout = format!("ConnectTimeout={}", lifecycle::START_TIMEOUT.as_secs() + 5);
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

/// `s` as a single-quoted shell word.
pub fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub fn status_code(status: ExitStatus) -> i32 {
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn exit_codes_pass_through_and_signals_add_128() {
        assert_eq!(status_code(ExitStatus::from_raw(3 << 8)), 3);
        assert_eq!(status_code(ExitStatus::from_raw(libc::SIGKILL)), 137);
    }

    #[test]
    fn ssh_command_reads_only_the_vm_config() {
        let vm = crate::vm::scratch("ssh command");
        let cmd = command(&vm, true);
        let args: Vec<_> = cmd.get_args().collect();
        let config = vm.dir().join("ssh_config");
        assert_eq!(args[..2], ["-F".as_ref(), config.as_os_str()]);
        assert!(args.contains(&"RequestTTY=force".as_ref()));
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
            "    StrictHostKeyChecking yes\n".to_owned(),
            "    HostKeyAlias vm.omvm\n".to_owned(),
            format!("    UserKnownHostsFile \"{dir}/known_hosts\"\n"),
        ] {
            assert!(config.contains(&line), "missing {line:?}");
        }
        fs::remove_dir_all(vm.state()).unwrap();
    }

    #[test]
    fn escapes_shell_arguments() {
        for value in ["", "abc", "space space", "it's\n$HOME`date`", "'(cmd);*"] {
            let out = Command::new("sh")
                .arg("-c")
                .arg(format!("printf %s {}", quote(value)))
                .output()
                .unwrap();
            assert_eq!(out.stdout, value.as_bytes());
        }
    }
}
