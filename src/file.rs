//! File operations that several modules share.
use std::fs::{self, DirBuilder, Metadata, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;

pub fn remove_if_exists(path: &Path) -> io::Result<()> {
    if_exists(fs::remove_file(path)).map(drop)
}

/// Replaces `path` with `contents` through a rename, so readers see the old or the new
/// file. The file is the user's alone, as OpenSSH requires of a config file.
pub fn replace(path: &Path, contents: &str) -> io::Result<()> {
    write_and_rename(path, contents, false)
}

/// `replace` for state that only commands change, such as a VM's settings: the contents
/// reach the disk before the rename, so an OS crash leaves the old or the new file, not
/// an empty one. Files that each start writes again do without the extra flush.
pub fn save(path: &Path, contents: &str) -> io::Result<()> {
    write_and_rename(path, contents, true)
}

fn write_and_rename(path: &Path, contents: &str, sync: bool) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".new");
    // Left by an interrupted replacement, perhaps with another mode.
    remove_if_exists(Path::new(&tmp))?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| {
        file.write_all(contents.as_bytes())?;
        // fsync(2) rather than sync_all, which on macOS also flushes the drive's cache
        // (F_FULLFSYNC) and slowed `create` by about 10 ms.
        // SAFETY: fsync takes a descriptor that `file` keeps open.
        if sync && unsafe { libc::fsync(file.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        fs::rename(&tmp, path)
    })();
    result.inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// Whether `a` and `b` describe the same file.
pub fn same(a: &Metadata, b: &Metadata) -> bool {
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

/// `result`, with None if the file was not found.
pub fn if_exists<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        result => result.map(Some),
    }
}

/// Creates `path`, which may exist, and its missing parents for the user alone.
pub fn create_private_dir(path: &Path) -> io::Result<()> {
    DirBuilder::new().mode(0o700).recursive(true).create(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_rename_removes_only_the_staged_file() {
        let dir = crate::scratch("failed-rename");
        let dest = dir.join("config");
        fs::create_dir(&dest).unwrap();
        assert!(save(&dest, "new").is_err());
        assert!(dest.is_dir());
        assert!(!dir.join("config.new").try_exists().unwrap());
        fs::remove_dir_all(dir).unwrap();
    }
}
