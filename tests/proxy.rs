//! Exercises the real `__proxy` without libkrun or a booted VM.
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

#[test]
fn relays_to_a_guest_that_answers_without_the_lifecycle_lock() {
    let state = std::env::temp_dir().join(format!("omvm-proxy-{}", std::process::id()));
    fs::create_dir_all(state.join(".locks")).unwrap();
    fs::create_dir_all(state.join("vm")).unwrap();
    fs::write(state.join("vm/config"), "").unwrap();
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

    let mut proxy = Command::new(env!("CARGO_BIN_EXE_omvm"))
        .arg("__proxy")
        .arg(&state)
        .arg(state.join("config"))
        .arg("vm")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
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
