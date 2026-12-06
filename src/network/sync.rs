//! Brings the names in running guests up to date after a change to the networks.
//!
//! Each running VM whose names change gets the latest names over SSH. Stopped VMs get
//! them at their next boot. The guest keeps the newest generation it has written, so
//! concurrent changes and restarts never leave older names behind.
use super::{Change, Networks};
use crate::{Result, err, guest, lifecycle, lock, replace_file, ssh, vm::Vm};
use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// For SSH and the script in one guest.
const TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(10);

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
        let failures: Vec<String> = vms
            .into_iter()
            .filter(|vm| before.hosts(vm) != after.hosts(vm))
            .filter_map(|vm| update(state, vm).err().map(|e| format!("{vm} ({e})")))
            .collect();
        if failures.is_empty() {
            return Ok(());
        }
        Err(err(format!(
            "the networks were saved, but /etc/hosts was not updated in: {}; their next start updates it",
            failures.join(", ")
        )))
    }
}

/// Writes the latest names to VM `name` if it runs.
fn update(state: &Path, name: &str) -> Result<()> {
    let Ok(vm) = Vm::load(state, name) else {
        return Ok(());
    };
    // Waits for a start to finish. A rescue boot leaves the VM's root alone.
    if !running(state, &vm)? {
        return Ok(());
    }
    let latest = Networks::load(state)?;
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

/// Notes the generation of the names that VM `vm`'s guest wrote at this boot, which it
/// logs to the console before sshd starts, if it is on a network. Without it, the
/// previous note, which is no newer, stays.
pub fn record_boot(state: &Path, vm: &Vm) {
    if Networks::load(state).is_ok_and(|n| n.of(vm.name()).next().is_none()) {
        return;
    }
    let log = fs::read(vm.dir().join(lifecycle::CONSOLE)).unwrap_or_default();
    let generation = String::from_utf8_lossy(&log)
        .lines()
        .filter_map(|line| line.trim_end().strip_prefix(guest::HOSTS_WRITTEN))
        .next_back()
        .and_then(|g| g.parse().ok());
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
        let _ = replace_file(&vm.hosts_generation(), &format!("{generation}\n"));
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

fn running(state: &Path, vm: &Vm) -> Result<bool> {
    let _guard = lock::lifecycle(state, vm.name())?;
    Ok(vm.running()? && !vm.rescue().exists())
}

/// Runs the guest's hosts script with `input` over SSH, without starting the VM.
fn push(vm: &Vm, input: &str) -> Result<()> {
    let script = format!("sudo -n sh -c {}", ssh::quote(guest::HOSTS));
    let mut child = ssh::command_running(vm)?
        .arg(script)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let input = input.to_owned();
    // Beside the wait, so the timeout covers it. A failed write shows in the exit status.
    thread::spawn(move || stdin.write_all(input.as_bytes()));
    if wait(&mut child)?.success() {
        return Ok(());
    }
    // A few lines at most, so they fit in the pipe.
    let mut stderr = String::new();
    let _ = child
        .stderr
        .take()
        .expect("piped stderr")
        .read_to_string(&mut stderr);
    Err(err(stderr
        .trim()
        .lines()
        .last()
        .unwrap_or("updating /etc/hosts failed")))
}

fn wait(child: &mut Child) -> Result<ExitStatus> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err(format!("timed out after {}s", TIMEOUT.as_secs())));
        }
        thread::sleep(POLL_INTERVAL);
    }
}
