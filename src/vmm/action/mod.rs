//! Host actions: commands in the guest that run the user's executable
//! `actions/NAME` in the config directory on the host.
//!
//! The worker passes the guest's client (`guest/omvm-action`), the script names and their
//! usage to `/omvm-init`, which installs the client with a copy per name and the usage,
//! which the client prints without arguments. A script's usage comes from its
//! second line, `# Usage: ARG...`, and its third, `# SUMMARY`. [`protocol`] defines what
//! the client and the host send. Any guest process can connect and send any context, so
//! the context is not proof of who called.
mod protocol;

use crate::{Result, err, name, remove_file_if_exists, ssh, vm::Vm};
use protocol::{CONTEXT, Header, MAX_REQUEST, REQUEST_VERSION, Request, STATUS_VERSION};
use std::collections::VecDeque;
use std::fs;
use std::io::{self, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// The client's own name, which no script may take.
const CLIENT: &str = "omvm-action";
const CLIENT_SCRIPT: &str = include_str!("../../../guest/omvm-action");
/// For the whole request, however slowly it arrives.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// For a header read on the accepting thread, which accepts nothing meanwhile: libkrun
/// stalls every vsock connection of the VM while an unaccepted one fills its socket.
const FULL_TIMEOUT: Duration = Duration::from_secs(1);
/// Connections at once, so that the guest cannot exhaust the host's threads,
/// processes or memory.
const MAX_RUNNING: usize = 4;
/// The status of a refused request, as ssh reports its own errors.
const REFUSED: i32 = 255;
/// Exit statuses kept for clients that have not asked for them yet.
const KEPT_STATUSES: usize = 64;

/// Serves the guest's requests on the VM's host socket in the background, and returns
/// the variables with which `/omvm-init` installs the client, a copy per script name,
/// and their usage.
pub fn start(vm: &Vm, port: u32, config_dir: &Path) -> Result<String> {
    let home = crate::home()?;
    let actions = config_dir.join("actions");
    let client = super::after_shebang(
        CLIENT_SCRIPT,
        &format!(
            "ACTION_PORT={port}\nREQUEST_VERSION={REQUEST_VERSION}\nSTATUS_VERSION={STATUS_VERSION}\n"
        ),
    );
    let names = names(&actions)?;
    let usage: String = names.iter().map(|n| usage(n, &actions.join(n))).collect();
    let variables = format!(
        "ACTION_CLIENT={}\nACTION_NAMES={}\nACTION_USAGE={}\n",
        ssh::quote(&client),
        ssh::quote(&names.join(" ")),
        ssh::quote(&usage),
    );

    let socket = vm.action_socket();
    remove_file_if_exists(&socket)?;
    serve(
        UnixListener::bind(&socket)?,
        home,
        actions,
        vm.name().to_owned(),
    );
    Ok(variables)
}

/// Accepts requests in the background; `name` is the VM's name.
fn serve(listener: UnixListener, home: PathBuf, actions: PathBuf, name: String) {
    // Each connection holds a clone while it lasts.
    let running = Arc::new(());
    let statuses = Arc::new(Statuses::default());
    thread::spawn(move || {
        for stream in listener.incoming() {
            let stream = match stream {
                Ok(stream) => stream,
                Err(e) => {
                    eprintln!("omvm: action connection: {e}");
                    continue;
                }
            };
            // Counted from accept, as requests that never finish also take a thread.
            // The listener holds one more clone.
            let full = Arc::strong_count(&running) > MAX_RUNNING;
            let (home, actions, name, running, statuses) = (
                home.clone(),
                actions.clone(),
                name.clone(),
                running.clone(),
                statuses.clone(),
            );
            let serve = move || {
                let _running = running;
                if let Err(e) = run(stream, &home, &actions, &name, full, &statuses) {
                    eprintln!("omvm: action: {e}");
                }
            };
            // A refusal runs on this thread, so that a flood of connections waits here.
            if full {
                serve();
            } else {
                thread::spawn(serve);
            }
        }
    });
}

fn names(actions: &Path) -> Result<Vec<String>> {
    let mut names = name::list(actions, executable)?;
    names.retain(|n| n != CLIENT);
    Ok(names)
}

/// `NAME ARG...` and an indented summary line, from the script's second line,
/// `# Usage: ARG...`, and its third, `# SUMMARY`, within its first 4 KiB.
fn usage(name: &str, path: &Path) -> String {
    let mut head = vec![];
    if let Ok(file) = fs::File::open(path) {
        let _ = file.take(4096).read_to_end(&mut head);
    }
    let head = String::from_utf8_lossy(&head);
    let mut lines = head.lines().skip(1);
    let Some(args) = lines.next().and_then(|l| l.strip_prefix("# Usage:")) else {
        return format!("{name}\n");
    };
    let mut text = format!("{name} {}", args.trim()).trim_end().to_owned();
    if let Some(summary) = lines.next().and_then(|l| l.strip_prefix("# ")) {
        text = format!("{text}\n    {summary}");
    }
    text + "\n"
}

fn executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
}

/// Exit statuses by TOKEN, oldest first.
#[derive(Default)]
struct Statuses(Mutex<VecDeque<(String, i32)>>);

impl Statuses {
    fn put(&self, token: String, code: i32) {
        let mut statuses = self.0.lock().unwrap_or_else(|e| e.into_inner());
        statuses.push_back((token, code));
        if statuses.len() > KEPT_STATUSES {
            statuses.pop_front();
        }
    }

    fn take(&self, token: &str) -> Option<i32> {
        let mut statuses = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let at = statuses.iter().position(|(t, _)| t == token)?;
        statuses.remove(at).map(|(_, code)| code)
    }
}

/// Serves one connection: a request, with the connection as the script's stdout and
/// stderr, or a status query. `vm` is the VM's name. With `full`, refuses a request.
fn run(
    stream: UnixStream,
    home: &Path,
    actions: &Path,
    vm: &str,
    full: bool,
    statuses: &Statuses,
) -> Result<()> {
    let mut budget = MAX_REQUEST;
    let mut reader = BufReader::new(Deadline {
        stream: &stream,
        deadline: Instant::now() + if full { FULL_TIMEOUT } else { REQUEST_TIMEOUT },
    });
    let request = match protocol::read_header(&mut reader, &mut budget) {
        Ok(Header::Action(request)) => request,
        Ok(Header::Status { token }) => {
            if let Some(code) = statuses.take(&token) {
                let _ = protocol::write_status(&stream, code);
            }
            close(&stream);
            return Ok(());
        }
        // Without a TOKEN, no status waits for the client.
        Err(e) => {
            let _ = writeln!(&stream, "omvm-action: {e}");
            close(&stream);
            return Err(e);
        }
    };
    let token = request.token.clone();
    let result = start_action(&mut reader, &stream, request, home, actions, vm, full).and_then(
        |(mut child, input)| {
            // On its own thread: the script may exit without reading it all, and a
            // process it leaves behind may keep the pipe open.
            let mut stdin = child.stdin.take().expect("piped stdin");
            thread::spawn(move || stdin.write_all(&input));
            Ok(ssh::status_code(child.wait()?))
        },
    );
    if let Err(e) = &result {
        let _ = writeln!(&stream, "omvm-action: {e}");
    }
    // Before the connection closes, which is when the client asks for it.
    statuses.put(token, *result.as_ref().unwrap_or(&REFUSED));
    close(&stream);
    result.map(|_| ())
}

/// Checks the request and starts its script; returns the script and its stdin.
fn start_action(
    reader: &mut impl Read,
    stream: &UnixStream,
    request: Request,
    home: &Path,
    actions: &Path,
    vm: &str,
    full: bool,
) -> Result<(Child, Vec<u8>)> {
    let path = actions.join(&request.name);
    if request.name == CLIENT || !executable(&path) {
        return Err(err(format!("no action {}", request.name)));
    }
    // Refused rather than queued: a queued connection would go unread (see below). Only
    // after the header: a connection that libkrun closes before the guest's first data
    // reaches the host never ends for the guest.
    if full {
        return Err(err("too many actions running"));
    }
    // All of stdin before the script starts: libkrun's vsock device blocks on a
    // full host socket, which would stall every vsock connection of the VM (SSH
    // included) while the script writes output instead of reading.
    let mut input = vec![0; request.input_len];
    reader.read_exact(&mut input)?;
    let mut command = Command::new(&path);
    command.args(request.args).current_dir(home);
    for key in CONTEXT {
        command.env_remove(key);
    }
    // Set for the worker alone (see runtime::vmm_command).
    #[cfg(target_os = "macos")]
    command.env_remove("DYLD_FALLBACK_LIBRARY_PATH");
    command
        .envs(request.context)
        .env("OMVM_VM", vm)
        .stdin(Stdio::piped())
        .stdout(OwnedFd::from(stream.try_clone()?))
        .stderr(OwnedFd::from(stream.try_clone()?));
    // A script without a shebang fails here.
    let child = command
        .spawn()
        .map_err(|e| err(format!("{}: {e}", path.display())))?;
    Ok((child, input))
}

/// Ends the connection, which also ends output from processes the script left behind.
fn close(stream: &UnixStream) {
    let _ = stream.shutdown(Shutdown::Both);
}

/// `set_read_timeout` limits each read; this limits all of them together.
struct Deadline<'a> {
    stream: &'a UnixStream,
    deadline: Instant,
}

impl Read for Deadline<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.stream.set_read_timeout(Some(left))?;
        self.stream.read(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn connections_beyond_the_limit_are_refused() {
        let dir = crate::scratch("action-limit");
        let actions = dir.join("actions");
        fs::create_dir(&actions).unwrap();
        // Runs until the guest stops writing to the connection.
        let wait = actions.join("wait");
        fs::write(&wait, "#!/bin/sh\necho started\nexec cat <&1 >/dev/null\n").unwrap();
        fs::set_permissions(&wait, fs::Permissions::from_mode(0o755)).unwrap();
        let socket = dir.join("action.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        serve(listener, dir.clone(), actions, "vm".into());
        let send = |message: &[u8]| {
            let mut stream = UnixStream::connect(&socket).unwrap();
            stream.write_all(message).unwrap();
            stream
        };
        let request = |token: &str, expected: &[u8]| {
            let mut stream = send(protocol::request_header(token, "wait").as_bytes());
            let mut reply = vec![0; expected.len()];
            stream.read_exact(&mut reply).unwrap();
            assert_eq!(reply, expected);
            stream
        };
        let status = |token: &str| {
            let mut reply = String::new();
            send(format!("omvm-action-status/4\0{token}\0").as_bytes())
                .read_to_string(&mut reply)
                .unwrap();
            reply
        };
        let running: Vec<_> = (0..MAX_RUNNING)
            .map(|i| request(&format!("t{i}"), b"started\n"))
            .collect();
        let mut refused = request("over", b"omvm-action: too many actions running\n");
        assert_eq!(refused.read(&mut [0]).unwrap(), 0);
        assert_eq!(status("over"), "255\n");
        // A silent connection holds up the others only briefly.
        let silent = UnixStream::connect(&socket).unwrap();
        let started = Instant::now();
        assert_eq!(status("over"), "");
        assert!(started.elapsed() < REQUEST_TIMEOUT);
        drop(silent);
        for (i, mut stream) in running.into_iter().enumerate() {
            stream.shutdown(Shutdown::Write).unwrap();
            assert_eq!(stream.read(&mut [0]).unwrap(), 0);
            assert_eq!(status(&format!("t{i}")), "0\n");
        }
        // Each status is answered once.
        assert_eq!(status("t0"), "");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_exit_status_follows_the_output_on_a_second_connection() {
        let dir = crate::scratch("action-status");
        let actions = dir.join("actions");
        fs::create_dir(&actions).unwrap();
        let fail = actions.join("fail");
        fs::write(&fail, "#!/bin/sh\necho out\necho err >&2\nexit 7\n").unwrap();
        fs::set_permissions(&fail, fs::Permissions::from_mode(0o755)).unwrap();
        let statuses = Statuses::default();
        for (name, output, code) in [
            ("fail", &b"out\nerr\n"[..], 7),
            ("missing", b"omvm-action: no action missing\n", REFUSED),
            (
                "omvm-action",
                b"omvm-action: no action omvm-action\n",
                REFUSED,
            ),
        ] {
            let (guest, host) = UnixStream::pair().unwrap();
            (&guest)
                .write_all(protocol::request_header(name, name).as_bytes())
                .unwrap();
            let _ = run(host, &dir, &actions, "vm", false, &statuses);
            let mut reply = vec![];
            (&guest).read_to_end(&mut reply).unwrap();
            assert_eq!(reply, output, "{name}");
            assert_eq!(statuses.take(name), Some(code), "{name}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_process_left_holding_stdin_does_not_hold_the_status() {
        let dir = crate::scratch("action-stdin");
        let actions = dir.join("actions");
        fs::create_dir(&actions).unwrap();
        let script = actions.join("leave");
        fs::write(&script, "#!/bin/sh\nsleep 5 <&0 >/dev/null &\nexit 3\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        // More than a pipe holds. sh gives background jobs /dev/null unless told otherwise.
        let input = vec![0; 256 << 10];
        let header = format!("{REQUEST_VERSION}\0t\0leave\x000\0\0{}\0", input.len());
        let (guest, host) = UnixStream::pair().unwrap();
        let mut writer = guest.try_clone().unwrap();
        let sender = thread::spawn(move || {
            writer.write_all(header.as_bytes()).unwrap();
            writer.write_all(&input).unwrap();
        });
        let statuses = Statuses::default();
        let started = Instant::now();
        run(host, &dir, &actions, "vm", false, &statuses).unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(statuses.take("t"), Some(3));
        sender.join().unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_the_newest_statuses_are_kept() {
        let statuses = Statuses::default();
        for i in 0..=KEPT_STATUSES {
            statuses.put(i.to_string(), 1);
        }
        assert_eq!(statuses.take("0"), None);
        assert_eq!(statuses.take("1"), Some(1));
    }

    #[test]
    fn names_come_from_the_action_directory() {
        let dir = std::env::temp_dir().join(format!("omvm-action-{}", std::process::id()));
        assert!(names(&dir).unwrap().is_empty());
        fs::create_dir_all(dir.join("dir")).unwrap();
        for (file, mode) in [
            ("pr", 0o755),
            ("a", 0o700),
            ("notes", 0o644),
            ("b.sh", 0o755),
            ("omvm-action", 0o755),
            ("bad name", 0o755),
        ] {
            let path = dir.join(file);
            fs::write(&path, "").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        }
        assert_eq!(names(&dir).unwrap(), ["a", "pr"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn usage_comes_from_the_second_and_third_lines() {
        let dir = crate::scratch("action-usage");
        for (script, expected) in [
            (
                "#!/bin/sh\n# Usage: TITLE\n# Opens a PR.\n",
                "pr TITLE\n    Opens a PR.\n",
            ),
            (
                "#!/bin/sh\n# Usage:\n# Opens a PR.\n",
                "pr\n    Opens a PR.\n",
            ),
            ("#!/bin/sh\n# Usage: TITLE\nset -e\n", "pr TITLE\n"),
            ("#!/bin/sh\n# Opens a PR.\n", "pr\n"),
            ("#!/bin/sh\nset -e\n# Usage: TITLE\n", "pr\n"),
            ("#!/bin/sh\n", "pr\n"),
        ] {
            let path = dir.join("pr");
            fs::write(&path, script).unwrap();
            assert_eq!(usage("pr", &path), expected, "{script:?}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
