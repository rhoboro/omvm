//! Minimal dynamic loading for the C libraries the worker uses at runtime.
use crate::Result;
use libc::c_void;
use std::ffi::{CStr, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Opens a shared library and keeps it loaded until the process exits:
/// libkrun may still run threads after an error, so the handle is never closed.
/// The symbols are global: libkrun_init finds libkrun's in the process's namespace.
pub fn open(path: &CStr) -> Result<*mut c_void> {
    // SAFETY: path is NUL-terminated.
    let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
    if !handle.is_null() {
        return Ok(handle);
    }
    // SAFETY: dlerror returns a thread-local message or null right after a failure.
    let why = unsafe { libc::dlerror() };
    if why.is_null() {
        return Err("unknown loader error".into());
    }
    // SAFETY: a non-null dlerror message is NUL-terminated.
    Err(unsafe { CStr::from_ptr(why) }
        .to_string_lossy()
        .into_owned()
        .into())
}

/// Looks up `name` (NUL-terminated) and casts it to the function pointer type `F`.
///
/// # Safety
/// `F` must be the C function pointer type that matches the symbol's declaration.
pub unsafe fn symbol<F: Copy>(handle: *mut c_void, name: &str, missing: &str) -> Result<F> {
    debug_assert!(name.ends_with('\0'));
    // SAFETY: handle came from dlopen and name is NUL-terminated.
    let p = unsafe { libc::dlsym(handle, name.as_ptr().cast()) };
    if p.is_null() {
        return Err(format!("missing {}; {missing}", name.trim_end_matches('\0')).into());
    }
    // SAFETY: the caller guarantees F matches the symbol's C signature.
    Ok(unsafe { std::mem::transmute_copy::<*mut c_void, F>(&p) })
}

/// The resolved file of the loaded library that defines `symbol`.
pub fn file(symbol: *const c_void) -> Result<PathBuf> {
    // SAFETY: Dl_info is plain data, valid as zeros.
    let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
    // SAFETY: dladdr accepts any address and only writes to `info`.
    if unsafe { libc::dladdr(symbol, &mut info) } == 0 || info.dli_fname.is_null() {
        return Err("cannot find the file of a loaded library".into());
    }
    // SAFETY: dladdr points dli_fname at a NUL-terminated path that lives with the library.
    let path = unsafe { CStr::from_ptr(info.dli_fname) };
    Ok(Path::new(OsStr::from_bytes(path.to_bytes())).canonicalize()?)
}
