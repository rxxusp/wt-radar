//! Synthetic 100k-file monorepo metadata index and 20-worktree collision dataset generator.
//!
//! Stores fixed-size 32-byte keyed BLAKE3 digests in a flat sorted vector so indexing
//! 100,000 repository paths stays well within the `< 30 MB` RSS ceiling (~4 MB for 100k files).

use std::fmt::Write as _;

use wt_radar_proto::domain::{
    now_unix_ms, ChangeKind, FileChange, HashedSymbol, LineRange, SaltedHasher, SymbolKind,
    WorktreeState,
};

const KDF_CONTEXT: &str = "wt-radar v1 salted-hash key derivation";

/// Compact 40-byte metadata entry for a tracked file inside a 100k+ file monorepo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactFileEntry {
    /// Raw 256-bit keyed BLAKE3 digest of `path\0<normalized_rel_path>`.
    pub path_digest: [u8; 32],
    /// Repository service/package bucket identifier.
    pub package_id: u16,
    /// Bitmask flags (bit 0 = critical asset, bit 1 = AST-analyzable source file).
    pub flags: u8,
    /// Reserved alignment byte.
    pub _reserved: u8,
    /// File size estimate in bytes (capped to u32).
    pub approx_bytes: u32,
}

impl CompactFileEntry {
    pub const FLAG_CRITICAL_ASSET: u8 = 0b0000_0001;
    pub const FLAG_AST_SOURCE: u8 = 0b0000_0010;

    pub fn is_critical(&self) -> bool {
        (self.flags & Self::FLAG_CRITICAL_ASSET) != 0
    }
}

/// Compact, zero-code in-memory monorepo path index supporting O(log N) lookup
/// with ~40 bytes per tracked file (~4.0 MB for 100,000 files).
#[derive(Debug)]
pub struct MonorepoIndex {
    key: [u8; 32],
    entries: Vec<CompactFileEntry>,
    critical_count: usize,
}

impl MonorepoIndex {
    /// Build a synthetic `file_count`-file monorepo index using keyed BLAKE3 hashing.
    pub fn generate(file_count: usize, salt: &str) -> Self {
        let key = blake3::derive_key(KDF_CONTEXT, salt.as_bytes());
        let mut entries = Vec::with_capacity(file_count);
        let mut critical_count = 0usize;
        let mut path_buf = String::with_capacity(96);

        for idx in 0..file_count {
            path_buf.clear();
            let (pkg_id, flags) = write_synthetic_path(idx, &mut path_buf);
            if (flags & CompactFileEntry::FLAG_CRITICAL_ASSET) != 0 {
                critical_count += 1;
            }
            let digest = hash_path_raw(&key, path_buf.as_bytes());
            entries.push(CompactFileEntry {
                path_digest: digest,
                package_id: pkg_id,
                flags,
                _reserved: 0,
                approx_bytes: 512 + ((idx as u32 * 37) % 16_384),
            });
        }

        entries.sort_unstable_by_key(|e| e.path_digest);

        Self {
            key,
            entries,
            critical_count,
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn critical_count(&self) -> usize {
        self.critical_count
    }

    /// Approximate heap bytes owned by the flat index vector.
    pub fn index_heap_bytes(&self) -> usize {
        self.entries.capacity() * std::mem::size_of::<CompactFileEntry>()
    }

    /// Look up a relative path in O(log N) via binary search over 32-byte digests.
    pub fn lookup_path(&self, rel_path: &str) -> Option<&CompactFileEntry> {
        let digest = hash_path_raw(&self.key, rel_path.as_bytes());
        self.entries
            .binary_search_by_key(&digest, |e| e.path_digest)
            .ok()
            .map(|i| &self.entries[i])
    }
}

/// Compute a raw 32-byte domain-separated keyed BLAKE3 path digest matching `SaltedHasher::hash_path`.
#[inline]
pub fn hash_path_raw(key: &[u8; 32], normalized_rel_path: &[u8]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new_keyed(key);
    hasher.update(b"path\0");
    hasher.update(normalized_rel_path);
    *hasher.finalize().as_bytes()
}

/// Deterministically format synthetic monorepo paths without per-file heap allocations.
#[inline]
pub fn write_synthetic_path(idx: usize, out: &mut String) -> (u16, u8) {
    let pkg = (idx % 64) as u16;
    let module = (idx / 64) % 32;
    let file_num = idx / (64 * 32);

    // Every 500th file is a critical asset (lockfile, migration, IaC, or proto contract).
    if idx.is_multiple_of(500) {
        let kind = (idx / 500) % 4;
        match kind {
            0 => {
                let _ = write!(out, "services/svc-{pkg:02}/Cargo.lock");
            }
            1 => {
                let _ = write!(
                    out,
                    "services/svc-{pkg:02}/db/migrations/{file_num:04}_schema.sql"
                );
            }
            2 => {
                let _ = write!(out, "infra/svc-{pkg:02}/module-{module:02}/main.tf");
            }
            _ => {
                let _ = write!(out, "proto/svc-{pkg:02}/v1/service_{file_num:03}.proto");
            }
        }
        return (pkg, CompactFileEntry::FLAG_CRITICAL_ASSET);
    }

    let ext = match idx % 6 {
        0 => "rs",
        1 => "ts",
        2 => "py",
        3 => "go",
        4 => "java",
        _ => "cpp",
    };
    let _ = write!(
        out,
        "services/svc-{pkg:02}/src/mod_{module:02}/component_{file_num:04}.{ext}"
    );
    (pkg, CompactFileEntry::FLAG_AST_SOURCE)
}

/// Synthetic local worktree + `peer_count` concurrent peer worktrees containing
/// deterministic Tier 1 (path), Tier 2 (hunk), Tier 3 (AST semantic), and Tier 4 (critical asset)
/// collisions mixed with non-colliding files.
pub struct WorktreeScenario {
    pub local: WorktreeState,
    pub peers: Vec<WorktreeState>,
}

impl WorktreeScenario {
    /// Generate a realistic multi-worktree scenario (default: 1 local + 20 concurrent peers).
    pub fn generate(peer_count: usize, changes_per_worktree: usize, salt: &str) -> Self {
        let hasher = SaltedHasher::from_salt(salt);
        let repo_hash = hasher.hash_repo("git@github.com:acme/monorepo-100k.git");
        let ts = now_unix_ms();

        // Shared hotspot paths that trigger Tiers 1-4 across concurrent worktrees.
        let tier1_path = "services/svc-01/src/mod_01/router.rs";
        let tier2_path = "services/svc-02/src/mod_02/billing.ts";
        let tier3_path = "services/svc-03/src/mod_03/auth_service.rs";
        let tier4_path = "services/svc-00/Cargo.lock";
        let tier4_mig = "services/svc-01/db/migrations/0001_schema.sql";

        let shared_symbol_hash = hasher.hash_symbol(
            tier3_path,
            SymbolKind::Function,
            "auth::verify_session_token",
        );
        let sig_local = hasher
            .hash_signature("fn verify_session_token(tok: &str, aud: &str) -> Result<Claims>");
        let sig_remote =
            hasher.hash_signature("fn verify_session_token(tok: &str) -> Result<Claims>");

        let mut local_changes = vec![
            FileChange {
                path_hash: hasher.hash_path(tier1_path),
                local_path: Some(tier1_path.to_string()),
                kind: ChangeKind::Modified,
                hunks: vec![LineRange::new(10, 20)],
                symbols: vec![],
                is_critical_asset: false,
                critical_rule_id: None,
                modified_at_ms: ts,
            },
            FileChange {
                path_hash: hasher.hash_path(tier2_path),
                local_path: Some(tier2_path.to_string()),
                kind: ChangeKind::Modified,
                hunks: vec![LineRange::new(40, 65)],
                symbols: vec![],
                is_critical_asset: false,
                critical_rule_id: None,
                modified_at_ms: ts,
            },
            FileChange {
                path_hash: hasher.hash_path(tier3_path),
                local_path: Some(tier3_path.to_string()),
                kind: ChangeKind::Modified,
                hunks: vec![LineRange::new(100, 140)],
                symbols: vec![HashedSymbol {
                    symbol_hash: shared_symbol_hash.clone(),
                    kind: SymbolKind::Function,
                    range: LineRange::new(102, 138),
                    signature_hash: sig_local,
                    local_name: Some("auth::verify_session_token".into()),
                }],
                is_critical_asset: false,
                critical_rule_id: None,
                modified_at_ms: ts,
            },
            FileChange {
                path_hash: hasher.hash_path(tier4_path),
                local_path: Some(tier4_path.to_string()),
                kind: ChangeKind::Modified,
                hunks: vec![LineRange::new(1, 30)],
                symbols: vec![],
                is_critical_asset: true,
                critical_rule_id: Some("builtin:lockfile:cargo".into()),
                modified_at_ms: ts,
            },
            FileChange {
                path_hash: hasher.hash_path(tier4_mig),
                local_path: Some(tier4_mig.to_string()),
                kind: ChangeKind::Added,
                hunks: vec![LineRange::new(1, 25)],
                symbols: vec![],
                is_critical_asset: true,
                critical_rule_id: Some("builtin:migration:dir".into()),
                modified_at_ms: ts,
            },
        ];

        // Pad local worktree with non-colliding active edits.
        for i in local_changes.len()..changes_per_worktree {
            let p = format!("services/svc-10/src/mod_05/local_only_{i:03}.rs");
            local_changes.push(FileChange {
                path_hash: hasher.hash_path(&p),
                local_path: Some(p),
                kind: ChangeKind::Modified,
                hunks: vec![LineRange::new(15, 30)],
                symbols: vec![],
                is_critical_asset: false,
                critical_rule_id: None,
                modified_at_ms: ts,
            });
        }

        let local = WorktreeState {
            worktree_id: "wt-local-main".into(),
            repo_hash: repo_hash.clone(),
            branch_hash: hasher.hash_branch("feat/local-refactor"),
            local_branch: Some("feat/local-refactor".into()),
            local_root: Some("/workspace/monorepo".into()),
            developer_id: "dev-local".into(),
            agent_id: Some("agent-primary".into()),
            base_commit_hash: "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678".into(),
            changes: local_changes,
            updated_at_ms: ts,
            lease_ttl_secs: 60,
        };

        let mut peers = Vec::with_capacity(peer_count);
        for p_idx in 0..peer_count {
            let mut changes = Vec::with_capacity(changes_per_worktree);

            // Inject realistic collisions across the first 4 peers to exercise all 4 tiers.
            match p_idx {
                0 => {
                    // Tier 1 path collision (disjoint hunks, far apart)
                    changes.push(FileChange {
                        path_hash: hasher.hash_path(tier1_path),
                        local_path: None,
                        kind: ChangeKind::Modified,
                        hunks: vec![LineRange::new(300, 320)],
                        symbols: vec![],
                        is_critical_asset: false,
                        critical_rule_id: None,
                        modified_at_ms: ts,
                    });
                }
                1 => {
                    // Tier 2 hunk overlap
                    changes.push(FileChange {
                        path_hash: hasher.hash_path(tier2_path),
                        local_path: None,
                        kind: ChangeKind::Modified,
                        hunks: vec![LineRange::new(55, 80)],
                        symbols: vec![],
                        is_critical_asset: false,
                        critical_rule_id: None,
                        modified_at_ms: ts,
                    });
                }
                2 => {
                    // Tier 3 AST semantic symbol collision
                    changes.push(FileChange {
                        path_hash: hasher.hash_path(tier3_path),
                        local_path: None,
                        kind: ChangeKind::Modified,
                        hunks: vec![LineRange::new(200, 220)],
                        symbols: vec![HashedSymbol {
                            symbol_hash: shared_symbol_hash.clone(),
                            kind: SymbolKind::Function,
                            range: LineRange::new(205, 215),
                            signature_hash: sig_remote.clone(),
                            local_name: None,
                        }],
                        is_critical_asset: false,
                        critical_rule_id: None,
                        modified_at_ms: ts,
                    });
                }
                3 => {
                    // Tier 4 critical asset collisions
                    changes.push(FileChange {
                        path_hash: hasher.hash_path(tier4_path),
                        local_path: None,
                        kind: ChangeKind::Modified,
                        hunks: vec![LineRange::new(400, 420)],
                        symbols: vec![],
                        is_critical_asset: true,
                        critical_rule_id: Some("builtin:lockfile:cargo".into()),
                        modified_at_ms: ts,
                    });
                    changes.push(FileChange {
                        path_hash: hasher.hash_path(tier4_mig),
                        local_path: None,
                        kind: ChangeKind::Added,
                        hunks: vec![LineRange::new(1, 18)],
                        symbols: vec![],
                        is_critical_asset: true,
                        critical_rule_id: Some("builtin:migration:dir".into()),
                        modified_at_ms: ts,
                    });
                }
                _ => {}
            }

            while changes.len() < changes_per_worktree {
                let c_idx = changes.len();
                let rel = format!(
                    "services/svc-{:02}/src/mod_{:02}/peer_{p_idx:02}_{c_idx:03}.ts",
                    p_idx % 64,
                    c_idx % 32
                );
                changes.push(FileChange {
                    path_hash: hasher.hash_path(&rel),
                    local_path: None,
                    kind: ChangeKind::Modified,
                    hunks: vec![LineRange::new(
                        10 + (c_idx as u32 * 5),
                        25 + (c_idx as u32 * 5),
                    )],
                    symbols: vec![],
                    is_critical_asset: false,
                    critical_rule_id: None,
                    modified_at_ms: ts,
                });
            }

            peers.push(WorktreeState {
                worktree_id: format!("wt-peer-{p_idx:02}"),
                repo_hash: repo_hash.clone(),
                branch_hash: hasher.hash_branch(&format!("feat/peer-{p_idx:02}")),
                local_branch: None,
                local_root: None,
                developer_id: format!("dev-{:02}", p_idx + 1),
                agent_id: (p_idx % 2 == 0).then(|| format!("agent-{p_idx:02}")),
                base_commit_hash: "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678".into(),
                changes,
                updated_at_ms: ts,
                lease_ttl_secs: 60,
            });
        }

        Self { local, peers }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monorepo_index_matches_salted_hasher_and_stays_compact() {
        let salt = "bench-unit-salt";
        let idx = MonorepoIndex::generate(2_000, salt);
        assert_eq!(idx.len(), 2_000);
        assert_eq!(idx.critical_count(), 4);
        assert_eq!(std::mem::size_of::<CompactFileEntry>(), 40);

        let mut sample = String::new();
        write_synthetic_path(0, &mut sample);
        assert_eq!(sample, "services/svc-00/Cargo.lock");
        let found = idx.lookup_path(&sample).expect("path 0 must be indexed");
        assert!(found.is_critical());

        // Verify raw digest hex matches SaltedHasher::hash_path exactly.
        let hasher = SaltedHasher::from_salt(salt);
        let expected_hex = hasher.hash_path(&sample);
        let raw_hex: String = found
            .path_digest
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(raw_hex, expected_hex);
    }
}
