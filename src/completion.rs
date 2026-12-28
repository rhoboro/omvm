//! Candidates for the word after the supplied arguments.
use crate::{Result, args::Args, err, home, image, network::Networks, usage, vm};
use std::path::Path;

pub fn script(args: &mut Args) -> Result<()> {
    let shell = args.last("bash or zsh")?;
    let script = match shell.as_str() {
        "bash" => include_str!("../scripts/completion.bash"),
        "zsh" => include_str!("../scripts/completion.zsh"),
        _ => return Err(err("expected bash or zsh")),
    };
    print!("{script}");
    Ok(())
}

pub fn complete(args: &[String]) {
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    for word in candidates(&args) {
        println!("{word}");
    }
}

fn names(list: impl FnOnce(&Path) -> Result<Vec<String>>) -> Vec<String> {
    home()
        .and_then(|home| list(&vm::state_path(&home)))
        .unwrap_or_default()
}

fn networks() -> Vec<String> {
    names(|state| Ok(Networks::load(state)?.subnets.into_keys().collect()))
}

fn candidates(args: &[&str]) -> Vec<String> {
    let mut result = match args {
        [] => usage::commands().map(str::to_owned).collect(),
        [
            "start" | "stop" | "delete" | "update" | "stats" | "ssh" | "exec" | "forward" | "run"
            | "url" | "export",
        ]
        | ["image", "create"]
        | ["action", "list" | "cancel"] => names(vm::names),
        ["action" | "image" | "network"] => usage::subcommands(args[0]),
        ["completion"] => vec!["bash".into(), "zsh".into()],
        ["image", "delete"] => names(image::names),
        ["network", "inspect" | "delete"] => networks(),
        ["network", "create", _] | ["start" | "stop" | "delete", _] => settings(args[0], &[]),
        ["exec", _, flags @ ..] if !flags.contains(&"--") => settings("exec", &[]),
        ["create" | "update" | "stats", _, rest @ ..] => settings(args[0], rest),
        _ => vec![],
    };
    if matches!(args, ["stop" | "delete"] | ["image", "delete"]) {
        result.push(usage::ALL.into());
    }
    result
}

/// Values for an option that `args` leaves without one, or else the options.
fn settings(command: &str, args: &[&str]) -> Vec<String> {
    let options: Vec<_> = usage::options(command).collect();
    let mut args = args.iter();
    while let Some(&arg) = args.next() {
        let arg = usage::canonical(arg);
        if options.contains(&arg) && usage::value_label(arg).is_some() && args.next().is_none() {
            return match arg {
                "--image" => names(image::names),
                "--network" => networks(),
                _ => vec![],
            };
        }
    }
    options.into_iter().map(str::to_owned).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_options_from_usage() {
        assert_eq!(candidates(&["stop", "dev"]), ["-f"]);
        let create = candidates(&["create", "dev"]);
        assert!(create.iter().any(|arg| arg == "-p"));
        assert!(create.iter().any(|arg| arg == "--no-image"));
        for command in ["create", "update"] {
            for port in ["-p", "--port"] {
                assert!(candidates(&[command, "dev", port]).is_empty());
                assert_eq!(
                    candidates(&[command, "dev", port, "80:80"]),
                    candidates(&[command, "dev"])
                );
            }
        }
        assert_eq!(candidates(&["create", "dev", "--no-image"]), create);
        assert_eq!(
            candidates(&["update", "dev", "--image"]),
            candidates(&["update", "dev"])
        );
    }

    #[test]
    fn completes_exec_options_before_the_separator() {
        assert_eq!(candidates(&["exec", "dev"]), ["-i", "-t", "-it", "--"]);
        assert!(candidates(&["exec", "dev", "--"]).is_empty());
    }
}
