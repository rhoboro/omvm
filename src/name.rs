//! Names of VMs, images, scripts, and actions, which become path components.
use crate::{Result, file};
use std::fs;
use std::path::Path;

pub use omvm_sansio_model::name::{check, ok};

/// Sorted valid names of the entries in `dir` that pass `keep`; none if `dir` is missing.
pub fn list(dir: &Path, keep: impl Fn(&Path) -> bool) -> Result<Vec<String>> {
    let Some(entries) = file::if_exists(fs::read_dir(dir))? else {
        return Ok(vec![]);
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry?;
        if let Ok(name) = entry.file_name().into_string()
            && ok(&name)
            && keep(&entry.path())
        {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}
