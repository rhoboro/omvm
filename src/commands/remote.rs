//! Commands that replace omvm with an OpenSSH client, and its proxy.
use crate::{Result, err, guest, guest_script, lifecycle, lock, name, network, ssh, vm::Vm};
use std::convert::Infallible;
use std::io::{self, IsTerminal};
use std::path::Path;
use std::process::Stdio;

pub fn stats(vm: &Vm, interval: u32, count: u32) -> Result<Infallible> {
    if !vm.running()? {
        return Err(err("VM is not running"));
    }
    let mut client = ssh::command_running(vm, None, true)?;
    let redraw = u8::from(io::stdout().is_terminal());
    let remote = format!(
        "exec /bin/sh -c {} omvm-stats {interval} {count} {redraw} {}",
        guest::quote(guest::STATS),
        guest::quote(vm.name())
    );
    ssh::exec(client.stdin(Stdio::null()).arg(remote))
}

/// The generated SSH config's `ProxyCommand` starts a stopped VM.
pub fn ssh(vm: &Vm) -> Result<Infallible> {
    ssh::exec(&mut ssh::command(vm, tty()))
}

pub fn exec(vm: &Vm, stdin: bool, tty: bool, command: &[String]) -> Result<Infallible> {
    // The guest's terminal would echo piped input into the output.
    if stdin && tty && !io::stdin().is_terminal() {
        return Err(err("-i with -t needs a terminal on stdin"));
    }
    // SSH sends one command string, which the guest's shell parses.
    let remote = command
        .iter()
        .map(|arg| guest::quote(arg))
        .collect::<Vec<_>>()
        .join(" ");
    let mut client = ssh::command(vm, tty);
    if !stdin {
        client.stdin(Stdio::null());
    }
    ssh::exec(client.arg(remote))
}

/// `ProxyCommand` of the generated SSH config: starts the VM if it is stopped,
/// without init.sh, then relays stdio to the guest's sshd.
pub fn proxy(state: &Path, config_dir: &Path, name: &str) -> Result<()> {
    let vm = Vm::load(state, name)?;
    // Without the lock, which unrelated commands may hold for long, for a VM that answers.
    if let Some(ready) = ssh::connect_ready(&vm.ssh_socket()) {
        return ssh::relay_ready(ready);
    }
    // A VM that another command is starting runs before its guest answers, and that
    // command holds the lock until SSH answers.
    let guard = lock::lifecycle(state, name)?;
    let stopped = !vm.running()?;
    if stopped {
        lifecycle::start(&vm, false, config_dir, &guard)?;
    }
    drop(guard);
    if stopped {
        // Its own SSH connection, which uses none of this command's stdio.
        network::sync::record_boot(&vm);
    }
    ssh::relay_guest(&vm.ssh_socket())
}

/// Copies recursively between the host and an absolute guest path.
pub fn copy(state: &Path, src: &str, dst: &str) -> Result<Infallible> {
    let paths = CopyPaths::parse(src, dst)?;
    let vm = Vm::load(state, paths.name)?;
    ssh::exec(&mut ssh::scp(&vm, paths.host, paths.guest, paths.upload))
}

pub fn run(config_dir: &Path, vm: &Vm, name: &str, args: &[String]) -> Result<Infallible> {
    let script = guest_script::script(config_dir, name)?;
    ssh::exec(&mut guest_script::command(vm, &script, args, tty()))
}

fn tty() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

#[derive(Debug, PartialEq)]
struct CopyPaths<'a> {
    name: &'a str,
    host: &'a str,
    guest: &'a str,
    upload: bool,
}

impl<'a> CopyPaths<'a> {
    fn parse(src: &'a str, dst: &'a str) -> Result<Self> {
        let (name, host, guest, upload) = match (guest_path(src), guest_path(dst)) {
            (None, Some((name, guest))) => (name, src, guest, true),
            (Some((name, guest)), None) => (name, dst, guest, false),
            _ => return Err(err("cp requires exactly one NAME:PATH")),
        };
        if !guest.starts_with('/') {
            return Err(err("guest path must be absolute"));
        }
        Ok(Self {
            name,
            host,
            guest,
            upload,
        })
    }
}

/// Splits NAME:PATH; host paths containing ':' can be written as ./PATH.
fn guest_path(arg: &str) -> Option<(&str, &str)> {
    arg.split_once(':').filter(|(name, _)| name::ok(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cp_takes_one_absolute_guest_path() {
        let copy = |name, host, guest, upload| CopyPaths {
            name,
            host,
            guest,
            upload,
        };
        assert_eq!(
            CopyPaths::parse("./a:b", "vm:/x").unwrap(),
            copy("vm", "./a:b", "/x", true)
        );
        assert_eq!(
            CopyPaths::parse("vm:/x:y", "dir").unwrap(),
            copy("vm", "dir", "/x:y", false)
        );
        for (src, dst, error) in [
            ("a", "b", "exactly one"),
            ("vm:/x", "vm:/y", "exactly one"),
            ("../vm:/x", "dir", "exactly one"),
            ("vm:x", "dir", "absolute"),
            ("vm:", "dir", "absolute"),
        ] {
            let e = CopyPaths::parse(src, dst).unwrap_err().to_string();
            assert!(e.contains(error), "{src} {dst}: {e}");
        }
    }
}
