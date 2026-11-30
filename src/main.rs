mod args;
mod atomic_dir;
mod base;
mod commands;
mod config;
mod disk;
mod guest_script;
mod image;
mod lock;
mod name;
mod runtime;
mod ssh;
mod vm;
mod vmm;

use args::{Args, CreateOptions, ImageCommand, UpdateOptions};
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
/// Bump it when another omvm release would misread what this one writes.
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
  create NAME [-p HOST:GUEST] [--cpu COUNT] [--mem SIZE] [--disk GiB]
              [--overlay GiB] [--image IMAGE | --no-image] [--ssh-agent | --no-ssh-agent]
              [--nested] [--actions | --no-actions]
  start NAME [--rescue]   (boots the base with the VM's system at /rescue)
  stop (NAME | --all) [-f]
  update NAME [--cpu COUNT] [--mem SIZE] [--disk GiB] [--overlay GiB]
              [-p HOST:GUEST] [--remove-port HOST] [--ssh-agent | --no-ssh-agent]
  list
  ssh NAME
  forward NAME PORT   (temporary loopback forwarding, mainly for OAuth callbacks)
  cp SRC DST          (one side is NAME:PATH)
  run NAME SCRIPT [ARG...]  (runs ~/.config/omvm/scripts/SCRIPT.sh)
  image create NAME IMAGE | image list | image delete (IMAGE | --all)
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
    // without OMVM_HOME or OMVM_CONFIG_DIR, and the worker needs no state directory checks.
    // Keep __proxy's arguments unchanged: a stopped VM's ssh_config, written by an
    // earlier release, still invokes it.
    if action == "__proxy" {
        let state = args.required("STATE")?;
        let config_dir = args.required("CONFIG")?;
        let name = args.required("NAME")?;
        args.end()?;
        return commands::proxy(Path::new(&state), Path::new(&config_dir), &name).map(|()| 0);
    }
    if action == "__worker" {
        let dir = args.required("DIR")?;
        let lease = args.required("FD")?.parse()?;
        let config_dir = args.required("CONFIG")?;
        args.end()?;
        return vmm::worker(PathBuf::from(dir), lease, Path::new(&config_dir)).map(|()| 0);
    }
    if action == "__build" {
        let dir = args.required("DIR")?;
        args.end()?;
        return vmm::builder(Path::new(&dir)).map(|()| 0);
    }
    let home = home()?;
    let state = vm::state_dir(&home)?;
    let config_dir = config_dir(&home)?;
    match action.as_str() {
        "init" => {
            args.end()?;
            commands::init(&state).map(|()| 0)
        }
        "list" => {
            args.end()?;
            commands::list(&state).map(|()| 0)
        }
        "create" => {
            let name = args.required("NAME")?;
            let options = CreateOptions::parse(&mut args, |k| std::env::var_os(k))?;
            commands::create(&config_dir, &state, &name, options).map(|()| 0)
        }
        "image" => commands::image(&state, ImageCommand::parse(&mut args)?).map(|()| 0),
        "cp" => {
            let (src, dst) = (args.required("SRC")?, args.required("DST")?);
            args.end()?;
            commands::copy(&state, &src, &dst)
        }
        "update" => {
            let name = args.required("NAME")?;
            let options = UpdateOptions::parse(&mut args)?;
            commands::update(&state, &name, &options).map(|()| 0)
        }
        "start" => {
            let name = args.required("NAME")?;
            let rescue = args.flag(&["--rescue"])?;
            commands::start(&config_dir, &state, &name, rescue).map(|()| 0)
        }
        "stop" => {
            let target = args.target("NAME")?;
            let force = args.flag(&["-f", "--force"])?;
            match target {
                Some(name) => commands::stop(&state, &name, force),
                None => commands::stop_all(&state, force),
            }
            .map(|()| 0)
        }
        "delete" => {
            let target = args.target("NAME")?;
            let force = args.flag(&["-f", "--force"])?;
            match target {
                Some(name) => commands::delete(&state, &name, force),
                None => commands::delete_all(&state, force),
            }
            .map(|()| 0)
        }
        "ssh" => {
            let name = args.required("NAME")?;
            args.end()?;
            commands::ssh(&Vm::load(&state, &name)?)
        }
        "forward" => {
            let name = args.required("NAME")?;
            let port = args
                .required("PORT")?
                .parse::<NonZeroU16>()
                .map_err(|_| err("PORT must be between 1 and 65535"))?;
            args.end()?;
            ssh::forward(&Vm::load(&state, &name)?, port)
        }
        "run" => {
            let name = args.required("NAME")?;
            let script = args.required("SCRIPT")?;
            let rest = args.rest();
            commands::run(&config_dir, &Vm::load(&state, &name)?, &script, &rest)
        }
        "url" => {
            let name = args.required("NAME")?;
            args.end()?;
            // For editors such as Zed.
            println!("ssh://{}", Vm::load(&state, &name)?.ssh_alias());
            Ok(0)
        }
        _ => Err(err(format!("unknown command {action:?}; see omvm --help"))),
    }
}
