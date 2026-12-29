//! Names of VMs, images, scripts, and actions, which become path components.
use crate::{Result, err};

pub fn ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}

/// Fails unless `name` is valid; `kind` names what it is in the error.
pub fn check(kind: &str, name: &str) -> Result<()> {
    if !ok(name) {
        return Err(err(format!(
            "invalid {kind} name (use ASCII letters, digits, - and _)"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_names_are_safe_path_components() {
        assert!(!ok("../foo"));
        assert!(!ok(""));
        assert!(!ok("-a"));
        assert!(!ok(&"a".repeat(64)));
        assert!(ok("my-vm_1"));
        assert_eq!(
            check("VM", "a b").unwrap_err().to_string(),
            "invalid VM name (use ASCII letters, digits, - and _)"
        );
    }
}
