//! Guest scripts: shell scripts from the config directory that run as the guest user
//! over SSH. `init.sh` runs once in a new VM; `omvm run` runs `scripts/NAME.sh`.
use crate::{Result, err, vm};
use std::{fs, io, path::Path};

/// Runs the script in $1 with the remaining arguments under the guest's setup lock:
/// a second request must not race apt, daemon startup, or dotfile updates.
/// Only this outer shell holds the lock, so daemons the script starts cannot keep it.
/// The trailing exit keeps the shell from replacing itself with the script's.
pub const LOCKED: &str = r#"
exec 9>/run/omvm/setup.lock && flock 9 || exit
source=$1
shift
/bin/sh -c "$source" omvm-setup "$@" 9>&-
exit $?
"#;

pub const PRELUDE: &str = r#"
set -eu
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
"#;

/// A new VM runs it once.
pub fn init(config_dir: &Path) -> Result<String> {
    Ok(read(&config_dir.join("init.sh"))?.unwrap_or_default())
}

pub fn script(config_dir: &Path, name: &str) -> Result<String> {
    if !vm::name_ok(name) {
        return Err(err(
            "invalid script name (use ASCII letters, digits, - and _)",
        ));
    }
    let path = config_dir.join("scripts").join(format!("{name}.sh"));
    read(&path)?.ok_or_else(|| err(format!("no script {name}; create {}", path.display())))
}

fn read(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(script) => Ok(Some(script)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(err(format!("{}: {e}", path.display()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scripts_come_from_the_user_config() {
        let config = std::env::temp_dir().join(format!("omvm-guest-script-{}", std::process::id()));
        let dir = config.join("scripts");
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(init(&config).unwrap(), "");
        assert!(script(&config, "node").is_err());
        fs::write(dir.join("node.sh"), "echo node\n").unwrap();
        fs::write(config.join("init.sh"), "echo init\n").unwrap();
        assert_eq!(script(&config, "node").unwrap(), "echo node\n");
        assert_eq!(init(&config).unwrap(), "echo init\n");
        assert!(script(&config, "init").is_err());
        assert!(script(&config, "../node").is_err());
        fs::remove_dir_all(&config).unwrap();
    }
}
