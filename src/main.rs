/// std's, except that a closed stdout does not panic (see `sys::write_stdout`).
macro_rules! print {
    ($($arg:tt)*) => {
        crate::sys::write_stdout(format_args!($($arg)*)).expect("write to stdout")
    };
}
macro_rules! println {
    ($($arg:tt)*) => { print!("{}\n", format_args!($($arg)*)) };
}

mod action;
mod args;
mod atomic_dir;
mod base;
mod commands;
mod completion;
mod config;
mod disk;
mod file;
mod guest;
mod guest_script;
mod image;
mod lifecycle;
mod lock;
mod name;
mod network;
mod parallel;
mod ssh;
mod sys;
mod transfer;
mod usage;
mod vm;
mod vmm;
mod wait;

use args::{Args, CreateOptions, ImageCommand, NetworkCommand, VmFlags};
use std::error::Error;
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

/// A directory named after `name` and the test process.
#[cfg(test)]
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("omvm-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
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
    let Some(action) = raw.next() else {
        eprintln!("{}", usage::all());
        return Ok(2);
    };
    let action = action.to_str().ok_or("arguments must be UTF-8")?;
    if action == "__nat" {
        vmm::nat_worker(raw)?;
        return Ok(0);
    }
    if action == "__action_monitor" {
        let len = raw
            .next()
            .and_then(|s| s.to_str()?.parse().ok())
            .ok_or("missing input length")?;
        let timeout = raw
            .next()
            .and_then(|s| s.to_str()?.parse().ok())
            .ok_or("missing timeout")?;
        let path = PathBuf::from(raw.next().ok_or("missing action path")?);
        let code = action::monitor::run(len, timeout, &path, raw.collect()).unwrap_or_else(|e| {
            eprintln!("omvm-action: {e}");
            255
        });
        return Ok(code);
    }
    let mut args = Args::parse(raw)?;
    // Internal commands get absolute paths: ProxyCommand from editors may run
    // without OMVM_HOME or OMVM_CONFIG_DIR, and the relay and worker need no state directory checks.
    // Keep __proxy's arguments unchanged: a stopped VM's ssh_config, written by an
    // earlier release, still invokes it.
    match action {
        "__complete" => completion::complete(&args.rest()),
        "--help" | "-h" | "help" => println!("{}", usage::all()),
        _ if matches!(args.peek(), Some("--help" | "-h")) => println!("{}", usage::help(action)),
        "--version" => println!("{} {VERSION}", env!("CARGO_PKG_NAME")),
        "completion" => completion::script(&mut args)?,
        "__proxy" => {
            let state = args.required("STATE")?;
            let config_dir = args.required("CONFIG")?;
            let name = args.last("NAME")?;
            commands::proxy(Path::new(&state), Path::new(&config_dir), &name)?;
        }
        "__ssh_relay" => {
            let socket = args.required("SOCKET")?;
            let worker = args.next().map(|pid| pid.parse()).transpose()?;
            args.end()?;
            match worker {
                Some(worker) => ssh::relay_worker(Path::new(&socket), worker)?,
                None => ssh::relay_guest(Path::new(&socket))?,
            }
        }
        "__worker" => {
            let dir = args.required("DIR")?;
            let lease = args.required("FD")?.parse()?;
            let config_dir = args.last("CONFIG")?;
            vmm::worker(Path::new(&dir), lease, Path::new(&config_dir))?;
        }
        "__build" => vmm::builder(Path::new(&args.last("DIR")?))?,
        _ => command(action, args)?,
    }
    Ok(0)
}

/// OpenSSH clients replace this process, preserving their exit status.
fn command(action: &str, mut args: Args) -> Result<()> {
    let home = home()?;
    let state = vm::state_dir(&home)?;
    let config_dir = config_dir(&home)?;
    match action {
        "init" => {
            args.end()?;
            commands::init(&state)
        }
        "list" => {
            args.end()?;
            commands::list(&state)
        }
        "create" => {
            let name = args.required("NAME")?;
            let options = CreateOptions::parse(&mut args, |k| std::env::var_os(k))?;
            commands::create(&config_dir, &state, &name, options)
        }
        "action" => {
            let (name, token) = args.action()?;
            action::control::command(&Vm::load(&state, &name)?, token.as_deref())
        }
        "image" => commands::image(&state, ImageCommand::parse(&mut args)?),
        "network" => commands::network(&state, NetworkCommand::parse(&mut args)?),
        "cp" => {
            let src = args.required("SRC")?;
            let dst = args.last("DST")?;
            match commands::copy(&state, &src, &dst)? {}
        }
        "update" => {
            let name = args.required("NAME")?;
            commands::update(&state, &name, &VmFlags::update(&mut args)?)
        }
        "start" => {
            let name = args.required("NAME")?;
            let rescue = args.flag(&["--rescue"])?;
            commands::start(&config_dir, &state, &name, rescue)
        }
        "stop" => match args.vm_target()? {
            (Some(name), force) => commands::stop(&state, &name, force),
            (None, force) => commands::stop_all(&state, force),
        },
        "delete" => match args.vm_target()? {
            (Some(name), force) => commands::delete(&state, &name, force),
            (None, force) => commands::delete_all(&state, force),
        },
        "export" => commands::export(&state, &args.last("NAME")?),
        "import" => commands::import(&config_dir, &state, &args.last("NAME")?),
        "stats" => {
            let name = args.required("NAME")?;
            let (interval, count) = args.stats()?;
            match commands::stats(&Vm::load(&state, &name)?, interval, count)? {}
        }
        "ssh" => {
            let name = args.last("NAME")?;
            match commands::ssh(&Vm::load(&state, &name)?)? {}
        }
        "exec" => {
            let name = args.required("NAME")?;
            let (stdin, tty, command) = args.exec_command()?;
            match commands::exec(&Vm::load(&state, &name)?, stdin, tty, &command)? {}
        }
        "forward" => {
            let name = args.required("NAME")?;
            let port = args.forward_port()?;
            match ssh::forward(&Vm::load(&state, &name)?, port)? {}
        }
        "run" => {
            let name = args.required("NAME")?;
            let script = args.required("SCRIPT")?;
            let rest = args.rest();
            match commands::run(&config_dir, &Vm::load(&state, &name)?, &script, &rest)? {}
        }
        "url" => {
            let name = args.last("NAME")?;
            // For editors such as Zed.
            println!("ssh://{}", Vm::load(&state, &name)?.ssh_alias());
            Ok(())
        }
        _ => Err(err(format!("unknown command {action:?}; see omvm --help"))),
    }
}
