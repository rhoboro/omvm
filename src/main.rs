mod action;
mod args;
mod atomic_dir;
mod base;
mod commands;
mod config;
mod disk;
mod guest;
mod guest_script;
mod image;
mod lifecycle;
mod lock;
mod name;
mod network;
mod ssh;
mod sys;
mod vm;
mod vmm;

use args::{Args, CreateOptions, Flags, ImageCommand, NetworkCommand};
use std::error::Error;
use std::io;
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use vm::Vm;

pub type Result<T> = std::result::Result<T, Box<dyn Error>>;
pub fn err(message: impl Into<String>) -> Box<dyn Error> {
    message.into().into()
}

/// The version of what omvm keeps on disk: VM configurations, the base, and images.
/// Bump it according to the policy in `docs/development.md`.
pub const FORMAT: &str = "omvm-1";
/// This binary's release, which a running worker records in its VM's lease.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Homebrew's links to installed formulas on Apple Silicon.
const HOMEBREW: &str = "/opt/homebrew/opt";

fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| err("HOME is not set"))
}

/// Absolute: the worker and `ProxyCommand` use it from other working directories.
fn config_dir(home: &Path) -> Result<PathBuf> {
    let dir = std::env::var_os("OMVM_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config/omvm"));
    Ok(std::path::absolute(dir)?)
}

fn remove_file_if_exists(path: &Path) -> io::Result<()> {
    ignore_missing(std::fs::remove_file(path))
}

/// Replaces `path` with `contents` through a rename, so readers see the old or the new file.
fn replace_file(path: &Path, contents: &str) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".new");
    std::fs::write(&tmp, contents)?;
    std::fs::rename(tmp, path)
}

fn ignore_missing(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// A directory named after `name` and the test process.
#[cfg(test)]
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("omvm-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

const USAGE: &str = "Usage: omvm <command>
  init                (builds or refreshes the Ubuntu base for new VMs)
  create NAME [-p HOST[-END]:GUEST[-END][/tcp|/udp]]
              [--cpu COUNT] [--mem SIZE] [--disk GiB]
              [--overlay GiB] [--image IMAGE | --no-image] [--ssh-agent | --no-ssh-agent]
              [--nested] [--actions | --no-actions] [--action-timeout SECONDS]
              [--network NETWORK]...
  start NAME [--rescue]   (boots the base with the VM's system at /rescue)
  stop (NAME | --all) [-f]
  update NAME [--cpu COUNT] [--mem SIZE] [--disk GiB] [--overlay GiB]
              [-p HOST[-END]:GUEST[-END][/tcp|/udp]] [--remove-port HOST[-END][/tcp|/udp]]
              [--ssh-agent | --no-ssh-agent]
              [--actions | --no-actions] [--action-timeout SECONDS]
              [--network NETWORK... | --no-network]   (replaces the VM's networks)
  list
  ssh NAME
  forward NAME PORT   (temporary loopback forwarding, mainly for OAuth callbacks)
  cp SRC DST          (one side is NAME:PATH)
  run NAME SCRIPT [ARG...]  (runs ~/.config/omvm/scripts/SCRIPT.sh)
  action list NAME | action cancel NAME ID
  image create NAME IMAGE | image list | image delete (IMAGE | --all)
  network create NAME [--subnet CIDR] | network list | network inspect NAME
              | network delete NAME
  url NAME
  delete (NAME | --all) [-f]";

/// The USAGE entry for `action`, or the whole USAGE if there is none.
fn command_usage(action: &str) -> String {
    let mut lines = vec![];
    let mut matched = false;
    for line in USAGE.lines().skip(1) {
        if !line.starts_with("    ") {
            matched = line.split_whitespace().next() == Some(action);
        }
        if matched {
            lines.push(line);
        }
    }
    if lines.is_empty() {
        return USAGE.to_string();
    }
    format!("Usage: omvm\n{}", lines.join("\n"))
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(e) => {
            eprintln!("omvm: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<i32> {
    let mut raw = std::env::args_os().skip(1);
    if raw.next().as_deref() == Some(std::ffi::OsStr::new("__action_monitor")) {
        let len = raw
            .next()
            .and_then(|s| s.to_str()?.parse().ok())
            .ok_or_else(|| err("missing input length"))?;
        let timeout = raw
            .next()
            .and_then(|s| s.to_str()?.parse().ok())
            .ok_or_else(|| err("missing timeout"))?;
        let path = PathBuf::from(raw.next().ok_or_else(|| err("missing action path"))?);
        return Ok(
            match action::monitor::run(len, timeout, &path, raw.collect()) {
                Ok(code) => code,
                Err(e) => {
                    eprintln!("omvm-action: {e}");
                    255
                }
            },
        );
    }
    let mut args = Args::from_env()?;
    let Some(action) = args.next() else {
        eprintln!("{USAGE}");
        return Ok(2);
    };
    if matches!(&*action, "--help" | "-h" | "help") {
        println!("{USAGE}");
        return Ok(0);
    }
    if matches!(args.peek(), Some("--help" | "-h")) {
        println!("{}", command_usage(&action));
        return Ok(0);
    }
    if action == "--version" {
        println!("{} {VERSION}", env!("CARGO_PKG_NAME"));
        return Ok(0);
    }
    // Internal commands get absolute paths: ProxyCommand from editors may run
    // without OMVM_HOME or OMVM_CONFIG_DIR, and the relay and worker need no state directory checks.
    // Keep __proxy's arguments unchanged: a stopped VM's ssh_config, written by an
    // earlier release, still invokes it.
    match action.as_str() {
        "__proxy" => {
            let state = args.required("STATE")?;
            let config_dir = args.required("CONFIG")?;
            let name = args.required("NAME")?;
            args.end()?;
            commands::proxy(Path::new(&state), Path::new(&config_dir), &name)?;
        }
        "__ssh_relay" => {
            let socket = args.required("SOCKET")?;
            args.end()?;
            ssh::relay_guest(Path::new(&socket))?;
        }
        "__worker" => {
            let dir = args.required("DIR")?;
            let lease = args.required("FD")?.parse()?;
            let config_dir = args.required("CONFIG")?;
            args.end()?;
            vmm::worker(Path::new(&dir), lease, Path::new(&config_dir))?;
        }
        "__build" => {
            let dir = args.required("DIR")?;
            args.end()?;
            vmm::builder(Path::new(&dir))?;
        }
        _ => return command(&action, args),
    }
    Ok(0)
}

/// Runs a user command; those that run an OpenSSH client return its exit status.
fn command(action: &str, mut args: Args) -> Result<i32> {
    let home = home()?;
    let state = vm::state_dir(&home)?;
    let config_dir = config_dir(&home)?;
    match action {
        "init" => {
            args.end()?;
            commands::init(&state)?;
        }
        "list" => {
            args.end()?;
            commands::list(&state)?;
        }
        "create" => {
            let name = args.required("NAME")?;
            let options = CreateOptions::parse(&mut args, |k| std::env::var_os(k))?;
            commands::create(&config_dir, &state, &name, options)?;
        }
        "action" => {
            let op = args.required("list or cancel")?;
            let name = args.required("NAME")?;
            let token = match op.as_str() {
                "list" => None,
                "cancel" => Some(args.required("ID")?),
                _ => return Err(err(command_usage("action"))),
            };
            args.end()?;
            action::control::command(&Vm::load(&state, &name)?, token.as_deref())?;
        }
        "image" => commands::image(&state, ImageCommand::parse(&mut args)?)?,
        "network" => commands::network(&state, NetworkCommand::parse(&mut args)?)?,
        "cp" => {
            let (src, dst) = (args.required("SRC")?, args.required("DST")?);
            args.end()?;
            return commands::copy(&state, &src, &dst);
        }
        "update" => {
            let name = args.required("NAME")?;
            commands::update(&state, &name, &Flags::parse_update(&mut args)?)?;
        }
        "start" => {
            let name = args.required("NAME")?;
            let rescue = args.flag(&["--rescue"])?;
            commands::start(&config_dir, &state, &name, rescue)?;
        }
        "stop" => match (args.target("NAME")?, args.flag(&["-f", "--force"])?) {
            (Some(name), force) => commands::stop(&state, &name, force)?,
            (None, force) => commands::stop_all(&state, force)?,
        },
        "delete" => match (args.target("NAME")?, args.flag(&["-f", "--force"])?) {
            (Some(name), force) => commands::delete(&state, &name, force)?,
            (None, force) => commands::delete_all(&state, force)?,
        },
        "ssh" => {
            let name = args.required("NAME")?;
            args.end()?;
            return commands::ssh(&Vm::load(&state, &name)?);
        }
        "forward" => {
            let name = args.required("NAME")?;
            let port = args
                .required("PORT")?
                .parse::<NonZeroU16>()
                .map_err(|_| err("PORT must be between 1 and 65535"))?;
            args.end()?;
            return ssh::forward(&Vm::load(&state, &name)?, port);
        }
        "run" => {
            let name = args.required("NAME")?;
            let script = args.required("SCRIPT")?;
            let rest = args.rest();
            return commands::run(&config_dir, &Vm::load(&state, &name)?, &script, &rest);
        }
        "url" => {
            let name = args.required("NAME")?;
            args.end()?;
            // For editors such as Zed.
            println!("ssh://{}", Vm::load(&state, &name)?.ssh_alias());
        }
        _ => return Err(err(format!("unknown command {action:?}; see omvm --help"))),
    }
    Ok(0)
}
