//! Host actions: commands in the guest that run the user's executable
//! `actions/NAME` in the config directory on the host.
//!
//! The worker writes the guest's client (`guest/omvm-action`), the script names and their
//! usage to the guest config; `/omvm-init` installs the client with a link per name and
//! the usage, which the client prints without arguments. A script's usage comes from its
//! second line, `# Usage: ARG...`, and its third, `# SUMMARY`. Protocol v3:
//! the client sends NUL-terminated fields, `omvm-action/3`, NAME, ARGC, the arguments,
//! `KEY=VALUE` context pairs, an empty field and the length of its stdin, then its stdin.
//! The client never shuts down its side: libkrun may not pass a shutdown on to the host.
//! The script starts once stdin has arrived; the host sends its stdout and stderr mixed
//! and, once it exits, [`STATUS`] with its exit status in three digits and a newline,
//! then closes the connection. The marker tells a status from output cut short. A refused
//! request gets a message and the status 255. Any guest process can connect and send any
//! context, so the context is not proof of who called.
use crate::{Result, err, name, remove_file_if_exists, ssh, vm::Vm};
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const VERSION: &str = "omvm-action/3";
/// The client's own name, which no script may take.
const CLIENT: &str = "omvm-action";
const CLIENT_SCRIPT: &str = include_str!("../../guest/omvm-action");
/// The context the guest may set; the rest is dropped. The host sets `OMVM_VM`.
const CONTEXT: [&str; 8] = [
    "OMVM_PWD",
    "OMVM_UID",
    "OMVM_GID",
    "OMVM_GIT_ROOT",
    "OMVM_GIT_BRANCH",
    "OMVM_GIT_HEAD",
    "OMVM_GIT_REMOTE",
    "OMVM_GIT_REMOTE_URL",
];
/// The header and stdin together.
const MAX_REQUEST: usize = 1 << 20;
/// For the whole request, however slowly it arrives.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Connections at once, so that the guest cannot exhaust the host's threads,
/// processes or memory.
const MAX_RUNNING: usize = 4;
/// The status of a refused request, as ssh reports its own errors.
const REFUSED: i32 = 255;
/// Precedes the exit status at the end of the output; `guest/omvm-action` matches it.
const STATUS: &str = "\0omvm-action exit ";

/// Writes the client, the script names and their usage to the guest config, then serves the
/// guest's requests on the VM's host socket in the background.
pub fn start(vm: &Vm, port: u32, config_dir: &Path) -> Result<()> {
    let home = crate::home()?;
    let actions = config_dir.join("actions");
    let config = vm.guest_config();
    fs::write(
        config.join(CLIENT),
        super::after_shebang(CLIENT_SCRIPT, &format!("ACTION_PORT={port}\n")),
    )?;
    let names = names(&actions)?;
    let list: String = names.iter().map(|n| format!("{n}\n")).collect();
    fs::write(config.join("actions"), list)?;
    let usage: String = names.iter().map(|n| usage(n, &actions.join(n))).collect();
    fs::write(config.join("usage"), usage)?;

    let socket = vm.action_socket();
    remove_file_if_exists(&socket)?;
    serve(
        UnixListener::bind(&socket)?,
        home,
        actions,
        vm.name().to_owned(),
    );
    Ok(())
}

/// Accepts requests in the background; `name` is the VM's name.
fn serve(listener: UnixListener, home: PathBuf, actions: PathBuf, name: String) {
    // Each connection holds a clone while it lasts.
    let running = Arc::new(());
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
            let (home, actions, name, running) =
                (home.clone(), actions.clone(), name.clone(), running.clone());
            let serve = move || {
                let _running = running;
                if let Err(e) = run(stream, &home, &actions, &name, full) {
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
    names.retain(|n| name_ok(n));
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

fn name_ok(name: &str) -> bool {
    name::ok(name) && name != CLIENT
}

/// Runs one request with the connection as the script's stdout and stderr; `vm` is the
/// VM's name. The connection closes when the script exits. With `full`, refuses it.
fn run(mut stream: UnixStream, home: &Path, actions: &Path, vm: &str, full: bool) -> Result<()> {
    let mut budget = MAX_REQUEST;
    let mut reader = Deadline {
        stream: &stream,
        deadline: Instant::now() + REQUEST_TIMEOUT,
    };
    let request = read_request(&mut reader, &mut budget).and_then(|request| {
        let path = actions.join(&request.name);
        if !executable(&path) {
            return Err(err(format!("no action {}", request.name)));
        }
        // Refused rather than queued: a queued connection would go unread (see below).
        // Checked after the header (see refuse).
        if full {
            return Err(err("too many actions running"));
        }
        // All of stdin before the script starts: libkrun's vsock device blocks on a
        // full host socket, which would stall every vsock connection of the VM (SSH
        // included) while the script writes output instead of reading.
        let mut input = vec![0; request.input_len];
        reader.read_exact(&mut input)?;
        Ok((request, path, input))
    });
    let (request, path, input) = match request {
        Ok(found) => found,
        Err(e) => {
            refuse(&mut stream, &e.to_string());
            return Err(e);
        }
    };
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
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            refuse(&mut stream, &format!("{}: {e}", path.display()));
            return Err(e.into());
        }
    };
    drop(command);
    // The script may exit without reading it all.
    let _ = child.stdin.take().expect("piped stdin").write_all(&input);
    let status = child.wait();
    let code = status
        .as_ref()
        .map_or(REFUSED, |&status| ssh::status_code(status));
    end(&mut stream, code);
    status?;
    Ok(())
}

/// Sends the exit status and ends the connection, which also ends output from
/// processes the script left behind.
fn end(stream: &mut UnixStream, code: i32) {
    let _ = writeln!(stream, "{STATUS}{:03}", code.clamp(0, REFUSED));
    let _ = stream.shutdown(Shutdown::Both);
}

/// Tells the guest why its request fails and ends the connection. Only after the
/// guest's first data: a connection that libkrun closes before that data reaches the
/// host never ends for the guest.
fn refuse(stream: &mut UnixStream, message: &str) {
    let _ = writeln!(stream, "omvm-action: {message}");
    end(stream, REFUSED);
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

#[derive(Debug, PartialEq)]
struct Request {
    name: String,
    args: Vec<OsString>,
    context: Vec<(&'static str, OsString)>,
    input_len: usize,
}

/// Reads a protocol v3 header, leaving the rest of `input` unread.
fn read_request(input: &mut impl Read, budget: &mut usize) -> Result<Request> {
    let mut field = || read_field(input, budget);
    if field()? != VERSION.as_bytes() {
        return Err(err(format!("unsupported request; expected {VERSION}")));
    }
    let name = String::from_utf8(field()?).unwrap_or_default();
    name::check("action", &name)?;
    if name == CLIENT {
        return Err(err(format!("no action {CLIENT}")));
    }
    let argc: usize = String::from_utf8(field()?)?.parse()?;
    let args = (0..argc)
        .map(|_| field().map(OsString::from_vec))
        .collect::<Result<_>>()?;
    let mut context = vec![];
    loop {
        let pair = field()?;
        if pair.is_empty() {
            break;
        }
        let Some(eq) = pair.iter().position(|&b| b == b'=') else {
            continue;
        };
        if let Some(key) = CONTEXT
            .into_iter()
            .find(|key| key.as_bytes() == &pair[..eq])
        {
            context.push((key, OsString::from_vec(pair[eq + 1..].to_vec())));
        }
    }
    let input_len: usize = String::from_utf8(field()?)?.parse()?;
    if input_len > *budget {
        return Err(too_large());
    }
    Ok(Request {
        name,
        args,
        context,
        input_len,
    })
}

fn too_large() -> Box<dyn std::error::Error> {
    err(format!("request exceeds {} MiB", MAX_REQUEST >> 20))
}

/// One NUL-terminated field, read a byte at a time so that the script's stdin
/// starts right after the header.
fn read_field(input: &mut impl Read, budget: &mut usize) -> Result<Vec<u8>> {
    let mut field = vec![];
    let mut byte = [0];
    loop {
        *budget = budget.checked_sub(1).ok_or_else(too_large)?;
        input.read_exact(&mut byte)?;
        if byte[0] == 0 {
            return Ok(field);
        }
        field.push(byte[0]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn parse(bytes: &[u8]) -> Result<Request> {
        read_request(&mut &bytes[..], &mut { MAX_REQUEST })
    }

    #[test]
    fn requests_keep_arguments_and_known_context_only() {
        let mut input = &b"omvm-action/3\0pr\x002\0a b\0\0OMVM_PWD=/x=y\0PATH=/evil\0junk\0\
OMVM_UID=\0\x005\0stdin"[..];
        let mut budget = MAX_REQUEST;
        let request = read_request(&mut input, &mut budget).unwrap();
        assert_eq!(
            request,
            Request {
                name: "pr".into(),
                args: vec!["a b".into(), "".into()],
                context: vec![("OMVM_PWD", "/x=y".into()), ("OMVM_UID", "".into())],
                input_len: 5,
            }
        );
        assert_eq!(input, b"stdin");
    }

    #[test]
    fn invalid_requests() {
        for bad in [
            &b""[..],
            b"omvm-action/2\0pr\x000\0\0\x000\0",
            b"omvm-action/3\0../pr\x000\0\0\x000\0",
            b"omvm-action/3\0omvm-action\x000\0\0\x000\0",
            b"omvm-action/3\0pr\0x\0\0\x000\0",
            b"omvm-action/3\0pr\x002\0a\0",
            b"omvm-action/3\0pr\x000\0OMVM_PWD=/",
            b"omvm-action/3\0pr\x000\0\0",
            b"omvm-action/3\0pr\x000\0\0x\0",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        let long = [
            b"omvm-action/3\0pr\x001\0".as_slice(),
            &vec![b'a'; MAX_REQUEST],
        ]
        .concat();
        assert!(parse(&long).unwrap_err().to_string().contains("exceeds"));
        let stdin_too_long = format!("omvm-action/3\0pr\x000\0\0{MAX_REQUEST}\0");
        let error = parse(stdin_too_long.as_bytes()).unwrap_err();
        assert!(error.to_string().contains("exceeds"), "{error}");
    }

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
        let request = |expected: &[u8]| {
            let mut stream = UnixStream::connect(&socket).unwrap();
            stream
                .write_all(b"omvm-action/3\0wait\x000\0\x000\0")
                .unwrap();
            let mut reply = vec![0; expected.len()];
            stream.read_exact(&mut reply).unwrap();
            assert_eq!(reply, expected);
            stream
        };
        let running: Vec<_> = (0..MAX_RUNNING).map(|_| request(b"started\n")).collect();
        let mut refused =
            request(b"omvm-action: too many actions running\n\0omvm-action exit 255\n");
        assert_eq!(refused.read(&mut [0]).unwrap(), 0);
        for mut stream in running {
            stream.shutdown(Shutdown::Write).unwrap();
            let mut status = vec![];
            stream.read_to_end(&mut status).unwrap();
            assert_eq!(status, b"\0omvm-action exit 000\n");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn output_ends_with_the_exit_status() {
        let dir = crate::scratch("action-status");
        let actions = dir.join("actions");
        fs::create_dir(&actions).unwrap();
        let fail = actions.join("fail");
        fs::write(&fail, "#!/bin/sh\necho out\necho err >&2\nexit 7\n").unwrap();
        fs::set_permissions(&fail, fs::Permissions::from_mode(0o755)).unwrap();
        for (name, expected) in [
            ("fail", &b"out\nerr\n\0omvm-action exit 007\n"[..]),
            (
                "missing",
                b"omvm-action: no action missing\n\0omvm-action exit 255\n",
            ),
        ] {
            let (guest, host) = UnixStream::pair().unwrap();
            let request = format!("omvm-action/3\0{name}\x000\0\x000\0");
            (&guest).write_all(request.as_bytes()).unwrap();
            let _ = run(host, &dir, &actions, "vm", false);
            let mut reply = vec![];
            (&guest).read_to_end(&mut reply).unwrap();
            assert_eq!(reply, expected, "{name}");
        }
        fs::remove_dir_all(&dir).unwrap();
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
