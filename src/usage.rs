//! Shared command reference for help, diagnostics and shell completion.

/// A target in place of a name, not an option.
pub const ALL: &str = "--all";

const USAGE: &[&str] = &[
    "init                (builds or refreshes the Ubuntu base for new VMs)",
    "create NAME [-p HOST[-END]:GUEST[-END][/tcp|/udp]] [--host-port PORT[-END][/tcp|/udp]]
              [--cpu COUNT] [--mem SIZE] [--disk GiB]
              [--overlay GiB] [--image IMAGE | --no-image] [--ssh-agent | --no-ssh-agent]
              [--nat | --no-nat] [--nested] [--actions | --no-actions] [--action-timeout SECONDS]
              [--network NETWORK]...",
    "start NAME [--rescue]   (boots the base with the VM's system at /rescue)",
    "stop (NAME | --all) [-f]",
    "update NAME [--cpu COUNT] [--mem SIZE] [--disk GiB] [--overlay GiB]
              [-p HOST[-END]:GUEST[-END][/tcp|/udp]] [--remove-port HOST[-END][/tcp|/udp]]
              [--host-port PORT[-END][/tcp|/udp]] [--remove-host-port PORT[-END][/tcp|/udp]]
              [--ssh-agent | --no-ssh-agent]
              [--nat | --no-nat]
              [--actions | --no-actions] [--action-timeout SECONDS]
              [--network NETWORK]... [--no-network]   (replaces the VM's networks)",
    "list",
    "stats NAME [--interval SECONDS] [--count COUNT]",
    "ssh NAME",
    "exec NAME [-i] [-t] [-it] -- COMMAND [ARG...]",
    "forward NAME PORT   (temporary loopback forwarding, mainly for OAuth callbacks)",
    "cp SRC DST          (one side is NAME:PATH)",
    "run NAME SCRIPT [ARG...]  (runs ~/.config/omvm/scripts/SCRIPT.sh)",
    "action list NAME | action cancel NAME ID",
    "image create NAME IMAGE | image list | image delete (IMAGE | --all)",
    "export NAME         (writes a stopped VM to stdout as tar.gz)",
    "import NAME         (creates a VM from exported tar.gz on stdin)",
    "network create NAME [--subnet CIDR] | network list | network inspect NAME
              | network delete NAME",
    "url NAME",
    "delete (NAME | --all) [-f]",
    "completion (bash | zsh)",
];

pub fn all() -> String {
    format!("Usage: omvm <command>\n  {}", USAGE.join("\n  "))
}

fn entries() -> impl Iterator<Item = (&'static str, &'static str)> {
    USAGE
        .iter()
        .filter_map(|&text| Some((text.split_whitespace().next()?, text)))
}

fn entry(command: &str) -> Option<&'static str> {
    entries().find_map(|(name, text)| (name == command).then_some(text))
}

pub fn help(command: &str) -> String {
    entry(command).map_or_else(all, |text| format!("Usage: omvm\n  {text}"))
}

pub fn commands() -> impl Iterator<Item = &'static str> {
    entries().map(|(name, _)| name)
}

pub fn subcommands(command: &str) -> Vec<String> {
    entry(command)
        .unwrap_or_default()
        .split('|')
        .filter_map(|variant| {
            let mut words = variant.split_whitespace();
            if words.next()? != command {
                return None;
            }
            Some(words.next()?.to_owned())
        })
        .collect()
}

fn option_name(word: &str) -> &str {
    word.trim_matches(['[', ']', '(', ')', '|', '.'])
}

pub fn options(command: &str) -> impl Iterator<Item = &'static str> {
    entry(command)
        .unwrap_or_default()
        .split_whitespace()
        .map(option_name)
        .filter(|&word| word.starts_with('-') && word != ALL)
}

pub fn canonical(option: &str) -> &str {
    match option {
        "--port" => "-p",
        _ => option,
    }
}

/// The placeholder after `option` in USAGE, if it takes a value.
pub fn value_label(option: &str) -> Option<&'static str> {
    if !option.starts_with('-') {
        return None;
    }
    let mut pairs = USAGE.iter().flat_map(|text| {
        let words = text.split_whitespace();
        words.clone().zip(words.skip(1))
    });
    let (opt, label) = pairs.find(|(opt, label)| {
        option_name(opt) == option && label.starts_with(|c: char| c.is_ascii_uppercase())
    })?;
    let label = label.strip_suffix("...").unwrap_or(label);
    if opt.starts_with('[') {
        return label.strip_suffix(']').or(Some(label));
    }
    Some(label)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn value_labels_come_from_usage() {
        for (option, label) in [
            ("-p", Some("HOST[-END]:GUEST[-END][/tcp|/udp]")),
            ("--remove-port", Some("HOST[-END][/tcp|/udp]")),
            ("--host-port", Some("PORT[-END][/tcp|/udp]")),
            ("--remove-host-port", Some("PORT[-END][/tcp|/udp]")),
            ("--network", Some("NETWORK")),
            ("--image", Some("IMAGE")),
            ("--disk", Some("GiB")),
            ("--interval", Some("SECONDS")),
            ("--no-image", None),
            ("--no-network", None),
            ("-f", None),
            ("NAME", None),
        ] {
            assert_eq!(value_label(option), label, "{option}");
        }
    }
}
