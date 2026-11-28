//! `.wtradar.toml` policy loader and deterministic salt resolution.

use std::io::ErrorKind;
use std::path::Path;

use wt_radar_proto::{PolicyConfig, SaltedHasher};

use crate::error::{CoreError, Result};

/// Default policy filename located at a repository root.
pub const POLICY_FILE_NAME: &str = ".wtradar.toml";

/// Load and validate `.wtradar.toml` from `repo_root`, falling back to
/// [`PolicyConfig::default()`] when the file does not exist.
pub fn load_policy(repo_root: &Path) -> Result<PolicyConfig> {
    let policy_path = repo_root.join(POLICY_FILE_NAME);
    match std::fs::read_to_string(&policy_path) {
        Ok(contents) => {
            let cfg = PolicyConfig::parse_toml(&contents)?;
            Ok(cfg)
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            let cfg = PolicyConfig::default();
            cfg.validate()?;
            Ok(cfg)
        }
        Err(err) => Err(CoreError::io(policy_path, err)),
    }
}

/// Resolve the hashing salt from the configured environment variable
/// (`policy.hub.salt_env_var`, defaulting to `WT_RADAR_SALT`), or derive a
/// deterministic local-only salt scoped to `repo_identifier`.
pub fn resolve_salt(policy: &PolicyConfig, repo_identifier: &str) -> String {
    if let Ok(env_salt) = std::env::var(&policy.hub.salt_env_var) {
        let trimmed = env_salt.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    format!("wt-radar-local-v1:{repo_identifier}")
}

/// Construct a [`SaltedHasher`] for `repo_identifier` using `policy`.
pub fn build_hasher(policy: &PolicyConfig, repo_identifier: &str) -> SaltedHasher {
    let salt = resolve_salt(policy, repo_identifier);
    SaltedHasher::from_salt(&salt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use wt_radar_proto::Severity;

    #[test]
    fn load_policy_falls_back_to_default_when_missing() {
        let dir = tempdir().unwrap();
        let cfg = load_policy(dir.path()).unwrap();
        assert_eq!(cfg, PolicyConfig::default());
    }

    #[test]
    fn load_policy_parses_and_validates_present_file() {
        let dir = tempdir().unwrap();
        std::fs::write(
            dir.path().join(POLICY_FILE_NAME),
            r#"
version = 1
[severity]
tier1_path = "warn"
hunk_proximity_lines = 10
[resources]
max_rss_mb = 48
"#,
        )
        .unwrap();

        let cfg = load_policy(dir.path()).unwrap();
        assert_eq!(cfg.severity.tier1_path, Severity::Warn);
        assert_eq!(cfg.severity.hunk_proximity_lines, 10);
        assert_eq!(cfg.resources.max_rss_mb, 48);
    }

    #[test]
    fn load_policy_rejects_invalid_toml() {
        let dir = tempdir().unwrap();
        std::fs::write(
            dir.path().join(POLICY_FILE_NAME),
            r#"
[hub]
enabled = true
"#,
        )
        .unwrap();

        let err = load_policy(dir.path()).unwrap_err();
        assert!(matches!(err, CoreError::Policy(_)));
    }
}
