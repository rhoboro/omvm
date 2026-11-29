use crate::{HOMEBREW, Result, err, remove_file_if_exists};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

const GIB: u64 = 1 << 30;

#[derive(Clone, Copy)]
pub enum Disk {
    Overlay,
    Storage,
}

impl Disk {
    pub const ALL: [Self; 2] = [Self::Overlay, Self::Storage];

    pub fn name(self) -> &'static str {
        match self {
            Self::Overlay => "overlay",
            Self::Storage => "storage",
        }
    }

    /// The ext4 label, limited to 16 bytes, by which the guest finds the disk.
    pub fn label(self) -> &'static str {
        match self {
            Self::Overlay => "omvm-ovl",
            Self::Storage => "omvm-data",
        }
    }

    pub fn path(self, dir: &Path) -> PathBuf {
        dir.join(format!("{}.img", self.name()))
    }

    pub fn create(self, dir: &Path, size_gib: u32) -> Result<()> {
        format(&self.path(dir), u64::from(size_gib) * GIB, self.label())
    }

    pub fn capacity_gib(self, dir: &Path) -> Result<u32> {
        let path = self.path(dir);
        let bytes = fs::metadata(&path)
            .map_err(|e| err(format!("{}: {e}", path.display())))?
            .len();
        capacity_gib(bytes).ok_or_else(|| {
            err(format!(
                "invalid image size: {} ({bytes} bytes)",
                path.display()
            ))
        })
    }

    /// Bytes allocated on the host; blocks shared with clones count in full.
    pub fn used_bytes(self, dir: &Path) -> io::Result<u64> {
        Ok(fs::metadata(self.path(dir))?.blocks() * 512)
    }

    /// Replace the image with a resized copy; nothing to do at the same size.
    /// The caller must hold the stopped VM's lifecycle lock through the replacement.
    pub fn resize(self, dir: &Path, size_gib: u32) -> Result<()> {
        if self.capacity_gib(dir).ok() == Some(size_gib) {
            return Ok(());
        }
        let path = self.path(dir);
        if !fs::symlink_metadata(&path)?.is_file() {
            return Err(err(format!("{} image must be a regular file", self.name())));
        }
        let staged = dir.join(format!("{}.resize", self.name()));
        remove_file_if_exists(&staged)?;
        // The only commit point is the rename. An interrupted tool can leave a
        // temporary image behind, but it never edits the VM's active image.
        if let Err(e) = resize_copy(&path, &staged, size_gib)
            .and_then(|()| fs::rename(&staged, &path).map_err(Into::into))
        {
            let _ = fs::remove_file(staged);
            return Err(e);
        }

        #[cfg(target_os = "linux")]
        File::open(dir)
            .and_then(|directory| directory.sync_all())
            .map_err(|e| {
                err(format!(
                    "{} image was replaced, but syncing the VM directory failed: {e}",
                    self.name()
                ))
            })?;
        Ok(())
    }
}

/// Creates a sparse ext4 image.
pub fn format(path: &Path, bytes: u64, label: &str) -> Result<()> {
    File::create(path)?.set_len(bytes)?;
    check_command(
        e2fs_command("mke2fs")
            .args(["-q", "-F", "-t", "ext4", "-m", "0", "-L", label])
            // A new sparse file reads as zeros, so zeroing the journal would only allocate it.
            .args(["-E", "lazy_journal_init=1"])
            .arg(path),
    )
}

fn capacity_gib(bytes: u64) -> Option<u32> {
    u32::try_from(bytes / GIB)
        .ok()
        .filter(|&gib| gib != 0 && bytes.is_multiple_of(GIB))
}

fn resize_copy(path: &Path, staged: &Path, size_gib: u32) -> Result<()> {
    check_command(clone_command().arg(path).arg(staged))?;
    let check = status(e2fs_command("e2fsck").args(["-f", "-p"]).arg(staged))?;
    if !matches!(check.code(), Some(0 | 1)) {
        return Err(err(format!(
            "e2fsck exited with {check}; disk was not resized"
        )));
    }
    check_command(
        e2fs_command("resize2fs")
            .arg(staged)
            .arg(format!("{size_gib}G")),
    )?;
    let image = OpenOptions::new().write(true).open(staged)?;
    image.set_len(u64::from(size_gib) * GIB)?;
    image.sync_all().map_err(Into::into)
}

/// `cp` that shares blocks with the source where the filesystem allows it.
pub fn clone_command() -> Command {
    let mut copy = Command::new("cp");
    copy.arg("-a");
    #[cfg(target_os = "linux")]
    copy.args(["--reflink=auto", "--sparse=always"]);
    #[cfg(target_os = "macos")]
    copy.arg("-c");
    copy
}

fn e2fs_command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    if cfg!(target_os = "macos") {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let sbin = Path::new(HOMEBREW).join("e2fsprogs/sbin");
        if let Ok(path) = std::env::join_paths(std::env::split_paths(&path).chain([sbin])) {
            cmd.env("PATH", path);
        }
    }
    cmd
}

fn status(cmd: &mut Command) -> Result<ExitStatus> {
    cmd.status().map_err(|e| err(format!("start {cmd:?}: {e}")))
}

pub(super) fn check_command(cmd: &mut Command) -> Result<()> {
    let status = status(cmd)?;
    successful(&cmd.get_program().to_string_lossy(), status)
}

pub(super) fn successful(action: &str, status: ExitStatus) -> Result<()> {
    status
        .success()
        .then_some(())
        .ok_or_else(|| err(format!("{action} exited with {status}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capacity_is_measured_in_whole_gib() {
        assert_eq!(capacity_gib(0), None);
        assert_eq!(capacity_gib(GIB - 1), None);
        assert_eq!(capacity_gib(GIB + 1), None);
        assert_eq!(capacity_gib(2 * GIB), Some(2));
        assert_eq!(capacity_gib((u64::from(u32::MAX) + 1) * GIB), None);
    }
}
