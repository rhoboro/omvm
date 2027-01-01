//! Terminal and script output for VM settings and network membership.
use crate::{
    Result,
    config::Config,
    disk::Disk,
    network::{self, Networks},
    sys,
    vm::{self, Vm},
};
use std::fmt::Write as _;
use std::io::{self, IsTerminal};
use std::path::Path;

pub(super) fn print_settings(vm: &Vm, config: &Config) {
    let networks = network::load(vm.state()).map_or_else(
        |_| "?".into(),
        |networks| networks_text(&networks, vm.name()),
    );
    println!(
        "{}: {} vCPU, {} MiB RAM, {} GiB disk, {} GiB overlay, ports {}, networks {}",
        vm.name(),
        config.cpu,
        config.mem,
        disk_columns(Disk::Storage, vm).0,
        disk_columns(Disk::Overlay, vm).0,
        config.ports_text(),
        networks,
    );
}

/// The networks of VM `name`, or - for none.
fn networks_text(networks: &Networks, name: &str) -> String {
    let names: Vec<&str> = networks.of(name).map(|m| m.net.as_str()).collect();
    if names.is_empty() {
        return "-".into();
    }
    names.join(",")
}

pub fn list(state: &Path) -> Result<()> {
    let mut rows = vec![
        [
            "NAME",
            "STATE",
            "CPU",
            "MEM(MiB)",
            "DISK/OVERLAY(GiB)",
            "USED(GiB)",
            "SSH-AGENT",
            "ACTIONS",
            "PORTS (127.0.0.1:HOST:GUEST[/udp])",
            "NAT",
            "NETWORKS",
        ]
        .map(String::from),
    ];
    let networks = network::load(state);
    for vm in vm::list(state)? {
        let config = vm.config().ok();
        let column = |text: fn(&Config) -> String| config.as_ref().map_or_else(|| "?".into(), text);
        let status = if config.is_some() {
            status(&vm)
        } else {
            "broken"
        };
        let (storage_size, storage_used) = disk_columns(Disk::Storage, &vm);
        let (overlay_size, overlay_used) = disk_columns(Disk::Overlay, &vm);
        rows.push([
            vm.name().into(),
            status.into(),
            column(|c| c.cpu.to_string()),
            column(|c| c.mem.to_string()),
            format!("{storage_size}/{overlay_size}"),
            format!("{storage_used}/{overlay_used}"),
            column(|c| on_off(c.ssh_agent)),
            column(|c| on_off(c.actions)),
            column(Config::ports_text),
            column(|c| on_off(c.nat)),
            networks
                .as_ref()
                .map_or_else(|_| "?".into(), |n| networks_text(n, vm.name())),
        ]);
    }
    write_table(&rows)
}

fn on_off(on: bool) -> String {
    if on { "on" } else { "off" }.into()
}

/// Pad columns for a terminal; keep tab-separated fields for scripts.
fn write_table<const N: usize>(rows: &[[String; N]]) -> Result<()> {
    let text = table(rows, io::stdout().is_terminal());
    Ok(sys::write_stdout(format_args!("{text}"))?)
}

fn table<const N: usize>(rows: &[[String; N]], terminal: bool) -> String {
    let widths: [usize; N] = if terminal {
        std::array::from_fn(|i| rows.iter().map(|row| row[i].len()).max().unwrap_or(0))
    } else {
        [0; N]
    };
    let separator = if terminal { "   " } else { "\t" };
    let mut text = String::new();
    for row in rows {
        let start = text.len();
        for (i, cell) in row.iter().enumerate() {
            if i > 0 {
                text.push_str(separator);
            }
            if terminal && i + 1 < N {
                write!(text, "{cell:width$}", width = widths[i]).unwrap();
            } else {
                text.push_str(cell);
            }
        }
        if terminal {
            text.truncate(start + text[start..].trim_end().len());
        }
        text.push('\n');
    }
    text
}

fn disk_columns(disk: Disk, vm: &Vm) -> (String, String) {
    match disk.usage(vm.dir()) {
        Ok((size, bytes)) => (
            size.map_or_else(|| "?".into(), |size| size.to_string()),
            format!("{:.1}", bytes as f64 / f64::from(1 << 30)),
        ),
        Err(_) => ("?".into(), "?".into()),
    }
}

fn status(vm: &Vm) -> &'static str {
    match vm.running() {
        Ok(true) => "running",
        Ok(false) => "stopped",
        Err(_) => "?",
    }
}

pub(super) fn networks(state: &Path) -> Result<()> {
    let mut rows = vec![["NAME", "SUBNET"].map(String::from)];
    for (name, subnet) in network::load(state)?.subnets {
        rows.push([name, subnet.to_string()]);
    }
    write_table(&rows)
}

pub(super) fn inspect(state: &Path, name: &str) -> Result<()> {
    let networks = network::load(state)?;
    let subnet = networks.subnet(name)?;
    println!("{name}: {subnet}");
    let mut rows = vec![["VM", "IP", "MAC", "STATUS"].map(String::from)];
    for m in networks.members_of(name) {
        let status = Vm::load(state, &m.vm).map_or("missing", |vm| status(&vm));
        rows.push([
            m.vm.clone(),
            m.ip.to_string(),
            network::mac_text(network::mac(m.ip)),
            status.into(),
        ]);
    }
    write_table(&rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File};

    #[test]
    fn table_preserves_empty_fields_only_where_needed() {
        let rows =
            [["VM", "IP", "MAC"], ["a", "", "x"], ["b", "", ""]].map(|row| row.map(String::from));
        assert_eq!(table(&rows, false), "VM\tIP\tMAC\na\t\tx\nb\t\t\n");
        assert_eq!(table(&rows, true), "VM   IP   MAC\na         x\nb\n");
    }

    #[test]
    fn disk_columns_distinguish_missing_images_from_invalid_capacities() {
        let state = super::super::two_vms("disk-columns");
        let vm = Vm::load(&state, "a").unwrap();
        let disk = Disk::Overlay;
        let columns = |size: &str, used: &str| (size.to_owned(), used.to_owned());
        assert_eq!(disk_columns(disk, &vm), columns("?", "?"));
        let file = File::create(disk.path(vm.dir())).unwrap();
        assert_eq!(disk_columns(disk, &vm), columns("?", "0.0"));
        file.set_len(1 << 30).unwrap();
        assert_eq!(disk_columns(disk, &vm), columns("1", "0.0"));
        fs::remove_dir_all(&state).unwrap();
    }
}
