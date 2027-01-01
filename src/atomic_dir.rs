//! Directories that appear and disappear whole: VMs, the base, and images.
use crate::Result;
use crate::file;
use crate::lock::StateGuard;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

const STAGING_PREFIX: &str = ".staging-";
const TRASH_PREFIX: &str = ".trash-";

/// Fills a private directory and renames it to `dest`, which is therefore never partial.
pub fn publish(
    dest: &Path,
    _shared: &StateGuard,
    fill: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    stage(dest, fill, |staged| fs::rename(staged, dest))
}

/// Publishes a complete directory in place of `dest`. The old one is renamed aside
/// first; if interrupted between the renames, `restore` brings it back.
pub fn replace(
    dest: &Path,
    shared: &StateGuard,
    fill: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    if !restore(dest, shared)? {
        return publish(dest, shared, fill);
    }
    stage(dest, fill, |staged| replace_by_rename(staged, dest))
}

fn backup_path(dest: &Path) -> PathBuf {
    let mut name = OsString::from(".previous-");
    name.push(dest.file_name().expect("replacement has a filename"));
    dest.with_file_name(name)
}

/// Returns whether `dest` exists after recovering an interrupted replacement.
/// If `dest` exists, backup cleanup is best effort.
pub fn restore(dest: &Path, _shared: &StateGuard) -> io::Result<bool> {
    let backup = backup_path(dest);
    if dest.try_exists()? {
        let _ = fs::remove_dir_all(&backup);
        return Ok(true);
    }
    Ok(file::if_exists(fs::rename(backup, dest))?.is_some())
}

fn replace_by_rename(staged: &Path, dest: &Path) -> io::Result<()> {
    let backup = backup_path(dest);
    remove_if_exists(&backup)?;
    fs::rename(dest, &backup)?;
    if let Err(e) = fs::rename(staged, dest) {
        fs::rename(&backup, dest).map_err(|restore| {
            io::Error::other(format!(
                "could not publish replacement ({e}) or restore the previous directory at {} ({restore})",
                backup.display()
            ))
        })?;
        return Err(e);
    }
    let _ = fs::remove_dir_all(backup);
    Ok(())
}

fn stage(
    dest: &Path,
    fill: impl FnOnce(&Path) -> Result<()>,
    commit: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<()> {
    sweep(dest.parent().expect("published directories have a parent"));
    let staged = dest.with_file_name(format!("{STAGING_PREFIX}{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&staged)?;
    let result = fill(&staged).and_then(|()| commit(&staged).map_err(Into::into));
    if result.is_err() {
        let _ = fs::remove_dir_all(&staged);
    }
    result
}

/// Deletes `dir` after renaming it away, so an interruption never leaves it partial.
pub fn remove(dir: &Path) -> Result<()> {
    // Named after `dir`, so that trash that cannot be deleted does not keep the others.
    let name = dir.file_name().expect("removed directories have a name");
    let trash = dir.with_file_name(format!(
        "{TRASH_PREFIX}{}-{}",
        name.display(),
        std::process::id()
    ));
    // Left by an earlier process with this PID.
    remove_if_exists(&trash)?;
    fs::rename(dir, &trash)?;
    // A concurrent sweep may delete it first.
    remove_if_exists(&trash).map_err(Into::into)
}

/// Deletes what interrupted commands left in `parent`. The state lock keeps staging
/// directories that are still in use out of sight; trash is never needed again.
fn sweep(parent: &Path) {
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // Best effort: the next sweep tries again.
        if name.starts_with(STAGING_PREFIX) || name.starts_with(TRASH_PREFIX) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn remove_if_exists(dir: &Path) -> io::Result<()> {
    file::if_exists(fs::remove_dir_all(dir)).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lock;

    /// The state lock, kept outside `state` so the tests see only what they create.
    /// The lock holds while its file is open, so its directory can go at once.
    fn shared(name: &str) -> StateGuard {
        let locks = crate::scratch(&format!("{name}-locks"));
        fs::create_dir_all(locks.join(lock::DIR)).unwrap();
        let guard = lock::state(&locks).unwrap();
        fs::remove_dir_all(locks).unwrap();
        guard
    }

    #[test]
    fn replacement_preserves_the_old_directory_until_commit() {
        let state = crate::scratch("replace");
        let shared = shared("replace");
        let dest = state.join("base");
        replace(&dest, &shared, |staged| {
            Ok(fs::write(staged.join("old"), "old")?)
        })
        .unwrap();

        assert!(
            replace(&dest, &shared, |staged| {
                fs::write(staged.join("partial"), "")?;
                Err(crate::err("build failed"))
            })
            .is_err()
        );
        assert!(dest.join("old").is_file());

        // Simulate a failed commit: the source no longer exists when renamed.
        assert!(replace(&dest, &shared, |staged| Ok(fs::remove_dir(staged)?)).is_err());
        assert!(dest.join("old").is_file());

        replace(&dest, &shared, |staged| {
            assert!(dest.join("old").is_file());
            Ok(fs::write(staged.join("new"), "new")?)
        })
        .unwrap();
        assert_eq!(fs::read_to_string(dest.join("new")).unwrap(), "new");
        assert!(!dest.join("old").exists());
        assert_eq!(fs::read_dir(&state).unwrap().count(), 1);
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn an_interrupted_replacement_is_restored() {
        let state = crate::scratch("replace-interrupted");
        let shared = shared("replace-interrupted");
        let dest = state.join("base");
        publish(&dest, &shared, |staged| {
            Ok(fs::write(staged.join("old"), "")?)
        })
        .unwrap();
        // Interrupted between the two renames.
        fs::rename(&dest, backup_path(&dest)).unwrap();
        assert!(restore(&dest, &shared).unwrap());
        assert!(dest.join("old").is_file());
        assert!(!backup_path(&dest).exists());
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn recovery_discards_the_backup_after_publication() {
        let state = crate::scratch("replace-published");
        let shared = shared("replace-published");
        let dest = state.join(".base");
        let backup = backup_path(&dest);
        for (dir, contents) in [(&dest, "new"), (&backup, "old")] {
            fs::create_dir(dir).unwrap();
            fs::write(dir.join("version"), contents).unwrap();
        }

        assert!(restore(&dest, &shared).unwrap());
        assert_eq!(fs::read_to_string(dest.join("version")).unwrap(), "new");
        assert!(!backup.exists());
        assert!(restore(&dest, &shared).unwrap());
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn interrupted_leftovers_are_replaced_and_swept() {
        let state = crate::scratch("sweep");
        let shared = shared("sweep");
        let own = std::process::id().to_string();
        for name in [".staging-1", ".trash-1", &format!(".trash-vm-{own}"), "vm"] {
            fs::create_dir(state.join(name)).unwrap();
            fs::write(state.join(name).join("file"), "").unwrap();
        }
        remove(&state.join("vm")).unwrap();
        assert!(!state.join("vm").exists());
        fs::create_dir(state.join(format!(".staging-{own}"))).unwrap();
        publish(&state.join("new"), &shared, |_| Ok(())).unwrap();
        let left: Vec<_> = fs::read_dir(&state)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["new"]);
        fs::remove_dir_all(&state).unwrap();
    }
}
