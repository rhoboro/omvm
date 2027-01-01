//! Exercises commands on stopped VMs and networks without libkrun or a booted VM.
use std::fs::{self, File};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

struct Host(PathBuf);

impl Host {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("omvm-{name}-{}", std::process::id()));
        fs::create_dir_all(dir.join("bin")).unwrap();
        // omvm refuses a state directory that others can write to, whatever the umask.
        fs::DirBuilder::new()
            .mode(0o700)
            .create(dir.join("state"))
            .unwrap();
        let host = Self(dir);
        // The images hold no filesystem.
        for tool in ["mke2fs", "e2fsck", "resize2fs"] {
            host.stub(tool, "exit 0");
        }
        host
    }

    fn stub(&self, tool: &str, script: &str) {
        let path = self.0.join("bin").join(tool);
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn path(&self, path: &str) -> PathBuf {
        self.0.join("state").join(path)
    }

    /// Stdout, or stderr if the command fails.
    fn run(&self, line: &str) -> Result<String, String> {
        let path = std::env::var("PATH").unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_omvm"))
            .env_clear()
            .env("HOME", &self.0)
            .env("OMVM_HOME", self.0.join("state"))
            .env("PATH", format!("{}/bin:{path}", self.0.display()))
            .args(line.split_whitespace())
            .output()
            .unwrap();
        let text = |bytes| String::from_utf8(bytes).unwrap();
        if output.status.success() {
            Ok(text(output.stdout))
        } else {
            Err(text(output.stderr))
        }
    }

    #[track_caller]
    fn ok(&self, line: &str) -> String {
        self.run(line).unwrap_or_else(|e| panic!("{line}: {e}"))
    }

    #[track_caller]
    fn rejects(&self, line: &str, error: &str) {
        let e = self.run(line).expect_err(line);
        assert!(e.contains(error), "{line}: {e}");
    }

    /// A stopped VM with 1 GiB disks.
    fn vm(&self, name: &str) {
        fs::create_dir_all(self.path(name)).unwrap();
        fs::write(self.path(name).join("config"), "omvm-1\n").unwrap();
        disk(&self.path(name).join("overlay.img"));
        disk(&self.path(name).join("storage.img"));
    }

    fn image(&self, name: &str) {
        let image = self.path(".images").join(name);
        fs::create_dir_all(image.join("root")).unwrap();
        fs::write(image.join("format"), "omvm-1").unwrap();
        fs::write(image.join("base.img"), "").unwrap();
        disk(&image.join("overlay.img"));
    }

    fn config(&self, name: &str) -> String {
        fs::read_to_string(self.path(name).join("config")).unwrap()
    }

    /// The columns of VM `name` in the list.
    fn listed(&self, name: &str) -> Vec<String> {
        let list = self.ok("list");
        let row = list.lines().find(|l| l.split('\t').next() == Some(name));
        row.unwrap().split('\t').map(String::from).collect()
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn disk(path: &Path) {
    File::create(path).unwrap().set_len(1 << 30).unwrap();
}

#[test]
fn networks_are_created_listed_and_deleted_once_unused() {
    let host = Host::new("networks");
    assert_eq!(host.ok("network create lan-a"), "lan-a: 172.16.0.0/24\n");
    assert_eq!(
        host.ok("network create lan-b --subnet 192.168.77.0/24"),
        "lan-b: 192.168.77.0/24\n"
    );
    for (bad, error) in [
        ("bad_name", "invalid network name"),
        ("LAN-A", "already exists"),
        ("x --subnet 10.0.2.0/24", "overlaps the NAT"),
        ("x --subnet 192.168.77.128/25", "overlaps the NAT"),
        ("x --subnet 8.8.8.0/24", "must be a private IPv4 range"),
    ] {
        host.rejects(&format!("network create {bad}"), error);
    }
    assert_eq!(
        host.ok("network list"),
        "NAME\tSUBNET\nlan-a\t172.16.0.0/24\nlan-b\t192.168.77.0/24\n"
    );
    host.vm("vm");
    host.ok("update vm --network lan-a");
    host.rejects("network delete lan-a", "network lan-a has VMs: vm");
    host.ok("delete vm");
    host.ok("network delete lan-a");
    host.ok("network delete lan-b");
    assert_eq!(host.ok("network list"), "NAME\tSUBNET\n");
}

#[test]
fn a_missing_or_full_network_saves_nothing() {
    let host = Host::new("full");
    host.image("img");
    host.rejects("create new --image img --network nope", "nope");
    assert!(!host.path("new").exists());

    host.ok("network create lan --subnet 192.168.78.0/30");
    for vm in ["a", "b", "c"] {
        host.vm(vm);
    }
    host.ok("update a --network lan");
    host.ok("update b --network lan");
    let full = "network lan has no free address";
    host.rejects("create new --image img --disk 1 --network lan", full);
    assert!(!host.path("new").exists());
    host.rejects("update c --network lan -p 7100:80", full);
    assert_eq!(host.config("c"), "omvm-1\n");
}

#[test]
fn update_saves_valid_settings_only() {
    let host = Host::new("update");
    host.vm("vm");
    host.ok("update vm --cpu 2 --mem 1G --disk 2 -p 80:8080");
    host.ok("update vm --remove-port 80 -p 81:8080 --ssh-agent --actions");
    let listed = host.listed("vm");
    assert_eq!(listed[1..5], ["stopped", "2", "1024", "2/1"]);
    assert_eq!(listed[6..], ["on", "on", "81:8080", "on", "-"]);

    let config = host.config("vm");
    for (bad, error) in [
        ("--mem 128M", "memory must be at least 256M"),
        ("--mem 768M --remove-port 82", "host port 82 is not mapped"),
        ("--mem 768M -p 81:80", "duplicate host port 81"),
        ("--no-nat", "port mappings require NAT"),
    ] {
        host.rejects(&format!("update vm --disk 3 {bad}"), error);
    }
    let lease = File::create(host.path("vm/lease")).unwrap();
    lease.lock().unwrap();
    host.rejects("update vm --disk 3", "stop it first");
    drop(lease);
    assert_eq!(host.config("vm"), config);
    assert_eq!(host.listed("vm")[4], "2/1");
}

#[test]
fn a_failed_resize_keeps_the_original_disk() {
    let host = Host::new("resize");
    host.vm("vm");
    host.image("img");
    let overlay = [
        host.path("vm/overlay.img"),
        host.path(".images/img/overlay.img"),
    ];
    // Damages the working copy.
    host.stub("resize2fs", ": >\"$1\"\nexit 42");
    host.rejects("update vm --mem 768M --overlay 2", "42");
    host.rejects("create new --image img --disk 1 --overlay 2", "42");
    for path in overlay {
        assert_eq!(fs::metadata(path).unwrap().len(), 1 << 30);
    }
    assert_eq!(host.config("vm"), "omvm-1\n");
    assert!(!host.path("vm/overlay.resize").exists());
    assert!(!host.path("new").exists());
}

#[test]
fn a_partial_update_reports_only_what_it_applied() {
    let host = Host::new("partial-update");
    host.vm("vm");
    fs::remove_file(host.path("vm/storage.img")).unwrap();
    let update = "update vm --overlay 3 --disk 2 --mem 768M";
    host.rejects(update, "\nApplied before failure: overlay=3 GiB\n");
    let retried = host.run(update).unwrap_err();
    assert!(!retried.contains("Applied before failure"), "{retried}");
    assert_eq!(host.config("vm"), "omvm-1\n");

    host.vm("saved");
    host.ok("network create lan");
    // Fails only when the networks are saved.
    fs::create_dir(host.path("networks.conf.new")).unwrap();
    let update = "update saved --overlay 3 --mem 768M --network lan";
    host.rejects(
        update,
        "\nApplied before failure: overlay=3 GiB, VM config\n",
    );
    assert_ne!(host.config("saved"), "omvm-1\n");
    let retried = host.run(update).unwrap_err();
    assert!(retried.contains("change networks"), "{retried}");
    assert!(!retried.contains("Applied before failure"), "{retried}");
}

#[test]
fn only_one_of_two_updates_gets_the_last_address() {
    let host = Host::new("last-address");
    host.ok("network create lan --subnet 192.168.78.0/30");
    for vm in ["a", "b", "c"] {
        host.vm(vm);
    }
    host.ok("update a --network lan");
    let [b, c] = std::thread::scope(|scope| {
        // Holds both updates after they checked the networks and saved the config. Taken
        // in the scope, so that a panic releases it before the scope waits for them.
        let networks = File::create(host.path(".locks/.networks")).unwrap();
        networks.lock().unwrap();
        let updates = ["b", "c"].map(|vm| {
            let host = &host;
            scope.spawn(move || host.run(&format!("update {vm} --mem 768M --network lan")))
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while ["b", "c"].iter().any(|vm| host.config(vm) == "omvm-1\n") && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(1));
        }
        networks.unlock().unwrap();
        updates.map(|update| update.join().unwrap())
    });
    let error = match (b, c) {
        (Ok(_), Err(e)) | (Err(e), Ok(_)) => e,
        results => panic!("{results:?}"),
    };
    assert_eq!(
        error,
        "omvm: change networks: network lan has no free address\n\
         Applied before failure: VM config\n"
    );
    for vm in ["b", "c"] {
        assert_eq!(host.listed(vm)[3], "768");
    }
    let members = ["a", "b", "c"].map(|vm| host.listed(vm)[10].clone());
    assert_eq!(members.iter().filter(|nets| *nets == "-").count(), 1);
    let conf = fs::read_to_string(host.path("networks.conf")).unwrap();
    for address in ["192.168.78.1", "192.168.78.2"] {
        assert_eq!(conf.matches(address).count(), 1, "{conf}");
    }
}

#[test]
fn a_vm_that_cannot_be_read_is_listed_as_broken() {
    let host = Host::new("unreadable");
    host.vm("vm");
    fs::write(host.path("file"), "").unwrap();
    assert!(!host.ok("list").contains("file"));
    host.rejects("start file", "not found");

    // Following the link fails, even for root.
    fs::remove_file(host.path("vm/config")).unwrap();
    symlink("config", host.path("vm/config")).unwrap();
    host.vm("other");
    assert_eq!(host.listed("vm")[1], "broken");
    assert_eq!(host.listed("other")[1], "stopped");
    host.rejects("start vm", "look for a VM in");
    host.rejects("stop --all", "could not stop: vm (look for a VM in");
}

#[test]
fn delete_force_deletes_vms_that_cannot_be_read() {
    let host = Host::new("delete-force");
    for command in ["delete vm -f", "delete --all -f"] {
        for name in ["vm", "locked", "other"] {
            host.vm(name);
        }
        fs::remove_file(host.path("vm/config")).unwrap();
        symlink("config", host.path("vm/config")).unwrap();
        fs::set_permissions(host.path("locked"), fs::Permissions::from_mode(0o000)).unwrap();
        // Leaving the networks fails.
        fs::write(host.path("networks.conf"), "invalid\n").unwrap();
        host.rejects("delete vm", "look for a VM in");
        host.rejects("delete --all", "look for a VM in");
        assert!(host.path("other").exists());
        host.ok(command);
        assert!(!host.path("vm").exists());
        if command == "delete vm -f" {
            host.ok("delete locked -f");
        }
        assert!(!host.path("locked").exists());
    }
    assert!(!host.path("other").exists());
    host.rejects("delete vm -f", "not found");
}

#[test]
fn nothing_is_created_without_agent_keys_or_from_a_broken_image() {
    let host = Host::new("create");
    host.image("default");
    host.rejects("create new --ssh-agent", "SSH agent has no usable keys");
    fs::remove_file(host.path(".images/default/overlay.img")).unwrap();
    host.rejects("create new --disk 1", "Using image default");
    assert!(!host.path("new").exists());
}

#[test]
fn broken_vms_can_be_listed_and_deleted_but_other_directories_cannot() {
    let host = Host::new("broken");
    for name in ["invalid", "missing"] {
        host.vm(name);
        fs::create_dir(host.path(name).join("guest-config")).unwrap();
    }
    fs::write(host.path("invalid/config"), "invalid\n").unwrap();
    fs::remove_file(host.path("missing/config")).unwrap();
    for name in ["invalid", "missing"] {
        assert_eq!(host.listed(name)[1..3], ["broken", "?"]);
        host.rejects(&format!("start {name}"), "read configuration");
        host.ok(&format!("delete {name}"));
        assert!(!host.path(name).exists());
    }

    fs::create_dir_all(host.path("unrelated/sub")).unwrap();
    assert!(!host.ok("list").contains("unrelated"));
    host.rejects("delete unrelated -f", "not found");
    assert!(host.path("unrelated/sub").exists());
}

#[test]
fn url_names_the_ssh_host() {
    let host = Host::new("url");
    host.vm("vm");
    assert_eq!(host.ok("url vm"), "ssh://vm.omvm\n");
}
