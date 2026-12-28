//! Exercises the real `__proxy` without libkrun or a booted VM.
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// A state directory with the VM `vm`.
fn state(name: &str) -> PathBuf {
    let state = std::env::temp_dir().join(format!("omvm-{name}-{}", std::process::id()));
    fs::create_dir_all(state.join(".locks")).unwrap();
    fs::create_dir_all(state.join("vm")).unwrap();
    fs::write(state.join("vm/config"), "omvm-1\n").unwrap();
    state
}

fn proxy(state: &Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_omvm"))
        .arg("__proxy")
        .arg(state)
        .arg(state.join("config"))
        .arg("vm")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

#[test]
fn starts_a_vm_that_was_stopping_once_it_has_stopped() {
    let state = state("proxy-stopping");
    // As a worker holds it while its guest stops: nothing answers SSH.
    let lease = File::create(state.join("vm/lease")).unwrap();
    lease.lock().unwrap();
    let mut proxy = proxy(&state);
    thread::sleep(Duration::from_millis(300));
    assert!(proxy.try_wait().unwrap().is_none(), "did not wait");
    lease.unlock().unwrap();
    // The VM has no disks, so its start fails after this message.
    let output = proxy.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("vm: booting"), "{stderr}");
    fs::remove_dir_all(&state).unwrap();
}

#[test]
fn relays_to_a_guest_that_answers_without_the_lifecycle_lock() {
    let state = state("proxy");
    // Such as `image create` waiting for the base while it holds the VM's lock.
    let lock = File::create(state.join(".locks/vm")).unwrap();
    lock.lock().unwrap();
    let listener = UnixListener::bind(state.join("vm/ssh.sock")).unwrap();
    let guest = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.write_all(b"SSH-guest\r\n").unwrap();
        let mut client = vec![0; 11];
        stream.read_exact(&mut client).unwrap();
        client
    });

    let mut proxy = proxy(&state);
    proxy
        .stdin
        .as_ref()
        .unwrap()
        .write_all(b"SSH-client\n")
        .unwrap();
    let mut stdout = proxy.stdout.take().unwrap();
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut banner = vec![0; 11];
        stdout.read_exact(&mut banner).unwrap();
        sender.send(banner).unwrap();
    });
    let banner = receiver.recv_timeout(Duration::from_secs(10));
    if banner.is_err() {
        proxy.kill().unwrap();
    }
    assert_eq!(banner.unwrap(), b"SSH-guest\r\n");
    assert_eq!(guest.join().unwrap(), b"SSH-client\n");

    drop(proxy.stdin.take());
    proxy.wait().unwrap();
    drop(lock);
    fs::remove_dir_all(&state).unwrap();
}
