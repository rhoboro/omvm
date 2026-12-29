use crate::ports::Protocol;
pub use crate::ports::{HostPort, PortMapping};
use crate::{FORMAT, Result, err};
use std::collections::HashSet;
use std::fmt::Write;
use std::ops::RangeInclusive;

const MIN_MEMORY_MIB: u32 = 256;
const MAX_PORT_RANGE: usize = 1024;

#[derive(Clone, PartialEq)]
pub struct Config {
    pub cpu: u8,
    pub mem: u32,
    pub ports: Vec<PortMapping>,
    pub host_ports: Vec<HostPort>,
    pub nat: bool,
    pub ssh_agent: bool,
    /// Lets the guest run the user's host actions (see `action`).
    pub actions: bool,
    /// Host action deadline in seconds, or 0 for no deadline.
    pub action_timeout: u32,
    /// Exposes hardware virtualization to the guest (/dev/kvm).
    pub nested: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            cpu: 1,
            mem: 1024,
            ports: vec![],
            host_ports: vec![],
            nat: true,
            ssh_agent: false,
            actions: false,
            action_timeout: 0,
            nested: false,
        }
    }
}

impl Config {
    pub fn change_nat(
        &mut self,
        nat: bool,
        removed: &[HostPort],
        added: &[PortMapping],
    ) -> Result<()> {
        let mut mapped: HashSet<_> = self.ports.iter().map(|p| p.host).collect();
        for host in removed {
            if !mapped.remove(host) {
                return Err(err(format!("host port {host} is not mapped")));
            }
        }
        let mut ports: Vec<_> = self
            .ports
            .iter()
            .copied()
            .filter(|p| mapped.contains(&p.host))
            .collect();
        for port in added {
            if !mapped.insert(port.host) {
                return Err(err(format!("duplicate host port {}", port.host)));
            }
            ports.push(*port);
        }
        if !nat && !ports.is_empty() {
            return Err(err("port mappings require NAT"));
        }
        if !nat && !self.host_ports.is_empty() {
            return Err(err("host ports require NAT"));
        }
        self.nat = nat;
        self.ports = ports;
        Ok(())
    }

    /// Changes the host ports. `change_nat` checks them against the NAT setting.
    pub fn change_host_ports(&mut self, removed: &[HostPort], added: &[HostPort]) -> Result<()> {
        for port in removed {
            let Some(i) = self.host_ports.iter().position(|p| p == port) else {
                return Err(err(format!("host port {port} is not set")));
            };
            self.host_ports.remove(i);
        }
        for port in added {
            if port.number == 53 {
                return Err(err("host port 53 is the gateway DNS"));
            }
            if self.host_ports.contains(port) {
                return Err(err(format!("duplicate host port {port}")));
            }
            self.host_ports.push(*port);
        }
        Ok(())
    }

    pub fn parse(text: &str) -> Result<Self> {
        let mut c = Self::default();
        let mut lines = text.lines();
        if lines.next() != Some(FORMAT) {
            return Err(err("unsupported VM configuration version"));
        }
        let mut ports = Vec::new();
        let mut host_ports = Vec::new();
        for line in lines {
            let (k, v) = line
                .split_once('\t')
                .ok_or_else(|| err("invalid VM configuration"))?;
            match k {
                "cpu" => c.cpu = cpus(v)?,
                "mem" => c.mem = memory_mib(v.parse()?)?,
                "port" => ports.extend(port_mappings(v)?),
                "host-port" => host_ports.extend(self::host_ports(v)?),
                "nat" if v == "off" => c.nat = false,
                "ssh-agent" if v == "on" => c.ssh_agent = true,
                "actions" if v == "on" => c.actions = true,
                "action-timeout" => c.action_timeout = action_timeout(v)?,
                "nested" if v == "on" => c.nested = true,
                _ => return Err(err("unknown VM configuration field")),
            }
        }
        c.change_host_ports(&[], &host_ports)?;
        c.change_nat(c.nat, &[], &ports)?;
        Ok(c)
    }

    pub fn ports_text(&self) -> String {
        let ports: Vec<_> = self.ports.iter().map(PortMapping::to_string).collect();
        ports.join(",")
    }

    pub fn text(&self) -> String {
        let mut text = format!("{FORMAT}\ncpu\t{}\nmem\t{}\n", self.cpu, self.mem);
        if !self.nat {
            text.push_str("nat\toff\n");
        }
        if self.ssh_agent {
            text.push_str("ssh-agent\ton\n");
        }
        if self.actions {
            text.push_str("actions\ton\n");
        }
        if self.action_timeout != 0 {
            writeln!(text, "action-timeout\t{}", self.action_timeout).unwrap();
        }
        if self.nested {
            text.push_str("nested\ton\n");
        }
        for port in &self.ports {
            writeln!(text, "port\t{port}").unwrap();
        }
        for port in &self.host_ports {
            writeln!(text, "host-port\t{port}").unwrap();
        }
        text
    }
}

pub fn action_timeout(value: &str) -> Result<u32> {
    value
        .parse()
        .map_err(|_| err("action timeout must be a nonnegative integer in seconds (0 disables it)"))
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

pub fn port_mappings(value: &str) -> Result<Vec<PortMapping>> {
    let (value, protocol) = split_protocol(value)?;
    let (host, guest) = value
        .split_once(':')
        .ok_or_else(|| err("port must be HOST[-END]:GUEST[-END][/tcp|/udp]"))?;
    let (host, guest) = (port_range(host)?, port_range(guest)?);
    if host.len() != guest.len() {
        return Err(err("host and guest port ranges must have the same length"));
    }
    Ok(host
        .zip(guest)
        .map(|(number, guest)| PortMapping {
            host: HostPort { number, protocol },
            guest,
        })
        .collect())
}

pub fn host_ports(value: &str) -> Result<Vec<HostPort>> {
    let (range, protocol) = split_protocol(value)?;
    Ok(port_range(range)?
        .map(|number| HostPort { number, protocol })
        .collect())
}

fn port_range(value: &str) -> Result<RangeInclusive<u16>> {
    let (start, end) = value.split_once('-').unwrap_or((value, value));
    let (start, end) = (port_number(start)?, port_number(end)?);
    if start > end {
        return Err(err(format!("port range {value:?} must be ascending")));
    }
    let range = start..=end;
    if range.len() > MAX_PORT_RANGE {
        return Err(err(format!(
            "port range {value:?} must contain at most {MAX_PORT_RANGE} ports"
        )));
    }
    Ok(range)
}

fn split_protocol(value: &str) -> Result<(&str, Protocol)> {
    match value.split_once('/') {
        None => Ok((value, Protocol::Tcp)),
        Some((ports, "tcp")) => Ok((ports, Protocol::Tcp)),
        Some((ports, "udp")) => Ok((ports, Protocol::Udp)),
        Some((_, protocol)) => Err(err(format!(
            "invalid port protocol {protocol:?}; use tcp or udp"
        ))),
    }
}

fn port_number(value: &str) -> Result<u16> {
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

    fn mapping(value: &str) -> PortMapping {
        port_mappings(value).unwrap()[0]
    }

    #[test]
    fn configuration_round_trip() {
        let mut c = Config::default();
        let minimal = Config::parse("omvm-1\nmem\t768\n").unwrap();
        assert_eq!(minimal.cpu, 1);
        assert!(minimal.nat);
        assert!(!minimal.ssh_agent && !minimal.nested && !minimal.actions);
        assert_eq!(minimal.text(), "omvm-1\ncpu\t1\nmem\t768\n");
        c.cpu = 2;
        c.ssh_agent = true;
        c.nested = true;
        c.actions = true;
        c.change_nat(true, &[], &[mapping("2222:22"), mapping("2222:53/udp")])
            .unwrap();
        c.change_host_ports(&[], &host_ports("8080-8081/udp").unwrap())
            .unwrap();
        let text = c.text();
        assert!(text.ends_with("host-port\t8080/udp\nhost-port\t8081/udp\n"));
        let parsed = Config::parse(&text).unwrap();
        assert!(parsed.ssh_agent && parsed.nested && parsed.actions);
        assert_eq!(parsed.cpu, 2);
        assert_eq!(parsed.ports, c.ports);
        assert_eq!(parsed.host_ports, c.host_ports);
        assert_eq!(parsed.text(), text);
    }

    #[test]
    fn nat_off_round_trip() {
        let c = Config {
            nat: false,
            ..Config::default()
        };
        let text = c.text();
        assert!(text.contains("\nnat\toff\n"));
        let loaded = Config::parse(&text).unwrap();
        assert!(!loaded.nat);
        assert_eq!(loaded.text(), text);
        assert!(Config::parse(&format!("{text}port\t2222:22\n")).is_err());
        assert!(Config::parse(&format!("{text}host-port\t8080\n")).is_err());
        assert!(Config::parse("omvm-1\nnat\tbogus\n").is_err());
    }

    #[test]
    fn reads_configs_from_release_formats() {
        let v0_3 =
            "omvm-1\ncpu\t2\nmem\t768\nssh-agent\ton\nactions\ton\nnested\ton\nport\t2222:22\n";
        let v0_5 = "omvm-1\ncpu\t2\nmem\t768\nssh-agent\ton\nactions\ton\naction-timeout\t30\nnested\ton\nport\t2222:22\nport\t5353:53/udp\n";
        let udp = [mapping("2222:22"), mapping("5353:53/udp")];
        for (text, timeout, ports) in [(v0_3, 0, &udp[..1]), (v0_5, 30, &udp[..])] {
            let config = Config::parse(text).unwrap();
            assert_eq!((config.cpu, config.mem), (2, 768));
            assert!(config.ssh_agent && config.actions && config.nested);
            assert_eq!(config.ports, ports);
            assert_eq!(config.action_timeout, timeout);
        }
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
        assert!(port_mappings("0:22").is_err());
        assert!(port_mappings("12345:65536").is_err());
        assert_eq!(
            port_mappings("80:x").err().unwrap().to_string(),
            r#"port "x" must be between 1 and 65535"#
        );
    }

    #[test]
    fn port_protocols_and_bounds() {
        assert_eq!(mapping("1:65535/tcp"), mapping("1:65535"));
        assert_eq!(mapping("65535:1/udp").to_string(), "65535:1/udp");
        for bad in [
            "0:1/udp",
            "1:0/udp",
            "65536:1/udp",
            "1:65536/udp",
            "1:2/",
            "1:2/UDP",
            "1:2/sctp",
            "1:2/udp/tcp",
            "1/udp:2",
            "1/udp",
        ] {
            assert!(port_mappings(bad).is_err(), "{bad}");
        }
        for bad in ["0/udp", "65536/udp", "1/udp/tcp", "1:2/udp"] {
            assert!(host_ports(bad).is_err(), "{bad}");
        }
        let mut c = Config::default();
        c.change_nat(true, &[], &[mapping("12345:80"), mapping("12345:53/udp")])
            .unwrap();
        assert!(c.change_nat(true, &[], &[mapping("12345:54/udp")]).is_err());
        assert!(c.change_nat(true, &[], &[mapping("12345:81/tcp")]).is_err());
    }

    #[test]
    fn port_ranges() {
        let ports = port_mappings("1-1024:1-1024/udp").unwrap();
        assert_eq!(ports.len(), 1024);
        assert_eq!(ports.first(), Some(&mapping("1:1/udp")));
        assert_eq!(ports.last(), Some(&mapping("1024:1024/udp")));
        assert!(port_mappings("1-1025:1-1025/udp").is_err());
        assert_eq!(mapping("5-5:6/udp"), mapping("5:6/udp"));
        for bad in [
            "2-1:3-4",
            "1-2:4-3",
            "1-2:3-5",
            "1-2:3",
            "1-:2-3",
            "0-1:2-3",
            "65535-65536:2-3",
            "1-2-3:4-5",
        ] {
            assert!(port_mappings(bad).is_err(), "{bad}");
        }
        assert!(host_ports("2-1/udp").is_err());
        assert!(host_ports("1-1025/udp").is_err());
    }
}
