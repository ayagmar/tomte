//! Black-box tests of the `tomte` binary.

use std::process::Command;

/// Catches the binary drifting from the workspace version, or `--version`
/// writing to the wrong stream.
#[test]
fn version_prints_workspace_version_on_stdout() {
    let out = Command::new(env!("CARGO_BIN_EXE_tomte"))
        .arg("--version")
        .env_clear()
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("tomte {}\n", env!("CARGO_PKG_VERSION"))
    );
    assert!(out.stderr.is_empty(), "{out:?}");
}

/// Catches unknown input being treated as success.
#[test]
fn unknown_argument_fails_with_usage() {
    let out = Command::new(env!("CARGO_BIN_EXE_tomte"))
        .arg("--bogus")
        .env_clear()
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");
}
