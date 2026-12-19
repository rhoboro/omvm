use std::fs;
use std::process::Command;

#[test]
fn completes_from_existing_state_without_initializing_it() {
    let dir = std::env::temp_dir().join(format!("omvm-completion-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let state = dir.join("state");
    let candidates = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_omvm"))
            .env("OMVM_HOME", &state)
            .arg("__complete")
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    };
    assert!(candidates(&[]).contains("\ncompletion\n"));
    assert!(candidates(&["create", "vm", "--image"]).is_empty());
    assert!(!state.exists());

    fs::create_dir_all(state.join("work")).unwrap();
    fs::write(state.join("work/config"), "").unwrap();
    fs::create_dir_all(state.join(".images/default")).unwrap();
    fs::create_dir(state.join(".images/.staging-test")).unwrap();
    fs::write(
        state.join("networks.conf"),
        "version 1\nnetwork private 192.168.50.0/24\n",
    )
    .unwrap();

    assert_eq!(candidates(&["start"]), "work\n");
    assert_eq!(candidates(&["image", "delete"]), "default\n--all\n");
    assert_eq!(candidates(&["network", "inspect"]), "private\n");
    assert_eq!(
        candidates(&["create", "vm", "--network", "private", "--image"]),
        "default\n"
    );
    assert_eq!(
        candidates(&["update", "work", "--mem=512M", "--network"]),
        "private\n"
    );
    assert!(candidates(&["image", "create", "work"]).is_empty());
    assert!(candidates(&["update", "work", "--mem"]).is_empty());
    assert!(!state.join(".locks").exists());
    fs::remove_dir_all(dir).unwrap();
}
