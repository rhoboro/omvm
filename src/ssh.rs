//! The host's SSH access to a guest: the generated client config, the OpenSSH commands
//! that use it, and the proxy to the VM's socket.
use crate::{Result, base, err, guest_script, runtime, vm::Vm};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::num::NonZeroU16;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::thread;

/// Relays stdio to the guest's sshd.
pub fn proxy(socket: &Path) -> Result<()> {
    let stream = UnixStream::connect(socket).map_err(|e| {
        err(format!(
            "connect {}: {e}; is the VM running?",
            socket.display()
        ))
    })?;
    let upstream = stream.try_clone()?;
    // Unbuffered handles: SSH must see each chunk as soon as it arrives.
    let stdin = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    thread::spawn(move || {
        let _ = relay(stdin, &upstream);
        let _ = upstream.shutdown(Shutdown::Write);
    });
    let stdout = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    match relay(&stream, stdout) {
        // SSH closes the pipe once its session ends.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => Ok(result?),
    }
}

/// A plain read/write loop. On Linux, io::copy splices between pipes and sockets,
/// which stalled SSH's handshake through this proxy.
fn relay(mut from: impl Read, mut to: impl Write) -> io::Result<()> {
    let mut buf = [0; 64 * 1024];
    loop {
        match from.read(&mut buf)? {
            0 => return Ok(()),
            n => to.write_all(&buf[..n])?,
        }
    }
}

/// Runs `script` in the guest under the setup lock.
pub fn script_command(vm: &Vm, script: &str, args: &[String], tty: bool) -> Command {
    let mut cmd = command(vm, tty);
    cmd.arg(setup_command(script, args));
    cmd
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

/// `ProxyCommand` passes `config_dir` to the VMs it starts.
pub fn write_config(vm: &Vm, config_dir: &Path) -> Result<()> {
    fs::write(config_path(vm), config(vm, config_dir)?).map_err(Into::into)
}

fn config_path(vm: &Vm) -> PathBuf {
    vm.dir.join("ssh_config")
}

/// The VM's only SSH client settings: omvm and external clients both use this host block.
/// It is rewritten only on start, so later releases must accept its `__proxy` call.
/// AES-GCM comes first: with AES instructions, it moves data faster than ChaCha20.
fn config(vm: &Vm, config_dir: &Path) -> Result<String> {
    let alias = vm.ssh_alias();
    let executable = ssh_path(&std::env::current_exe()?)?;
    let state = ssh_path(
        vm.dir
            .parent()
            .expect("VM directory in the state directory"),
    )?;
    let config_dir = ssh_path(config_dir)?;
    let name = vm.name();
    let known = ssh_path(&vm.dir.join("known_hosts"))?;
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
    let connect_timeout = format!("ConnectTimeout={}", runtime::START_TIMEOUT.as_secs() + 5);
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

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub fn status_code(status: ExitStatus) -> i32 {
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

/// `args` become the script's positional parameters.
fn setup_command(script: &str, args: &[String]) -> String {
    let source = format!("{}{script}", guest_script::PRELUDE);
    let mut command = format!(
        "exec /bin/sh -c {} omvm-setup {}",
        quote(guest_script::LOCKED),
        quote(&source)
    );
    for arg in args {
        command.push(' ');
        command.push_str(&quote(arg));
    }
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_command_reads_only_the_vm_config() {
        let vm = Vm {
            dir: "/tmp/omvm home/test".into(),
        };
        let cmd = command(&vm, true);
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args[..2], ["-F", "/tmp/omvm home/test/ssh_config"]);
        assert!(args.contains(&"RequestTTY=force".as_ref()));
        assert_eq!(args.last().unwrap(), &"test.omvm");
    }

    #[test]
    fn ssh_config_proxies_to_the_vm_and_pins_its_host_key() {
        let vm = Vm {
            dir: "/tmp/omvm home/test".into(),
        };
        let config = config(&vm, Path::new("/tmp/omvm config")).unwrap();
        for line in [
            "Host test.omvm\n",
            " __proxy \"/tmp/omvm home\" \"/tmp/omvm config\" test\n",
            "    IdentityFile \"/tmp/omvm home/test/id_ed25519\"\n",
            "    StrictHostKeyChecking yes\n",
            "    HostKeyAlias test.omvm\n",
            "    UserKnownHostsFile \"/tmp/omvm home/test/known_hosts\"\n",
        ] {
            assert!(config.contains(line), "missing {line:?}");
        }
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
