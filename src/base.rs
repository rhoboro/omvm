//! The base that new VMs clone: an Alpine boot root and a read-only Ubuntu image
//! with OpenSSH and socat. `base_build` builds it.
use crate::{FORMAT, Result, disk, err};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The account that SSH logs in as, created in the base like on Ubuntu's cloud images.
pub const USER: &str = "ubuntu";
/// The ext4 label of the base disk.
pub const LABEL: &str = "omvm-base";
/// The last line the guest prints; libkrun also exits with status 0 if it panics.
pub const DONE: &str = "done";

/// The host directory that becomes the guest's boot root.
pub fn root(dir: &Path) -> PathBuf {
    dir.join("root")
}

/// The read-only image under the overlay.
pub fn disk(dir: &Path) -> PathBuf {
    dir.join("base.img")
}

/// Records `FORMAT` in a base or image directory.
fn format(dir: &Path) -> PathBuf {
    dir.join("format")
}

pub fn mark_format(dir: &Path) -> io::Result<()> {
    fs::write(format(dir), FORMAT)
}

/// Fails unless `dir`, a base or image directory, has this omvm's format.
pub fn check_format(dir: &Path, what: &str, fix: &str) -> Result<()> {
    if !fs::read_to_string(format(dir)).is_ok_and(|text| text == FORMAT) {
        return Err(err(format!(
            "{what} was written by an incompatible omvm; {fix}"
        )));
    }
    Ok(())
}

/// Clones the boot root and links the image between base, VM, and image directories.
/// Nothing writes a published image, so links share its blocks and page cache.
pub fn copy(from: &Path, to: &Path) -> Result<()> {
    disk::clone(&root(from), &root(to))?;
    fs::hard_link(disk(from), disk(to)).map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_this_format_is_accepted() {
        let dir = crate::scratch("format");
        let check = || check_format(&dir, "the base", "rebuild it");
        let e = check().unwrap_err();
        assert_eq!(
            e.to_string(),
            "the base was written by an incompatible omvm; rebuild it"
        );
        fs::write(format(&dir), "omvm-0").unwrap();
        assert!(check().is_err());
        mark_format(&dir).unwrap();
        check().unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }
}
