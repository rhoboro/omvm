//! Parses command-line arguments into typed options; has no other effects.
use crate::config::{Config, cpus, gib, memory, port, port_number};
use crate::disk::Disk;
use crate::{Result, err};
use std::collections::VecDeque;
use std::ffi::OsString;

const DEFAULT_STORAGE_GIB: u32 = 10;

/// The image a new VM starts from.
#[derive(Debug, PartialEq)]
pub enum ImageChoice {
    /// The default image if there is one.
    Default,
    Named(String),
    None,
}

pub struct CreateOptions {
    pub config: Config,
    pub storage_gib: u32,
    pub overlay_gib: Option<u32>,
    pub image: ImageChoice,
}

impl CreateOptions {
    /// `env` looks up an environment variable.
    pub fn parse(args: &mut Args, env: impl Fn(&str) -> Option<OsString>) -> Result<Self> {
        let mut config = Config::default();
        let (mut cpu, mut mem) = (None, None);
        let (mut storage_gib, mut overlay_gib) = (DEFAULT_STORAGE_GIB, None);
        let (mut image, mut no_image) = (None, false);
        let (mut ssh_agent, mut no_ssh_agent) = (false, false);
        let (mut actions, mut no_actions) = (false, false);
        while let Some(flag) = args.next() {
            let (opt, inline) = split_option(&flag);
            let mut value = |label| args.option_value(inline, label);
            match opt {
                "-p" | "--port" => config.add_port(port(&value("HOST:GUEST")?)?)?,
                "--cpu" => cpu = Some(cpus(&value("COUNT")?)?),
                "--mem" => mem = Some(memory(&value("SIZE")?)?),
                "--disk" => storage_gib = gib(&value("GiB")?)?,
                "--overlay" => overlay_gib = Some(gib(&value("GiB")?)?),
                "--image" => image = Some(value("IMAGE")?),
                "--no-image" if inline.is_none() => no_image = true,
                "--ssh-agent" if inline.is_none() => ssh_agent = true,
                "--no-ssh-agent" if inline.is_none() => no_ssh_agent = true,
                "--nested" if inline.is_none() => config.nested = true,
                "--actions" if inline.is_none() => actions = true,
                "--no-actions" if inline.is_none() => no_actions = true,
                _ => return Err(err(format!("unknown create option {flag:?}"))),
            }
        }
        let image = match (image, no_image) {
            (Some(_), true) => {
                return Err(err("--image and --no-image cannot be used together"));
            }
            (Some(name), false) => ImageChoice::Named(name),
            (None, true) => ImageChoice::None,
            (None, false) => ImageChoice::Default,
        };
        config.cpu = cpu.map_or_else(|| env_or("OMVM_DEFAULT_CPU", &env, cpus, config.cpu), Ok)?;
        config.mem =
            mem.map_or_else(|| env_or("OMVM_DEFAULT_MEM", &env, memory, config.mem), Ok)?;
        config.ssh_agent = switch("ssh-agent", ssh_agent, no_ssh_agent, &env)?;
        config.actions = switch("actions", actions, no_actions, &env)?;
        Ok(Self {
            config,
            storage_gib,
            overlay_gib,
            image,
        })
    }
}

/// `parse(OMVM_...)`, otherwise `default` when unset.
fn env_or<T>(
    key: &str,
    env: impl Fn(&str) -> Option<OsString>,
    parse: impl FnOnce(&str) -> Result<T>,
    default: T,
) -> Result<T> {
    env(key).map_or(Ok(default), |v| {
        parse(&v.to_string_lossy()).map_err(|e| err(format!("{key}: {e}")))
    })
}

/// The `--NAME` / `--no-NAME` pair, otherwise `OMVM_NAME` (1 or 0, off when unset).
fn switch(name: &str, on: bool, off: bool, env: impl Fn(&str) -> Option<OsString>) -> Result<bool> {
    let key = format!("OMVM_{}", name.to_uppercase().replace('-', "_"));
    match (on, off) {
        (true, true) => Err(err(format!(
            "--{name} and --no-{name} cannot be used together"
        ))),
        (true, false) => Ok(true),
        (false, true) => Ok(false),
        (false, false) => match env(&key).as_deref().map(|v| v.to_str()) {
            None | Some(Some("" | "0")) => Ok(false),
            Some(Some("1")) => Ok(true),
            _ => Err(err(format!("{key} must be 1 or 0"))),
        },
    }
}

/// Changes to a VM; None or empty keeps the current value.
#[derive(Default)]
pub struct UpdateOptions {
    cpu: Option<u8>,
    mem: Option<u32>,
    storage_gib: Option<u32>,
    overlay_gib: Option<u32>,
    added_ports: Vec<(u16, u16)>,
    removed_ports: Vec<u16>,
    ssh_agent: Option<bool>,
}

impl UpdateOptions {
    pub fn parse(args: &mut Args) -> Result<Self> {
        if args.peek().is_none() {
            return Err(err(
                "update requires --cpu, --mem, --disk, --overlay, -p, --remove-port, --ssh-agent, or --no-ssh-agent",
            ));
        }
        let mut options = Self::default();
        let (mut ssh_agent, mut no_ssh_agent) = (false, false);
        while let Some(flag) = args.next() {
            let (opt, inline) = split_option(&flag);
            let mut value = |label| args.option_value(inline, label);
            match opt {
                "--cpu" => options.cpu = Some(cpus(&value("COUNT")?)?),
                "--mem" => options.mem = Some(memory(&value("SIZE")?)?),
                "--overlay" => options.overlay_gib = Some(gib(&value("GiB")?)?),
                "--disk" => options.storage_gib = Some(gib(&value("GiB")?)?),
                "-p" | "--port" => options.added_ports.push(port(&value("HOST:GUEST")?)?),
                "--remove-port" => options.removed_ports.push(port_number(&value("HOST")?)?),
                "--ssh-agent" if inline.is_none() => ssh_agent = true,
                "--no-ssh-agent" if inline.is_none() => no_ssh_agent = true,
                _ => return Err(err(format!("unknown update option {flag:?}"))),
            }
        }
        if ssh_agent || no_ssh_agent {
            options.ssh_agent = Some(switch("ssh-agent", ssh_agent, no_ssh_agent, |_| None)?);
        }
        Ok(options)
    }

    /// The disks to resize and their new sizes in GiB.
    pub fn resizes(&self) -> impl Iterator<Item = (Disk, u32)> {
        [
            (Disk::Overlay, self.overlay_gib),
            (Disk::Storage, self.storage_gib),
        ]
        .into_iter()
        .filter_map(|(disk, size)| Some((disk, size?)))
    }

    /// Applies the changes other than disk sizes.
    pub fn apply(&self, config: &mut Config) -> Result<()> {
        config.cpu = self.cpu.unwrap_or(config.cpu);
        config.mem = self.mem.unwrap_or(config.mem);
        config.ssh_agent = self.ssh_agent.unwrap_or(config.ssh_agent);
        // Removals first, so a mapping can be replaced in one command.
        for &host in &self.removed_ports {
            config.remove_port(host)?;
        }
        for &port in &self.added_ports {
            config.add_port(port)?;
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq)]
pub enum ImageCommand {
    Create {
        vm: String,
        image: String,
    },
    List,
    /// None deletes every image.
    Delete(Option<String>),
}

impl ImageCommand {
    pub fn parse(args: &mut Args) -> Result<Self> {
        let command = match args.required("image command")?.as_str() {
            "create" => Self::Create {
                vm: args.required("NAME")?,
                image: args.required("IMAGE")?,
            },
            "list" => Self::List,
            "delete" => Self::Delete(args.target("IMAGE")?),
            other => {
                return Err(err(format!(
                    "unknown image command {other:?}; see omvm --help"
                )));
            }
        };
        args.end()?;
        Ok(command)
    }
}

pub struct Args(VecDeque<String>);
impl Args {
    pub fn from_env() -> Result<Self> {
        std::env::args_os()
            .skip(1)
            .map(|s| s.into_string().map_err(|_| err("arguments must be UTF-8")))
            .collect::<Result<_>>()
            .map(Self)
    }

    pub fn rest(&mut self) -> Vec<String> {
        self.0.drain(..).collect()
    }

    pub fn next(&mut self) -> Option<String> {
        self.0.pop_front()
    }

    pub fn peek(&self) -> Option<&str> {
        self.0.front().map(String::as_str)
    }

    pub fn required(&mut self, label: &str) -> Result<String> {
        self.next().ok_or_else(|| err(format!("expected {label}")))
    }

    pub fn end(&mut self) -> Result<()> {
        if let Some(a) = self.next() {
            return Err(err(format!("unexpected argument {a:?}")));
        }
        Ok(())
    }

    fn consume(&mut self, forms: &[&str]) -> bool {
        self.peek().is_some_and(|arg| forms.contains(&arg)) && self.next().is_some()
    }

    /// A required `label`, or None for `--all`.
    pub fn target(&mut self, label: &str) -> Result<Option<String>> {
        if self.consume(&["--all"]) {
            return Ok(None);
        }
        self.required(label).map(Some)
    }

    pub fn flag(&mut self, forms: &[&str]) -> Result<bool> {
        let present = self.consume(forms);
        self.end()?;
        Ok(present)
    }

    fn option_value(&mut self, inline: Option<&str>, label: &str) -> Result<String> {
        inline
            .map(str::to_owned)
            .map_or_else(|| self.required(label), Ok)
    }
}

fn split_option(flag: &str) -> (&str, Option<&str>) {
    match flag.split_once('=') {
        Some((key, value)) if key.starts_with("--") => (key, Some(value)),
        _ => (flag, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Args {
        Args(line.split_whitespace().map(str::to_owned).collect())
    }

    /// `env` holds the environment variables that are set.
    fn create(line: &str, env: &[(&str, &str)]) -> Result<CreateOptions> {
        CreateOptions::parse(&mut args(line), |k| {
            env.iter().find(|(key, _)| *key == k).map(|(_, v)| v.into())
        })
    }

    fn update(line: &str) -> Result<UpdateOptions> {
        UpdateOptions::parse(&mut args(line))
    }

    #[test]
    fn create_options() {
        let options = create("", &[]).unwrap();
        assert_eq!(options.config.text(), Config::default().text());
        assert_eq!((options.storage_gib, options.overlay_gib), (10, None));
        assert_eq!(options.image, ImageChoice::Default);

        let line = "--cpu=2 --mem 1G --disk 3 --overlay=4 -p 80:81 --port 82:83 --image dev --nested --actions";
        let options = create(line, &[]).unwrap();
        assert_eq!((options.config.cpu, options.config.mem), (2, 1024));
        assert_eq!(options.config.ports, [(80, 81), (82, 83)]);
        assert!(options.config.nested);
        assert!(options.config.actions);
        assert_eq!((options.storage_gib, options.overlay_gib), (3, Some(4)));
        assert_eq!(options.image, ImageChoice::Named("dev".into()));
        assert_eq!(create("--no-image", &[]).unwrap().image, ImageChoice::None);

        for bad in [
            "--cpu",
            "--mem 255M",
            "--disk 0",
            "-p 80",
            "-p 80:1 -p 80:2",
            "--nested=on",
            "--actions=on",
            "--image dev --no-image",
            "--bogus",
        ] {
            assert!(create(bad, &[]).is_err(), "{bad}");
        }
    }

    #[test]
    fn resource_defaults_come_from_the_environment_unless_given() {
        let env = &[("OMVM_DEFAULT_CPU", "3"), ("OMVM_DEFAULT_MEM", "2G")];
        let resources = |line| {
            let config = create(line, env).unwrap().config;
            (config.cpu, config.mem)
        };
        assert_eq!(resources(""), (3, 2048));
        assert_eq!(resources("--cpu=2 --mem=512M"), (2, 512));
        let e = create("", &[("OMVM_DEFAULT_MEM", "255M")]).err().unwrap();
        assert!(e.to_string().starts_with("OMVM_DEFAULT_MEM"), "{e}");
    }

    #[test]
    fn switches_are_opt_in_and_the_flag_overrides_the_environment() {
        let config = |line, env| create(line, env).unwrap().config;
        for off in [
            &[][..],
            &[("OMVM_SSH_AGENT", "")],
            &[("OMVM_SSH_AGENT", "0")],
        ] {
            assert!(!config("", off).ssh_agent);
            assert!(config("--ssh-agent", off).ssh_agent);
        }
        let on = &[("OMVM_SSH_AGENT", "1")];
        assert!(config("", on).ssh_agent);
        assert!(!config("--no-ssh-agent", on).ssh_agent);
        assert!(create("", &[("OMVM_SSH_AGENT", "yes")]).is_err());
        assert!(create("--ssh-agent --no-ssh-agent", &[]).is_err());

        let on = &[("OMVM_ACTIONS", "1")];
        assert!(config("", on).actions && !config("", on).ssh_agent);
        assert!(!config("--no-actions", on).actions);
        assert!(create("--actions --no-actions", &[]).is_err());
    }

    #[test]
    fn update_changes_only_what_is_given() {
        let mut config = Config::default();
        config.add_port((80, 1)).unwrap();
        let options = update("-p 80:2 --remove-port 80 --cpu 2 --disk 5").unwrap();
        options.apply(&mut config).unwrap();
        assert_eq!((config.cpu, config.mem), (2, Config::default().mem));
        assert_eq!(config.ports, [(80, 2)]);
        assert_eq!((options.storage_gib, options.overlay_gib), (Some(5), None));
        assert!(
            update("--remove-port 81")
                .unwrap()
                .apply(&mut config)
                .is_err()
        );
        assert!(update("-p 80:3").unwrap().apply(&mut config).is_err());
        update("--ssh-agent").unwrap().apply(&mut config).unwrap();
        assert!(config.ssh_agent);
        update("--cpu 1").unwrap().apply(&mut config).unwrap();
        assert!(config.ssh_agent);
        update("--no-ssh-agent")
            .unwrap()
            .apply(&mut config)
            .unwrap();
        assert!(!config.ssh_agent);
        for bad in [
            "",
            "--cpu 0",
            "--nested",
            "--remove-port x",
            "--ssh-agent=on",
            "--ssh-agent --no-ssh-agent",
        ] {
            assert!(update(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn image_commands() {
        let parse = |line| ImageCommand::parse(&mut args(line));
        let (vm, image) = ("vm".into(), "dev".into());
        assert_eq!(
            parse("create vm dev").unwrap(),
            ImageCommand::Create { vm, image }
        );
        assert_eq!(parse("list").unwrap(), ImageCommand::List);
        assert_eq!(
            parse("delete dev").unwrap(),
            ImageCommand::Delete(Some("dev".into()))
        );
        assert_eq!(parse("delete --all").unwrap(), ImageCommand::Delete(None));
        for bad in ["", "create vm", "list x", "delete", "bogus"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }
}
