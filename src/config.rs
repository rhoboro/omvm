use crate::{FORMAT, Result, err};
use std::fmt::Write;

const MIN_MEMORY_MIB: u32 = 256;

pub struct Config {
    pub cpu: u8,
    pub mem: u32,
    pub ports: Vec<(u16, u16)>,
    pub ssh_agent: bool,
    /// Lets the guest run the user's host actions (see `vmm::action`).
    pub actions: bool,
    /// Exposes hardware virtualization to the guest (/dev/kvm).
    pub nested: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            cpu: 1,
            mem: 1024,
            ports: vec![],
            ssh_agent: false,
            actions: false,
            nested: false,
        }
    }
}

impl Config {
    pub fn add_port(&mut self, (host, guest): (u16, u16)) -> Result<()> {
        if self.ports.iter().any(|(h, _)| *h == host) {
            return Err(err("duplicate host port"));
        }
        self.ports.push((host, guest));
        Ok(())
    }

    pub fn remove_port(&mut self, host: u16) -> Result<()> {
        let count = self.ports.len();
        self.ports.retain(|(h, _)| *h != host);
        if self.ports.len() == count {
            return Err(err(format!("host port {host} is not mapped")));
        }
        Ok(())
    }

    pub fn parse(text: &str) -> Result<Self> {
        let mut c = Self::default();
        let mut lines = text.lines();
        if lines.next() != Some(FORMAT) {
            return Err(err("unsupported VM configuration version"));
        }
        for line in lines {
            let (k, v) = line
                .split_once('\t')
                .ok_or_else(|| err("invalid VM configuration"))?;
            match k {
                "cpu" => c.cpu = cpus(v)?,
                "mem" => c.mem = memory_mib(v.parse()?)?,
                "port" => c.add_port(port(v)?)?,
                "ssh-agent" if v == "on" => c.ssh_agent = true,
                "actions" if v == "on" => c.actions = true,
                "nested" if v == "on" => c.nested = true,
                _ => return Err(err("unknown VM configuration field")),
            }
        }
        Ok(c)
    }

    pub fn ports_text(&self) -> String {
        let ports: Vec<_> = self.ports.iter().map(|(h, g)| format!("{h}:{g}")).collect();
        ports.join(",")
    }

    pub fn text(&self) -> String {
        let mut text = format!("{FORMAT}\ncpu\t{}\nmem\t{}\n", self.cpu, self.mem);
        if self.ssh_agent {
            text.push_str("ssh-agent\ton\n");
        }
        if self.actions {
            text.push_str("actions\ton\n");
        }
        if self.nested {
            text.push_str("nested\ton\n");
        }
        for (h, g) in &self.ports {
            writeln!(text, "port\t{h}:{g}").unwrap();
        }
        text
    }
}

/// Parses a disk size in GiB.
pub fn gib(value: &str) -> Result<u32> {
    value
        .parse()
        .ok()
        .filter(|&n| n != 0)
        .ok_or_else(|| err(format!("size {value:?} must be a positive number of GiB")))
}

/// Parses a memory size such as `512M` or `16G` into MiB.
pub fn memory(value: &str) -> Result<u32> {
    let mib = match value.split_at_checked(value.len().saturating_sub(1)) {
        Some((n, "M")) => n.parse().ok(),
        Some((n, "G")) => n.parse::<u32>().ok().and_then(|n| n.checked_mul(1024)),
        _ => None,
    };
    memory_mib(
        mib.ok_or_else(|| err("memory must be a number ending with M or G, e.g. 512M or 16G"))?,
    )
}

fn memory_mib(mib: u32) -> Result<u32> {
    if mib < MIN_MEMORY_MIB {
        return Err(err(format!("memory must be at least {MIN_MEMORY_MIB}M")));
    }
    Ok(mib)
}

/// Parses a HOST:GUEST port mapping.
pub fn port(value: &str) -> Result<(u16, u16)> {
    let (host, guest) = value
        .split_once(':')
        .ok_or_else(|| err("port must be HOST:GUEST"))?;
    Ok((port_number(host)?, port_number(guest)?))
}

pub fn port_number(value: &str) -> Result<u16> {
    value
        .parse()
        .ok()
        .filter(|&n| n != 0)
        .ok_or_else(|| err(format!("port {value:?} must be between 1 and 65535")))
}

pub fn cpus(value: &str) -> Result<u8> {
    match value.parse::<u8>() {
        Ok(n @ 1..=32) => Ok(n),
        _ => Err(err("CPU count must be between 1 and 32")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn configuration_round_trip() {
        let mut c = Config::default();
        let minimal = "omvm-1\nmem\t768\n";
        assert_eq!(Config::parse(minimal).unwrap().cpu, 1);
        assert!(!Config::parse(minimal).unwrap().ssh_agent);
        assert!(!Config::parse(minimal).unwrap().nested);
        assert!(!Config::parse(minimal).unwrap().actions);
        assert_eq!(
            Config::parse(minimal).unwrap().text(),
            "omvm-1\ncpu\t1\nmem\t768\n"
        );
        c.cpu = 2;
        c.ssh_agent = true;
        c.nested = true;
        c.actions = true;
        c.add_port(port("2222:22").unwrap()).unwrap();
        let text = c.text();
        assert!(Config::parse(&text).unwrap().ssh_agent);
        assert!(Config::parse(&text).unwrap().nested);
        assert!(Config::parse(&text).unwrap().actions);
        assert_eq!(Config::parse(&text).unwrap().text(), text);
        assert_eq!(Config::parse(&text).unwrap().cpu, 2);
    }

    #[test]
    fn invalid_input() {
        assert!(Config::parse("omvm-1\nssh-agent\tbogus\n").is_err());
        assert!(Config::parse("omvm-1\nnested\toff\n").is_err());
        assert!(Config::parse("omvm-1\nactions\toff\n").is_err());
        assert!(Config::parse("omvm-1\nmem\t255\n").is_err());
        assert!(Config::parse("omvm-1\nmem\t-1\n").is_err());
        assert_eq!(Config::parse("omvm-1\nmem\t256\n").unwrap().mem, 256);
        assert!(cpus("0").is_err());
        assert_eq!(cpus("32").unwrap(), 32);
        assert!(cpus("33").is_err());
        assert_eq!(memory("512M").unwrap(), 512);
        assert_eq!(memory("16G").unwrap(), 16384);
        for bad in [
            "", "M", "512", "255M", "1K", "16g", "-1G", "4194304G", "１Ｇ",
        ] {
            assert!(memory(bad).is_err(), "{bad}");
        }
        assert_eq!(gib("4").unwrap(), 4);
        assert_eq!(
            gib("abc").unwrap_err().to_string(),
            r#"size "abc" must be a positive number of GiB"#
        );
        for bad in ["0", "-1", "4294967296"] {
            assert!(gib(bad).is_err(), "{bad}");
        }
        let mut c = Config::default();
        assert!(port("0:22").is_err());
        assert!(port("12345:65536").is_err());
        assert_eq!(
            port("80:x").unwrap_err().to_string(),
            r#"port "x" must be between 1 and 65535"#
        );
        c.add_port((12345, 80)).unwrap();
        assert!(c.add_port((12345, 81)).is_err());
        assert!(c.remove_port(12346).is_err());
        c.remove_port(12345).unwrap();
        c.add_port((12345, 81)).unwrap();
    }
}
