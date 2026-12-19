//! Host actions: commands in the guest that run the user's executable
//! `actions/NAME` in the config directory on the host.
//!
//! The worker passes the guest's client (`guest/omvm-action`), the script names and their
//! usage to `/omvm-init`, which installs the client with a copy per name and the usage,
//! which the client prints without arguments. A script's usage comes from its
//! second line, `# Usage: ARG...`, and its third, `# SUMMARY`. [`protocol`] defines what
//! the client and the host send. Any guest process can connect and send any context, so
//! the context is not proof of who called.
pub(crate) mod control;
pub(crate) mod monitor;
mod path;
mod protocol;

use crate::guest::{self, Variables};
use crate::{Result, err, name, sys, vm::Vm};
use protocol::{
    CANCEL_VERSION, CONTEXT, Header, MAX_REQUEST, REQUEST_VERSION, Request, STATUS_VERSION,
};
use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::io::{self, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

/// The client's own name, which no script may take.
const CLIENT: &str = "omvm-action";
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
/// Guest cancellations kept for requests not yet started.
const KEPT_CANCELS: usize = 64;

fn variables(port: u32, names: &[String], usage: String) -> Variables {
    let client = client_variables(port).after_shebang(guest::ACTION);
    let mut variables = Variables::default();
    variables.set(guest::ACTION_CLIENT, client);
    variables.set(guest::ACTION_NAMES, names.join(" "));
    variables.set(guest::ACTION_USAGE, usage);
    variables
}

/// The variables with which the client reaches the host on `port`.
fn client_variables(port: u32) -> Variables {
    let mut client = Variables::default();
    client.set(guest::STAGE, guest::STAGE_DIR);
    client.set(guest::ACTION_PORT, port);
    client.set(guest::REQUEST_VERSION, REQUEST_VERSION);
    client.set(guest::STATUS_VERSION, STATUS_VERSION);
    client.set(guest::CANCEL_VERSION, CANCEL_VERSION);
    client
}

/// Serves the guest's requests on the VM's host socket in the background, and returns
/// the variables with which `/omvm-init` installs the client, a copy per script name,
/// and their usage.
pub fn start(vm: &Vm, port: u32, config_dir: &Path, timeout: u32) -> Result<Variables> {
    let home = crate::home()?;
    let actions = config_dir.join("actions");
    let names = names(&actions)?;
    let usage: String = names.iter().map(|n| usage(n, &actions.join(n))).collect();
    let variables = variables(port, &names, usage);

    monitor::reset_sigchld()?;
    let listener = UnixListener::bind(vm.action_socket())?;
    let host = UnixListener::bind(vm.action_control_socket())?;
    let service = Service {
        home,
        actions,
        vm: vm.name().to_owned(),
        timeout,
        // The worker's omvm in `<state>/.bin/`, which no sweep removes while the worker runs.
        executable: std::env::current_exe()?,
        requests: Arc::default(),
        path: Default::default(),
    };
    control::serve(host, service.requests.clone());
    serve(listener, service);
    Ok(variables)
}

struct Service {
    home: PathBuf,
    actions: PathBuf,
    vm: String,
    timeout: u32,
    executable: PathBuf,
    requests: Arc<Requests>,
    /// The scripts' PATH, from the first action on.
    path: OnceLock<Option<OsString>>,
}

fn serve(listener: UnixListener, service: Service) {
    let service = Arc::new(service);
    // Each connection being served holds a clone until it ends.
    let connections = Arc::new(());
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
            let full = Arc::strong_count(&connections) > MAX_RUNNING;
            let connection = connections.clone();
            let service = service.clone();
            let serve = move || {
                let _connection = connection;
                if let Err(e) = run(stream, full, &service) {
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

/// The guest's requests by TOKEN. A token belongs to one request from its header until
/// the client takes its status (or the status ages out).
#[derive(Default)]
struct Requests(Mutex<Tokens>);

#[derive(Default)]
struct Tokens {
    open: BTreeMap<String, Open>,
    /// Oldest first.
    finished: VecDeque<Finished>,
    /// Oldest first.
    early: VecDeque<EarlyCancel>,
}

/// A request whose action has not finished.
enum Open {
    /// The request's header has arrived, but its action has not started yet.
    Reserved,
    Running {
        name: String,
        /// The action monitor's control socket.
        control: UnixStream,
    },
}

/// The exit status of an action whose client has not asked for it yet.
struct Finished {
    token: String,
    code: i32,
}

/// A guest cancellation that arrived before its action started.
struct EarlyCancel {
    token: String,
    at: Instant,
}

impl Requests {
    fn lock(&self) -> MutexGuard<'_, Tokens> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn reserve(&self, token: &str) -> bool {
        let mut tokens = self.lock();
        if tokens.open.contains_key(token) || tokens.finished.iter().any(|f| f.token == token) {
            return false;
        }
        tokens.open.insert(token.to_owned(), Open::Reserved);
        true
    }

    /// Records a running action; a cancellation that came first stops it at once.
    fn start(&self, token: &str, name: String, control: UnixStream) -> io::Result<()> {
        let mut tokens = self.lock();
        if let Some(i) = tokens
            .early
            .iter()
            .position(|c| c.token == token && c.at.elapsed() < REQUEST_TIMEOUT)
        {
            tokens.early.remove(i);
            control.shutdown(Shutdown::Write)?;
        }
        tokens
            .open
            .insert(token.to_owned(), Open::Running { name, control });
        Ok(())
    }

    /// Returns whether the action was running. Ctrl-C in the guest can send its
    /// cancellation before the host reads the request, so a guest's is kept for a while.
    fn cancel(&self, token: &str, guest: bool) -> io::Result<bool> {
        let mut tokens = self.lock();
        if let Some(Open::Running { control, .. }) = tokens.open.get(token) {
            sys::shutdown_write(control)?;
            return Ok(true);
        }
        if guest {
            let cancel = EarlyCancel {
                token: token.to_owned(),
                at: Instant::now(),
            };
            push_bounded(&mut tokens.early, cancel, KEPT_CANCELS);
        }
        Ok(false)
    }

    /// `TOKEN\tNAME` lines for the running actions.
    fn list(&self) -> String {
        let mut text = String::new();
        for (token, open) in &self.lock().open {
            if let Open::Running { name, .. } = open {
                text.push_str(&format!("{token}\t{name}\n"));
            }
        }
        text
    }

    fn put(&self, token: String, code: i32) {
        let mut tokens = self.lock();
        tokens.open.remove(&token);
        push_bounded(
            &mut tokens.finished,
            Finished { token, code },
            KEPT_STATUSES,
        );
    }

    fn take(&self, token: &str) -> Option<i32> {
        let mut tokens = self.lock();
        let at = tokens.finished.iter().position(|f| f.token == token)?;
        let finished = tokens.finished.remove(at)?;
        Some(finished.code)
    }
}

/// Appends `item`, dropping the oldest items beyond `limit`.
fn push_bounded<T>(queue: &mut VecDeque<T>, item: T, limit: usize) {
    queue.push_back(item);
    if queue.len() > limit {
        queue.pop_front();
    }
}

/// Serves one connection, then ends it, which also ends output from processes the script
/// left behind.
fn run(stream: UnixStream, full: bool, service: &Service) -> Result<()> {
    let result = respond(&stream, full, service);
    let _ = stream.shutdown(Shutdown::Both);
    result
}

/// Answers a request, with the connection as the script's stdout and stderr, a status
/// query, or a cancellation. With `full`, refuses a request.
fn respond(stream: &UnixStream, full: bool, service: &Service) -> Result<()> {
    sys::set_write_timeout(stream, Some(FULL_TIMEOUT))?;
    let mut reader = BufReader::new(Deadline {
        stream,
        deadline: Instant::now() + if full { FULL_TIMEOUT } else { REQUEST_TIMEOUT },
    });
    let request = match protocol::read_header(&mut reader) {
        Ok(Header::Action(request)) => request,
        Ok(Header::Status { token }) => {
            if let Some(code) = service.requests.take(&token) {
                let _ = writeln!(&*stream, "{code}");
            }
            return Ok(());
        }
        Ok(Header::Cancel { token }) => {
            service.requests.cancel(&token, true)?;
            return Ok(());
        }
        // Without a TOKEN, no status waits for the client.
        Err(e) => {
            let _ = writeln!(&*stream, "omvm-action: {e}");
            return Err(e);
        }
    };
    let token = request.token.clone();
    if !service.requests.reserve(&token) {
        let _ = writeln!(&*stream, "omvm-action: action ID is already in use");
        return Ok(());
    }
    let result = execute(&mut reader, stream, request, full, service);
    let _ = sys::set_write_timeout(stream, Some(FULL_TIMEOUT));
    if let Err(e) = &result {
        let _ = writeln!(&*stream, "omvm-action: {e}");
    }
    // Before the connection closes, which is when the client asks for it.
    service
        .requests
        .put(token, *result.as_ref().unwrap_or(&REFUSED));
    result.map(|_| ())
}

/// Checks the request, starts its monitor, and always reaps the monitor.
fn execute(
    reader: &mut impl Read,
    stream: &UnixStream,
    request: Request,
    full: bool,
    service: &Service,
) -> Result<i32> {
    let path = service.actions.join(&request.name);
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
    let (mut ours, peer) = UnixStream::pair()?;
    service
        .requests
        .start(&request.token, request.name, ours.try_clone()?)?;
    sys::set_write_timeout(stream, None)?;
    let mut command = Command::new(&service.executable);
    if let Some(path) = service.path.get_or_init(|| path::resolve(&service.home)) {
        command.env("PATH", path);
    }
    command
        .arg("__action_monitor")
        .arg(input.len().to_string())
        .arg(service.timeout.to_string())
        .arg(&path)
        .args(request.args)
        .current_dir(&service.home);
    for key in CONTEXT {
        command.env_remove(key);
    }
    // Set for the worker alone (see vmm::command).
    #[cfg(target_os = "macos")]
    command.env_remove("DYLD_FALLBACK_LIBRARY_PATH");
    command
        .envs(request.context)
        .env("OMVM_VM", &service.vm)
        .stdin(Stdio::from(OwnedFd::from(peer)))
        .stdout(Stdio::from(OwnedFd::from(stream.try_clone()?)))
        .stderr(Stdio::from(OwnedFd::from(stream.try_clone()?)));
    let mut child = command
        .spawn()
        .map_err(|e| err(format!("start action monitor: {e}")))?;
    // A concurrent cancel shuts down our write half, including during this write.
    if ours.write_all(&input).is_err() {
        let _ = ours.shutdown(Shutdown::Write);
    }
    Ok(sys::status_code(child.wait()?))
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
        sys::set_read_timeout(self.stream, left)?;
        self.stream.read(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn variables_are_what_the_scripts_read() {
        let names = variables(1, &[], String::new()).names();
        assert_eq!(names, guest::reads::names(&[guest::reads::INIT_ACTIONS]));
        let names = client_variables(1).names();
        assert_eq!(names, guest::reads::names(&[guest::reads::CLIENT]));
    }

    #[test]
    fn one_request_owns_the_token_until_its_status_is_taken() {
        let requests = Requests::default();
        assert!(requests.reserve("t"));
        assert!(!requests.reserve("t"));
        requests.put("t".into(), 7);
        assert!(!requests.reserve("t"));
        assert_eq!(requests.take("t"), Some(7));
        assert!(requests.reserve("t"));
    }

    #[test]
    fn a_guest_cancellation_before_the_start_stops_the_action() {
        let requests = Requests::default();
        assert!(!requests.cancel("id", true).unwrap());
        assert!(requests.reserve("id"));
        assert_eq!(requests.list(), "");
        let (ours, mut peer) = UnixStream::pair().unwrap();
        requests.start("id", "job".into(), ours).unwrap();
        assert_eq!(requests.list(), "id\tjob\n");
        assert!(requests.cancel("id", false).unwrap());
        peer.set_read_timeout(Some(FULL_TIMEOUT)).unwrap();
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        requests.put("id".into(), 130);
        assert_eq!(requests.list(), "");
        assert!(!requests.cancel("id", false).unwrap());
    }

    #[test]
    fn a_cancellation_is_read_after_the_guest_has_closed() {
        let service = Service {
            home: PathBuf::new(),
            actions: PathBuf::new(),
            vm: "vm".into(),
            timeout: 0,
            executable: PathBuf::new(),
            requests: Arc::default(),
            path: Default::default(),
        };
        let (mut guest, host) = UnixStream::pair().unwrap();
        write!(guest, "{CANCEL_VERSION}\0id\0").unwrap();
        drop(guest);
        run(host, false, &service).unwrap();
        assert_eq!(service.requests.lock().early.len(), 1);
    }

    #[test]
    fn only_the_newest_statuses_are_kept() {
        let requests = Requests::default();
        for i in 0..=KEPT_STATUSES {
            requests.put(i.to_string(), 1);
        }
        assert_eq!(requests.take("0"), None);
        assert_eq!(requests.take("1"), Some(1));
    }

    #[test]
    fn refused_requests_report_a_status_exactly_once() {
        let actions = crate::scratch("action-refusals");
        for script in [CLIENT, "valid"] {
            let path = actions.join(script);
            fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let service = Service {
            home: actions.clone(),
            actions: actions.clone(),
            vm: "vm".into(),
            timeout: 0,
            executable: actions.join("never-starts"),
            requests: Arc::default(),
            path: Default::default(),
        };
        let send = |message: &str, full| {
            let (mut guest, host) = UnixStream::pair().unwrap();
            guest.write_all(message.as_bytes()).unwrap();
            let _ = run(host, full, &service);
            let mut output = String::new();
            guest.read_to_string(&mut output).unwrap();
            output
        };
        for (name, full, reason) in [
            ("missing", false, "no action missing"),
            (CLIENT, false, "no action omvm-action"),
            ("valid", true, "too many actions running"),
        ] {
            assert_eq!(
                send(&protocol::request_header("id", name), full),
                format!("omvm-action: {reason}\n")
            );
            let status = format!("{STATUS_VERSION}\0id\0");
            assert_eq!(send(&status, true), "255\n");
            assert_eq!(send(&status, true), "");
        }
        fs::remove_dir_all(actions).unwrap();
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
