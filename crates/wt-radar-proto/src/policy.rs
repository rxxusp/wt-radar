//! `.wtradar.toml` Policy-as-Code configuration schema, built-in critical asset rules,
//! resource ceilings, and validation.

use std::sync::OnceLock;

use globset::{Glob, GlobMatcher};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::domain::{normalize_rel_path, CollisionTier, Severity};

/// Default policy schema version.
pub const POLICY_SCHEMA_VERSION: u32 = 1;

/// Errors returned while parsing or validating `.wtradar.toml`.
#[derive(Debug, Error)]
pub enum PolicyError {
    #[error("failed to parse .wtradar.toml: {0}")]
    TomlParse(#[from] toml::de::Error),
    #[error("failed to serialize .wtradar.toml: {0}")]
    TomlSerialize(#[from] toml::ser::Error),
    #[error("invalid glob pattern '{pattern}': {source}")]
    InvalidGlob {
        pattern: String,
        #[source]
        source: globset::Error,
    },
    #[error("policy validation error: {0}")]
    Validation(String),
}

/// Top-level `.wtradar.toml` Policy-as-Code configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PolicyConfig {
    pub version: u32,
    pub severity: SeverityPolicy,
    pub critical_assets: CriticalAssetsPolicy,
    pub watcher: WatcherPolicy,
    pub resources: ResourceLimits,
    pub hub: HubPolicy,
    pub ast: AstPolicy,
    pub hooks: HooksPolicy,
}

impl Default for PolicyConfig {
    fn default() -> Self {
        Self {
            version: POLICY_SCHEMA_VERSION,
            severity: SeverityPolicy::default(),
            critical_assets: CriticalAssetsPolicy::default(),
            watcher: WatcherPolicy::default(),
            resources: ResourceLimits::default(),
            hub: HubPolicy::default(),
            ast: AstPolicy::default(),
            hooks: HooksPolicy::default(),
        }
    }
}

/// Mapping from collision tiers to enforcement severities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SeverityPolicy {
    pub tier1_path: Severity,
    pub tier2_hunk: Severity,
    pub tier3_ast_semantic: Severity,
    pub tier4_critical_asset: Severity,
    /// Adjacent lines around a diff hunk considered a proximity collision.
    pub hunk_proximity_lines: u32,
}

impl Default for SeverityPolicy {
    fn default() -> Self {
        Self {
            tier1_path: Severity::Info,
            tier2_hunk: Severity::Warn,
            tier3_ast_semantic: Severity::Warn,
            tier4_critical_asset: Severity::Block,
            hunk_proximity_lines: 5,
        }
    }
}

/// A single protected glob rule triggering Tier 4 critical asset handling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtectedRule {
    pub id: String,
    pub pattern: String,
    #[serde(default = "default_block_severity")]
    pub severity: Severity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

fn default_block_severity() -> Severity {
    Severity::Block
}

/// Configuration for Tier 4 critical assets (lockfiles, DB migrations, IaC, schemas).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CriticalAssetsPolicy {
    pub enable_builtins: bool,
    pub protected_globs: Vec<ProtectedRule>,
}

impl Default for CriticalAssetsPolicy {
    fn default() -> Self {
        Self {
            enable_builtins: true,
            protected_globs: Vec::new(),
        }
    }
}

impl CriticalAssetsPolicy {
    /// Built-in critical asset rules covering lockfiles, database migrations,
    /// IaC manifests, and wire/API schemas.
    pub fn builtin_rules() -> Vec<ProtectedRule> {
        let specs: &[(&str, &str, &str)] = &[
            // Lockfiles
            (
                "builtin:lockfile:cargo",
                "**/Cargo.lock",
                "Rust dependency lockfile",
            ),
            (
                "builtin:lockfile:npm",
                "**/package-lock.json",
                "npm dependency lockfile",
            ),
            (
                "builtin:lockfile:yarn",
                "**/yarn.lock",
                "Yarn dependency lockfile",
            ),
            (
                "builtin:lockfile:pnpm",
                "**/pnpm-lock.yaml",
                "pnpm dependency lockfile",
            ),
            (
                "builtin:lockfile:poetry",
                "**/poetry.lock",
                "Poetry dependency lockfile",
            ),
            (
                "builtin:lockfile:uv",
                "**/uv.lock",
                "uv dependency lockfile",
            ),
            (
                "builtin:lockfile:go",
                "**/go.sum",
                "Go module checksum lockfile",
            ),
            (
                "builtin:lockfile:gem",
                "**/Gemfile.lock",
                "Ruby Bundler lockfile",
            ),
            (
                "builtin:lockfile:composer",
                "**/composer.lock",
                "PHP Composer lockfile",
            ),
            (
                "builtin:lockfile:flake",
                "**/flake.lock",
                "Nix flake lockfile",
            ),
            // Database migrations & schemas
            (
                "builtin:migration:dir",
                "**/migrations/**",
                "Database migration directory",
            ),
            (
                "builtin:migration:prisma",
                "**/prisma/migrations/**",
                "Prisma database migration",
            ),
            (
                "builtin:migration:alembic",
                "**/alembic/versions/**",
                "Alembic database migration",
            ),
            (
                "builtin:migration:rails",
                "**/db/schema.rb",
                "Rails schema snapshot",
            ),
            // IaC & deployment manifests
            (
                "builtin:iac:terraform",
                "**/*.tf",
                "Terraform infrastructure definition",
            ),
            (
                "builtin:iac:tfvars",
                "**/*.tfvars",
                "Terraform variables file",
            ),
            (
                "builtin:iac:terragrunt",
                "**/terragrunt.hcl",
                "Terragrunt configuration",
            ),
            (
                "builtin:iac:helm-chart",
                "**/Chart.yaml",
                "Helm chart metadata",
            ),
            (
                "builtin:iac:helm-values",
                "**/helm/**/values*.yaml",
                "Helm values file",
            ),
            ("builtin:iac:k8s", "**/k8s/**/*.yaml", "Kubernetes manifest"),
            (
                "builtin:iac:dockerfile",
                "**/Dockerfile*",
                "Container image definition",
            ),
            (
                "builtin:iac:compose",
                "**/docker-compose*.y*ml",
                "Docker Compose manifest",
            ),
            // API & wire contracts
            (
                "builtin:schema:proto",
                "**/*.proto",
                "Protobuf wire contract",
            ),
            (
                "builtin:schema:openapi-yaml",
                "**/openapi*.yaml",
                "OpenAPI specification",
            ),
            (
                "builtin:schema:openapi-json",
                "**/openapi*.json",
                "OpenAPI specification",
            ),
            (
                "builtin:schema:graphql",
                "**/schema.graphql",
                "GraphQL schema",
            ),
        ];

        specs
            .iter()
            .map(|(id, pattern, reason)| ProtectedRule {
                id: (*id).to_string(),
                pattern: (*pattern).to_string(),
                severity: Severity::Block,
                reason: Some((*reason).to_string()),
            })
            .collect()
    }

    /// Returns custom protected rules followed by built-in rules (if enabled).
    /// Custom rules take precedence over built-ins when matching.
    pub fn effective_rules(&self) -> Vec<ProtectedRule> {
        let mut rules = self.protected_globs.clone();
        if self.enable_builtins {
            rules.extend(Self::builtin_rules());
        }
        rules
    }
}

/// Filesystem watcher debounce, burst-throttling, and ignore rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WatcherPolicy {
    pub debounce_ms: u64,
    pub max_burst_events: usize,
    pub burst_window_ms: u64,
    pub ignore_globs: Vec<String>,
}

impl Default for WatcherPolicy {
    fn default() -> Self {
        Self {
            debounce_ms: 150,
            max_burst_events: 256,
            burst_window_ms: 1_000,
            ignore_globs: vec![
                ".git/**".into(),
                "target/**".into(),
                "node_modules/**".into(),
                "dist/**".into(),
                "build/**".into(),
                ".wt-radar/**".into(),
                "*.swp".into(),
                ".DS_Store".into(),
            ],
        }
    }
}

/// Hard resource ceilings to guarantee a lightweight background daemon (<30 MB RSS, <1% CPU).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ResourceLimits {
    pub max_rss_mb: u32,
    pub max_cpu_percent: f32,
    pub max_tracked_files: usize,
    pub max_file_size_bytes: u64,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            max_rss_mb: 30,
            max_cpu_percent: 1.0,
            max_tracked_files: 10_000,
            max_file_size_bytes: 1_048_576,
        }
    }
}

/// Authentication configuration for connecting to `wt-radar-hub` (mTLS and/or OIDC).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HubAuthConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_cert_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_cert_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_key_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oidc_issuer_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oidc_audience: Option<String>,
    pub oidc_token_env_var: String,
}

impl Default for HubAuthConfig {
    fn default() -> Self {
        Self {
            ca_cert_path: None,
            client_cert_path: None,
            client_key_path: None,
            oidc_issuer_url: None,
            oidc_audience: None,
            oidc_token_env_var: "WT_RADAR_OIDC_TOKEN".into(),
        }
    }
}

/// Optional team synchronization hub connection and lease TTL parameters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HubPolicy {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// Ephemeral worktree lease TTL in seconds (default: 60s).
    pub lease_ttl_secs: u32,
    /// Heartbeat interval in seconds (must be strictly less than `lease_ttl_secs`).
    pub heartbeat_interval_secs: u32,
    pub reconnect_backoff_ms: u64,
    pub max_reconnect_backoff_ms: u64,
    pub salt_env_var: String,
    pub auth: HubAuthConfig,
}

impl Default for HubPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: None,
            lease_ttl_secs: 60,
            heartbeat_interval_secs: 20,
            reconnect_backoff_ms: 500,
            max_reconnect_backoff_ms: 30_000,
            salt_env_var: "WT_RADAR_SALT".into(),
            auth: HubAuthConfig::default(),
        }
    }
}

/// Per-language toggles for Tier 3 AST semantic analysis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AstLanguages {
    pub rust: bool,
    pub typescript: bool,
    pub javascript: bool,
    pub python: bool,
    pub go: bool,
    pub java: bool,
    pub kotlin: bool,
}

impl Default for AstLanguages {
    fn default() -> Self {
        Self {
            rust: true,
            typescript: true,
            javascript: true,
            python: true,
            go: true,
            java: true,
            kotlin: true,
        }
    }
}

/// Tier 3 AST analyzer settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AstPolicy {
    pub enabled: bool,
    pub languages: AstLanguages,
}

impl Default for AstPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            languages: AstLanguages::default(),
        }
    }
}

/// Git hook and CI gate enforcement behavior.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HooksPolicy {
    pub block_on_severity: Severity,
    pub allow_bypass_env: String,
}

impl Default for HooksPolicy {
    fn default() -> Self {
        Self {
            block_on_severity: Severity::Block,
            allow_bypass_env: "WT_RADAR_BYPASS".into(),
        }
    }
}

impl PolicyConfig {
    /// Parse a `.wtradar.toml` document and validate all fields and glob patterns.
    pub fn parse_toml(input: &str) -> Result<Self, PolicyError> {
        let cfg: Self = toml::from_str(input)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Serialize this policy configuration to TOML.
    pub fn to_toml(&self) -> Result<String, PolicyError> {
        Ok(toml::to_string_pretty(self)?)
    }

    /// Validate invariants and pre-check all glob patterns.
    pub fn validate(&self) -> Result<(), PolicyError> {
        if self.version == 0 {
            return Err(PolicyError::Validation("version must be >= 1".into()));
        }
        if self.resources.max_rss_mb == 0 {
            return Err(PolicyError::Validation(
                "resources.max_rss_mb must be > 0".into(),
            ));
        }
        if !(self.resources.max_cpu_percent > 0.0 && self.resources.max_cpu_percent <= 100.0) {
            return Err(PolicyError::Validation(
                "resources.max_cpu_percent must be in (0.0, 100.0]".into(),
            ));
        }
        if self.hub.lease_ttl_secs < 10 {
            return Err(PolicyError::Validation(
                "hub.lease_ttl_secs must be >= 10".into(),
            ));
        }
        if self.hub.heartbeat_interval_secs == 0
            || self.hub.heartbeat_interval_secs >= self.hub.lease_ttl_secs
        {
            return Err(PolicyError::Validation(
                "hub.heartbeat_interval_secs must be > 0 and < hub.lease_ttl_secs".into(),
            ));
        }
        if self.hub.enabled
            && self
                .hub
                .endpoint
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
        {
            return Err(PolicyError::Validation(
                "hub.endpoint is required when hub.enabled = true".into(),
            ));
        }
        if self.watcher.max_burst_events == 0 {
            return Err(PolicyError::Validation(
                "watcher.max_burst_events must be > 0".into(),
            ));
        }

        for rule in self.critical_assets.effective_rules() {
            compile_glob(&rule.pattern)?;
        }
        for pattern in &self.watcher.ignore_globs {
            compile_glob(pattern)?;
        }
        Ok(())
    }

    /// Resolve configured default severity for a collision tier.
    pub fn severity_for_tier(&self, tier: CollisionTier) -> Severity {
        match tier {
            CollisionTier::Tier1Path => self.severity.tier1_path,
            CollisionTier::Tier2Hunk => self.severity.tier2_hunk,
            CollisionTier::Tier3AstSemantic => self.severity.tier3_ast_semantic,
            CollisionTier::Tier4CriticalAsset => self.severity.tier4_critical_asset,
        }
    }

    /// Check if a repository-relative path matches any custom or built-in critical asset rule.
    pub fn matches_critical_asset(&self, rel_path: &str) -> Option<ProtectedRule> {
        let normalized = normalize_rel_path(rel_path);
        for rule in &self.critical_assets.protected_globs {
            if let Ok(matcher) = compile_glob(&rule.pattern) {
                if matcher.is_match(&normalized) {
                    return Some(rule.clone());
                }
            }
        }
        if self.critical_assets.enable_builtins {
            for (rule, matcher) in builtin_matchers() {
                if matcher.is_match(&normalized) {
                    return Some(rule.clone());
                }
            }
        }
        None
    }

    /// Check if a repository-relative path should be ignored by the watcher.
    pub fn is_ignored(&self, rel_path: &str) -> bool {
        let normalized = normalize_rel_path(rel_path);
        self.watcher.ignore_globs.iter().any(|pattern| {
            compile_glob(pattern)
                .map(|m| m.is_match(&normalized))
                .unwrap_or(false)
        })
    }
}

fn builtin_matchers() -> &'static [(ProtectedRule, GlobMatcher)] {
    static MATCHERS: OnceLock<Vec<(ProtectedRule, GlobMatcher)>> = OnceLock::new();
    MATCHERS.get_or_init(|| {
        CriticalAssetsPolicy::builtin_rules()
            .into_iter()
            .filter_map(|rule| {
                let matcher = compile_glob(&rule.pattern).ok()?;
                Some((rule, matcher))
            })
            .collect()
    })
}

fn compile_glob(pattern: &str) -> Result<GlobMatcher, PolicyError> {
    Glob::new(pattern)
        .map(|g| g.compile_matcher())
        .map_err(|source| PolicyError::InvalidGlob {
            pattern: pattern.to_string(),
            source,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy_is_valid_and_enforces_resource_ceilings() {
        let cfg = PolicyConfig::default();
        cfg.validate().expect("default policy must be valid");
        assert_eq!(cfg.resources.max_rss_mb, 30);
        assert!((cfg.resources.max_cpu_percent - 1.0).abs() < f32::EPSILON);
        assert_eq!(cfg.hub.lease_ttl_secs, 60);
        assert_eq!(cfg.hub.heartbeat_interval_secs, 20);
        assert_eq!(
            cfg.severity_for_tier(CollisionTier::Tier1Path),
            Severity::Info
        );
        assert_eq!(
            cfg.severity_for_tier(CollisionTier::Tier2Hunk),
            Severity::Warn
        );
        assert_eq!(
            cfg.severity_for_tier(CollisionTier::Tier3AstSemantic),
            Severity::Warn
        );
        assert_eq!(
            cfg.severity_for_tier(CollisionTier::Tier4CriticalAsset),
            Severity::Block
        );
    }

    #[test]
    fn builtin_critical_assets_match_lockfiles_migrations_and_iac() {
        let cfg = PolicyConfig::default();

        let lock = cfg
            .matches_critical_asset("Cargo.lock")
            .expect("Cargo.lock");
        assert_eq!(lock.id, "builtin:lockfile:cargo");
        assert_eq!(lock.severity, Severity::Block);

        assert!(cfg
            .matches_critical_asset("services/api/package-lock.json")
            .is_some());
        assert!(cfg
            .matches_critical_asset("db/migrations/001_init.sql")
            .is_some());
        assert!(cfg.matches_critical_asset("infra/prod/main.tf").is_some());
        assert!(cfg.matches_critical_asset("proto/wt_radar.proto").is_some());
        assert!(cfg.matches_critical_asset("src/utils/math.rs").is_none());
    }

    #[test]
    fn custom_protected_globs_override_builtins_and_ignore_globs_work() {
        let toml_doc = r#"
            version = 1

            [severity]
            tier1_path = "warn"
            tier4_critical_asset = "block"
            hunk_proximity_lines = 8

            [critical_assets]
            enable_builtins = true

            [[critical_assets.protected_globs]]
            id = "custom-cargo-lock"
            pattern = "Cargo.lock"
            severity = "warn"
            reason = "Downgraded during workspace refactor"

            [watcher]
            debounce_ms = 200
            ignore_globs = ["target/**", "generated/**"]

            [hub]
            enabled = true
            endpoint = "https://hub.example.internal:50051"
            lease_ttl_secs = 90
            heartbeat_interval_secs = 30
        "#;

        let cfg = PolicyConfig::parse_toml(toml_doc).expect("valid custom toml");
        assert_eq!(cfg.severity.hunk_proximity_lines, 8);
        assert_eq!(cfg.hub.lease_ttl_secs, 90);
        let matched = cfg.matches_critical_asset("Cargo.lock").unwrap();
        assert_eq!(matched.id, "custom-cargo-lock");
        assert_eq!(matched.severity, Severity::Warn);
        assert!(cfg.is_ignored("generated/client.ts"));
        assert!(!cfg.is_ignored("src/client.ts"));
    }

    #[test]
    fn rejects_invalid_hub_and_glob_configurations() {
        let missing_endpoint = r#"
            [hub]
            enabled = true
        "#;
        assert!(PolicyConfig::parse_toml(missing_endpoint).is_err());

        let bad_heartbeat = r#"
            [hub]
            lease_ttl_secs = 30
            heartbeat_interval_secs = 30
        "#;
        assert!(PolicyConfig::parse_toml(bad_heartbeat).is_err());

        let bad_glob = r#"
            [watcher]
            ignore_globs = ["[unclosed"]
        "#;
        assert!(PolicyConfig::parse_toml(bad_glob).is_err());
    }

    #[test]
    fn repo_root_example_wtradar_toml_is_valid() {
        let example = include_str!("../../../.wtradar.toml");
        let cfg = PolicyConfig::parse_toml(example).expect("root .wtradar.toml must parse cleanly");
        assert_eq!(cfg.version, 1);
        assert_eq!(cfg.resources.max_rss_mb, 30);
        assert!(cfg
            .matches_critical_asset("crates/wt-radar-proto/proto/wt_radar.proto")
            .is_some());

        // Roundtrip serialize -> parse preserves configuration.
        let serialized = cfg.to_toml().expect("serialize policy");
        let reparsed = PolicyConfig::parse_toml(&serialized).expect("reparse policy");
        assert_eq!(cfg, reparsed);
    }
}
