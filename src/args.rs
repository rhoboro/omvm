//! Parses command-line arguments into typed options; has no other effects.
use crate::config::{
    Config, HostPort, PortMapping, action_timeout, cpus, gib, host_ports, memory, port_mappings,
};
use crate::disk::Disk;
use crate::network::Subnet;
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
    pub networks: Vec<String>,
}

impl CreateOptions {
    /// `env` looks up an environment variable, consulted only for what the flags leave out.
    pub fn parse(args: &mut Args, env: impl Fn(&str) -> Option<OsString>) -> Result<Self> {
        let mut flags = Flags::parse(args, true)?;
        let image = match (flags.image.take(), flags.no_image) {
            (Some(_), true) => return Err(err("--image and --no-image cannot be used together")),
            (Some(name), false) => ImageChoice::Named(name),
            (None, true) => ImageChoice::None,
            (None, false) => ImageChoice::Default,
        };
        let mut config = Config {
            nested: flags.nested,
            ..Config::default()
        };
        if flags.cpu.is_none() {
            config.cpu = env_or("OMVM_DEFAULT_CPU", &env, cpus, config.cpu)?;
        }
        if flags.mem.is_none() {
            config.mem = env_or("OMVM_DEFAULT_MEM", &env, memory, config.mem)?;
        }
        if flags.ssh_agent.is_none() {
            config.ssh_agent = env_switch("OMVM_SSH_AGENT", &env)?;
        }
        if flags.actions.is_none() {
            config.actions = env_switch("OMVM_ACTIONS", &env)?;
        }
        flags.apply(&mut config)?;
        Ok(Self {
            config,
            storage_gib: flags.storage_gib.unwrap_or(DEFAULT_STORAGE_GIB),
            overlay_gib: flags.overlay_gib,
            image,
            networks: flags.networks,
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

/// `OMVM_...` as a switch: 1 or 0, off when unset or empty.
fn env_switch(key: &str, env: impl Fn(&str) -> Option<OsString>) -> Result<bool> {
    match env(key).as_deref().map(|v| v.to_str()) {
        None | Some(Some("" | "0")) => Ok(false),
        Some(Some("1")) => Ok(true),
        _ => Err(err(format!("{key} must be 1 or 0"))),
    }
}

/// The flags of `update`, and of `create`, which adds `--nested` and the image.
/// None or empty keeps the current value.
#[derive(Default)]
pub struct Flags {
    cpu: Option<u8>,
    mem: Option<u32>,
    storage_gib: Option<u32>,
    overlay_gib: Option<u32>,
    added_ports: Vec<PortMapping>,
    removed_ports: Vec<HostPort>,
    ssh_agent: Option<bool>,
    actions: Option<bool>,
    action_timeout: Option<u32>,
    nested: bool,
    image: Option<String>,
    no_image: bool,
    networks: Vec<String>,
    no_network: bool,
}

impl Flags {
    pub fn parse_update(args: &mut Args) -> Result<Self> {
        if args.peek().is_none() {
            return Err(err(
                "update requires --cpu, --mem, --disk, --overlay, -p, --remove-port, --ssh-agent, --no-ssh-agent, --actions, --no-actions, --action-timeout, --network, or --no-network",
            ));
        }
        Self::parse(args, false)
    }

    fn parse(args: &mut Args, create: bool) -> Result<Self> {
        let mut flags = Self::default();
        while let Some(flag) = args.next() {
            let (opt, inline) = split_option(&flag);
            let switch = inline.is_none();
            let mut value = |label| args.option_value(inline, label);
            match opt {
                "--cpu" => flags.cpu = Some(cpus(&value("COUNT")?)?),
                "--mem" => flags.mem = Some(memory(&value("SIZE")?)?),
                "--disk" => flags.storage_gib = Some(gib(&value("GiB")?)?),
                "--overlay" => flags.overlay_gib = Some(gib(&value("GiB")?)?),
                "-p" | "--port" => flags
                    .added_ports
                    .extend(port_mappings(&value("HOST[-END]:GUEST[-END][/tcp|/udp]")?)?),
                "--action-timeout" => {
                    flags.action_timeout = Some(action_timeout(&value("SECONDS")?)?);
                }
                "--ssh-agent" if switch => set(&mut flags.ssh_agent, true, "ssh-agent")?,
                "--no-ssh-agent" if switch => set(&mut flags.ssh_agent, false, "ssh-agent")?,
                "--actions" if switch => set(&mut flags.actions, true, "actions")?,
                "--no-actions" if switch => set(&mut flags.actions, false, "actions")?,
                "--network" => {
                    let net = value("NETWORK")?;
                    if flags.networks.contains(&net) {
                        return Err(err(format!("network {net} is given twice")));
                    }
                    flags.networks.push(net);
                }
                "--no-network" if !create && switch => flags.no_network = true,
                "--remove-port" if !create => {
                    flags
                        .removed_ports
                        .extend(host_ports(&value("HOST[-END][/tcp|/udp]")?)?);
                }
                "--nested" if create && switch => flags.nested = true,
                "--image" if create => flags.image = Some(value("IMAGE")?),
                "--no-image" if create && switch => flags.no_image = true,
                _ => {
                    let command = if create { "create" } else { "update" };
                    return Err(err(format!("unknown {command} option {flag:?}")));
                }
            }
        }
        if flags.no_network && !flags.networks.is_empty() {
            return Err(err("--network and --no-network cannot be used together"));
        }
        Ok(flags)
    }

    /// The networks the VM is to be on, or None to keep them.
    pub fn networks(&self) -> Option<&[String]> {
        (self.no_network || !self.networks.is_empty()).then_some(&self.networks)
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
        config.actions = self.actions.unwrap_or(config.actions);
        config.action_timeout = self.action_timeout.unwrap_or(config.action_timeout);
        config.change_ports(&self.removed_ports, &self.added_ports)
    }
}

/// Sets the `--NAME` / `--no-NAME` pair, which cannot be used together.
fn set(switch: &mut Option<bool>, on: bool, name: &str) -> Result<()> {
    if *switch == Some(!on) {
        return Err(err(format!(
            "--{name} and --no-{name} cannot be used together"
        )));
    }
    *switch = Some(on);
    Ok(())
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

#[derive(Debug, PartialEq)]
pub enum NetworkCommand {
    Create {
        name: String,
        subnet: Option<Subnet>,
    },
    List,
    Inspect(String),
    Delete(String),
}

impl NetworkCommand {
    pub fn parse(args: &mut Args) -> Result<Self> {
        let command = match args.required("network command")?.as_str() {
            "create" => {
                let name = args.required("NAME")?;
                let subnet = match args.next() {
                    None => None,
                    Some(flag) => match split_option(&flag) {
                        ("--subnet", inline) => Some(args.option_value(inline, "CIDR")?.parse()?),
                        _ => return Err(err(format!("unknown network create option {flag:?}"))),
                    },
                };
                Self::Create { name, subnet }
            }
            "list" => Self::List,
            "inspect" => Self::Inspect(args.required("NAME")?),
            "delete" => Self::Delete(args.required("NAME")?),
            other => {
                return Err(err(format!(
                    "unknown network command {other:?}; see omvm --help"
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

    fn update(line: &str) -> Result<Flags> {
        Flags::parse_update(&mut args(line))
    }

    /// Applies the `update` flags in `line` to `config`.
    fn apply(line: &str, config: &mut Config) -> Result<()> {
        update(line)?.apply(config)
    }

    #[test]
    fn create_options() {
        let options = create("", &[]).unwrap();
        assert_eq!(options.config.text(), Config::default().text());
        assert_eq!((options.storage_gib, options.overlay_gib), (10, None));
        assert_eq!(options.image, ImageChoice::Default);

        let line = "--cpu=2 --mem 1G --disk 3 --overlay=4 -p 80:81 --port 80:83/udp --image dev --nested --actions";
        let options = create(line, &[]).unwrap();
        assert_eq!((options.config.cpu, options.config.mem), (2, 1024));
        assert_eq!(options.config.ports_text(), "80:81,80:83/udp");
        assert!(options.config.nested);
        assert!(options.config.actions);
        assert_eq!((options.storage_gib, options.overlay_gib), (3, Some(4)));
        assert_eq!(options.image, ImageChoice::Named("dev".into()));
        assert_eq!(create("--no-image", &[]).unwrap().image, ImageChoice::None);
        let options = create("--network a --network=b", &[]).unwrap();
        assert_eq!(options.networks, ["a", "b"]);

        for bad in [
            "--cpu",
            "--mem 255M",
            "--disk 0",
            "-p 80",
            "-p 80:1 -p 80:2",
            "--nested=on",
            "--actions=on",
            "--image dev --no-image",
            "--network",
            "--network a --network a",
            "--no-network",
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
    fn action_timeout_is_opt_in_and_can_be_cleared() {
        let mut config = create("--actions", &[]).unwrap().config;
        assert_eq!(config.action_timeout, 0);
        let configured = create("--actions --action-timeout=90", &[]).unwrap().config;
        assert_eq!(
            Config::parse(&configured.text()).unwrap().action_timeout,
            90
        );
        apply("--action-timeout 90", &mut config).unwrap();
        assert_eq!(config.action_timeout, 90);
        apply("--action-timeout 0", &mut config).unwrap();
        assert!(!config.text().contains("action-timeout"));
        for flags in [
            "--action-timeout",
            "--action-timeout=abc",
            "--action-timeout=-1",
            "--action-timeout=4294967296",
        ] {
            assert!(create(flags, &[]).is_err());
            assert!(update(flags).is_err());
        }
    }

    #[test]
    fn update_changes_only_what_is_given() {
        let mut config = create("-p 80:1", &[]).unwrap().config;
        let options = update("-p 80:2 --remove-port 80 --cpu 2 --disk 5").unwrap();
        options.apply(&mut config).unwrap();
        assert_eq!((config.cpu, config.mem), (2, Config::default().mem));
        assert_eq!(config.ports_text(), "80:2");
        assert_eq!((options.storage_gib, options.overlay_gib), (Some(5), None));
        assert!(apply("--remove-port 81", &mut config).is_err());
        assert!(apply("-p 80:3", &mut config).is_err());
        apply("--ssh-agent", &mut config).unwrap();
        assert!(config.ssh_agent);
        apply("--cpu 1", &mut config).unwrap();
        assert!(config.ssh_agent);
        apply("--no-ssh-agent", &mut config).unwrap();
        assert!(!config.ssh_agent);
        apply("--actions", &mut config).unwrap();
        assert!(config.actions && !config.ssh_agent);
        apply("--ssh-agent", &mut config).unwrap();
        assert!(config.actions);
        apply("--no-actions", &mut config).unwrap();
        assert!(!config.actions && config.ssh_agent);
        for bad in [
            "",
            "--cpu 0",
            "--nested",
            "--remove-port x",
            "--ssh-agent=on",
            "--ssh-agent --no-ssh-agent",
            "--actions=on",
            "--no-actions=off",
            "--actions --no-actions",
        ] {
            assert!(update(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn update_removes_only_the_selected_protocol() {
        let mut config = create("-p 80:81/tcp -p 80:82/udp", &[]).unwrap().config;
        apply("--remove-port=80/udp -p 80:83/udp", &mut config).unwrap();
        assert_eq!(config.ports_text(), "80:81,80:83/udp");
        apply("--remove-port 80", &mut config).unwrap();
        assert_eq!(config.ports_text(), "80:83/udp");
        assert!(apply("--remove-port 80/tcp", &mut config).is_err());
        assert!(update("--remove-port 80/sctp").is_err());
    }

    #[test]
    fn create_port_ranges() {
        let config = create("-p 5000:80 -p 5000-5002:6000-6002/udp", &[])
            .unwrap()
            .config;
        let before = config.text();
        assert_eq!(
            config.ports_text(),
            "5000:80,5000:6000/udp,5001:6001/udp,5002:6002/udp"
        );
        assert_eq!(Config::parse(&before).unwrap().text(), before);
    }

    #[test]
    fn update_port_ranges_are_atomic_on_error() {
        let mut config = create("-p 5000:80 -p 5000-5002:6000-6002/udp", &[])
            .unwrap()
            .config;
        let before = config.text();
        assert!(apply("--remove-port 5000-5003/udp", &mut config).is_err());
        assert!(
            apply(
                "--remove-port 5000/udp -p 4999-5001:6099-6101/udp",
                &mut config
            )
            .is_err()
        );
        assert_eq!(config.text(), before);
    }

    #[test]
    fn update_port_ranges_can_be_replaced() {
        let mut config = create("-p 5000:80 -p 5000-5002:6000-6002/udp", &[])
            .unwrap()
            .config;
        apply(
            "--remove-port 5000-5002/udp -p 5010-5012:6010-6012/udp",
            &mut config,
        )
        .unwrap();
        assert_eq!(
            config.ports_text(),
            "5000:80,5010:6010/udp,5011:6011/udp,5012:6012/udp"
        );
    }

    #[test]
    fn create_accepts_inline_port_ranges() {
        assert_eq!(
            create("--port=5000-5001:8000-8001", &[])
                .unwrap()
                .config
                .ports_text(),
            "5000:8000,5001:8001"
        );
    }

    #[test]
    fn network_changes_replace_the_list_or_keep_it() {
        assert_eq!(update("--cpu 2").unwrap().networks(), None);
        let names = ["a".to_owned(), "b".to_owned()];
        assert_eq!(
            update("--network a --network b").unwrap().networks(),
            Some(&names[..])
        );
        assert_eq!(update("--no-network").unwrap().networks(), Some(&[][..]));
        for bad in [
            "--network a --no-network",
            "--network a --network a",
            "--no-network=x",
        ] {
            assert!(update(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn network_commands() {
        let parse = |line| NetworkCommand::parse(&mut args(line));
        let create = |name: &str, subnet: Option<&str>| NetworkCommand::Create {
            name: name.into(),
            subnet: subnet.map(|s| s.parse().unwrap()),
        };
        assert_eq!(parse("create n").unwrap(), create("n", None));
        let subnet = Some("192.168.5.0/24");
        assert_eq!(
            parse("create n --subnet 192.168.5.0/24").unwrap(),
            create("n", subnet)
        );
        assert_eq!(
            parse("create n --subnet=192.168.5.0/24").unwrap(),
            create("n", subnet)
        );
        assert_eq!(parse("list").unwrap(), NetworkCommand::List);
        assert_eq!(
            parse("inspect n").unwrap(),
            NetworkCommand::Inspect("n".into())
        );
        assert_eq!(
            parse("delete n").unwrap(),
            NetworkCommand::Delete("n".into())
        );
        for bad in [
            "",
            "create",
            "create n --subnet",
            "create n --subnet x",
            "create n --bogus",
            "list x",
            "delete",
            "bogus",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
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
