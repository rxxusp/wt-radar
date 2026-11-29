//! Integration tests for the opt-in Git `pre-commit` hook manager (`wt-radar hook`):
//! fresh install/status/uninstall, preservation of existing user hooks, idempotent re-install
//! and `--force` severity updates, linked-worktree → shared common hooks dir resolution,
//! `core.hooksPath` support, and end-to-end hook execution against a real Tier 4 collision.
//!
//! `git` is used ONLY for test fixture setup; hook path resolution itself is pure-Rust `gix`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use clap::Parser;
use serde_json::Value;
use tempfile::TempDir;
use wt_radar_cli::cli::{Cli, CliSeverity, Command as CliCommand, HookCommand};
use wt_radar_cli::hook::{
    hook_status, install_hook, render_managed_block, resolve_hook_location, uninstall_hook,
    InstallOutcome, UninstallOutcome, HOOK_BEGIN_MARKER, HOOK_END_MARKER,
};

const WT_RADAR_BIN: &str = env!("CARGO_BIN_EXE_wt-radar");

fn run_git(dir: &Path, args: &[&str]) -> Output {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("spawn git for test fixture");
    assert!(
        out.status.success(),
        "git {:?} failed: stdout={}, stderr={}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// Create `<tmp>/main` with one commit (including `Cargo.lock`).
fn init_repo() -> (TempDir, PathBuf) {
    let tmp = TempDir::new().expect("tempdir");
    let main = tmp.path().join("main");
    std::fs::create_dir_all(&main).unwrap();
    run_git(&main, &["init", "-b", "main"]);
    run_git(&main, &["config", "user.name", "Hook Test"]);
    run_git(&main, &["config", "user.email", "hook@wt-radar.dev"]);
    run_git(&main, &["config", "commit.gpgsign", "false"]);
    std::fs::write(main.join("README.md"), "# hook fixture\n").unwrap();
    std::fs::write(
        main.join("Cargo.lock"),
        "version = 3\n\n[[package]]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    run_git(&main, &["add", "."]);
    run_git(&main, &["commit", "-m", "initial"]);
    (tmp, main)
}

fn add_worktree(main: &Path, name: &str) -> PathBuf {
    let wt = main.parent().unwrap().join(name);
    let wt_str = wt.to_string_lossy().to_string();
    run_git(main, &["worktree", "add", "-b", name, &wt_str]);
    wt
}

fn canon(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

fn assert_same_path(actual: &Path, expected: &Path) {
    assert_eq!(
        canon(actual),
        canon(expected),
        "path mismatch: actual={} expected={}",
        actual.display(),
        expected.display()
    );
}

fn wt_radar(args: &[&str]) -> Output {
    Command::new(WT_RADAR_BIN)
        .args(args)
        .env_remove("WT_RADAR_HUB_URL")
        .output()
        .expect("spawn wt-radar binary")
}

fn hook_status_json(path: &Path) -> Value {
    let p = path.to_string_lossy().to_string();
    let out = wt_radar(&["hook", "status", "--json", "--path", &p]);
    assert!(
        out.status.success(),
        "hook status failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("valid hook status JSON")
}

#[test]
fn hook_subcommands_parse_with_defaults() {
    let cli = Cli::try_parse_from(["wt-radar", "hook", "install"]).unwrap();
    match cli.command {
        CliCommand::Hook(args) => match args.command {
            HookCommand::Install(a) => {
                assert_eq!(a.fail_on, CliSeverity::Block);
                assert!(!a.force);
                assert!(a.path.is_none());
            }
            other => panic!("unexpected {other:?}"),
        },
        other => panic!("unexpected {other:?}"),
    }

    let cli = Cli::try_parse_from([
        "wt-radar",
        "hook",
        "install",
        "--path",
        "repo",
        "--fail-on",
        "warn",
        "--force",
    ])
    .unwrap();
    let CliCommand::Hook(args) = cli.command else {
        panic!("expected hook");
    };
    let HookCommand::Install(a) = args.command else {
        panic!("expected install");
    };
    assert_eq!(a.fail_on, CliSeverity::Warn);
    assert!(a.force);
    assert_eq!(a.path.as_deref(), Some(Path::new("repo")));

    let cli = Cli::try_parse_from(["wt-radar", "hook", "status", "--json"]).unwrap();
    assert!(matches!(
        cli.command,
        CliCommand::Hook(ref a) if matches!(a.command, HookCommand::Status(ref s) if s.json)
    ));
    let cli = Cli::try_parse_from(["wt-radar", "hook", "uninstall"]).unwrap();
    assert!(matches!(
        cli.command,
        CliCommand::Hook(ref a) if matches!(a.command, HookCommand::Uninstall(_))
    ));
    assert!(Cli::try_parse_from(["wt-radar", "hook", "install", "--fail-on", "nope"]).is_err());
}

#[test]
fn fresh_repo_install_status_uninstall_round_trip() {
    let (_tmp, main) = init_repo();
    let main_str = main.to_string_lossy().to_string();

    let loc = resolve_hook_location(&main).unwrap();
    assert!(!loc.core_hooks_path);
    assert_same_path(&loc.hooks_dir, &main.join(".git").join("hooks"));
    assert_eq!(loc.hook_path, loc.hooks_dir.join("pre-commit"));
    assert!(!loc.hook_path.exists());

    let before = hook_status_json(&main);
    assert_eq!(before["installed"], Value::Bool(false));
    assert_eq!(before["fail_on"], Value::Null);

    // Install through the real CLI binary (default --fail-on block).
    let out = wt_radar(&["hook", "install", "--path", &main_str]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let content = std::fs::read_to_string(&loc.hook_path).unwrap();
    assert!(content.starts_with("#!/bin/sh\n"), "content: {content}");
    assert!(content.contains(&render_managed_block(CliSeverity::Block)));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&loc.hook_path)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755, "hook mode {mode:o}");
    }

    let status = hook_status_json(&main);
    assert_eq!(status["installed"], Value::Bool(true));
    assert_eq!(status["fail_on"], Value::String("block".into()));
    assert_eq!(status["core_hooks_path"], Value::Bool(false));
    assert_same_path(
        Path::new(status["hook_path"].as_str().unwrap()),
        &loc.hook_path,
    );

    let out = wt_radar(&["hook", "uninstall", "--path", &main_str]);
    assert!(out.status.success());
    assert!(!loc.hook_path.exists(), "pre-commit should be deleted");
    assert_eq!(
        hook_status_json(&main)["installed"],
        Value::Bool(false),
        "status after uninstall"
    );

    // Uninstalling again is a harmless no-op.
    assert_eq!(
        uninstall_hook(&loc.hook_path).unwrap(),
        UninstallOutcome::NotInstalled
    );
}

#[test]
fn existing_custom_hook_is_preserved_on_install_and_uninstall() {
    let (_tmp, main) = init_repo();
    let loc = resolve_hook_location(&main).unwrap();
    std::fs::create_dir_all(&loc.hooks_dir).unwrap();
    let original = "#!/bin/sh\n# team lint hook\necho \"running custom checks\"\n";
    std::fs::write(&loc.hook_path, original).unwrap();

    assert_eq!(
        install_hook(&loc.hook_path, CliSeverity::Block, false).unwrap(),
        InstallOutcome::Appended
    );
    let content = std::fs::read_to_string(&loc.hook_path).unwrap();
    assert!(content.starts_with(original), "user content kept first");
    assert!(content.ends_with(&render_managed_block(CliSeverity::Block)));
    assert_eq!(content.matches(HOOK_BEGIN_MARKER).count(), 1);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&loc.hook_path)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o755, 0o755, "appended hook must be executable");
    }

    let status = hook_status(&loc).unwrap();
    assert!(status.installed);
    assert!(status.hook_file_exists);
    assert_eq!(status.fail_on, Some(CliSeverity::Block));

    assert_eq!(
        uninstall_hook(&loc.hook_path).unwrap(),
        UninstallOutcome::RemovedBlock
    );
    let restored = std::fs::read_to_string(&loc.hook_path).unwrap();
    assert_eq!(restored, original, "user hook restored byte-for-byte");
    assert!(!restored.contains(HOOK_END_MARKER));
    assert!(!hook_status(&loc).unwrap().installed);
}

#[test]
fn reinstall_is_idempotent_and_force_updates_fail_on() {
    let (_tmp, main) = init_repo();
    let main_str = main.to_string_lossy().to_string();
    let loc = resolve_hook_location(&main).unwrap();

    assert_eq!(
        install_hook(&loc.hook_path, CliSeverity::Block, false).unwrap(),
        InstallOutcome::Created
    );
    let first = std::fs::read_to_string(&loc.hook_path).unwrap();

    // Re-install without --force (even with a different severity) is a no-op.
    assert_eq!(
        install_hook(&loc.hook_path, CliSeverity::Warn, false).unwrap(),
        InstallOutcome::AlreadyInstalled {
            fail_on: Some(CliSeverity::Block)
        }
    );
    assert_eq!(std::fs::read_to_string(&loc.hook_path).unwrap(), first);

    // --force via the CLI replaces the managed block: block -> warn.
    let out = wt_radar(&[
        "hook",
        "install",
        "--path",
        &main_str,
        "--fail-on",
        "warn",
        "--force",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let updated = std::fs::read_to_string(&loc.hook_path).unwrap();
    assert_eq!(updated.matches(HOOK_BEGIN_MARKER).count(), 1);
    assert_eq!(updated.matches(HOOK_END_MARKER).count(), 1);
    assert!(updated.contains("wt-radar status --fail-on warn || exit $?"));
    assert!(!updated.contains("--fail-on block"));

    let status = hook_status_json(&main);
    assert_eq!(status["installed"], Value::Bool(true));
    assert_eq!(status["fail_on"], Value::String("warn".into()));

    assert_eq!(
        install_hook(&loc.hook_path, CliSeverity::Info, true).unwrap(),
        InstallOutcome::Replaced {
            previous: Some(CliSeverity::Warn),
            current: CliSeverity::Info
        }
    );
}

#[test]
fn install_from_linked_worktree_targets_common_hooks_dir() {
    let (_tmp, main) = init_repo();
    let wt = add_worktree(&main, "agent-a");
    let wt_str = wt.to_string_lossy().to_string();

    let from_wt = resolve_hook_location(&wt).unwrap();
    let from_main = resolve_hook_location(&main).unwrap();
    assert!(!from_wt.core_hooks_path);
    assert_same_path(&from_wt.hooks_dir, &main.join(".git").join("hooks"));
    assert_eq!(canon(&from_wt.hooks_dir), canon(&from_main.hooks_dir));

    let out = wt_radar(&["hook", "install", "--path", &wt_str]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let shared = main.join(".git").join("hooks").join("pre-commit");
    assert!(shared.is_file(), "hook must land in the shared common dir");
    assert!(std::fs::read_to_string(&shared)
        .unwrap()
        .contains(HOOK_BEGIN_MARKER));

    // Visible as installed from both the linked worktree and the main worktree.
    assert_eq!(hook_status_json(&wt)["installed"], Value::Bool(true));
    assert_eq!(hook_status_json(&main)["installed"], Value::Bool(true));
}

#[test]
fn relative_core_hooks_path_is_honored_from_any_worktree() {
    let (_tmp, main) = init_repo();
    let wt = add_worktree(&main, "agent-b");
    run_git(&main, &["config", "core.hooksPath", ".githooks"]);

    let expected_dir = canon(&main).join(".githooks");
    for start in [&main, &wt] {
        let loc = resolve_hook_location(start).unwrap();
        assert!(
            loc.core_hooks_path,
            "core.hooksPath detected from {start:?}"
        );
        assert_eq!(canon(&loc.hooks_dir), expected_dir);
    }

    let loc = resolve_hook_location(&wt).unwrap();
    assert_eq!(
        install_hook(&loc.hook_path, CliSeverity::Block, false).unwrap(),
        InstallOutcome::Created
    );
    assert!(expected_dir.join("pre-commit").is_file());
    assert!(!main.join(".git").join("hooks").join("pre-commit").exists());

    let status = hook_status_json(&main);
    assert_eq!(status["installed"], Value::Bool(true));
    assert_eq!(status["core_hooks_path"], Value::Bool(true));
}

#[test]
fn absolute_core_hooks_path_is_honored() {
    let (tmp, main) = init_repo();
    let custom = tmp.path().join("shared-hooks");
    let custom_str = custom.to_string_lossy().replace('\\', "/");
    run_git(&main, &["config", "core.hooksPath", &custom_str]);

    let loc = resolve_hook_location(&main).unwrap();
    assert!(loc.core_hooks_path);
    install_hook(&loc.hook_path, CliSeverity::Warn, false).unwrap();
    assert!(custom.join("pre-commit").is_file());
    assert_same_path(&loc.hooks_dir, &custom);
    assert_eq!(hook_status(&loc).unwrap().fail_on, Some(CliSeverity::Warn));
}

/// Run the installed hook script exactly like Git would (cwd = worktree root).
#[cfg(unix)]
fn run_installed_hook(hook: &Path, cwd: &Path, skip: bool, socket: &Path) -> Output {
    let bin_dir = Path::new(WT_RADAR_BIN).parent().unwrap();
    let path_env = std::env::join_paths(std::iter::once(bin_dir.to_path_buf()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .unwrap();
    let mut cmd = Command::new("sh");
    cmd.arg(hook)
        .current_dir(cwd)
        .env("PATH", path_env)
        .env("WT_RADAR_SOCKET", socket)
        .env_remove("WT_RADAR_HUB_URL")
        .env_remove("WT_RADAR_SKIP_HOOK");
    if skip {
        cmd.env("WT_RADAR_SKIP_HOOK", "1");
    }
    cmd.output().expect("run installed pre-commit hook")
}

#[cfg(unix)]
#[test]
fn installed_hook_blocks_on_collision_and_honors_skip_env() {
    let (tmp, main) = init_repo();
    let wt = add_worktree(&main, "agent-c");
    let socket = tmp.path().join("no-daemon.sock");

    // Tier 4 critical asset collision: both worktrees edit Cargo.lock (uncommitted, on disk).
    std::fs::write(
        main.join("Cargo.lock"),
        "version = 3\n\n[[package]]\nname = \"fixture\"\nversion = \"0.2.0\"\n",
    )
    .unwrap();
    std::fs::write(
        wt.join("Cargo.lock"),
        "version = 3\n\n[[package]]\nname = \"fixture\"\nversion = \"0.3.0\"\n",
    )
    .unwrap();

    let loc = resolve_hook_location(&wt).unwrap();
    install_hook(&loc.hook_path, CliSeverity::Block, false).unwrap();

    let blocked = run_installed_hook(&loc.hook_path, &wt, false, &socket);
    assert!(
        !blocked.status.success(),
        "hook must fail on a block collision: stdout={} stderr={}",
        String::from_utf8_lossy(&blocked.stdout),
        String::from_utf8_lossy(&blocked.stderr)
    );
    assert_eq!(
        blocked.status.code(),
        Some(2),
        "propagates status exit code"
    );

    let skipped = run_installed_hook(&loc.hook_path, &wt, true, &socket);
    assert!(
        skipped.status.success(),
        "WT_RADAR_SKIP_HOOK=1 must bypass: stderr={}",
        String::from_utf8_lossy(&skipped.stderr)
    );
    assert!(skipped.stdout.is_empty(), "skip must not run wt-radar");

    // Real `git commit` invokes the hook from the shared hooks dir and is rejected.
    std::fs::write(wt.join("notes.txt"), "agent notes\n").unwrap();
    run_git(&wt, &["add", "notes.txt"]);
    let bin_dir = Path::new(WT_RADAR_BIN).parent().unwrap();
    let path_env = std::env::join_paths(std::iter::once(bin_dir.to_path_buf()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .unwrap();
    let commit = |skip: bool| {
        let mut cmd = Command::new("git");
        cmd.args(["commit", "-m", "agent change"])
            .current_dir(&wt)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("PATH", &path_env)
            .env("WT_RADAR_SOCKET", &socket)
            .env_remove("WT_RADAR_HUB_URL")
            .env_remove("WT_RADAR_SKIP_HOOK");
        if skip {
            cmd.env("WT_RADAR_SKIP_HOOK", "1");
        }
        cmd.output().expect("spawn git commit")
    };
    let rejected = commit(false);
    assert!(
        !rejected.status.success(),
        "git commit must be rejected by the wt-radar hook"
    );
    let accepted = commit(true);
    assert!(
        accepted.status.success(),
        "git commit with WT_RADAR_SKIP_HOOK=1 must succeed: {}",
        String::from_utf8_lossy(&accepted.stderr)
    );
}

#[cfg(unix)]
#[test]
fn installed_hook_passes_without_collisions() {
    let (tmp, main) = init_repo();
    let socket = tmp.path().join("no-daemon.sock");
    let loc = resolve_hook_location(&main).unwrap();
    install_hook(&loc.hook_path, CliSeverity::Block, false).unwrap();
    let out = run_installed_hook(&loc.hook_path, &main, false, &socket);
    assert!(
        out.status.success(),
        "clean repo must pass: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
