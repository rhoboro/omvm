use std::process::{Command, Stdio};

#[test]
fn a_closed_stdout_is_not_an_error() {
    let state = std::env::temp_dir().join(format!("omvm-closed-stdout-{}", std::process::id()));
    for args in [&["--help"][..], &["completion", "bash"], &["list"]] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let output = Command::new(env!("CARGO_BIN_EXE_omvm"))
            .env("OMVM_HOME", &state)
            .args(args)
            .stdout(Stdio::from(writer))
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stderr), "", "{args:?}");
        assert!(output.status.success(), "{args:?}");
    }
    std::fs::remove_dir_all(state).unwrap();
}
