//! Directories that appear and disappear whole: VMs, the base, and images.
use crate::Result;
use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;

const STAGING_PREFIX: &str = ".staging-";
const TRASH_PREFIX: &str = ".trash-";

/// Fills a private directory and renames it to `dest`, which is therefore never partial.
/// The caller holds the state lock.
pub fn publish(dest: &Path, fill: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    sweep(dest.parent().expect("published directories have a parent"));
    let staged = dest.with_file_name(format!("{STAGING_PREFIX}{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&staged)?;
    let result = fill(&staged).and_then(|()| fs::rename(&staged, dest).map_err(Into::into));
    if result.is_err() {
        let _ = fs::remove_dir_all(&staged);
    }
    result
}

/// Deletes `dir` after renaming it away, so an interruption never leaves it partial.
pub fn remove(dir: &Path) -> Result<()> {
    let trash = dir.with_file_name(format!("{TRASH_PREFIX}{}", std::process::id()));
    // Left by an earlier process with this PID.
    remove_if_exists(&trash)?;
    fs::rename(dir, &trash)?;
    // A concurrent sweep may delete it first.
    remove_if_exists(&trash).map_err(Into::into)
}

/// Deletes what interrupted commands left in `parent`. The state lock keeps staging
/// directories that are still in use out of sight; trash is never needed again.
fn sweep(parent: &Path) {
    for entry in fs::read_dir(parent).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // Best effort: the next sweep tries again.
        if name.starts_with(STAGING_PREFIX) || name.starts_with(TRASH_PREFIX) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn remove_if_exists(dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_leftovers_are_replaced_and_swept() {
        let state = crate::scratch("sweep");
        let own = std::process::id().to_string();
        for name in [".staging-1", ".trash-1", &format!(".trash-{own}"), "vm"] {
            fs::create_dir(state.join(name)).unwrap();
            fs::write(state.join(name).join("file"), "").unwrap();
        }
        remove(&state.join("vm")).unwrap();
        assert!(!state.join("vm").exists());
        fs::create_dir(state.join(format!(".staging-{own}"))).unwrap();
        publish(&state.join("new"), |_| Ok(())).unwrap();
        let left: Vec<_> = fs::read_dir(&state)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["new"]);
        fs::remove_dir_all(&state).unwrap();
    }
}
