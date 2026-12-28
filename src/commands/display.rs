//! Terminal and script output for VM settings and network membership.
use crate::{
    Result,
    config::Config,
    disk::Disk,
    network::{self, Networks},
    sys,
    vm::{self, Vm},
};
use std::io::{self, IsTerminal};
use std::path::Path;

pub(super) fn print_settings(vm: &Vm, config: &Config) {
    let networks = Networks::load(vm.state()).map_or_else(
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
    let networks = Networks::load(state);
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
    let terminal = io::stdout().is_terminal();
    let widths: [usize; N] =
        std::array::from_fn(|i| rows.iter().map(|row| row[i].len()).max().unwrap_or(0));
    let mut text = String::new();
    for row in rows {
        if terminal {
            let cells: Vec<_> = row
                .iter()
                .zip(widths)
                .map(|(cell, width)| format!("{cell:width$}"))
                .collect();
            text.push_str(cells.join("   ").trim_end());
        } else {
            text.push_str(&row.join("\t"));
        }
        text.push('\n');
    }
    Ok(sys::write_stdout(format_args!("{text}"))?)
}

fn disk_columns(disk: Disk, vm: &Vm) -> (String, String) {
    match disk.usage(&vm.dir()) {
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
    for (name, subnet) in Networks::load(state)?.subnets {
        rows.push([name, subnet.to_string()]);
    }
    write_table(&rows)
}

pub(super) fn inspect(state: &Path, name: &str) -> Result<()> {
    let networks = Networks::load(state)?;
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
    fn disk_columns_distinguish_missing_images_from_invalid_capacities() {
        let state = super::super::two_vms("disk-columns");
        let vm = Vm::load(&state, "a").unwrap();
        let disk = Disk::Overlay;
        let columns = |size: &str, used: &str| (size.to_owned(), used.to_owned());
        assert_eq!(disk_columns(disk, &vm), columns("?", "?"));
        let file = File::create(disk.path(&vm.dir())).unwrap();
        assert_eq!(disk_columns(disk, &vm), columns("?", "0.0"));
        file.set_len(1 << 30).unwrap();
        assert_eq!(disk_columns(disk, &vm), columns("1", "0.0"));
        fs::remove_dir_all(&state).unwrap();
    }
}
