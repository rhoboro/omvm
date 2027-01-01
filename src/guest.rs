//! The scripts in `guest/` and what the host and they agree on: the variables the host
//! sets right after their shebang, the replies of `/omvm-init` on its vsock ports, and
//! the lines that the host reads from the guest's console. The tests check the scripts
//! against these definitions.
use std::fmt::{self, Display, Write as _};

/// Starts and stops the guest, as its init. See `vmm`.
pub const INIT: &str = include_str!("../guest/omvm-init");
/// Fills the base disk in the throwaway VM of `omvm init`. See `base`.
pub const BUILD: &str = include_str!("../guest/omvm-build");
/// Writes the private networks' names to `/etc/hosts`. See `network::sync`.
pub const HOSTS: &str = include_str!("../guest/omvm-hosts");
/// Prints the guest's resource usage. See `commands::stats`.
pub const STATS: &str = include_str!("../guest/omvm-stats");
/// The guest's command for host actions. See `action`.
pub const ACTION: &str = include_str!("../guest/omvm-action");

/// The guest's directory, on a tmpfs, for what omvm sets up at each boot.
pub const STAGE_DIR: &str = "/run/omvm";

/// A single word for the guest's shell, including empty arguments.
pub struct Quoted<'a>(pub &'a str);

impl Display for Quoted<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_char('\'')?;
        let mut rest = self.0;
        while let Some((before, after)) = rest.split_once('\'') {
            f.write_str(before)?;
            f.write_str("'\\''")?;
            rest = after;
        }
        f.write_str(rest)?;
        f.write_char('\'')
    }
}

/// Append positional arguments to a shell command, or build one from scratch.
pub fn append_args(command: &mut String, args: &[String]) {
    for arg in args {
        if !command.is_empty() {
            command.push(' ');
        }
        write!(command, "{}", Quoted(arg)).unwrap();
    }
}

/// Text from the guest without control characters, with which the guest could drive the
/// host's terminal.
pub fn printable(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

/// The name of a variable that the host sets in a guest script.
#[derive(Clone, Copy)]
pub struct Variable(&'static str);

// Set in INIT, HOSTS and ACTION.
/// STAGE_DIR.
pub const STAGE: Variable = Variable("STAGE");

// Set in INIT and BUILD.
pub const BASE_LABEL: Variable = Variable("BASE_LABEL");
/// The guest's NAT address with its prefix length.
pub const ADDRESS: Variable = Variable("ADDRESS");
pub const GATEWAY: Variable = Variable("GATEWAY");
pub const DNS: Variable = Variable("DNS");
pub const MTU: Variable = Variable("MTU");
pub const GUEST_USER: Variable = Variable("GUEST_USER");

// Set in INIT.
pub const OVERLAY_LABEL: Variable = Variable("OVERLAY_LABEL");
pub const STORAGE_LABEL: Variable = Variable("STORAGE_LABEL");
pub const SSH_PORT: Variable = Variable("SSH_PORT");
pub const CONTROL_PORT: Variable = Variable("CONTROL_PORT");
pub const FREEZE_PORT: Variable = Variable("FREEZE_PORT");
pub const AUTHORIZED_KEY: Variable = Variable("AUTHORIZED_KEY");
pub const HOST_KEY: Variable = Variable("HOST_KEY");
/// Set only for a rescue boot.
pub const RESCUE: Variable = Variable("RESCUE");
/// Set only for `--ssh-agent` VMs.
pub const AGENT_PORT: Variable = Variable("AGENT_PORT");
/// The ACTION script with its variables. Set only for `--actions` VMs, like
/// ACTION_NAMES and ACTION_USAGE.
pub const ACTION_CLIENT: Variable = Variable("ACTION_CLIENT");
/// The action names, separated by spaces.
pub const ACTION_NAMES: Variable = Variable("ACTION_NAMES");
pub const ACTION_USAGE: Variable = Variable("ACTION_USAGE");
/// Set on every boot except a rescue, like NET_IFACES, NET_HOSTS and HOSTS_SCRIPT, so
/// that a VM off its networks loses their names. NET_IFACES is empty off them.
pub const NET_GENERATION: Variable = Variable("NET_GENERATION");
/// A line of `MAC ADDRESS/PREFIX` for each NIC.
pub const NET_IFACES: Variable = Variable("NET_IFACES");
/// The lines that the HOSTS script writes to `/etc/hosts`.
pub const NET_HOSTS: Variable = Variable("NET_HOSTS");
/// The HOSTS script.
pub const HOSTS_SCRIPT: Variable = Variable("HOSTS_SCRIPT");

// Set in BUILD.
/// The line that the script prints last once the base is complete.
pub const DONE: Variable = Variable("DONE");

// Set in ACTION.
pub const ACTION_PORT: Variable = Variable("ACTION_PORT");
pub const REQUEST_VERSION: Variable = Variable("REQUEST_VERSION");
pub const STATUS_VERSION: Variable = Variable("STATUS_VERSION");
pub const CANCEL_VERSION: Variable = Variable("CANCEL_VERSION");

/// Variables for a guest script, in the order they are set.
#[derive(Default)]
pub struct Variables {
    assignments: Vec<(Variable, String)>,
}

impl Variables {
    pub fn set(&mut self, variable: Variable, value: impl Display) {
        self.assignments.push((variable, value.to_string()));
    }

    /// Adds the variables of `other` after these.
    pub fn extend(&mut self, other: Variables) {
        self.assignments.extend(other.assignments);
    }

    /// `script` with these variables, as lines of `NAME=VALUE` quoted for the shell,
    /// right after its shebang.
    pub fn after_shebang(&self, script: &str) -> String {
        let (shebang, body) = script.split_once('\n').expect("guest script has a shebang");
        let mut text = format!("{shebang}\n");
        for (Variable(name), value) in &self.assignments {
            writeln!(text, "{name}={}", Quoted(value)).unwrap();
        }
        text.push_str(body);
        text
    }

    #[cfg(test)]
    pub fn names(&self) -> std::collections::BTreeSet<&'static str> {
        self.assignments
            .iter()
            .map(|(Variable(name), _)| *name)
            .collect()
    }
}

/// INIT's reply on CONTROL_PORT once it has taken the request to stop.
pub const STOP_ACCEPTED: &[u8; 3] = b"ok\n";
/// INIT's reply on FREEZE_PORT once the overlay disk is frozen.
pub const FROZEN: &[u8; 7] = b"frozen\n";
/// What the host sends on FREEZE_PORT to thaw the disk: an empty line.
pub const THAW: &[u8; 1] = b"\n";
/// INIT's reply on FREEZE_PORT once the disk is thawed.
pub const THAWED: &[u8; 7] = b"thawed\n";

/// The prefix of INIT's console lines that the host shows while it waits.
pub const INIT_PROGRESS: &str = "omvm-init: ";
/// The prefix of BUILD's stderr lines that the host shows while it waits.
pub const BUILD_PROGRESS: &str = "omvm-build: ";
/// The prefix of INIT's console line with the NET_GENERATION whose names it wrote
/// to `/etc/hosts`.
pub const HOSTS_WRITTEN: &str = "omvm-hosts: generation ";

/// The variables that each script reads, by when the host sets them. The tests check
/// both the scripts and the host's variables against these.
#[cfg(test)]
pub mod reads {
    use super::*;
    use std::collections::BTreeSet;

    pub const INIT_EVERY_BOOT: &[Variable] = &[
        STAGE,
        BASE_LABEL,
        MTU,
        GUEST_USER,
        OVERLAY_LABEL,
        STORAGE_LABEL,
        SSH_PORT,
        CONTROL_PORT,
        FREEZE_PORT,
        AUTHORIZED_KEY,
        HOST_KEY,
    ];
    pub const INIT_NAT: &[Variable] = &[ADDRESS, GATEWAY, DNS];
    /// Without NAT.
    pub const INIT_DNS: &[Variable] = &[DNS];
    pub const INIT_RESCUE: &[Variable] = &[RESCUE];
    pub const INIT_AGENT: &[Variable] = &[AGENT_PORT];
    pub const INIT_ACTIONS: &[Variable] = &[ACTION_CLIENT, ACTION_NAMES, ACTION_USAGE];
    pub const INIT_NETWORKS: &[Variable] = &[NET_GENERATION, NET_IFACES, NET_HOSTS, HOSTS_SCRIPT];
    pub const BUILDER: &[Variable] = &[BASE_LABEL, ADDRESS, GATEWAY, DNS, MTU, GUEST_USER, DONE];
    pub const HOSTS: &[Variable] = &[STAGE];
    pub const CLIENT: &[Variable] = &[
        STAGE,
        ACTION_PORT,
        REQUEST_VERSION,
        STATUS_VERSION,
        CANCEL_VERSION,
    ];

    pub fn names(groups: &[&[Variable]]) -> BTreeSet<&'static str> {
        groups
            .iter()
            .flat_map(|group| group.iter().map(|v| v.0))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// The uppercase variables that `script` expands, as `$NAME` or `${NAME...}`.
    fn expanded(script: &str) -> BTreeSet<&str> {
        let mut names = BTreeSet::new();
        for (i, _) in script.match_indices('$') {
            let rest = script[i + 1..].trim_start_matches('{');
            let end = rest
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .unwrap_or(rest.len());
            let name = &rest[..end];
            let uppercase = name.chars().all(|c| !c.is_ascii_lowercase());
            if !name.is_empty() && uppercase && !name.starts_with(|c: char| c.is_ascii_digit()) {
                names.insert(name);
            }
        }
        names
    }

    /// `own` are the uppercase variables that come from the guest, not the host.
    fn assert_reads(script: &str, groups: &[&[Variable]], own: &[&str]) {
        let mut expected = reads::names(groups);
        expected.extend(own);
        assert_eq!(expanded(script), expected);
    }

    #[test]
    fn the_scripts_read_the_variables_that_the_host_sets() {
        let init = [
            reads::INIT_EVERY_BOOT,
            reads::INIT_NAT,
            reads::INIT_RESCUE,
            reads::INIT_AGENT,
            reads::INIT_ACTIONS,
            reads::INIT_NETWORKS,
        ];
        assert_reads(INIT, &init, &["PATH"]);
        assert_reads(BUILD, &[reads::BUILDER], &[]);
        assert_reads(HOSTS, &[reads::HOSTS], &[]);
        let own = [
            "OMVM_ACTION_IO",
            "OMVM_ACTION_MESSAGE",
            "OMVM_ACTION_TOKEN",
            "PWD",
        ];
        assert_reads(ACTION, &[reads::CLIENT], &own);
    }

    #[test]
    fn escapes_shell_arguments() {
        let args = [
            "",
            "abc",
            "space space",
            "it's\n$HOME`date`",
            "'(cmd);*",
            "''",
            "末尾'",
        ]
        .map(String::from);
        let mut command = String::new();
        append_args(&mut command, &args);
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("printf '%s\\0' {command}"))
            .output()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, format!("{}\0", args.join("\0")).as_bytes());
    }

    #[test]
    fn variables_follow_the_shebang_in_order() {
        let mut variables = Variables::default();
        variables.set(MTU, 1500);
        let mut more = Variables::default();
        more.set(NET_HOSTS, "a b\nit's");
        variables.extend(more);
        assert_eq!(
            variables.after_shebang("#!/bin/sh\nbody\n"),
            "#!/bin/sh\nMTU='1500'\nNET_HOSTS='a b\nit'\\''s'\nbody\n"
        );
    }

    /// Whether INIT runs `echo` with exactly `reply`, without its newline. Each echo
    /// ends a command in a `SYSTEM:` string: before `;` or the closing `"`.
    fn echoes(reply: &[u8]) -> bool {
        let line = std::str::from_utf8(reply).unwrap();
        let echo = format!("echo {}", line.strip_suffix('\n').unwrap());
        INIT.match_indices(&echo).any(|(i, _)| {
            let next = INIT[i + echo.len()..].chars().next();
            next == Some(';') || next == Some('"')
        })
    }

    #[test]
    fn init_sends_the_replies_and_lines_that_the_host_expects() {
        for reply in [&STOP_ACCEPTED[..], FROZEN, THAWED] {
            assert!(echoes(reply), "{}", String::from_utf8_lossy(reply));
        }
        assert!(INIT.contains(INIT_PROGRESS));
        let hosts_written = format!("\"{HOSTS_WRITTEN}${}\"", NET_GENERATION.0);
        assert!(INIT.contains(&hosts_written), "{hosts_written}");
        assert!(BUILD.contains(BUILD_PROGRESS));
    }
}
