//! Parses command-line arguments into typed options; has no other effects.
use crate::config::{
    Config, HostPort, PortMapping, action_timeout, cpus, gib, host_ports, memory, port_mappings,
};
use crate::disk::Disk;
use crate::network::Subnet;
use crate::{Result, err, usage};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::num::NonZeroU16;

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
        let mut nested = false;
        let mut image = None;
        let mut no_image = false;
        let flags = SharedFlags::parse(args, |flag, args| {
            match split_option(flag) {
                ("--nested", None) => nested = true,
                (opt @ "--image", inline) => image = Some(args.option_value(inline, opt)?),
                ("--no-image", None) => no_image = true,
                _ => return Err(err(format!("unknown create option {flag:?}"))),
            }
            Ok(())
        })?;
        let image = match (image, no_image) {
            (Some(_), true) => return Err(err("--image and --no-image cannot be used together")),
            (Some(name), false) => ImageChoice::Named(name),
            (None, true) => ImageChoice::None,
            (None, false) => ImageChoice::Default,
        };
        let mut config = Config {
            nested,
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
        flags.apply(&mut config, &[])?;
        Ok(Self {
            config,
            storage_gib: flags.storage_gib.unwrap_or(Disk::Storage.default_gib()),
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

#[derive(Default)]
struct SharedFlags {
    cpu: Option<u8>,
    mem: Option<u32>,
    storage_gib: Option<u32>,
    overlay_gib: Option<u32>,
    added_ports: Vec<PortMapping>,
    nat: Option<bool>,
    ssh_agent: Option<bool>,
    actions: Option<bool>,
    action_timeout: Option<u32>,
    networks: Vec<String>,
}

impl SharedFlags {
    fn parse(
        args: &mut Args,
        mut specific: impl FnMut(&str, &mut Args) -> Result<()>,
    ) -> Result<Self> {
        let mut flags = Self::default();
        while let Some(flag) = args.next() {
            let (opt, inline) = split_option(&flag);
            let opt = usage::canonical(opt);
            let switch = inline.is_none();
            let mut value = || args.option_value(inline, opt);
            match opt {
                "--cpu" => flags.cpu = Some(cpus(&value()?)?),
                "--mem" => flags.mem = Some(memory(&value()?)?),
                "--disk" => flags.storage_gib = Some(gib(&value()?)?),
                "--overlay" => flags.overlay_gib = Some(gib(&value()?)?),
                "-p" => flags.added_ports.extend(port_mappings(&value()?)?),
                "--action-timeout" => {
                    flags.action_timeout = Some(action_timeout(&value()?)?);
                }
                "--ssh-agent" if switch => set(&mut flags.ssh_agent, true, "ssh-agent")?,
                "--no-ssh-agent" if switch => set(&mut flags.ssh_agent, false, "ssh-agent")?,
                "--nat" if switch => set(&mut flags.nat, true, "nat")?,
                "--no-nat" if switch => set(&mut flags.nat, false, "nat")?,
                "--actions" if switch => set(&mut flags.actions, true, "actions")?,
                "--no-actions" if switch => set(&mut flags.actions, false, "actions")?,
                "--network" => flags.networks.push(value()?),
                _ => specific(&flag, args)?,
            }
        }
        Ok(flags)
    }

    fn apply(&self, config: &mut Config, removed_ports: &[HostPort]) -> Result<()> {
        config.change_nat(
            self.nat.unwrap_or(config.nat),
            removed_ports,
            &self.added_ports,
        )?;
        config.cpu = self.cpu.unwrap_or(config.cpu);
        config.mem = self.mem.unwrap_or(config.mem);
        config.ssh_agent = self.ssh_agent.unwrap_or(config.ssh_agent);
        config.actions = self.actions.unwrap_or(config.actions);
        config.action_timeout = self.action_timeout.unwrap_or(config.action_timeout);
        Ok(())
    }
}

/// Changes requested by `update`.
pub struct UpdateOptions {
    shared: SharedFlags,
    removed_ports: Vec<HostPort>,
    no_network: bool,
}

impl UpdateOptions {
    pub fn parse(args: &mut Args) -> Result<Self> {
        if args.peek().is_none() {
            return Err(err(
                "update requires a setting to change; see omvm update --help",
            ));
        }
        let mut removed_ports = Vec::new();
        let mut no_network = false;
        let shared = SharedFlags::parse(args, |flag, args| {
            match split_option(flag) {
                ("--no-network", None) => no_network = true,
                (opt @ "--remove-port", inline) => {
                    let ports = args.option_value(inline, opt)?;
                    removed_ports.extend(host_ports(&ports)?);
                }
                _ => return Err(err(format!("unknown update option {flag:?}"))),
            }
            Ok(())
        })?;
        if no_network && !shared.networks.is_empty() {
            return Err(err("--network and --no-network cannot be used together"));
        }
        Ok(Self {
            shared,
            removed_ports,
            no_network,
        })
    }

    /// The networks the VM is to be on, or None to keep them.
    pub fn networks(&self) -> Option<&[String]> {
        (self.no_network || !self.shared.networks.is_empty()).then_some(&self.shared.networks)
    }

    /// The disks to resize and their new sizes in GiB.
    pub fn resizes(&self) -> impl Iterator<Item = (Disk, u32)> {
        [
            (Disk::Overlay, self.shared.overlay_gib),
            (Disk::Storage, self.shared.storage_gib),
        ]
        .into_iter()
        .filter_map(|(disk, size)| Some((disk, size?)))
    }

    pub fn apply(&self, config: &mut Config) -> Result<()> {
        self.shared.apply(config, &self.removed_ports)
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
                        (opt @ "--subnet", inline) => {
                            Some(args.option_value(inline, opt)?.parse()?)
                        }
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
    pub fn parse(args: impl Iterator<Item = OsString>) -> Result<Self> {
        args.map(|s| s.into_string().map_err(|_| err("arguments must be UTF-8")))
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

    pub fn last(&mut self, label: &str) -> Result<String> {
        let value = self.required(label)?;
        self.end()?;
        Ok(value)
    }

    pub fn end(&mut self) -> Result<()> {
        if let Some(a) = self.next() {
            return Err(err(format!("unexpected argument {a:?}")));
        }
        Ok(())
    }

    /// A required `label`, or None for `--all`.
    fn target(&mut self, label: &str) -> Result<Option<String>> {
        let name = self.required(label)?;
        Ok((name != usage::ALL).then_some(name))
    }

    pub fn flag(&mut self, forms: &[&str]) -> Result<bool> {
        let present = self.peek().is_some_and(|arg| forms.contains(&arg));
        if present {
            self.next();
        }
        self.end()?;
        Ok(present)
    }

    pub fn vm_target(&mut self) -> Result<(Option<String>, bool)> {
        Ok((self.target("NAME")?, self.flag(&["-f", "--force"])?))
    }

    pub fn action(&mut self) -> Result<(String, Option<String>)> {
        let op = self.required("list or cancel")?;
        let name = self.required("NAME")?;
        let token = match op.as_str() {
            "list" => None,
            "cancel" => Some(self.required("ID")?),
            _ => return Err(err(usage::help("action"))),
        };
        self.end()?;
        Ok((name, token))
    }

    pub fn forward_port(&mut self) -> Result<NonZeroU16> {
        let port = self
            .required("PORT")?
            .parse()
            .map_err(|_| err("PORT must be between 1 and 65535"))?;
        self.end()?;
        Ok(port)
    }

    /// Interval in seconds and report count (zero means unlimited).
    pub fn stats(&mut self) -> Result<(u32, u32)> {
        let (mut interval, mut count) = (1, 0);
        while let Some(flag) = self.next() {
            let (opt, inline) = split_option(&flag);
            let target = match opt {
                "--interval" => &mut interval,
                "--count" => &mut count,
                _ => return Err(err(format!("unexpected argument: {flag}"))),
            };
            *target = self
                .option_value(inline, opt)?
                .parse::<std::num::NonZeroU32>()
                .map_err(|_| err(format!("{opt} requires a positive integer")))?
                .get();
        }
        Ok((interval, count))
    }

    pub fn exec_command(&mut self) -> Result<(bool, bool, Vec<String>)> {
        let (mut stdin, mut tty) = (false, false);
        loop {
            match self.next().as_deref() {
                Some("-i") => stdin = true,
                Some("-t") => tty = true,
                Some("-it" | "-ti") => (stdin, tty) = (true, true),
                Some("--") => break,
                _ => return Err(err("expected -- before COMMAND")),
            }
        }
        if self.peek().is_none() {
            return Err(err("expected COMMAND"));
        }
        Ok((stdin, tty, self.rest()))
    }

    fn option_value(&mut self, inline: Option<&str>, option: &str) -> Result<String> {
        let label = usage::value_label(option).unwrap_or(option);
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
    fn completion_and_parser_agree_on_option_values() {
        for command in ["create", "update", "stats"] {
            for flag in usage::options(command) {
                let result = match command {
                    "create" => create(flag, &[]).map(|_| ()),
                    "update" => update(flag).map(|_| ()),
                    _ => args(flag).stats().map(|_| ()),
                };
                if usage::value_label(flag).is_some() {
                    let error = result.unwrap_err().to_string();
                    assert!(error.starts_with("expected "), "{command} {flag}: {error}");
                } else {
                    result.unwrap();
                }
            }
        }
    }

    /// Applies the `update` flags in `line` to `config`.
    fn apply(line: &str, config: &mut Config) -> Result<()> {
        update(line)?.apply(config)
    }

    #[test]
    fn stats_defaults_and_options() {
        assert_eq!(args("").stats().unwrap(), (1, 0));
        assert_eq!(args("--interval 2").stats().unwrap(), (2, 0));
        assert_eq!(args("--count 1").stats().unwrap(), (1, 1));
        assert_eq!(args("--count=3 --interval 2").stats().unwrap(), (2, 3));
        for invalid in [
            "--count 0",
            "--interval=0",
            "--interval -1",
            "--count",
            "--other",
        ] {
            assert!(args(invalid).stats().is_err(), "{invalid}");
        }
    }

    #[test]
    fn exec_requires_a_command_after_the_separator() {
        assert_eq!(
            args("-t -- vim --help").exec_command().unwrap(),
            (false, true, vec!["vim".into(), "--help".into()])
        );
        assert_eq!(
            args("-i -- cat").exec_command().unwrap(),
            (true, false, vec!["cat".into()])
        );
        assert_eq!(
            args("-- jq -i -t --").exec_command().unwrap(),
            (
                false,
                false,
                vec!["jq".into(), "-i".into(), "-t".into(), "--".into()]
            )
        );
        for flags in ["-it", "-ti", "-i -t", "-t -i"] {
            assert_eq!(
                args(&format!("{flags} -- vim")).exec_command().unwrap(),
                (true, true, vec!["vim".into()])
            );
        }
        for invalid in ["", "-t", "jq .", "--", "-i jq", "-it --"] {
            assert!(args(invalid).exec_command().is_err(), "{invalid:?}");
        }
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
            "--no-network",
            "--bogus",
        ] {
            assert!(create(bad, &[]).is_err(), "{bad}");
        }
    }

    #[test]
    fn nat_switches_and_port_mappings() {
        assert!(create("", &[]).unwrap().config.nat);
        assert!(create("--nat -p 80:81", &[]).unwrap().config.nat);
        assert!(!create("--no-nat --network a", &[]).unwrap().config.nat);
        for bad in ["--nat --no-nat", "--no-nat=on", "--no-nat -p 80:81"] {
            assert!(create(bad, &[]).is_err(), "{bad}");
        }

        let mut config = create("-p 80:81 -p 80:81/udp", &[]).unwrap().config;
        let update =
            |config: &mut Config, line: &str| UpdateOptions::parse(&mut args(line))?.apply(config);
        let before = config.text();
        assert!(update(&mut config, "--no-nat --remove-port 80").is_err());
        assert_eq!(config.text(), before);
        update(
            &mut config,
            "--no-nat --remove-port 80 --remove-port 80/udp",
        )
        .unwrap();
        assert!(!config.nat && config.ports.is_empty());
        update(&mut config, "--cpu 2").unwrap();
        assert!(!config.nat);
        update(&mut config, "--nat -p 80:81").unwrap();
        assert!(config.nat && !config.ports.is_empty());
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
        let mut resizes = options.resizes();
        assert!(matches!(resizes.next(), Some((Disk::Storage, 5))));
        assert!(resizes.next().is_none());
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
        for bad in ["--network a --no-network", "--no-network=x"] {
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
