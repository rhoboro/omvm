//! Host-only control socket, which lists and cancels running actions.
use super::Requests;
use crate::{Result, err, name, sys, vm::Vm};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(1);
const MAX_COMMAND: u64 = 1024;

pub(super) fn serve(listener: UnixListener, requests: Arc<Requests>) -> io::Result<()> {
    thread::Builder::new()
        .name("omvm-action-control".into())
        .spawn(move || {
            for stream in sys::incoming(&listener) {
                if let Err(e) = handle(&requests, stream) {
                    let _ = writeln!(io::stderr(), "omvm: action control: {e}");
                }
            }
        })
        .map(|_| ())
}

fn handle(requests: &Requests, stream: UnixStream) -> io::Result<()> {
    let mut command = String::new();
    sys::set_write_timeout(&stream, Some(TIMEOUT))?;
    BufReader::new(super::Deadline {
        stream: &stream,
        deadline: Instant::now() + TIMEOUT,
    })
    .take(MAX_COMMAND)
    .read_line(&mut command)?;
    respond(requests, &command, stream)
}

fn respond(requests: &Requests, command: &str, mut output: impl Write) -> io::Result<()> {
    if command == "list\n" {
        return write!(output, "OK\n{}", requests.list());
    }
    let Some(token) = command
        .strip_prefix("cancel ")
        .and_then(|s| s.strip_suffix('\n'))
    else {
        return writeln!(
            output,
            "invalid action control command (expected list or cancel ID)"
        );
    };
    if let Err(e) = name::check("action ID", token) {
        return writeln!(output, "{e}");
    }
    if requests.cancel(token, false)? {
        writeln!(output, "OK")
    } else {
        writeln!(output, "action is not running")
    }
}

pub fn command(vm: &Vm, token: Option<&str>) -> Result<()> {
    if let Some(token) = token {
        name::check("action ID", token)?;
    }
    let mut stream = UnixStream::connect(vm.action_control_socket()).map_err(|e| {
        err(format!(
            "cannot contact host actions for {}: {e}",
            vm.name()
        ))
    })?;
    sys::set_write_timeout(&stream, Some(TIMEOUT))?;
    sys::set_read_timeout(&stream, Duration::from_secs(2))?;
    match token {
        Some(id) => writeln!(stream, "cancel {id}")?,
        None => writeln!(stream, "list")?,
    }
    let mut reply = String::new();
    stream.take(8192).read_to_string(&mut reply)?;
    let rows = reply.strip_prefix("OK\n").ok_or_else(|| {
        err(if reply.is_empty() {
            "host action control closed without a reply".to_owned()
        } else {
            reply.trim_end().to_owned()
        })
    })?;
    print!("{rows}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_commands_and_missing_actions_have_distinct_errors() {
        let requests = Requests::default();
        let response = |cmd| {
            let mut reply = Vec::new();
            respond(&requests, cmd, &mut reply).unwrap();
            String::from_utf8(reply).unwrap()
        };
        assert!(response("bogus\n").starts_with("invalid action control command"));
        assert!(response("cancel bad id\n").starts_with("invalid action ID"));
        assert_eq!(response("cancel absent\n"), "action is not running\n");
    }
}
