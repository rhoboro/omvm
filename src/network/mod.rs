//! Storage and guest integration for private networks.
pub mod sync;

use crate::guest::{self, Variables};
use crate::{Result, err, file, lock};
pub use omvm_sansio_model::network::{Networks, Subnet, mac, mac_text};
use std::fs;
use std::path::Path;

const FILE: &str = "networks.conf";

/// The settings before and after a change.
pub struct Change {
    pub before: Networks,
    pub after: Networks,
}

pub fn load(state: &Path) -> Result<Networks> {
    let text = file::if_exists(fs::read_to_string(state.join(FILE)))
        .map_err(|e| err(format!("read {FILE}: {e}")))?;
    text.map_or(Ok(Networks::default()), |text| {
        Networks::parse(&text).map_err(|e| err(format!("{FILE}: {e}")))
    })
}

/// Applies `change` under the network lock and saves the result as the next generation.
/// Saves nothing if `change` changes nothing.
pub fn change(state: &Path, change: impl FnOnce(&mut Networks) -> Result<()>) -> Result<Change> {
    let _networks = lock::networks(state)?;
    let before = load(state)?;
    let mut after = before.clone();
    change(&mut after)?;
    if after != before {
        after.generation += 1;
        file::save(&state.join(FILE), &after.text())?;
    }
    Ok(Change { before, after })
}

/// Snapshot running guests before deciding which addresses can be reused.
pub fn set(state: &Path, networks: &mut Networks, vm: &str, nets: &[String]) -> Result<()> {
    let applied = networks
        .retirement_peers()
        .filter_map(|name| {
            sync::applied(state, name).map(|generation| (name.to_owned(), generation))
        })
        .collect();
    networks.set(vm, nets, &applied)
}

/// The guest's script that writes the names to `/etc/hosts`, with its variables.
pub fn hosts_script() -> String {
    hosts_variables().after_shebang(guest::HOSTS)
}

fn hosts_variables() -> Variables {
    let mut variables = Variables::default();
    variables.set(guest::STAGE, guest::STAGE_DIR);
    variables
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changing_networks_leaves_the_state_lock_free() {
        let vm = crate::vm::scratch("network-lock");
        let state = vm.state();
        change(state, |_| {
            lock::open(&state.join(lock::DIR).join(".state"))?.try_lock()?;
            Ok(())
        })
        .unwrap();
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn the_host_sets_what_the_hosts_script_reads() {
        let names = hosts_variables().names();
        assert_eq!(names, guest::reads::names(&[guest::reads::HOSTS]));
    }
}
