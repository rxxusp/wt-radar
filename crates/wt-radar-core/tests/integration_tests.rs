//! End-to-end integration tests exercising real Git repositories with multiple
//! linked worktrees, pure-Rust `gix` discovery, `.gitignore` filtering, all 4
//! collision tiers (including all 6 AST language families), pre-edit `check_file`,
//! remote peer sync, and resource/burst AST degradation.

use std::path::Path;
use std::process::Command;

use tempfile::tempdir;
use wt_radar_core::{
    current_rss_bytes, load_policy, AdaptiveDebouncer, RadarEngine, ResourceGuard,
};
use wt_radar_proto::{
    ChangeKind, CollisionTier, FileChange, FsEvent, FsEventKind, FsWatcher, LineRange,
    MockFsWatcher, PolicyConfig, Severity, WorktreeState,
};

/// Helper using `git` ONLY for test fixture setup (never used by `wt-radar-core` itself!).
fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("spawn git for test fixture");
    assert!(
        out.status.success(),
        "git {:?} failed: stdout={}, stderr={}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_multi_worktree_repo() -> (
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let tmp = tempdir().unwrap();
    let main_dir = tmp.path().join("repo");
    let wt_a_dir = tmp.path().join("wt-agent-a");
    let wt_b_dir = tmp.path().join("wt-agent-b");

    std::fs::create_dir_all(main_dir.join("src")).unwrap();
    std::fs::create_dir_all(main_dir.join("db/migrations")).unwrap();

    run_git(&main_dir, &["init", "-b", "main"]);
    run_git(&main_dir, &["config", "user.name", "Test Dev"]);
    run_git(&main_dir, &["config", "user.email", "test@wt-radar.dev"]);

    // .gitignore to verify gix honors ignore rules
    std::fs::write(main_dir.join(".gitignore"), "*.log\nignored_dir/\n").unwrap();

    // Base files covering Tier 1, Tier 2, Tier 3 (6 languages), and Tier 4
    let readme = (1..=60)
        .map(|i| format!("Documentation line {i}"))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(main_dir.join("README.md"), readme).unwrap();

    let notes = (1..=30)
        .map(|i| format!("Note line {i}"))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(main_dir.join("notes.txt"), notes).unwrap();

    std::fs::write(
        main_dir.join("src/billing.rs"),
        "pub fn calculate_invoice(amount: u64) -> u64 {\n    amount * 100\n}\n",
    )
    .unwrap();
    std::fs::write(
        main_dir.join("src/checkout.rs"),
        "use crate::billing::calculate_invoice;\n\npub fn run_checkout(v: u64) -> u64 {\n    calculate_invoice(v)\n}\n",
    )
    .unwrap();

    std::fs::write(
        main_dir.join("src/api.ts"),
        "export function fetchAccount(id: string): string {\n  return id;\n}\n",
    )
    .unwrap();
    std::fs::write(
        main_dir.join("src/ui.ts"),
        "import { fetchAccount } from './api';\nexport function renderProfile(id: string) {\n  return fetchAccount(id);\n}\n",
    )
    .unwrap();

    std::fs::write(
        main_dir.join("src/model.py"),
        "def score_candidate(vec):\n    return sum(vec)\n",
    )
    .unwrap();
    std::fs::write(
        main_dir.join("src/router.go"),
        "package app\n\nfunc RouteOrder(id string) string {\n\treturn id\n}\n",
    )
    .unwrap();
    std::fs::write(
        main_dir.join("src/Service.java"),
        "public class Service {\n    public String loadUser(String id) {\n        return id;\n    }\n}\n",
    )
    .unwrap();
    std::fs::write(
        main_dir.join("src/engine.cpp"),
        "int computeHash(int seed) {\n    return seed * 31;\n}\n",
    )
    .unwrap();

    std::fs::write(main_dir.join("Cargo.lock"), "# lock v1\nversion = 3\n").unwrap();
    std::fs::write(
        main_dir.join("db/migrations/001.sql"),
        "CREATE TABLE users (id INT PRIMARY KEY);\n",
    )
    .unwrap();

    run_git(&main_dir, &["add", "."]);
    run_git(&main_dir, &["commit", "-m", "initial commit"]);

    // Create 2 linked worktrees on separate branches.
    run_git(
        &main_dir,
        &[
            "worktree",
            "add",
            "-b",
            "feat/agent-a",
            wt_a_dir.to_str().unwrap(),
        ],
    );
    run_git(
        &main_dir,
        &[
            "worktree",
            "add",
            "-b",
            "feat/agent-b",
            wt_b_dir.to_str().unwrap(),
        ],
    );

    (tmp, main_dir, wt_a_dir, wt_b_dir)
}

#[test]
fn real_git_multi_worktree_detects_all_four_tiers_and_respects_gitignore() {
    let (_tmp, main_dir, wt_a, wt_b) = init_multi_worktree_repo();

    // Ignored files in both worktrees MUST NOT produce collisions or tracked changes.
    std::fs::write(wt_a.join("debug.log"), "agent-a log\n").unwrap();
    std::fs::write(wt_b.join("debug.log"), "agent-b log\n").unwrap();
    std::fs::create_dir_all(wt_a.join("ignored_dir")).unwrap();
    std::fs::create_dir_all(wt_b.join("ignored_dir")).unwrap();
    std::fs::write(wt_a.join("ignored_dir/cache.bin"), "aaa").unwrap();
    std::fs::write(wt_b.join("ignored_dir/cache.bin"), "bbb").unwrap();

    // Tier 1 (Path only): disjoint lines far apart in README.md (line 2 vs line 58).
    let readme_a = std::fs::read_to_string(wt_a.join("README.md"))
        .unwrap()
        .replace("Documentation line 2", "Documentation line 2 edited by A");
    std::fs::write(wt_a.join("README.md"), readme_a).unwrap();
    let readme_b = std::fs::read_to_string(wt_b.join("README.md"))
        .unwrap()
        .replace("Documentation line 58", "Documentation line 58 edited by B");
    std::fs::write(wt_b.join("README.md"), readme_b).unwrap();

    // Tier 2 (Hunk overlap): both edit line 12 of notes.txt.
    let notes_a = std::fs::read_to_string(wt_a.join("notes.txt"))
        .unwrap()
        .replace("Note line 12", "Note line 12 updated by A");
    std::fs::write(wt_a.join("notes.txt"), notes_a).unwrap();
    let notes_b = std::fs::read_to_string(wt_b.join("notes.txt"))
        .unwrap()
        .replace("Note line 12", "Note line 12 updated by B");
    std::fs::write(wt_b.join("notes.txt"), notes_b).unwrap();

    // Tier 3 (AST Semantic cross-file):
    //   wt-a changes Rust signature `calculate_invoice` in src/billing.rs
    //   wt-b edits callsite in src/checkout.rs
    std::fs::write(
        wt_a.join("src/billing.rs"),
        "pub fn calculate_invoice(amount: u64, currency: &str) -> u64 {\n    amount * 100\n}\n",
    )
    .unwrap();
    std::fs::write(
        wt_b.join("src/checkout.rs"),
        "use crate::billing::calculate_invoice;\n\npub fn run_checkout(v: u64) -> u64 {\n    calculate_invoice(v + 1)\n}\n",
    )
    .unwrap();

    // Tier 3 (AST Semantic cross-file TypeScript):
    //   wt-a changes `fetchAccount` in src/api.ts
    //   wt-b edits callsite in src/ui.ts
    std::fs::write(
        wt_a.join("src/api.ts"),
        "export function fetchAccount(id: string, includeRoles: boolean): string {\n  return id;\n}\n",
    )
    .unwrap();
    std::fs::write(
        wt_b.join("src/ui.ts"),
        "import { fetchAccount } from './api';\nexport function renderProfile(id: string) {\n  return fetchAccount(id).toUpperCase();\n}\n",
    )
    .unwrap();

    // Tier 3 (AST Semantic same-file Python, Go, Java, C++):
    std::fs::write(
        wt_a.join("src/model.py"),
        "def score_candidate(vec, weight=1.0):\n    return sum(vec) * weight\n",
    )
    .unwrap();
    std::fs::write(
        wt_b.join("src/model.py"),
        "def score_candidate(vec):\n    return sum(vec) + 1\n",
    )
    .unwrap();

    std::fs::write(
        wt_a.join("src/router.go"),
        "package app\n\nfunc RouteOrder(id string, region string) string {\n\treturn id + region\n}\n",
    )
    .unwrap();
    std::fs::write(
        wt_b.join("src/router.go"),
        "package app\n\nfunc RouteOrder(id string) string {\n\treturn \"ord:\" + id\n}\n",
    )
    .unwrap();

    std::fs::write(
        wt_a.join("src/Service.java"),
        "public class Service {\n    public String loadUser(String id, boolean active) {\n        return id;\n    }\n}\n",
    )
    .unwrap();
    std::fs::write(
        wt_b.join("src/Service.java"),
        "public class Service {\n    public String loadUser(String id) {\n        return id.trim();\n    }\n}\n",
    )
    .unwrap();

    std::fs::write(
        wt_a.join("src/engine.cpp"),
        "int computeHash(int seed, int salt) {\n    return seed * 31 + salt;\n}\n",
    )
    .unwrap();
    std::fs::write(
        wt_b.join("src/engine.cpp"),
        "int computeHash(int seed) {\n    return seed * 37;\n}\n",
    )
    .unwrap();

    // Tier 4 (Critical Assets): Cargo.lock and db/migrations/001.sql
    std::fs::write(wt_a.join("Cargo.lock"), "# lock v1\nversion = 4\n").unwrap();
    std::fs::write(wt_b.join("Cargo.lock"), "# lock v1\nversion = 5\n").unwrap();
    std::fs::write(
        wt_a.join("db/migrations/001.sql"),
        "CREATE TABLE users (id INT PRIMARY KEY, email TEXT);\n",
    )
    .unwrap();
    std::fs::write(
        wt_b.join("db/migrations/001.sql"),
        "CREATE TABLE users (id INT PRIMARY KEY, phone TEXT);\n",
    )
    .unwrap();

    // Discover from inside linked worktree `wt_a` to test worktree-relative discovery!
    let engine = RadarEngine::discover(&wt_a).expect("discover engine from linked worktree");
    assert_eq!(engine.policy(), &load_policy(&main_dir).unwrap());
    assert_eq!(engine.repo_hash().len(), 64);

    let report = engine.scan_once().expect("scan_once");
    assert_eq!(
        report.worktrees.len(),
        3,
        "expected main + 2 linked worktrees"
    );
    assert!(!report.degraded_ast);

    // Ignored files must not appear in any worktree's changes.
    for wt in &report.worktrees {
        assert!(
            !wt.changes
                .iter()
                .any(|c| c.local_path.as_deref() == Some("debug.log")
                    || c.local_path.as_deref() == Some("ignored_dir/cache.bin")),
            ".gitignore entries must be excluded"
        );
    }

    // Verify Tier 1 on README.md
    let readme_ev = report
        .collisions
        .iter()
        .find(|e| e.local_path.as_deref() == Some("README.md"))
        .expect("Tier 1 collision on README.md");
    assert_eq!(readme_ev.tier, CollisionTier::Tier1Path);
    assert_eq!(readme_ev.severity, Severity::Info);

    // Verify Tier 2 on notes.txt
    let notes_ev = report
        .collisions
        .iter()
        .find(|e| e.local_path.as_deref() == Some("notes.txt"))
        .expect("Tier 2 collision on notes.txt");
    assert_eq!(notes_ev.tier, CollisionTier::Tier2Hunk);
    assert_eq!(notes_ev.severity, Severity::Warn);
    assert!(!notes_ev.overlapping_ranges.is_empty());

    // Verify Tier 3 cross-file Rust & TypeScript collisions
    assert!(
        report.collisions.iter().any(|e| {
            e.tier == CollisionTier::Tier3AstSemantic
                && (e.local_path.as_deref() == Some("src/billing.rs")
                    || e.local_path.as_deref() == Some("src/checkout.rs"))
                && !e.overlapping_symbol_hashes.is_empty()
        }),
        "expected Rust cross-file Tier 3 AST collision, got: {:#?}",
        report.collisions
    );
    assert!(
        report.collisions.iter().any(|e| {
            e.tier == CollisionTier::Tier3AstSemantic
                && (e.local_path.as_deref() == Some("src/api.ts")
                    || e.local_path.as_deref() == Some("src/ui.ts"))
                && !e.overlapping_symbol_hashes.is_empty()
        }),
        "expected TypeScript cross-file Tier 3 AST collision"
    );

    // Verify Tier 3 same-file Python, Go, Java, C++ collisions
    for lang_file in [
        "src/model.py",
        "src/router.go",
        "src/Service.java",
        "src/engine.cpp",
    ] {
        let ev = report
            .collisions
            .iter()
            .find(|e| e.local_path.as_deref() == Some(lang_file))
            .unwrap_or_else(|| panic!("expected collision on {lang_file}"));
        assert_eq!(
            ev.tier,
            CollisionTier::Tier3AstSemantic,
            "expected Tier 3 AST semantic collision on {lang_file}"
        );
        assert!(!ev.overlapping_symbol_hashes.is_empty());
    }

    // Verify Tier 4 on Cargo.lock & db/migrations/001.sql
    let cargo_ev = report
        .collisions
        .iter()
        .find(|e| e.local_path.as_deref() == Some("Cargo.lock"))
        .expect("Tier 4 collision on Cargo.lock");
    assert_eq!(cargo_ev.tier, CollisionTier::Tier4CriticalAsset);
    assert_eq!(cargo_ev.severity, Severity::Block);
    assert_eq!(cargo_ev.rule_id.as_deref(), Some("builtin:lockfile:cargo"));

    let mig_ev = report
        .collisions
        .iter()
        .find(|e| e.local_path.as_deref() == Some("db/migrations/001.sql"))
        .expect("Tier 4 collision on db/migrations/001.sql");
    assert_eq!(mig_ev.tier, CollisionTier::Tier4CriticalAsset);
    assert_eq!(mig_ev.severity, Severity::Block);
    assert_eq!(mig_ev.rule_id.as_deref(), Some("builtin:migration:dir"));

    // Verify pre-edit `check_file` from clean `main` worktree detects active edits in wt-a/wt-b.
    let main_engine = RadarEngine::discover(&main_dir).unwrap();
    let lock_checks = main_engine
        .check_file(&main_dir.join("Cargo.lock"), &[])
        .unwrap();
    assert!(!lock_checks.is_empty());
    assert_eq!(lock_checks[0].tier, CollisionTier::Tier4CriticalAsset);
    assert_eq!(lock_checks[0].severity, Severity::Block);
}

#[test]
fn scan_with_remote_detects_zero_code_peer_collisions_without_plaintext_paths() {
    let (_tmp, main_dir, _wt_a, _wt_b) = init_multi_worktree_repo();
    std::fs::write(
        main_dir.join("notes.txt"),
        "Note line 1\nNote line 2\nNote line 3 changed locally\n",
    )
    .unwrap();

    let engine = RadarEngine::discover(&main_dir).unwrap();
    let remote_peer = WorktreeState {
        worktree_id: "remote-wt-42".into(),
        repo_hash: engine.repo_hash().to_string(),
        branch_hash: engine.hasher().hash_branch("feat/remote-teammate"),
        local_branch: None, // stripped over protobuf wire!
        local_root: None,
        developer_id: "teammate@acme.dev".into(),
        agent_id: Some("claude-code".into()),
        base_commit_hash: "abc123".into(),
        changes: vec![FileChange {
            path_hash: engine.hasher().hash_path("notes.txt"),
            local_path: None, // stripped over protobuf wire!
            kind: ChangeKind::Modified,
            hunks: vec![LineRange::new(2, 4)],
            symbols: vec![],
            is_critical_asset: false,
            critical_rule_id: None,
            modified_at_ms: 1_700_000_000_000,
        }],
        updated_at_ms: 1_700_000_000_000,
        lease_ttl_secs: 60,
    };

    let report = engine.scan_with_remote(&[remote_peer]).unwrap();
    assert_eq!(report.collisions.len(), 1);
    let ev = &report.collisions[0];
    assert_eq!(ev.tier, CollisionTier::Tier2Hunk);
    assert_eq!(ev.remote_worktree_id, "remote-wt-42");
    assert_eq!(ev.remote_developer_id, "teammate@acme.dev");
    assert_eq!(ev.remote_agent_id.as_deref(), Some("claude-code"));
    // Local engine resolves `local_path` from its own local FileChange even though remote stripped it!
    assert_eq!(ev.local_path.as_deref(), Some("notes.txt"));
}

#[test]
fn burst_debouncer_and_resource_guard_degrade_ast_gracefully() {
    let (_tmp, main_dir, wt_a, wt_b) = init_multi_worktree_repo();
    std::fs::write(
        wt_a.join("src/model.py"),
        "def score_candidate(vec, x=1):\n    return sum(vec)\n",
    )
    .unwrap();
    std::fs::write(
        wt_b.join("src/model.py"),
        "def score_candidate(vec):\n    return sum(vec) + 2\n",
    )
    .unwrap();

    // Configure an aggressive burst policy to simulate `git rebase` shedding AST.
    let mut policy = PolicyConfig::default();
    policy.watcher.debounce_ms = 50;
    policy.watcher.max_burst_events = 5;
    policy.watcher.burst_window_ms = 500;

    let mut watcher = MockFsWatcher::new();
    watcher.watch(&main_dir).unwrap();
    for i in 0..8u64 {
        watcher.push_event(FsEvent {
            path: main_dir.join(format!("src/f{i}.rs")),
            kind: FsEventKind::Modified,
            timestamp_ms: 10_000 + i * 5,
        });
    }

    let mut debouncer = AdaptiveDebouncer::with_cooldown(&policy.watcher, 1_000).unwrap();
    debouncer.drain_from(&mut watcher, &main_dir);
    let batch = debouncer.flush(10_200).expect("burst batch");
    assert!(batch.degraded_ast);

    let engine = RadarEngine::with_policy(main_dir.clone(), policy).unwrap();
    let degraded_report = engine
        .scan_with_remote_and_degradation(&[], batch.degraded_ast)
        .unwrap();
    assert!(degraded_report.degraded_ast);

    // When AST is degraded, src/model.py gracefully falls back to Tier 2 Hunk instead of Tier 3 AST.
    let model_ev = degraded_report
        .collisions
        .iter()
        .find(|e| e.local_path.as_deref() == Some("src/model.py"))
        .expect("fallback Tier 2 collision on src/model.py");
    assert_eq!(model_ev.tier, CollisionTier::Tier2Hunk);

    // Confirm RSS measurement & resource guard integration.
    let guard = ResourceGuard::new(&engine.policy().resources);
    assert_eq!(guard.max_rss_bytes(), 30 * 1024 * 1024);
    let rss = current_rss_bytes();
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    assert!(rss > 0);
    let _ = rss;
}

#[test]
fn committed_branch_divergence_and_deletion_are_detected_against_merge_base() {
    let (_tmp, main_dir, wt_a, wt_b) = init_multi_worktree_repo();

    // Worktree A commits an edit to notes.txt (so wt_a working tree is clean, but diverged from main).
    let notes_a = std::fs::read_to_string(wt_a.join("notes.txt"))
        .unwrap()
        .replace("Note line 5", "Note line 5 committed on branch A");
    std::fs::write(wt_a.join("notes.txt"), notes_a).unwrap();
    run_git(&wt_a, &["add", "notes.txt"]);
    run_git(&wt_a, &["commit", "-m", "branch A edit"]);

    // Worktree B edits the same line uncommitted, AND deletes src/billing.rs while main edits it.
    let notes_b = std::fs::read_to_string(wt_b.join("notes.txt"))
        .unwrap()
        .replace("Note line 5", "Note line 5 uncommitted on branch B");
    std::fs::write(wt_b.join("notes.txt"), notes_b).unwrap();

    std::fs::remove_file(wt_b.join("src/billing.rs")).unwrap();
    std::fs::write(
        main_dir.join("src/billing.rs"),
        "pub fn calculate_invoice(amount: u64) -> u64 {\n    amount * 200\n}\n",
    )
    .unwrap();

    let engine = RadarEngine::discover(&main_dir).unwrap();
    let report = engine.scan_once().unwrap();

    // Committed branch A vs uncommitted branch B must collide at Tier 2 on notes.txt!
    let notes_ev = report
        .collisions
        .iter()
        .find(|e| e.local_path.as_deref() == Some("notes.txt"))
        .expect("committed branch divergence must collide on notes.txt");
    assert_eq!(notes_ev.tier, CollisionTier::Tier2Hunk);

    // Deleted src/billing.rs in wt_b vs modified src/billing.rs in main must collide!
    let del_ev = report
        .collisions
        .iter()
        .find(|e| e.local_path.as_deref() == Some("src/billing.rs"))
        .expect("deletion vs modification must collide on src/billing.rs");
    assert!(
        matches!(
            del_ev.tier,
            CollisionTier::Tier3AstSemantic | CollisionTier::Tier2Hunk | CollisionTier::Tier1Path
        ),
        "unexpected tier: {:?}",
        del_ev.tier
    );
}

#[test]
fn native_fs_watcher_watches_and_unwatches_real_directory() {
    use std::time::{Duration, Instant};
    use wt_radar_core::NativeFsWatcher;

    let dir = tempdir().unwrap();
    let mut watcher = NativeFsWatcher::new().expect("create NativeFsWatcher");
    watcher.watch(dir.path()).expect("watch tempdir");
    assert_eq!(watcher.watched_paths().len(), 1);

    let file = dir.path().join("touched.rs");
    std::fs::write(&file, "fn touched() {}\n").unwrap();

    // Poll briefly for OS FSEvents/inotify delivery.
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut received = false;
    while Instant::now() < deadline {
        if watcher.next_event().is_some() {
            received = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        received,
        "expected NativeFsWatcher to emit an event for newly written file"
    );

    watcher.unwatch(dir.path()).expect("unwatch tempdir");
    assert!(watcher.watched_paths().is_empty());
    assert!(watcher.unwatch(dir.path()).is_err());
}
