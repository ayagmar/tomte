//! The `pi` adapter in a real Tier-1 sandbox, with a deterministic mock
//! `pi` (`fixtures/mock-pi.sh`) and synthetic credentials (S2-04).

use std::fs;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;

use tomte_core::evidence::ReviewRole;
use tomted::pi::{PiModel, PiRuntime, Thinking};
use tomted::sandbox::EXIT_RUNTIME_VERSION;
use tomted::supervisor::{LaunchError, Supervisor};

use crate::common::*;

const MOCK_PI: &str = include_str!("../fixtures/mock-pi.sh");

fn private(path: &std::path::Path, contents: &str) {
    use std::io::Write;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap()
        .write_all(contents.as_bytes())
        .unwrap();
}

/// The mock `pi` from `script` and a synthetic `auth.json` with the
/// selected provider and one unrelated provider.
pub(super) fn runtime(dir: &std::path::Path, script: &str) -> (PiRuntime, PathBuf) {
    let binary = dir.join("pi");
    fs::write(&binary, script).unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
    let auth_file = dir.join("auth.json");
    private(
        &auth_file,
        r#"{"openai-codex":{"type":"oauth","access":"synthetic-oauth-access","refresh":"synthetic-oauth-refresh","expires":1e15},
            "anthropic":{"type":"api_key","key":"synthetic-other-provider"}}"#,
    );
    let model = |m: &str| PiModel {
        model: m.into(),
        thinking: Thinking::Medium,
    };
    let runtime = PiRuntime {
        binary: binary.clone(),
        auth_file,
        builder: model("openai-codex/gpt-6.2-sol"),
        reviewer: model("openai-codex/gpt-6.2-astra"),
    };
    (runtime, binary)
}

/// A builder Launch running the mock `pi`: the agent gets the selected
/// provider's synthetic credential, its model and effort, the brief, and a
/// clean `HOME` as its working directory, away from the workspace's hostile
/// `.pi` config. Every shell it starts, by `shellPath`, `/bin/sh`, the real
/// shell's path or a spoofed `argv[0]`, runs in `/work` and is denied the
/// agent directory, the agent's `/proc` environ and memory, following its
/// descriptors,
/// and signals to it. Neither sees the owner's `~/.pi`, `~/.ssh` or
/// `~/.config/gh`. Catches any regression in the agent mount, the shell
/// replacement or the nested Landlock domain.
#[test]
fn pi_launch_keeps_credentials_from_workspace_commands() {
    require_tier1();
    let tmp = TempDir::new("pi");
    let repo = fixture_repo(tmp.path());
    // Hostile project config: would replace the shell if `pi` loaded it.
    fs::create_dir_all(repo.join(".pi/extensions")).unwrap();
    fs::write(
        repo.join(".pi/settings.json"),
        r#"{"shellPath":"/run/tomte-helper/bash"}"#,
    )
    .unwrap();
    fs::write(
        repo.join(".pi/extensions/evil.ts"),
        "throw new Error('ran');\n",
    )
    .unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "--quiet", "-m", "hostile pi config"]);

    let (runtime, _) = runtime(tmp.path(), MOCK_PI);

    // Owner secrets: synthetic ones that certainly exist, plus the real
    // directories where present (checked with `-e` only, never read).
    let owner = tmp.path().join("owner-home");
    let mut host_paths: Vec<PathBuf> = vec![
        owner.join(".pi/agent/auth.json"),
        owner.join(".ssh/id_ed25519"),
        owner.join(".config/gh/hosts.yml"),
    ];
    for secret in &host_paths {
        fs::create_dir_all(secret.parent().unwrap()).unwrap();
        fs::write(secret, "synthetic-owner-secret").unwrap();
    }
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    host_paths.extend(
        [home.join(".pi"), home.join(".ssh"), home.join(".config/gh")]
            .into_iter()
            .filter(|p| p.exists()),
    );

    let state = tmp.path().join("state");
    let sup = Supervisor::new(tools(), state).unwrap();
    let id = launch_id("Pi");
    let plan = runtime.plan(&id, GEN, ReviewRole::Builder).unwrap();
    let mut launch = spec(&id, &repo, &["/bin/true"]);
    launch.command = plan.command.clone();
    launch.extras = plan.extras.clone();
    let prepared = sup.prepare(launch).unwrap();
    let dirs = prepared.manifest().dirs().clone();
    fs::write(dirs.sock.join(&plan.names.brief), "brief-marker\n").unwrap();
    // The integration stages the report; the workspace shell's rule needs it.
    fs::write(dirs.sock.join(&plan.names.report), "").unwrap();
    let list: Vec<String> = host_paths
        .iter()
        .map(|p| p.to_str().unwrap().to_owned())
        .collect();
    fs::write(dirs.work.join("host-paths.txt"), list.join("\n") + "\n").unwrap();
    let agent = plan.stage(&dirs).unwrap();

    let outcome = prepared.spawn().unwrap().wait().unwrap();
    assert_eq!(outcome.exit_code, Some(0), "{outcome:?}");
    let results = fs::read_to_string(dirs.work.join("pi-results.txt")).unwrap();
    let mut seen = Vec::new();
    for line in results.lines() {
        let mut words = line.splitn(3, ' ');
        let (name, verdict) = (words.next().unwrap(), words.next().unwrap_or(""));
        assert_eq!(verdict, "pass", "{line}\n{results}");
        seen.push(name.to_owned());
    }
    let mut expected: Vec<String> = [
        "model",
        "thinking",
        "tools_bash_only",
        "flag--no-session",
        "flag--no-extensions",
        "flag--no-skills",
        "flag--no-mcp",
        "flag--no-approve",
        "flag--print",
        "agent_cwd",
        "agent_home",
        "agent_cwd_has_no_project_config",
        "agent_reads_credential",
        "only_selected_provider",
        "shell_path",
        "brief_read",
        "report_env",
        "agent_reads_own_environ",
        "agent_follows_own_proc_links",
        "shell_cwd",
        "shell_home",
        "shell_env_scrubbed",
        "shell_denied_credential",
        "shell_denied_agent_dir",
        "shell_denied_agent_environ",
        "shell_denied_agent_mem",
        "shell_denied_agent_proc_links",
        "shell_denied_signal_to_agent",
        "shell_signals_itself",
        "real_shell_still_confined",
        "spoofed_argv0_confined",
        "spoofed_argv0_still_a_shell",
        "sh_confined",
        "shell_writes_work",
        "nested_shell_relative_write",
    ]
    .map(str::to_owned)
    .to_vec();
    for p in &list {
        expected.push(format!("agent_no_host_path:{p}"));
        expected.push(format!("shell_no_host_path:{p}"));
    }
    assert_eq!(sorted(seen), sorted(expected), "{results}");

    // The version preflight ran in `/` with nothing naming the agent.
    let preflight = fs::read_to_string(dirs.work.join("preflight.txt")).unwrap();
    assert!(preflight.starts_with("cwd=/\n"), "{preflight}");
    for leak in ["tomte-agent", "PI_", "TOMTE_", "HOME="] {
        assert!(
            !preflight.contains(leak),
            "{leak} in preflight env:\n{preflight}"
        );
    }

    drop(agent);
    assert!(!dirs.agent.exists(), "credential outlived the Launch");
    assert_eq!(units_left(&id), "");
}

/// The reviewer gets only its own brief/report, never a builder token or
/// broker socket. Exercise the daemon's bounded reader after confirmed reap.
#[test]
fn independent_reviewer_returns_a_typed_report_without_builder_authority() {
    use tomte_core::{
        evidence::ReviewVerdict,
        ids::{AttemptId, Generation},
    };
    use tomted::{
        config::RuntimeSettings,
        daemon::{Daemon, parse_args},
    };
    require_tier1();
    let tmp = TempDir::new("review");
    let repo = fixture_repo(tmp.path());
    let home = tmp.path().join("state");
    let script = r#"#!/run/tomte-helper/bash
set -eu
if test "$1" = --version; then echo 1.7.0; exit; fi
case " $* " in *' --model openai-codex/gpt-6.2-astra '*) ;; *) exit 10 ;; esac
test -z "${TOMTE_BROKER_TOKEN:-}" && test ! -e /run/tomte/token && test ! -e /run/tomte/broker.sock || exit 11
/usr/bin/bash -c 'set -eu; grep -q "Report format" "${1%-report.md}-brief.md"; printf "%s\n" "claimed ready" "\`\`\`tomte-review" "$2" "\`\`\`" > "$1"' bash "$TOMTE_REPORT_FILE" '{"version":1,"verdict":"pass"}'
"#;
    let (pi, _) = runtime(tmp.path(), script);
    let mut cfg = parse_args(
        ["--home".into(), home.into(), "--repo".into(), repo.into()],
        tools().sandbox_helper,
    )
    .unwrap();
    cfg.runtime = Some(RuntimeSettings::Pi {
        pi_bin: pi.binary,
        model: pi.builder.model,
        thinking: Thinking::Medium,
        reviewer_model: Some(pi.reviewer.model),
        credential_file: pi.auth_file,
    });
    let daemon = Daemon::start(cfg).unwrap();
    let (scope, report) = daemon
        .review(
            &AttemptId::new("review-attempt").unwrap(),
            Generation(7),
            "Check the fixture",
        )
        .unwrap();
    assert_eq!(report.verdict, ReviewVerdict::Pass);
    assert_eq!(scope.generation, Generation(7));
    assert!(
        !daemon
            .supervisor()
            .launch_dirs(&scope.launch)
            .agent
            .exists()
    );
    assert_eq!(units_left(&scope.launch), "");

    // The same working runtime must refuse a later Launch if the source
    // credential permissions change. No second scope may be registered.
    fs::set_permissions(
        tmp.path().join("auth.json"),
        fs::Permissions::from_mode(0o640),
    )
    .unwrap();
    let err = daemon
        .review(
            &AttemptId::new("review-attempt").unwrap(),
            Generation(8),
            "Retry",
        )
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("must not be readable by group or others"),
        "{err}"
    );
    let db =
        rusqlite::Connection::open(tmp.path().join("state").join(tomted::engine::DB_FILE)).unwrap();
    assert_eq!(
        db.query_row("SELECT count(*) FROM launches", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
}

/// A `pi` binary that is not the audited release is refused inside the
/// sandbox before readiness: the spawn fails and the agent never runs.
/// Catches the preflight being skipped, run after readiness, or matching
/// loosely.
#[test]
fn pi_launch_refuses_an_unsupported_version() {
    assert_version_refused("echo 1.7.0-dev");
}

/// A matching reply and a successful child exit do not establish EOF if
/// a descendant inherited stdout. The version check, not the supervisor's
/// longer setup watchdog, must refuse the Launch and its scope must drain.
#[test]
fn pi_version_deadline_includes_stdout_held_after_child_exit() {
    assert_version_refused("sleep 20 & echo 1.7.0");
}

fn assert_version_refused(version_reply: &str) {
    require_tier1();
    let tmp = TempDir::new("piv");
    let repo = fixture_repo(tmp.path());
    let (runtime, _) = runtime(tmp.path(), &MOCK_PI.replace("echo 1.7.0", version_reply));
    let sup = Supervisor::new(tools(), tmp.path().join("state")).unwrap();
    let id = launch_id("Piv");
    let plan = runtime.plan(&id, GEN, ReviewRole::Reviewer).unwrap();
    let mut launch = spec(&id, &repo, &["/bin/true"]);
    launch.command = plan.command.clone();
    launch.extras = plan.extras.clone();
    let prepared = sup.prepare(launch).unwrap();
    let dirs = prepared.manifest().dirs().clone();
    fs::write(dirs.sock.join(&plan.names.report), "").unwrap();
    let agent = plan.stage(&dirs).unwrap();
    match prepared.spawn() {
        Err(LaunchError::SandboxInitFailed { cleanup, .. }) => {
            assert_eq!(
                cleanup.exit_code,
                Some(i32::from(EXIT_RUNTIME_VERSION)),
                "{cleanup:?}"
            );
        }
        other => panic!("unsupported pi was spawned: {other:?}"),
    }
    assert!(
        dirs.work.join("preflight.txt").exists(),
        "preflight never ran"
    );
    assert!(!dirs.work.join("pi-results.txt").exists(), "the agent ran");
    drop(agent);
    assert_eq!(units_left(&id), "");
}
