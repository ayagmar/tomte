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

/// Catches `tomte init` writing settings without an accepted Confidentiality
/// Disclosure, the disclosure not naming the provider, or `try` running
/// without init. Host-independent (`--skip-probe`), so CI runs it.
#[test]
fn init_requires_the_disclosure_and_try_requires_init() {
    let dir = tempfile::tempdir().unwrap();
    let (home, repo) = (dir.path().join("home"), dir.path().join("repo"));
    std::fs::create_dir_all(&repo).unwrap();
    let git = Command::new("git")
        .args(["init", "--quiet"])
        .arg(&repo)
        .env("HOME", dir.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(git.status.success(), "{git:?}");
    let tomte = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_tomte"))
            .arg("--home")
            .arg(&home)
            .arg("--repo")
            .arg(&repo)
            .args(args)
            .env_remove("TOMTE_HOME")
            .env_remove("TOMTE_REPO")
            .env("HOME", dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
    };
    let not_init = tomte(&["try", "#1"]);
    assert!(!not_init.status.success(), "{not_init:?}");
    assert!(String::from_utf8_lossy(&not_init.stderr).contains("tomte init"));

    let init = ["init", "--skip-probe", "--claude-bin", "/bin/sh"];
    let refused = tomte(&init);
    assert_eq!(refused.status.code(), Some(3), "{refused:?}");
    let shown = String::from_utf8_lossy(&refused.stdout);
    assert!(
        shown.contains("Anthropic") && shown.contains("source code"),
        "{shown}"
    );
    assert!(!home.join("tomte.toml").exists());

    let accepted = tomte(&[&init[..], &["--accept-disclosure"]].concat());
    assert!(accepted.status.success(), "{accepted:?}");
    let settings = std::fs::read_to_string(home.join("tomte.toml")).unwrap();
    assert!(settings.contains("provider = \"Anthropic\""), "{settings}");
    let again = tomte(&[&init[..], &["--accept-disclosure"]].concat());
    assert!(
        !again.status.success(),
        "replaced without --force: {again:?}"
    );

    let status = tomte(&["status"]);
    assert!(status.status.success(), "{status:?}");
    let text = String::from_utf8_lossy(&status.stdout);
    assert!(
        text.contains("tomted: not running") && text.contains("no tasks"),
        "{text}"
    );
}
