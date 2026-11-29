//! Fail-closed behavior that holds on any host, including CI runners
//! without Tier-1 support: acceptance Scenario 12c (a missing requirement
//! refuses before anything is created or spawned) and `tomte attach` on an
//! absent Launch.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::path::Path;
use std::process::{Command, Stdio};

use common::*;
use tomte_core::ids::AttemptId;
use tomte_core::launch::{FailureReason, Launch, LaunchEvent, LaunchState, scope_unit};
use tomted::host::{HostTools, Requirement};
use tomted::supervisor::{LaunchError, Supervisor, state_home_tag};

/// Scenario 12c: with a requirement simulated unavailable, `prepare` fails
/// closed: the Launch is `Failed(IsolationUnsupported)`, no workspace or
/// socket is created, nothing is authorized and no scope exists. `false`
/// stands in for a tool that cannot do its job (a `bwrap` whose namespace
/// setup is refused, a Landlock helper on a kernel below ABI 6).
fn assert_fails_closed(tools: HostTools, missing: Requirement) {
    let tmp = TempDir::new("s12c");
    let repo = fixture_repo(tmp.path());
    let sup = Supervisor::new(tools, tmp.path().join("state")).unwrap();
    let id = launch_id("C");
    let marker = sup.launch_dirs(&id).work.join("spawned");
    let err = sup
        .prepare(spec(&id, &repo, &["/usr/bin/touch", "/work/spawned"]))
        .unwrap_err();
    let LaunchError::IsolationUnsupported {
        launch,
        unavailable,
    } = err
    else {
        panic!("expected IsolationUnsupported, got {err:?}");
    };
    assert!(unavailable.lacks(missing), "{unavailable}");
    assert_eq!(
        launch.state(),
        LaunchState::Failed(FailureReason::IsolationUnsupported)
    );
    assert!(!sup.launch_dirs(&id).root.exists(), "workspace created");
    assert!(!marker.exists(), "command ran");
    assert!(!sup.attach_socket(&id).exists(), "attach socket created");
    assert_eq!(sup.fence_table().entry(&id), None, "authorized");
    if Path::new("/usr/bin/systemctl").exists() {
        let out = Command::new("/usr/bin/systemctl")
            .args(["--user", "list-units", "--all", "--plain", "--no-legend"])
            .arg(format!("tomte-launch-{id}*"))
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&out.stdout).trim().is_empty(),
            "{out:?}"
        );
    }
}

#[test]
fn scenario_12c_missing_namespaces_fail_closed_before_spawn() {
    let tools = HostTools {
        bwrap: "/usr/bin/false".into(),
        ..tools()
    };
    assert_fails_closed(tools, Requirement::Namespaces);
}

#[test]
fn scenario_12c_missing_landlock_fails_closed_before_spawn() {
    let tools = HostTools {
        sandbox_helper: "/usr/bin/false".into(),
        ..tools()
    };
    assert_fails_closed(tools, Requirement::Landlock);
}

/// Catches a missing tool being read as "nothing to check".
#[test]
fn scenario_12c_absent_tool_fails_closed() {
    let tools = HostTools {
        systemd_run: "/nonexistent/systemd-run".into(),
        ..tools()
    };
    assert_fails_closed(tools, Requirement::SystemdUserScope);
}

/// Catches a missing `systemctl` passing the probe, which would leave
/// `stop` unable to confirm a scope gone.
#[test]
fn scenario_12c_absent_systemctl_fails_closed() {
    let tools = HostTools {
        systemctl: "/nonexistent/systemctl".into(),
        ..tools()
    };
    assert_fails_closed(tools, Requirement::SystemctlUser);
}

/// Catches `tomte attach` treating an absent Launch as attached.
#[test]
fn attach_to_absent_launch_fails() {
    let tmp = TempDir::new("noatt");
    let out = Command::new(tomte_bin())
        .args(["attach", "nope", "--state-dir"])
        .arg(tmp.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(out.stdout.is_empty());
}

/// A database restored from another state home records that home's scope
/// units. Adoption refuses such a unit as historical: the Launch never
/// enters the stop registry, so its unit (possibly another daemon's live
/// Launch) is never probed or stopped, while the same Launch with this
/// home's unit is adopted. Catches a restart that trusts any recorded unit.
#[test]
fn foreign_scope_unit_is_never_adopted() {
    let tmp = TempDir::new("foreign");
    let other = TempDir::new("other-home");
    let sup = Supervisor::new(tools(), tmp.path().join("state")).unwrap();
    let id = launch_id("F");
    let launch = Launch::registered(id.clone(), AttemptId::new("att").unwrap(), GEN)
        .apply(LaunchEvent::DaemonRestarted)
        .unwrap()
        .launch;
    let foreign = scope_unit(&id, &state_home_tag(other.path()).unwrap());
    assert!(matches!(
        sup.adopt(launch.clone(), foreign),
        Err(LaunchError::ForeignUnit { .. })
    ));
    assert!(matches!(sup.stop(&id), Err(LaunchError::UnknownLaunch(_))));
    assert!(sup.stop_all().is_empty());
    sup.adopt(launch, sup.scope_unit(&id)).unwrap();
    assert_eq!(sup.launches().len(), 1);
}
