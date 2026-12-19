//! Brings the names in running guests up to date after a change to the networks.
//!
//! Each running VM whose names change gets the latest names over SSH. Stopped VMs get
//! them at their next boot. The guest keeps the newest generation it has written, so
//! concurrent changes and restarts never leave older names behind.
use super::{Change, Networks};
use crate::guest;
use crate::{Result, err, file, lock, parallel, ssh, vm::Vm, wait};
use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, ExitStatus, Stdio};
use std::thread;
use std::time::Duration;

/// For SSH and the script in one guest.
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PARALLEL_UPDATES: usize = 3;

impl Change {
    /// The change from this one's settings to `next`'s.
    pub fn then(self, next: Self) -> Self {
        Self {
            before: self.before,
            after: next.after,
        }
    }

    /// Updates the names in each running VM whose names the change affects. The caller
    /// holds no lock: the update waits for VMs that are starting.
    pub fn sync(&self, state: &Path) -> Result<()> {
        let (before, after) = (&self.before, &self.after);
        let vms: BTreeSet<&str> = before
            .members
            .iter()
            .chain(&after.members)
            .map(|m| m.vm.as_str())
            .collect();
        let changed: Vec<&str> = vms
            .into_iter()
            .filter(|vm| before.hosts(vm) != after.hosts(vm))
            .collect();
        update_all(state, &changed)
    }
}

/// Updates the names in the running VMs that an earlier change to VM `name`'s networks
/// may have failed to reach.
pub fn retry(state: &Path, name: &str) -> Result<()> {
    update_all(state, &Networks::load(state)?.maybe_outdated(name))
}

/// Updates `vms`, up to MAX_PARALLEL_UPDATES at a time.
fn update_all(state: &Path, vms: &[&str]) -> Result<()> {
    let failures: Vec<String> = parallel::map(vms, MAX_PARALLEL_UPDATES, |vm| {
        update(state, vm).map_err(|e| format!("{vm} ({e})"))
    })
    .into_iter()
    .filter_map(|r| r.err())
    .collect();
    if failures.is_empty() {
        return Ok(());
    }
    Err(err(format!(
        "the networks were saved, but /etc/hosts was not updated in: {}; their next start updates it",
        failures.join(", ")
    )))
}

/// Writes the latest names to VM `name` if it runs.
fn update(state: &Path, name: &str) -> Result<()> {
    let Ok(vm) = Vm::load(state, name) else {
        return Ok(());
    };
    // Waits for a start to finish. A rescue boot leaves the VM's root alone.
    if !running(&vm)? {
        return Ok(());
    }
    let latest = Networks::load(state)?;
    // Such as a VM that has just booted with them.
    if recorded(&vm) >= latest.generation {
        return Ok(());
    }
    let mut input = format!("{}\n", latest.generation);
    for line in latest.hosts(name) {
        input.push_str(&line);
        input.push('\n');
    }
    match push(&vm, &input) {
        Ok(()) => {
            record(&vm, latest.generation);
            Ok(())
        }
        // A VM that stopped meanwhile gets the names at its next boot.
        Err(_) if !vm.running()? => Ok(()),
        Err(e) => Err(e),
    }
}

/// Notes the generation of the names that VM `vm`'s guest wrote at this boot, if it is on
/// a network. `/omvm-init` logs it before sshd starts, so the first such line of the
/// console, which each start creates anew, is its own; later ones may come from guest
/// processes. Without it, the previous note, which is no newer, stays.
pub fn record_boot(vm: &Vm) {
    let Ok(networks) = Networks::load(vm.state()) else {
        return;
    };
    if networks.of(vm.name()).next().is_none() {
        return;
    }
    let log = fs::read(vm.console_log()).unwrap_or_default();
    let generation = String::from_utf8_lossy(&log)
        .lines()
        .find_map(|line| line.trim_end().strip_prefix(guest::HOSTS_WRITTEN))
        .and_then(|g| g.parse().ok())
        .filter(|&g| g <= networks.generation);
    if let Some(generation) = generation {
        record(vm, generation);
    }
}

/// Notes that VM `vm`'s guest has the names of `generation` or later, unless a newer
/// generation is noted. Without the note, the addresses its old names point at stay
/// unassigned for longer.
fn record(vm: &Vm, generation: u64) {
    let state = vm.state();
    // Updates that finish out of order would otherwise note an older generation last.
    let Ok(_guard) = lock::lifecycle(state, vm.name()) else {
        return;
    };
    if generation > recorded(vm) {
        let _ = file::replace(&vm.hosts_generation(), &format!("{generation}\n"));
    }
}

/// 0 if unknown.
fn recorded(vm: &Vm) -> u64 {
    let text = fs::read_to_string(vm.hosts_generation()).unwrap_or_default();
    text.trim().parse().unwrap_or(0)
}

/// The generation of the names in VM `name`'s guest, or None if it is stopped.
pub fn applied(state: &Path, name: &str) -> Option<u64> {
    let vm = Vm::load(state, name).ok()?;
    vm.running().unwrap_or(true).then(|| recorded(&vm))
}

fn running(vm: &Vm) -> Result<bool> {
    let _guard = lock::lifecycle(vm.state(), vm.name())?;
    Ok(vm.running()? && !vm.rescue().exists())
}

/// Runs the guest's hosts script with `input` over SSH, without starting the VM.
fn push(vm: &Vm, input: &str) -> Result<()> {
    let script = format!("sudo -n sh -c {}", guest::quote(&super::hosts_script()));
    let mut child = ssh::command_running(vm, None, false)?
        .arg(script)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let input = input.to_owned();
    // Beside the wait, so the timeout covers it. A failed write shows in the exit status.
    thread::spawn(move || stdin.write_all(input.as_bytes()));
    if finish(&mut child)?.success() {
        return Ok(());
    }
    // A few lines at most, so they fit in the pipe.
    let mut stderr = String::new();
    let _ = child
        .stderr
        .take()
        .expect("piped stderr")
        .read_to_string(&mut stderr);
    let last = stderr.trim().lines().last();
    Err(err(guest::printable(
        last.unwrap_or("updating /etc/hosts failed"),
    )))
}

/// Kills `child` if it runs longer than TIMEOUT.
fn finish(child: &mut Child) -> Result<ExitStatus> {
    let timed_out = format!("timed out after {}s", TIMEOUT.as_secs());
    if let Err(e) = wait::until(TIMEOUT, &timed_out, || Ok(child.try_wait()?.is_some())) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(e);
    }
    Ok(child.wait()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_first_generation_line_of_the_boot_counts() {
        let vm = crate::vm::scratch("record-boot");
        let state = vm.state();
        fs::create_dir(state.join(lock::DIR)).unwrap();
        let nat = "10.0.2.0/24".parse().unwrap();
        let joined = Networks::change(state, |networks| {
            networks.create("net", None, nat)?;
            networks.set("vm", &["net".into()], |_| None)
        });
        assert_eq!(joined.unwrap().after.generation, 1);
        let console = vm.console_log();
        let written = guest::HOSTS_WRITTEN;
        // Beyond the networks' generation, and then followed by a guest process's line.
        for (log, recorded_after) in [
            (format!("{written}2\n"), 0),
            (format!("boot\n{written}1\n{written}9\n"), 1),
        ] {
            fs::write(&console, log).unwrap();
            record_boot(&vm);
            assert_eq!(recorded(&vm), recorded_after);
        }
        fs::remove_dir_all(state).unwrap();
    }
}
