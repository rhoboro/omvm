//! Saved VM systems (root and overlay) that new VMs can start from.
use crate::{Result, base, err, runtime, vm};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

const DEFAULT: &str = "default";

fn dir(state: &Path) -> PathBuf {
    state.join(".images")
}

fn path(state: &Path, name: &str) -> Result<PathBuf> {
    if !vm::name_ok(name) {
        return Err(err(
            "invalid image name (use ASCII letters, digits, - and _)",
        ));
    }
    Ok(dir(state).join(name))
}

/// An existing image to create a VM from.
pub fn find(state: &Path, name: &str) -> Result<PathBuf> {
    let path = path(state, name)?;
    if !path.is_dir() {
        return Err(err(format!("image {name} does not exist")));
    }
    base::check_format(
        &path,
        &format!("image {name}"),
        &format!("delete it with omvm image delete {name}"),
    )?;
    Ok(path)
}

/// The image `create` uses unless told otherwise, if it exists.
pub fn find_default(state: &Path) -> Result<Option<PathBuf>> {
    if !dir(state).join(DEFAULT).is_dir() {
        return Ok(None);
    }
    let path = find(state, DEFAULT)?;
    eprintln!("Using image {DEFAULT} (--no-image to start from the Ubuntu base)");
    Ok(Some(path))
}

/// Copy a VM's system, freezing its overlay disk if it is running.
/// The caller holds the VM's lifecycle lock.
pub fn save(state: &Path, vm: &vm::Vm, name: &str) -> Result<()> {
    let dest = path(state, name)?;
    if dest.exists() {
        return Err(err(format!("image {name} already exists")));
    }
    let running = vm.running()?;
    // The image would lack the provisioned marker and hold a half-provisioned system.
    if running && vm.provisioning()? {
        return Err(err("init.sh is running; wait for it to finish"));
    }
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(dir(state))?;
    vm::publish(&dest, |staged| {
        // The lifecycle lock keeps the base unchanged; only the overlay needs a freeze.
        base::copy(&vm.dir, staged)?;
        let copy = || vm::copy_overlay(&vm.dir, staged);
        if running {
            runtime::while_frozen(vm, copy)?;
        } else {
            copy()?;
        }
        base::mark_format(staged).map_err(Into::into)
    })
}

/// Saved image names; the caller holds the state lock.
fn names(state: &Path) -> Result<Vec<String>> {
    vm::names(&dir(state), |_| true)
}

/// The caller holds the state lock.
pub fn list(state: &Path) -> Result<()> {
    let mut out = io::stdout().lock();
    for name in names(state)? {
        writeln!(out, "{name}")?;
    }
    Ok(())
}

pub fn remove(state: &Path, name: &str) -> Result<()> {
    vm::remove_dir(&find(state, name)?)
}

/// Remove every saved image.
pub fn remove_all(state: &Path) -> Result<()> {
    for name in names(state)? {
        remove(state, &name)?;
        println!("{name}");
    }
    Ok(())
}
