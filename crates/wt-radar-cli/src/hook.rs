//! Opt-in Git `pre-commit` hook manager (`wt-radar hook install | uninstall | status`).
//!
//! The hook location is resolved in pure Rust via `gix` (no `git` subprocesses): Git config
//! `core.hooksPath` is honored when set, otherwise the shared `<common-dir>/hooks` directory is
//! used so installing from any linked worktree protects every worktree of the repository.
//!
//! wt-radar only ever owns a clearly delimited managed block inside `pre-commit`; any existing
//! user hook content is preserved on install and left intact on uninstall.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result};
use serde::Serialize;

use crate::cli::{CliSeverity, HookCommand, HookInstallArgs, HookPathArgs, HookStatusArgs};

/// First line of the managed wt-radar block inside `pre-commit`.
pub const HOOK_BEGIN_MARKER: &str = "# BEGIN wt-radar pre-commit hook";
/// Last line of the managed wt-radar block inside `pre-commit`.
pub const HOOK_END_MARKER: &str = "# END wt-radar pre-commit hook";
/// Environment variable that skips the managed block when set to `1`.
pub const HOOK_SKIP_ENV: &str = "WT_RADAR_SKIP_HOOK";
/// Hook file name managed by wt-radar.
pub const PRE_COMMIT_HOOK_NAME: &str = "pre-commit";

const SHEBANG: &str = "#!/bin/sh";

/// Resolved `pre-commit` hook location.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HookLocation {
    /// Hooks directory (from `core.hooksPath` or `<common-dir>/hooks`).
    pub hooks_dir: PathBuf,
    /// Full path to the `pre-commit` hook file.
    pub hook_path: PathBuf,
    /// `true` when `core.hooksPath` is configured and honored.
    pub core_hooks_path: bool,
}

/// Resolve the shared `pre-commit` hook path for the repository enclosing `path`.
pub fn resolve_hook_location(path: &Path) -> Result<HookLocation> {
    let loc = wt_radar_core::resolve_hooks_dir(path)
        .with_context(|| format!("failed to discover Git repository at {}", path.display()))?;
    Ok(HookLocation {
        hook_path: loc.hooks_dir.join(PRE_COMMIT_HOOK_NAME),
        hooks_dir: loc.hooks_dir,
        core_hooks_path: loc.from_core_hooks_path,
    })
}

/// Render the managed wt-radar block (always terminated by a newline).
pub fn render_managed_block(fail_on: CliSeverity) -> String {
    format!(
        "{HOOK_BEGIN_MARKER}\n\
         if [ \"${{{HOOK_SKIP_ENV}:-0}}\" != \"1\" ]; then\n\
         \x20 wt-radar status --fail-on {fail_on} || exit $?\n\
         fi\n\
         {HOOK_END_MARKER}\n"
    )
}

/// Byte span of the managed block inside a hook script.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BlockSpan {
    /// Byte offset of the start of the BEGIN marker line.
    start: usize,
    /// Byte offset just past the END marker line (including its line terminator, if any).
    end: usize,
}

/// Locate the managed block (BEGIN marker line through END marker line).
fn find_managed_block(content: &str) -> Option<BlockSpan> {
    let mut offset = 0usize;
    let mut start: Option<usize> = None;
    for line in content.split_inclusive('\n') {
        let trimmed = line.trim();
        match start {
            None if trimmed == HOOK_BEGIN_MARKER => start = Some(offset),
            Some(s) if trimmed == HOOK_END_MARKER => {
                return Some(BlockSpan {
                    start: s,
                    end: offset + line.len(),
                });
            }
            _ => {}
        }
        offset += line.len();
    }
    None
}

/// Parse the configured `--fail-on` severity from the managed block in `content`.
pub fn parse_fail_on(content: &str) -> Option<CliSeverity> {
    let span = find_managed_block(content)?;
    content[span.start..span.end].lines().find_map(|line| {
        let (_, rest) = line.split_once("--fail-on")?;
        let value = rest
            .trim_start_matches(['=', ' ', '\t'])
            .split(|c: char| c.is_whitespace() || c == '|' || c == ';')
            .next()?;
        CliSeverity::parse(value)
    })
}

/// Whether `content` contains the managed wt-radar block.
pub fn has_managed_block(content: &str) -> bool {
    find_managed_block(content).is_some()
}

/// Result of [`install_hook`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallOutcome {
    /// A brand-new `pre-commit` file was created.
    Created,
    /// The managed block was appended to an existing user hook.
    Appended,
    /// The managed block already existed and was left untouched (no `--force`).
    AlreadyInstalled { fail_on: Option<CliSeverity> },
    /// The existing managed block was replaced (`--force`).
    Replaced {
        previous: Option<CliSeverity>,
        current: CliSeverity,
    },
}

/// Install (create, append, or replace) the managed block in the hook file at `hook_path`.
pub fn install_hook(hook_path: &Path, fail_on: CliSeverity, force: bool) -> Result<InstallOutcome> {
    let block = render_managed_block(fail_on);

    if !hook_path.exists() {
        if let Some(parent) = hook_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create hooks dir {}", parent.display()))?;
        }
        write_hook(hook_path, &format!("{SHEBANG}\n\n{block}"))?;
        return Ok(InstallOutcome::Created);
    }

    let existing = std::fs::read_to_string(hook_path)
        .with_context(|| format!("failed to read {}", hook_path.display()))?;

    if let Some(span) = find_managed_block(&existing) {
        let previous = parse_fail_on(&existing);
        if !force {
            ensure_executable(hook_path)?;
            return Ok(InstallOutcome::AlreadyInstalled { fail_on: previous });
        }
        let mut updated = String::with_capacity(existing.len() + block.len());
        updated.push_str(&existing[..span.start]);
        updated.push_str(&block);
        updated.push_str(&existing[span.end..]);
        write_hook(hook_path, &updated)?;
        return Ok(InstallOutcome::Replaced {
            previous,
            current: fail_on,
        });
    }

    let mut updated = existing.clone();
    if updated.trim().is_empty() {
        updated = format!("{SHEBANG}\n");
    } else if !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push('\n');
    updated.push_str(&block);
    write_hook(hook_path, &updated)?;
    Ok(InstallOutcome::Appended)
}

/// Result of [`uninstall_hook`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UninstallOutcome {
    /// No `pre-commit` file or no managed block was found.
    NotInstalled,
    /// Only the managed block remained, so the `pre-commit` file was deleted.
    RemovedFile,
    /// The managed block was removed; remaining user hook content was written back intact.
    RemovedBlock,
}

/// Remove ONLY the managed block from the hook file at `hook_path`.
pub fn uninstall_hook(hook_path: &Path) -> Result<UninstallOutcome> {
    if !hook_path.exists() {
        return Ok(UninstallOutcome::NotInstalled);
    }
    let existing = std::fs::read_to_string(hook_path)
        .with_context(|| format!("failed to read {}", hook_path.display()))?;
    let Some(span) = find_managed_block(&existing) else {
        return Ok(UninstallOutcome::NotInstalled);
    };

    let mut prefix = &existing[..span.start];
    // Drop the single blank separator line added when the block was appended.
    if prefix.ends_with("\n\n") {
        prefix = &prefix[..prefix.len() - 1];
    }
    let remaining = format!("{prefix}{}", &existing[span.end..]);

    if is_effectively_empty(&remaining) {
        std::fs::remove_file(hook_path)
            .with_context(|| format!("failed to remove {}", hook_path.display()))?;
        return Ok(UninstallOutcome::RemovedFile);
    }

    std::fs::write(hook_path, remaining)
        .with_context(|| format!("failed to write {}", hook_path.display()))?;
    Ok(UninstallOutcome::RemovedBlock)
}

/// `true` when only blank lines and/or a bare shebang line remain.
fn is_effectively_empty(content: &str) -> bool {
    content.lines().all(|line| {
        let t = line.trim();
        t.is_empty() || t.starts_with("#!")
    })
}

/// Serializable hook status reported by `wt-radar hook status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HookStatus {
    /// Whether the managed wt-radar block is present in `pre-commit`.
    pub installed: bool,
    /// Resolved `pre-commit` hook path.
    pub hook_path: PathBuf,
    /// Resolved hooks directory.
    pub hooks_dir: PathBuf,
    /// Whether `core.hooksPath` is configured and honored.
    pub core_hooks_path: bool,
    /// Whether the `pre-commit` file exists at all (possibly without our block).
    pub hook_file_exists: bool,
    /// Configured `--fail-on` severity parsed from the managed block.
    pub fail_on: Option<CliSeverity>,
}

impl Serialize for CliSeverity {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// Inspect the hook file for `location`.
pub fn hook_status(location: &HookLocation) -> Result<HookStatus> {
    let hook_file_exists = location.hook_path.is_file();
    let content = if hook_file_exists {
        std::fs::read_to_string(&location.hook_path)
            .with_context(|| format!("failed to read {}", location.hook_path.display()))?
    } else {
        String::new()
    };
    let installed = has_managed_block(&content);
    Ok(HookStatus {
        installed,
        hook_path: location.hook_path.clone(),
        hooks_dir: location.hooks_dir.clone(),
        core_hooks_path: location.core_hooks_path,
        hook_file_exists,
        fail_on: if installed {
            parse_fail_on(&content)
        } else {
            None
        },
    })
}

fn write_hook(hook_path: &Path, content: &str) -> Result<()> {
    std::fs::write(hook_path, content)
        .with_context(|| format!("failed to write {}", hook_path.display()))?;
    ensure_executable(hook_path)
}

/// Ensure the hook is executable (`0o755` bits) on Unix; Git for Windows ignores the mode.
#[cfg(unix)]
fn ensure_executable(hook_path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(hook_path)
        .with_context(|| format!("failed to stat {}", hook_path.display()))?
        .permissions();
    let mode = perms.mode();
    if mode & 0o755 != 0o755 {
        perms.set_mode(mode | 0o755);
        std::fs::set_permissions(hook_path, perms)
            .with_context(|| format!("failed to chmod {}", hook_path.display()))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn ensure_executable(_hook_path: &Path) -> Result<()> {
    Ok(())
}

fn resolve_dir(path: Option<PathBuf>) -> PathBuf {
    path.unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

/// Execute a `wt-radar hook` subcommand, printing human-readable or JSON output.
pub fn run_hook_command(command: HookCommand) -> Result<ExitCode> {
    match command {
        HookCommand::Install(args) => cmd_install(args),
        HookCommand::Uninstall(args) => cmd_uninstall(args),
        HookCommand::Status(args) => cmd_status(args),
    }
}

fn cmd_install(args: HookInstallArgs) -> Result<ExitCode> {
    let location = resolve_hook_location(&resolve_dir(args.path))?;
    let path = location.hook_path.display();
    match install_hook(&location.hook_path, args.fail_on, args.force)? {
        InstallOutcome::Created => {
            println!(
                "✓ Installed wt-radar pre-commit hook at {path} (--fail-on {})",
                args.fail_on
            );
        }
        InstallOutcome::Appended => {
            println!(
                "✓ Appended wt-radar block to existing pre-commit hook at {path} (--fail-on {})",
                args.fail_on
            );
        }
        InstallOutcome::AlreadyInstalled { fail_on } => {
            let current = fail_on.map_or("unknown", CliSeverity::as_str);
            println!(
                "✓ wt-radar pre-commit hook already installed at {path} (--fail-on {current}); \
                 pass --force to replace it"
            );
        }
        InstallOutcome::Replaced { previous, current } => {
            let previous = previous.map_or("unknown", CliSeverity::as_str);
            println!(
                "✓ Updated wt-radar pre-commit hook at {path} (--fail-on {previous} → {current})"
            );
        }
    }
    println!("  Bypass once with {HOOK_SKIP_ENV}=1 git commit ... (or git commit --no-verify)");
    Ok(ExitCode::SUCCESS)
}

fn cmd_uninstall(args: HookPathArgs) -> Result<ExitCode> {
    let location = resolve_hook_location(&resolve_dir(args.path))?;
    let path = location.hook_path.display();
    match uninstall_hook(&location.hook_path)? {
        UninstallOutcome::NotInstalled => {
            println!("wt-radar pre-commit hook is not installed at {path}");
        }
        UninstallOutcome::RemovedFile => {
            println!("✓ Removed wt-radar pre-commit hook ({path} deleted; nothing else remained)");
        }
        UninstallOutcome::RemovedBlock => {
            println!("✓ Removed wt-radar block from {path} (existing hook content preserved)");
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_status(args: HookStatusArgs) -> Result<ExitCode> {
    let location = resolve_hook_location(&resolve_dir(args.path))?;
    let status = hook_status(&location)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&status)?);
    } else if status.installed {
        let fail_on = status.fail_on.map_or("unknown", CliSeverity::as_str);
        println!(
            "✓ wt-radar pre-commit hook installed at {} (--fail-on {fail_on})",
            status.hook_path.display()
        );
    } else {
        println!(
            "✗ wt-radar pre-commit hook not installed (would install at {})",
            status.hook_path.display()
        );
    }
    if !args.json && status.core_hooks_path {
        println!(
            "  core.hooksPath is set: using {}",
            status.hooks_dir.display()
        );
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_block_matches_documented_shape() {
        let block = render_managed_block(CliSeverity::Block);
        assert_eq!(
            block,
            "# BEGIN wt-radar pre-commit hook\n\
             if [ \"${WT_RADAR_SKIP_HOOK:-0}\" != \"1\" ]; then\n\
             \x20 wt-radar status --fail-on block || exit $?\n\
             fi\n\
             # END wt-radar pre-commit hook\n"
        );
        assert_eq!(parse_fail_on(&block), Some(CliSeverity::Block));
        assert_eq!(
            parse_fail_on(&render_managed_block(CliSeverity::Warn)),
            Some(CliSeverity::Warn)
        );
    }

    #[test]
    fn effectively_empty_detection() {
        assert!(is_effectively_empty("#!/bin/sh\n\n"));
        assert!(is_effectively_empty("\n  \n"));
        assert!(!is_effectively_empty("#!/bin/sh\nnpm test\n"));
        assert!(!is_effectively_empty("# comment\n"));
    }

    #[test]
    fn find_block_requires_both_markers() {
        assert!(find_managed_block(&format!("{HOOK_BEGIN_MARKER}\necho hi\n")).is_none());
        assert!(find_managed_block(&format!("{HOOK_END_MARKER}\n")).is_none());
        let content = format!("#!/bin/sh\n{}", render_managed_block(CliSeverity::Info));
        let span = find_managed_block(&content).unwrap();
        assert_eq!(span.start, "#!/bin/sh\n".len());
        assert_eq!(span.end, content.len());
    }
}
