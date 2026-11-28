//! Native OS filesystem watcher (`notify`) and adaptive burst debouncer.
//!
//! Protects the engine against high-churn events (`git rebase`, `git checkout`,
//! `npm install`, `cargo clean`) by shedding deep Tier 3 AST scans when event
//! velocity exceeds `PolicyConfig.watcher.max_burst_events` within
//! `PolicyConfig.watcher.burst_window_ms`, and recovering automatically after
//! cooldown.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};

use globset::{Glob, GlobSet, GlobSetBuilder};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use wt_radar_proto::{
    now_unix_ms, FsEvent, FsEventKind, FsWatcher, PolicyConfig, WatchError, WatcherPolicy,
};

use crate::error::Result;

/// Native OS-backed [`FsWatcher`] using `notify` (FSEvents on macOS, inotify on Linux,
/// ReadDirectoryChangesW on Windows).
pub struct NativeFsWatcher {
    watcher: RecommendedWatcher,
    rx: Receiver<FsEvent>,
    watched: HashSet<PathBuf>,
}

impl NativeFsWatcher {
    /// Create a new native filesystem watcher.
    pub fn new() -> std::result::Result<Self, WatchError> {
        let (tx, rx) = mpsc::channel::<FsEvent>();
        let watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            let Ok(event) = res else {
                return;
            };
            let kind = map_notify_kind(&event.kind);
            let Some(kind) = kind else {
                return;
            };
            let ts = now_unix_ms();
            for path in event.paths {
                let _ = tx.send(FsEvent {
                    path,
                    kind,
                    timestamp_ms: ts,
                });
            }
        })
        .map_err(|err| WatchError::WatchFailed {
            path: PathBuf::new(),
            reason: err.to_string(),
        })?;

        Ok(Self {
            watcher,
            rx,
            watched: HashSet::new(),
        })
    }
}

fn map_notify_kind(kind: &EventKind) -> Option<FsEventKind> {
    match kind {
        EventKind::Create(_) => Some(FsEventKind::Created),
        EventKind::Modify(notify::event::ModifyKind::Name(_)) => Some(FsEventKind::Renamed),
        EventKind::Modify(_) => Some(FsEventKind::Modified),
        EventKind::Remove(_) => Some(FsEventKind::Removed),
        EventKind::Any | EventKind::Other => Some(FsEventKind::Rescan),
        EventKind::Access(_) => None,
    }
}

impl FsWatcher for NativeFsWatcher {
    fn watch(&mut self, path: &Path) -> std::result::Result<(), WatchError> {
        self.watcher
            .watch(path, RecursiveMode::Recursive)
            .map_err(|err| WatchError::WatchFailed {
                path: path.to_path_buf(),
                reason: err.to_string(),
            })?;
        self.watched.insert(path.to_path_buf());
        Ok(())
    }

    fn unwatch(&mut self, path: &Path) -> std::result::Result<(), WatchError> {
        if !self.watched.contains(path) {
            return Err(WatchError::NotWatched(path.to_path_buf()));
        }
        self.watcher
            .unwatch(path)
            .map_err(|err| WatchError::WatchFailed {
                path: path.to_path_buf(),
                reason: err.to_string(),
            })?;
        self.watched.remove(path);
        Ok(())
    }

    fn next_event(&mut self) -> Option<FsEvent> {
        self.rx.try_recv().ok()
    }

    fn watched_paths(&self) -> Vec<PathBuf> {
        self.watched.iter().cloned().collect()
    }
}

/// A coalesced batch of filesystem events ready for scanning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DebouncedBatch {
    /// Coalesced non-ignored events (deduplicated per path).
    pub events: Vec<FsEvent>,
    /// `true` when burst protection is active and Tier 3 AST scans should be shed.
    pub degraded_ast: bool,
    /// `true` when a `.git/HEAD`, `.git/index`, or `.git/refs/**` transition occurred.
    pub git_state_changed: bool,
    /// Total number of non-ignored raw events absorbed into this batch.
    pub raw_event_count: usize,
}

/// Adaptive burst-aware filesystem event debouncer.
///
/// Tracks incoming event velocity over a rolling `burst_window_ms` window. When
/// event count reaches `max_burst_events`, switches into degraded AST mode until
/// `cooldown_ms` elapses without further burst spikes.
#[derive(Debug)]
pub struct AdaptiveDebouncer {
    debounce_ms: u64,
    max_burst_events: usize,
    burst_window_ms: u64,
    cooldown_ms: u64,
    ignore_set: GlobSet,
    pending: BTreeMap<PathBuf, FsEvent>,
    raw_batch_count: usize,
    git_state_changed: bool,
    last_event_ms: Option<u64>,
    burst_window: VecDeque<u64>,
    burst_until_ms: Option<u64>,
}

impl AdaptiveDebouncer {
    /// Construct a debouncer configured from [`PolicyConfig`].
    pub fn from_policy(policy: &PolicyConfig) -> Result<Self> {
        Self::new(&policy.watcher)
    }

    /// Construct a debouncer from [`WatcherPolicy`] with a default cooldown window
    /// derived from `burst_window_ms` and `debounce_ms`.
    pub fn new(watcher: &WatcherPolicy) -> Result<Self> {
        let default_cooldown = watcher
            .burst_window_ms
            .max(watcher.debounce_ms.saturating_mul(4))
            .max(500);
        Self::with_cooldown(watcher, default_cooldown)
    }

    /// Construct a debouncer with an explicit burst cooldown duration in milliseconds.
    pub fn with_cooldown(watcher: &WatcherPolicy, cooldown_ms: u64) -> Result<Self> {
        let mut builder = GlobSetBuilder::new();
        for pattern in &watcher.ignore_globs {
            let glob =
                Glob::new(pattern).map_err(|source| wt_radar_proto::PolicyError::InvalidGlob {
                    pattern: pattern.clone(),
                    source,
                })?;
            builder.add(glob);
        }
        let ignore_set =
            builder
                .build()
                .map_err(|source| wt_radar_proto::PolicyError::InvalidGlob {
                    pattern: "<globset>".into(),
                    source,
                })?;

        Ok(Self {
            debounce_ms: watcher.debounce_ms,
            max_burst_events: watcher.max_burst_events.max(1),
            burst_window_ms: watcher.burst_window_ms.max(1),
            cooldown_ms: cooldown_ms.max(1),
            ignore_set,
            pending: BTreeMap::new(),
            raw_batch_count: 0,
            git_state_changed: false,
            last_event_ms: None,
            burst_window: VecDeque::new(),
            burst_until_ms: None,
        })
    }

    /// Returns `true` if `rel_path` is a `.git` state transition file we intentionally observe
    /// (`HEAD`, `index`, `MERGE_HEAD`, `REBASE_HEAD`, `refs/**`, or linked worktree `HEAD`/`index`).
    pub fn is_git_state_path(rel_path: &str) -> bool {
        let norm = wt_radar_proto::domain::normalize_rel_path(rel_path);
        let Some(rest) = norm.strip_prefix(".git/") else {
            return false;
        };
        if matches!(rest, "HEAD" | "index" | "MERGE_HEAD" | "REBASE_HEAD") {
            return true;
        }
        if rest.starts_with("refs/") {
            return true;
        }
        if let Some(wt_rest) = rest.strip_prefix("worktrees/") {
            if let Some((_, file)) = wt_rest.split_once('/') {
                return matches!(file, "HEAD" | "index" | "MERGE_HEAD" | "REBASE_HEAD");
            }
        }
        false
    }

    /// Returns `true` if `rel_path` should be ignored (including `.git/**` internals
    /// other than git state transitions, plus `PolicyConfig.watcher.ignore_globs`).
    pub fn should_ignore(&self, rel_path: &str) -> bool {
        let norm = wt_radar_proto::domain::normalize_rel_path(rel_path);
        if Self::is_git_state_path(&norm) {
            return false;
        }
        if norm == ".git" || norm.starts_with(".git/") {
            return true;
        }
        self.ignore_set.is_match(&norm)
    }

    /// Ingest a single filesystem event relative to `repo_root`.
    /// Returns `true` if the event was accepted (not ignored).
    pub fn push(&mut self, event: FsEvent, repo_root: &Path) -> bool {
        let rel = event
            .path
            .strip_prefix(repo_root)
            .unwrap_or(event.path.as_path())
            .to_string_lossy()
            .into_owned();

        if self.should_ignore(&rel) {
            return false;
        }

        let ts = event.timestamp_ms;
        self.record_burst_sample(ts);

        if Self::is_git_state_path(&rel) {
            self.git_state_changed = true;
        }

        self.raw_batch_count += 1;
        self.last_event_ms = Some(self.last_event_ms.map_or(ts, |prev| prev.max(ts)));
        self.pending.insert(event.path.clone(), event);
        true
    }

    /// Drain all currently queued events from an [`FsWatcher`] into this debouncer.
    pub fn drain_from<W: FsWatcher>(&mut self, watcher: &mut W, repo_root: &Path) -> usize {
        let mut accepted = 0;
        while let Some(ev) = watcher.next_event() {
            if self.push(ev, repo_root) {
                accepted += 1;
            }
        }
        accepted
    }

    /// Whether deep AST scans are currently shed at timestamp `now_ms`.
    pub fn is_degraded_ast(&self, now_ms: u64) -> bool {
        self.burst_until_ms.is_some_and(|until| now_ms < until)
    }

    /// Effective debounce interval at `now_ms` (widened during active bursts to coalesce churn).
    pub fn effective_debounce_ms(&self, now_ms: u64) -> u64 {
        if self.is_degraded_ast(now_ms) {
            self.debounce_ms.saturating_mul(2).max(self.debounce_ms)
        } else {
            self.debounce_ms
        }
    }

    /// Returns a [`DebouncedBatch`] if pending events have quieted past the effective
    /// debounce window by `now_ms`. Also clears expired burst state cleanly.
    pub fn flush(&mut self, now_ms: u64) -> Option<DebouncedBatch> {
        self.prune_burst_window(now_ms);
        if let Some(until) = self.burst_until_ms {
            if now_ms >= until {
                self.burst_until_ms = None;
            }
        }

        let last_ts = self.last_event_ms?;
        let wait_ms = self.effective_debounce_ms(now_ms);
        if now_ms.saturating_sub(last_ts) < wait_ms {
            return None;
        }

        let degraded_ast = self.is_degraded_ast(now_ms);
        let events = std::mem::take(&mut self.pending).into_values().collect();
        let raw_event_count = std::mem::take(&mut self.raw_batch_count);
        let git_state_changed = std::mem::take(&mut self.git_state_changed);
        self.last_event_ms = None;

        Some(DebouncedBatch {
            events,
            degraded_ast,
            git_state_changed,
            raw_event_count,
        })
    }

    /// Number of distinct paths waiting to be flushed.
    pub fn pending_paths(&self) -> usize {
        self.pending.len()
    }

    fn record_burst_sample(&mut self, ts: u64) {
        self.burst_window.push_back(ts);
        self.prune_burst_window(ts);

        if self.burst_window.len() >= self.max_burst_events {
            let until = ts.saturating_add(self.cooldown_ms);
            self.burst_until_ms = Some(self.burst_until_ms.map_or(until, |prev| prev.max(until)));
        }
    }

    fn prune_burst_window(&mut self, now_ms: u64) {
        let cutoff = now_ms.saturating_sub(self.burst_window_ms);
        while let Some(&front) = self.burst_window.front() {
            if front < cutoff {
                self.burst_window.pop_front();
            } else {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wt_radar_proto::MockFsWatcher;

    fn test_policy() -> PolicyConfig {
        let mut policy = PolicyConfig::default();
        policy.watcher.debounce_ms = 100;
        policy.watcher.max_burst_events = 10;
        policy.watcher.burst_window_ms = 1_000;
        policy
    }

    #[test]
    fn debouncer_ignores_git_internals_and_globs_but_keeps_git_state_transitions() {
        let policy = test_policy();
        let debouncer = AdaptiveDebouncer::from_policy(&policy).unwrap();

        assert!(debouncer.should_ignore(".git/objects/ab/123456"));
        assert!(debouncer.should_ignore(".git/logs/HEAD"));
        assert!(debouncer.should_ignore("target/debug/wt-radar"));
        assert!(debouncer.should_ignore("node_modules/react/index.js"));
        assert!(debouncer.should_ignore(".DS_Store"));

        assert!(!debouncer.should_ignore(".git/HEAD"));
        assert!(!debouncer.should_ignore(".git/index"));
        assert!(!debouncer.should_ignore(".git/refs/heads/main"));
        assert!(!debouncer.should_ignore(".git/worktrees/agent-a/HEAD"));
        assert!(!debouncer.should_ignore("src/lib.rs"));
    }

    #[test]
    fn adaptive_debouncer_sheds_ast_on_burst_and_recovers_after_cooldown() {
        let policy = test_policy();
        let mut debouncer = AdaptiveDebouncer::with_cooldown(&policy.watcher, 1_500).unwrap();
        let mut watcher = MockFsWatcher::new();
        let root = PathBuf::from("/repo");
        watcher.watch(&root).unwrap();

        // Normal single edit: not degraded.
        watcher.push_event(FsEvent {
            path: root.join("src/lib.rs"),
            kind: FsEventKind::Modified,
            timestamp_ms: 1_000,
        });
        assert_eq!(debouncer.drain_from(&mut watcher, &root), 1);
        assert!(debouncer.flush(1_050).is_none()); // still inside 100ms debounce
        let batch = debouncer.flush(1_150).expect("should flush after debounce");
        assert!(!batch.degraded_ast);
        assert_eq!(batch.events.len(), 1);
        assert!(!batch.git_state_changed);

        // Simulate high-churn burst (e.g., git rebase / npm install): 15 events in 50ms.
        for i in 0..15u64 {
            watcher.push_event(FsEvent {
                path: root.join(format!("src/file_{i}.rs")),
                kind: FsEventKind::Modified,
                timestamp_ms: 2_000 + i * 3,
            });
        }
        // Also include an ignored event and a git HEAD change.
        watcher.push_event(FsEvent {
            path: root.join(".git/objects/aa/bb"),
            kind: FsEventKind::Created,
            timestamp_ms: 2_050,
        });
        watcher.push_event(FsEvent {
            path: root.join(".git/HEAD"),
            kind: FsEventKind::Modified,
            timestamp_ms: 2_055,
        });

        let accepted = debouncer.drain_from(&mut watcher, &root);
        assert_eq!(accepted, 16); // 15 source files + .git/HEAD, object ignored
        assert!(debouncer.is_degraded_ast(2_100));

        // During burst, effective debounce is doubled (200ms).
        assert!(debouncer.flush(2_200).is_none());
        let burst_batch = debouncer.flush(2_300).expect("flush during burst cooldown");
        assert!(burst_batch.degraded_ast);
        assert!(burst_batch.git_state_changed);
        assert_eq!(burst_batch.events.len(), 16);

        // After cooldown (last burst sample at 2055 + 1500 = 3555), AST recovers cleanly.
        watcher.push_event(FsEvent {
            path: root.join("src/recovered.rs"),
            kind: FsEventKind::Modified,
            timestamp_ms: 4_000,
        });
        debouncer.drain_from(&mut watcher, &root);
        let recovered = debouncer.flush(4_150).expect("flush after cooldown");
        assert!(!recovered.degraded_ast);
        assert!(!debouncer.is_degraded_ast(4_150));
        assert_eq!(recovered.events.len(), 1);
    }
}
