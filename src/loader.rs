//! The loader search path that a worker needs on macOS to find libkrun.
use crate::HOMEBREW;
use std::process::Command;

const PATH: &str = "DYLD_FALLBACK_LIBRARY_PATH";

/// libkrun, libkrun_init, and libkrunfw are dlopen'd by bare soname, so only the loader
/// search path can find them. Scope it to the worker instead of the user's shell. The
/// fallback variable is searched last, so a user's DYLD_LIBRARY_PATH still takes precedence.
pub fn find_libkrun(worker: &mut Command) {
    if cfg!(target_os = "macos") {
        let libs = ["libkrun", "libkrunfw"].map(|formula| format!("{HOMEBREW}/{formula}/lib"));
        worker.env(PATH, libs.join(":"));
    }
}

/// Keeps the worker's path from the user's programs that it starts.
pub fn clear(command: &mut Command) {
    if cfg!(target_os = "macos") {
        command.env_remove(PATH);
    }
}
