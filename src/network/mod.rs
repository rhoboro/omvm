//! Private networks between VMs on one host: the settings in `networks.conf`, address
//! assignment, and the names each guest gets in `/etc/hosts`. Workers forward the frames
//! (see `vmm::lan`), and [`sync`] brings the names in running guests up to date.
pub mod sync;

use crate::guest::{self, Variables};
use crate::{Result, err, file, lock, name};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write};
use std::fs;
use std::net::Ipv4Addr;
use std::path::Path;
use std::str::FromStr;

const FILE: &str = "networks.conf";
const VERSION: &str = "version 1";
/// The ranges a subnet may come from.
const PRIVATE: [Subnet; 3] = [
    Subnet::new(Ipv4Addr::new(10, 0, 0, 0), 8),
    Subnet::new(Ipv4Addr::new(172, 16, 0, 0), 12),
    Subnet::new(Ipv4Addr::new(192, 168, 0, 0), 16),
];
/// Automatic subnets are the first free /24 in 172.16.0.0/12.
const AUTO_PREFIX: u8 = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Subnet {
    pub network: Ipv4Addr,
    pub prefix: u8,
}

impl Subnet {
    pub const fn new(network: Ipv4Addr, prefix: u8) -> Self {
        Self { network, prefix }
    }

    fn first(self) -> u32 {
        u32::from(self.network)
    }

    fn host_bits(self) -> u32 {
        u32::MAX.checked_shr(self.prefix.into()).unwrap_or(0)
    }

    fn last(self) -> u32 {
        self.first() | self.host_bits()
    }

    fn overlaps(self, other: Self) -> bool {
        self.first() <= other.last() && other.first() <= self.last()
    }

    fn within(self, other: Self) -> bool {
        other.first() <= self.first() && self.last() <= other.last()
    }

    /// The addresses a VM can have: all but the network and broadcast addresses.
    fn hosts(self) -> impl Iterator<Item = Ipv4Addr> {
        (self.first() + 1..self.last()).map(Ipv4Addr::from)
    }
}

impl fmt::Display for Subnet {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}/{}", self.network, self.prefix)
    }
}

impl FromStr for Subnet {
    type Err = Box<dyn std::error::Error>;

    /// An IPv4 network address with its prefix length, such as 172.30.50.0/24.
    fn from_str(text: &str) -> Result<Self> {
        let invalid = || {
            err(format!(
                "invalid subnet {text:?} (use an address such as 172.30.50.0/24)"
            ))
        };
        let (ip, prefix) = text.split_once('/').ok_or_else(invalid)?;
        let ip: Ipv4Addr = ip.parse().map_err(|_| invalid())?;
        let prefix: u8 = prefix
            .parse()
            .ok()
            .filter(|&p| p <= 32)
            .ok_or_else(invalid)?;
        let subnet = Self::new(ip, prefix);
        if u32::from(ip) & subnet.host_bits() != 0 {
            return Err(invalid());
        }
        Ok(subnet)
    }
}

/// The guest's script that writes the names to `/etc/hosts`, with its variables.
pub fn hosts_script() -> String {
    hosts_variables().after_shebang(guest::HOSTS)
}

fn hosts_variables() -> Variables {
    let mut variables = Variables::default();
    variables.set(guest::STAGE, guest::STAGE_DIR);
    variables
}

/// The MAC address of the NIC with `ip`: 02:00: and the address's four bytes.
/// Subnets do not overlap, so neither do these.
pub fn mac(ip: Ipv4Addr) -> [u8; 6] {
    let [a, b, c, d] = ip.octets();
    [0x02, 0x00, a, b, c, d]
}

pub fn mac_text(mac: [u8; 6]) -> String {
    mac.map(|b| format!("{b:02x}")).join(":")
}

/// Sorts by network, then VM.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Member {
    pub net: String,
    pub vm: String,
    pub ip: Ipv4Addr,
}

/// An address a VM left, held until no running guest can have its old name.
#[derive(Clone, Debug, PartialEq)]
pub struct Retired {
    net: String,
    ip: Ipv4Addr,
    /// The first generation without the address.
    generation: u64,
}

/// The contents of `networks.conf`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Networks {
    /// Grows by one with each change.
    pub generation: u64,
    pub subnets: BTreeMap<String, Subnet>,
    /// Sorted by network, then VM.
    pub members: Vec<Member>,
    pub retired: Vec<Retired>,
}

/// The settings before and after a change.
pub struct Change {
    pub before: Networks,
    pub after: Networks,
}

/// Whether `name` can be a label of a host name.
fn label_ok(name: &str) -> bool {
    name::ok(name) && !name.contains('_') && !name.ends_with('-')
}

impl Networks {
    pub fn load(state: &Path) -> Result<Self> {
        let text = file::if_exists(fs::read_to_string(state.join(FILE)))
            .map_err(|e| err(format!("read {FILE}: {e}")))?;
        text.map_or(Ok(Self::default()), |text| {
            Self::parse(&text).map_err(|e| err(format!("{FILE}: {e}")))
        })
    }

    fn parse(text: &str) -> Result<Self> {
        let mut lines = text.lines();
        if lines.next() != Some(VERSION) {
            return Err(err("unsupported format version"));
        }
        let mut networks = Self::default();
        for line in lines {
            let invalid = || err(format!("invalid line {line:?}"));
            let fields: Vec<&str> = line.split_whitespace().collect();
            match fields[..] {
                ["generation", n] => networks.generation = n.parse().map_err(|_| invalid())?,
                ["network", name, subnet] => {
                    networks.subnets.insert(name.into(), subnet.parse()?);
                }
                ["member", net, vm, ip] => networks.members.push(Member {
                    net: net.into(),
                    vm: vm.into(),
                    ip: ip.parse().map_err(|_| invalid())?,
                }),
                ["retired", net, ip, generation] => networks.retired.push(Retired {
                    net: net.into(),
                    ip: ip.parse().map_err(|_| invalid())?,
                    generation: generation.parse().map_err(|_| invalid())?,
                }),
                _ => return Err(invalid()),
            }
        }
        networks.members.sort();
        Ok(networks)
    }

    fn text(&self) -> String {
        let mut text = format!("{VERSION}\ngeneration {}\n", self.generation);
        for (name, subnet) in &self.subnets {
            let _ = writeln!(text, "network {name} {subnet}");
        }
        for m in &self.members {
            let _ = writeln!(text, "member {} {} {}", m.net, m.vm, m.ip);
        }
        for r in &self.retired {
            let _ = writeln!(text, "retired {} {} {}", r.net, r.ip, r.generation);
        }
        text
    }

    /// Applies `change` under the state lock and saves the result as the next generation.
    /// Saves nothing if `change` changes nothing.
    pub fn change(state: &Path, change: impl FnOnce(&mut Self) -> Result<()>) -> Result<Change> {
        let _shared = lock::state(state)?;
        let before = Self::load(state)?;
        let mut after = before.clone();
        change(&mut after)?;
        if after != before {
            after.generation += 1;
            file::save(&state.join(FILE), &after.text())?;
        }
        Ok(Change { before, after })
    }

    pub fn subnet(&self, net: &str) -> Result<Subnet> {
        self.subnets
            .get(net)
            .copied()
            .ok_or_else(|| err(format!("network {net} not found; see omvm network list")))
    }

    pub fn create(&mut self, name: &str, subnet: Option<Subnet>, nat: Subnet) -> Result<Subnet> {
        if !label_ok(name) {
            return Err(err(
                "invalid network name (use ASCII letters, digits, and -, not at the end)",
            ));
        }
        if self.subnets.keys().any(|n| n.eq_ignore_ascii_case(name)) {
            return Err(err(format!("network {name} already exists")));
        }
        let taken: Vec<Subnet> = self.subnets.values().copied().chain([nat]).collect();
        let free = |s: &Subnet| !taken.iter().any(|t| t.overlaps(*s));
        let subnet = match subnet {
            Some(s) => {
                if s.prefix > 30 || !PRIVATE.iter().any(|p| s.within(*p)) {
                    return Err(err(format!(
                        "subnet {s} must be a private IPv4 range of /30 or larger"
                    )));
                }
                if !free(&s) {
                    return Err(err(format!(
                        "subnet {s} overlaps the NAT or another network"
                    )));
                }
                s
            }
            None => {
                let auto = PRIVATE[1];
                let step = 1 << (32 - AUTO_PREFIX);
                (auto.first()..auto.last())
                    .step_by(step)
                    .map(|n| Subnet::new(n.into(), AUTO_PREFIX))
                    .find(free)
                    .ok_or_else(|| err("no free subnet in 172.16.0.0/12; use --subnet"))?
            }
        };
        self.subnets.insert(name.into(), subnet);
        Ok(subnet)
    }

    pub fn delete(&mut self, name: &str) -> Result<()> {
        self.subnet(name)?;
        let vms: Vec<&str> = self.members_of(name).map(|m| m.vm.as_str()).collect();
        if !vms.is_empty() {
            return Err(err(format!(
                "network {name} has VMs: {}; remove them with omvm update NAME --no-network",
                vms.join(", ")
            )));
        }
        self.subnets.remove(name);
        self.retired.retain(|r| r.net != name);
        Ok(())
    }

    pub fn members_of<'a>(&'a self, net: &'a str) -> impl Iterator<Item = &'a Member> {
        self.members.iter().filter(move |m| m.net == net)
    }

    /// The networks of VM `vm`, by name.
    pub fn of<'a>(&'a self, vm: &'a str) -> impl Iterator<Item = &'a Member> {
        self.members.iter().filter(move |m| m.vm == vm)
    }

    /// Fails unless VM `vm` can be on `nets`, each given once.
    pub fn check_join(&self, vm: &str, nets: &[String]) -> Result<()> {
        for (i, net) in nets.iter().enumerate() {
            self.subnet(net)?;
            if nets[..i].contains(net) {
                return Err(err(format!("network {net} is given twice")));
            }
        }
        if nets.is_empty() {
            return Ok(());
        }
        if !label_ok(vm) {
            return Err(err(format!(
                "VM {vm} cannot join networks: its name must be a host name (ASCII letters, digits, and -, not at the end)"
            )));
        }
        if let Some(m) = self
            .members
            .iter()
            .find(|m| m.vm != vm && m.vm.eq_ignore_ascii_case(vm))
        {
            return Err(err(format!(
                "VM {vm} cannot join networks: its name differs only in case from VM {}",
                m.vm
            )));
        }
        Ok(())
    }

    /// Puts VM `vm` on exactly `nets`, keeping its addresses on the networks it stays on
    /// and taking the lowest free address on the others. `applied` gives the generation
    /// of the names in a VM's guest, or None if it is stopped. An address a VM leaves is
    /// free again once every running guest on its network has a later generation.
    pub fn set(
        &mut self,
        vm: &str,
        nets: &[String],
        applied: impl Fn(&str) -> Option<u64>,
    ) -> Result<()> {
        self.check_join(vm, nets)?;
        let members = &self.members;
        self.retired.retain(|r| {
            members
                .iter()
                .filter(|m| m.net == r.net)
                .any(|m| applied(&m.vm).is_some_and(|g| g < r.generation))
        });
        let generation = self.generation + 1;
        let (stay, leave): (Vec<Member>, Vec<Member>) = self
            .members
            .drain(..)
            .partition(|m| m.vm != vm || nets.contains(&m.net));
        self.members = stay;
        self.retired.extend(leave.into_iter().map(|m| Retired {
            net: m.net,
            ip: m.ip,
            generation,
        }));
        for net in nets {
            if self.of(vm).any(|m| m.net == *net) {
                continue;
            }
            let ip = self
                .subnet(net)?
                .hosts()
                .find(|ip| {
                    self.members_of(net).all(|m| m.ip != *ip)
                        && !self.retired.iter().any(|r| r.net == *net && r.ip == *ip)
                })
                .ok_or_else(|| err(format!("network {net} has no free address")))?;
            self.members.push(Member {
                net: net.clone(),
                vm: vm.into(),
                ip,
            });
        }
        self.members.sort();
        Ok(())
    }

    /// The VMs whose guests may lack a change to VM `vm`'s networks: those on its networks
    /// and, as it may have left them, on networks with retired addresses.
    fn maybe_outdated<'a>(&'a self, vm: &'a str) -> Vec<&'a str> {
        let nets: BTreeSet<&str> = self
            .of(vm)
            .map(|m| m.net.as_str())
            .chain(self.retired.iter().map(|r| r.net.as_str()))
            .collect();
        let vms: BTreeSet<&str> = self
            .members
            .iter()
            .filter(|m| nets.contains(m.net.as_str()))
            .map(|m| m.vm.as_str())
            .collect();
        vms.into_iter().collect()
    }

    /// The `/etc/hosts` lines of VM `vm`, by address: each VM it shares a network with,
    /// by `VM.NET.omvm` for each shared network and by `VM.omvm` if they share only one.
    pub fn hosts(&self, vm: &str) -> Vec<String> {
        let mut peers: Vec<&Member> = self
            .of(vm)
            .flat_map(|mine| self.members_of(&mine.net))
            .filter(|m| m.vm != vm)
            .collect();
        peers.sort_by_key(|m| m.ip);
        peers
            .iter()
            .map(|Member { net, vm, ip }| {
                let mut line = format!("{ip}  {vm}.{net}.omvm");
                if peers.iter().filter(|m| m.vm == *vm).count() == 1 {
                    let _ = write!(line, " {vm}.omvm");
                }
                line
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAT: Subnet = Subnet::new(Ipv4Addr::new(10, 0, 2, 0), 24);

    fn nets(names: &[&str]) -> Vec<String> {
        names.iter().map(|&n| n.into()).collect()
    }

    fn stopped(_: &str) -> Option<u64> {
        None
    }

    fn ip(net: &Networks, net_name: &str, vm: &str) -> Ipv4Addr {
        net.of(vm).find(|m| m.net == net_name).unwrap().ip
    }

    #[test]
    fn the_host_sets_what_the_hosts_script_reads() {
        let names = hosts_variables().names();
        assert_eq!(names, guest::reads::names(&[guest::reads::HOSTS]));
    }

    #[test]
    fn subnets_are_network_addresses() {
        let s: Subnet = "172.30.50.0/24".parse().unwrap();
        assert_eq!(s.to_string(), "172.30.50.0/24");
        assert_eq!(s.hosts().count(), 254);
        for bad in [
            "",
            "172.30.50.1/24",
            "172.30.50.0",
            "172.30.50.0/33",
            "x/24",
        ] {
            assert!(bad.parse::<Subnet>().is_err(), "{bad}");
        }
    }

    #[test]
    fn subnets_are_private_and_do_not_overlap() {
        let mut n = Networks::default();
        assert_eq!(
            n.create("net1", None, NAT).unwrap().to_string(),
            "172.16.0.0/24"
        );
        assert_eq!(
            n.create("net2", None, NAT).unwrap().to_string(),
            "172.16.1.0/24"
        );
        let nat = "172.16.2.0/24".parse().unwrap();
        assert_eq!(
            n.create("net3", None, nat).unwrap().to_string(),
            "172.16.3.0/24"
        );
        let given = Some("192.168.77.0/28".parse().unwrap());
        assert_eq!(
            n.create("net4", given, NAT).unwrap().to_string(),
            "192.168.77.0/28"
        );
        for (name, subnet) in [
            ("net1", None),
            ("NET1", None),
            ("bad_name", None),
            ("x", Some("8.8.8.0/24")),
            ("x", Some("192.168.77.0/31")),
            ("x", Some("172.16.0.0/16")),
            ("x", Some("10.0.0.0/8")),
        ] {
            let subnet = subnet.map(|s| s.parse().unwrap());
            assert!(n.create(name, subnet, NAT).is_err(), "{name} {subnet:?}");
        }
    }

    #[test]
    fn settings_survive_a_round_trip() {
        let text = "version 1
generation 7
network net1 172.30.50.0/24
network net2 172.30.51.0/24
member net1 db 172.30.50.12
member net1 foo 172.30.50.13
member net2 foo 172.30.51.13
retired net1 172.30.50.14 6
";
        let n = Networks::parse(text).unwrap();
        assert_eq!(n.text(), text);
        assert_eq!(n.generation, 7);
        assert_eq!(Networks::parse("version 1\n").unwrap(), Networks::default());
        for bad in [
            "",
            "version 2\n",
            "version 1\nbogus\n",
            "version 1\nmember a b\n",
        ] {
            assert!(Networks::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn addresses_are_the_lowest_free_and_kept_on_change() {
        let mut n = Networks::default();
        n.create("net1", Some("192.168.5.0/30".parse().unwrap()), NAT)
            .unwrap();
        n.create("net2", None, NAT).unwrap();
        n.set("a", &nets(&["net1", "net2"]), stopped).unwrap();
        n.set("b", &nets(&["net1"]), stopped).unwrap();
        assert_eq!(ip(&n, "net1", "a").to_string(), "192.168.5.1");
        assert_eq!(ip(&n, "net1", "b").to_string(), "192.168.5.2");
        assert!(n.set("c", &nets(&["net1"]), stopped).is_err());
        n.set("a", &nets(&["net2"]), stopped).unwrap();
        assert_eq!(ip(&n, "net2", "a").to_string(), "172.16.0.1");
        assert_eq!(mac_text(mac(ip(&n, "net2", "a"))), "02:00:ac:10:00:01");
        assert_eq!(n.of("a").count(), 1);
        n.set("a", &[], stopped).unwrap();
        assert_eq!(n.of("a").count(), 0);
    }

    #[test]
    fn freed_addresses_are_taken_again() {
        let mut n = Networks::default();
        n.create("net1", None, NAT).unwrap();
        for vm in ["a", "b", "c"] {
            n.set(vm, &nets(&["net1"]), stopped).unwrap();
        }
        n.set("a", &[], stopped).unwrap();
        n.set("d", &nets(&["net1"]), stopped).unwrap();
        assert_eq!(ip(&n, "net1", "d").to_string(), "172.16.0.1");
        assert!(n.delete("net1").is_err());
        for vm in ["b", "c", "d"] {
            n.set(vm, &[], stopped).unwrap();
        }
        n.delete("net1").unwrap();
        assert!(n.subnets.is_empty());
    }

    #[test]
    fn left_addresses_wait_for_running_guests() {
        let mut n = Networks::default();
        n.create("net1", None, NAT).unwrap();
        for vm in ["a", "b", "c"] {
            n.set(vm, &nets(&["net1"]), stopped).unwrap();
        }
        n.generation = 5;
        n.set("a", &[], stopped).unwrap();
        // c runs with names older than generation 6.
        let c_at = |g| move |vm: &str| (vm == "c").then_some(g);
        n.set("d", &nets(&["net1"]), c_at(5)).unwrap();
        assert_eq!(ip(&n, "net1", "d").to_string(), "172.16.0.4");
        n.set("e", &nets(&["net1"]), c_at(6)).unwrap();
        assert_eq!(ip(&n, "net1", "e").to_string(), "172.16.0.1");
        assert!(n.retired.is_empty());
        n.set("e", &[], stopped).unwrap();
        n.delete("net1").unwrap_err();
        for vm in ["b", "c", "d"] {
            n.set(vm, &[], stopped).unwrap();
        }
        n.delete("net1").unwrap();
        assert!(n.retired.is_empty());
    }

    #[test]
    fn outdated_guests_are_found_after_joining_and_leaving() {
        let mut n = Networks::default();
        for net in ["net1", "net2", "net3"] {
            n.create(net, None, NAT).unwrap();
        }
        for (vm, net) in [("b", "net1"), ("c", "net2"), ("d", "net3")] {
            n.set(vm, &nets(&[net]), stopped).unwrap();
        }
        let outdated = |_: &str| Some(0);
        n.generation = 1;
        n.set("a", &nets(&["net1", "net2"]), outdated).unwrap();
        assert_eq!(n.maybe_outdated("a"), ["a", "b", "c"]);
        n.generation = 2;
        n.set("a", &nets(&["net1"]), outdated).unwrap();
        assert_eq!(n.maybe_outdated("a"), ["a", "b", "c"]);
        // c still lacks the change after another one.
        n.generation = 3;
        n.set("d", &[], outdated).unwrap();
        assert!(n.maybe_outdated("a").contains(&"c"));
        // Once every guest has the changes.
        n.generation = 4;
        n.set("a", &nets(&["net1"]), |_| Some(4)).unwrap();
        assert_eq!(n.maybe_outdated("a"), ["a", "b"]);
    }

    #[test]
    fn joining_checks_names() {
        let mut n = Networks::default();
        n.create("net1", None, NAT).unwrap();
        n.set("Db", &nets(&["net1"]), stopped).unwrap();
        for (vm, list) in [
            ("a", &["net9"][..]),
            ("a", &["net1", "net1"]),
            ("a_b", &["net1"]),
            ("a-", &["net1"]),
            ("db", &["net1"]),
        ] {
            assert!(n.check_join(vm, &nets(list)).is_err(), "{vm} {list:?}");
        }
        n.check_join("a_b", &[]).unwrap();
        n.check_join("Db", &nets(&["net1"])).unwrap();
    }

    #[test]
    fn hosts_name_peers_by_each_shared_network() {
        let mut n = Networks::default();
        for net in ["net1", "net2", "net3"] {
            n.create(net, None, NAT).unwrap();
        }
        n.set("web", &nets(&["net1", "net2"]), stopped).unwrap();
        n.set("db", &nets(&["net1"]), stopped).unwrap();
        n.set("foo", &nets(&["net1", "net2"]), stopped).unwrap();
        n.set("other", &nets(&["net3"]), stopped).unwrap();
        assert_eq!(
            n.hosts("web"),
            [
                "172.16.0.2  db.net1.omvm db.omvm",
                "172.16.0.3  foo.net1.omvm",
                "172.16.1.2  foo.net2.omvm",
            ]
        );
        assert_eq!(
            n.hosts("db"),
            [
                "172.16.0.1  web.net1.omvm web.omvm",
                "172.16.0.3  foo.net1.omvm foo.omvm"
            ]
        );
        assert!(n.hosts("other").is_empty());
        assert!(n.hosts("none").is_empty());
    }
}
