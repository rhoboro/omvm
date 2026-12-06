//! Exercises the real per-action executable without libkrun or a booted VM.
use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::{ffi::OsStringExt, net::UnixStream, process::CommandExt};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn start(path: &str, args: &[OsString], len: usize, timeout: u32) -> (Child, UnixStream) {
    let (control, inherited) = UnixStream::pair().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_omvm"));
    command
        .arg("__action_monitor")
        .arg(len.to_string())
        .arg(timeout.to_string())
        .arg(path)
        .args(args)
        .stdin(Stdio::from(OwnedFd::from(inherited)))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: dup2 and signal are async-signal-safe after fork.
    unsafe {
        command.pre_exec(|| {
            if libc::dup2(1, 42) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::signal(libc::SIGCHLD, libc::SIG_IGN) == libc::SIG_ERR {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let monitor = command.spawn().unwrap();
    (monitor, control)
}

#[test]
fn keeps_byte_arguments_stdin_and_natural_exit_status() {
    let (monitor, mut control) = start(
        "/bin/sh",
        &[
            "-c".into(),
            "test ! -e /dev/fd/42 || exit 99; printf '%s' \"$1\"; cat; echo err >&2; exit 17"
                .into(),
            "sh".into(),
            OsString::from_vec(vec![255]),
        ],
        3,
        5,
    );
    control.write_all(b"a\0b").unwrap();
    let output = monitor.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(17));
    assert_eq!(output.stdout, b"\xffa\0b");
    assert_eq!(output.stderr, b"err\n");
}

#[test]
fn worker_eof_interrupts_the_monitor_even_without_a_guest() {
    let (mut monitor, control) = start(
        "/bin/sh",
        &["-c".into(), "echo x; trap '' TERM; exec sleep 20".into()],
        0,
        5,
    );
    let mut ready = [0; 2];
    monitor
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut ready)
        .unwrap();
    assert_eq!(&ready, b"x\n");
    drop(control);
    assert_eq!(monitor.wait().unwrap().code(), Some(130));
}

#[test]
fn a_script_that_leaves_its_group_still_times_out() {
    // Moves to the monitor's group, which the session allows.
    let script = "import os, time; os.setpgid(0, os.getpgid(os.getppid())); print(flush=True); time.sleep(20)";
    let (mut monitor, _control) = start(
        "/usr/bin/env",
        &["python3".into(), "-c".into(), script.into()],
        0,
        1,
    );
    let mut moved = [0; 1];
    monitor
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut moved)
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while monitor.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let status = monitor.try_wait().unwrap();
    if status.is_none() {
        monitor.kill().unwrap();
    }
    assert_eq!(status.and_then(|s| s.code()), Some(124));
}

#[test]
fn no_wait_for_an_input_pipe_held_by_a_background_child() {
    let input = vec![0; 256 << 10];
    let (monitor, mut control) = start(
        "/bin/sh",
        &["-c".into(), "sleep 10 <&0 & exit 3".into()],
        input.len(),
        5,
    );
    control
        .set_write_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let started = Instant::now();
    control.write_all(&input).unwrap();
    let output = monitor.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(3));
    assert!(output.stderr.is_empty(), "{output:?}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "a child holding the action pipes survived its leader"
    );
}
