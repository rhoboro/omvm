//! Resolve the host action PATH once, independently of GUI shell initialization.
use crate::{Result, err, wait};
use std::env;
use std::ffi::{CStr, OsString};
use std::io::{self, Read};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

// SHELL can be unset or /bin/sh for ProxyCommand (see ssh::command).
fn login_shell() -> Result<OsString> {
    let mut entry = std::mem::MaybeUninit::uninit();
    let mut found = std::ptr::null_mut();
    let mut buf = vec![0; 16384];
    // SAFETY: entry, found and buf are writable for the duration of the call.
    let rc = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            entry.as_mut_ptr(),
            buf.as_mut_ptr(),
            buf.len(),
            &mut found,
        )
    };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc).into());
    }
    if found.is_null() {
        return Err(err("no login shell"));
    }
    // SAFETY: a non-null result points at the initialized entry.
    let ptr = unsafe { (*found).pw_shell };
    if ptr.is_null() {
        return Err(err("no login shell"));
    }
    // SAFETY: the shell string lives in the still-live buffer.
    let shell = unsafe { CStr::from_ptr(ptr) };
    Ok(OsString::from_vec(shell.to_bytes().to_vec()))
}

pub(super) fn resolve(home: &Path) -> Option<OsString> {
    login_shell()
        .and_then(|shell| {
            let mut cmd = Command::new(&shell);
            cmd.current_dir(home).env("SHELL", &shell);
            // Set for the worker alone (see vmm::command).
            #[cfg(target_os = "macos")]
            cmd.env_remove("DYLD_FALLBACK_LIBRARY_PATH");
            capture(cmd, Duration::from_secs(3))
        })
        .inspect_err(|e| eprintln!("omvm: using inherited action PATH: {e}"))
        .ok()
}

fn capture(mut cmd: Command, timeout: Duration) -> Result<OsString> {
    let (mut reader, writer) = UnixStream::pair()?;
    reader.set_nonblocking(true)?;
    // Use sh to read the exported value even in shells with a list-valued PATH.
    let mut child = cmd
        .args(["-lic", r#"exec /bin/sh -c 'printf "\0%s\0" "$PATH"'"#])
        .process_group(0)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::from(OwnedFd::from(writer)))
        .spawn()?;
    // Drain startup output without waiting for EOF from background jobs.
    let mut bytes = Vec::new();
    let mut drain = || match reader.read_to_end(&mut bytes) {
        Err(e) if e.kind() != io::ErrorKind::WouldBlock => Err(e),
        _ => Ok(()),
    };
    if let Err(e) = wait::until(timeout, "login shell timed out", || {
        drain()?;
        Ok(child.try_wait()?.is_some())
    }) {
        super::monitor::signal_group(child.id() as _, libc::SIGKILL);
        let _ = child.wait();
        return Err(e);
    }
    drain()?;
    if !child.wait()?.success() {
        return Err(err("login shell failed"));
    }
    // Startup and background job output is text, so the first NUL pair holds PATH.
    let mut fields = bytes.split(|b| *b == 0);
    let path = fields
        .nth(1)
        .filter(|p| !p.is_empty() && fields.next().is_some())
        .ok_or_else(|| err("missing shell PATH"))?;
    let mut dirs: Vec<_> = env::split_paths(&OsString::from_vec(path.to_vec())).collect();
    if let Some(inherited) = env::var_os("PATH") {
        for dir in env::split_paths(&inherited) {
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    Ok(env::join_paths(dirs)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_path_survives_startup_output_and_spaces() {
        let home = crate::scratch("login-path");
        std::fs::write(
            home.join(".bash_profile"),
            "echo welcome\nexport PATH='/custom bin:/bin'\n",
        )
        .unwrap();
        let mut shell = Command::new("/bin/bash");
        shell.env_clear().env("HOME", &home).current_dir(&home);
        let path = capture(shell, Duration::from_secs(3)).unwrap();
        assert_eq!(
            env::split_paths(&path).next().unwrap(),
            Path::new("/custom bin")
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn shell_path_survives_later_output() {
        // capture's arguments follow as $0 and $1, so this script stands in for the shell.
        let mut shell = Command::new("/bin/sh");
        shell.args(["-c", r#"printf 'early\n\0/first\0'; echo late"#]);
        let path = capture(shell, Duration::from_secs(3)).unwrap();
        assert_eq!(env::split_paths(&path).next().unwrap(), Path::new("/first"));
    }

    #[test]
    fn failed_or_stuck_shell_does_not_supply_a_path() {
        assert!(capture(Command::new("/usr/bin/false"), Duration::from_secs(1)).is_err());
        let mut shell = Command::new("/bin/sh");
        shell.args(["-c", "exec /bin/sleep 60"]);
        assert_eq!(
            capture(shell, Duration::from_millis(50))
                .unwrap_err()
                .to_string(),
            "login shell timed out"
        );
    }
}
