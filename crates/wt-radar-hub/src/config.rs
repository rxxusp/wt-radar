//! CLI flags, environment variables (`WT_RADAR_HUB_*`), and configuration validation.

use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{Parser, ValueEnum};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Hub deployment mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HubMode {
    /// Single-node Team Box mode (zero external dependencies; memory or SQLite).
    Team,
    /// Multi-replica Fleet mode (Postgres/Redis state + Redis/NATS pub/sub).
    Fleet,
}

impl fmt::Display for HubMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Team => f.write_str("team"),
            Self::Fleet => f.write_str("fleet"),
        }
    }
}

/// Pluggable worktree lease & audit storage backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StorageBackend {
    Memory,
    Sqlite,
    Postgres,
    Redis,
}

impl fmt::Display for StorageBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Memory => f.write_str("memory"),
            Self::Sqlite => f.write_str("sqlite"),
            Self::Postgres => f.write_str("postgres"),
            Self::Redis => f.write_str("redis"),
        }
    }
}

/// Pluggable pub/sub event fan-out backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PubSubBackend {
    Memory,
    Redis,
    Nats,
}

impl fmt::Display for PubSubBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Memory => f.write_str("memory"),
            Self::Redis => f.write_str("redis"),
            Self::Nats => f.write_str("nats"),
        }
    }
}

/// gRPC authentication mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuthMode {
    /// Open local / Team Box mode without transport or token authentication.
    None,
    /// Mutual TLS requiring valid client certificates signed by `--tls-client-ca`.
    Mtls,
    /// OIDC / JWT bearer token validation via JWKS or HS256 shared secret.
    Oidc,
}

impl fmt::Display for AuthMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => f.write_str("none"),
            Self::Mtls => f.write_str("mtls"),
            Self::Oidc => f.write_str("oidc"),
        }
    }
}

/// Structured log output format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    Json,
    Pretty,
}

impl fmt::Display for LogFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json => f.write_str("json"),
            Self::Pretty => f.write_str("pretty"),
        }
    }
}

/// Configuration validation errors.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("invalid hub configuration: {0}")]
    Invalid(String),
}

/// Complete runtime configuration for `wt-radar-hub`.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "wt-radar-hub",
    version,
    about = "Self-hosted zero-code coordination hub for wt-radar"
)]
pub struct HubConfig {
    /// gRPC server listen address.
    #[arg(
        long,
        env = "WT_RADAR_HUB_GRPC_ADDR",
        default_value = "0.0.0.0:50051"
    )]
    pub grpc_addr: SocketAddr,

    /// HTTP observability & readiness API listen address.
    #[arg(
        long,
        env = "WT_RADAR_HUB_HTTP_ADDR",
        default_value = "0.0.0.0:9090"
    )]
    pub http_addr: SocketAddr,

    /// Hub deployment mode (`team` or `fleet`).
    #[arg(long, value_enum, env = "WT_RADAR_HUB_MODE", default_value_t = HubMode::Team)]
    pub mode: HubMode,

    /// State storage backend (`memory`, `sqlite`, `postgres`, `redis`).
    #[arg(long, value_enum, env = "WT_RADAR_HUB_STORAGE", default_value_t = StorageBackend::Memory)]
    pub storage: StorageBackend,

    /// Path to SQLite database file when `--storage sqlite`.
    #[arg(
        long,
        env = "WT_RADAR_HUB_SQLITE_PATH",
        default_value = "./wt-radar-hub.db"
    )]
    pub sqlite_path: PathBuf,

    /// PostgreSQL connection URL when `--storage postgres`.
    #[arg(long, env = "WT_RADAR_HUB_DATABASE_URL")]
    pub database_url: Option<String>,

    /// Event pub/sub backend (`memory`, `redis`, `nats`).
    #[arg(long, value_enum, env = "WT_RADAR_HUB_PUBSUB", default_value_t = PubSubBackend::Memory)]
    pub pubsub: PubSubBackend,

    /// Redis / Valkey connection URL when `--storage redis` or `--pubsub redis`.
    #[arg(long, env = "WT_RADAR_HUB_REDIS_URL")]
    pub redis_url: Option<String>,

    /// NATS server URL when `--pubsub nats`.
    #[arg(long, env = "WT_RADAR_HUB_NATS_URL")]
    pub nats_url: Option<String>,

    /// Default ephemeral worktree lease TTL in seconds.
    #[arg(long, env = "WT_RADAR_HUB_LEASE_TTL_SECS", default_value_t = 60)]
    pub lease_ttl_secs: u32,

    /// Background lease expiration reaper sweep interval in seconds.
    #[arg(long, env = "WT_RADAR_HUB_REAPER_INTERVAL_SECS", default_value_t = 5)]
    pub reaper_interval_secs: u64,

    /// Authentication mode (`none`, `mtls`, `oidc`).
    #[arg(long, value_enum, env = "WT_RADAR_HUB_AUTH_MODE", default_value_t = AuthMode::None)]
    pub auth_mode: AuthMode,

    /// Server TLS certificate PEM path (required for `--auth-mode mtls`).
    #[arg(long, env = "WT_RADAR_HUB_TLS_CERT")]
    pub tls_cert: Option<PathBuf>,

    /// Server TLS private key PEM path (required for `--auth-mode mtls`).
    #[arg(long, env = "WT_RADAR_HUB_TLS_KEY")]
    pub tls_key: Option<PathBuf>,

    /// Client CA certificate PEM path (required for `--auth-mode mtls`).
    #[arg(long, env = "WT_RADAR_HUB_TLS_CLIENT_CA")]
    pub tls_client_ca: Option<PathBuf>,

    /// Expected OIDC `iss` claim when `--auth-mode oidc`.
    #[arg(long, env = "WT_RADAR_HUB_OIDC_ISSUER")]
    pub oidc_issuer: Option<String>,

    /// Expected OIDC `aud` claim when `--auth-mode oidc`.
    #[arg(long, env = "WT_RADAR_HUB_OIDC_AUDIENCE")]
    pub oidc_audience: Option<String>,

    /// OIDC JWKS endpoint URL when `--auth-mode oidc`.
    #[arg(long, env = "WT_RADAR_HUB_OIDC_JWKS_URL")]
    pub oidc_jwks_url: Option<String>,

    /// HS256 shared secret for dev/test OIDC validation when `--auth-mode oidc`.
    #[arg(long, env = "WT_RADAR_HUB_OIDC_HS256_SECRET")]
    pub oidc_hs256_secret: Option<String>,

    /// Slack Incoming Webhook URL for collision alerts.
    #[arg(long, env = "WT_RADAR_HUB_WEBHOOK_SLACK")]
    pub webhook_slack: Option<String>,

    /// Discord Webhook URL for collision alerts.
    #[arg(long, env = "WT_RADAR_HUB_WEBHOOK_DISCORD")]
    pub webhook_discord: Option<String>,

    /// Mattermost Incoming Webhook URL for collision alerts.
    #[arg(long, env = "WT_RADAR_HUB_WEBHOOK_MATTERMOST")]
    pub webhook_mattermost: Option<String>,

    /// Webhook deduplication window in seconds.
    #[arg(long, env = "WT_RADAR_HUB_WEBHOOK_DEDUP_SECS", default_value_t = 30)]
    pub webhook_dedup_secs: u64,

    /// Log output format (`json` or `pretty`).
    #[arg(long, value_enum, env = "WT_RADAR_HUB_LOG_FORMAT", default_value_t = LogFormat::Json)]
    pub log_format: LogFormat,

    /// Optional OpenTelemetry OTLP HTTP endpoint (e.g., `http://localhost:4318/v1/traces`).
    #[arg(long, env = "WT_RADAR_HUB_OTLP_ENDPOINT")]
    pub otlp_endpoint: Option<String>,
}

impl Default for HubConfig {
    fn default() -> Self {
        Self {
            grpc_addr: "0.0.0.0:50051".parse().expect("valid default grpc addr"),
            http_addr: "0.0.0.0:9090".parse().expect("valid default http addr"),
            mode: HubMode::Team,
            storage: StorageBackend::Memory,
            sqlite_path: PathBuf::from("./wt-radar-hub.db"),
            database_url: None,
            pubsub: PubSubBackend::Memory,
            redis_url: None,
            nats_url: None,
            lease_ttl_secs: 60,
            reaper_interval_secs: 5,
            auth_mode: AuthMode::None,
            tls_cert: None,
            tls_key: None,
            tls_client_ca: None,
            oidc_issuer: None,
            oidc_audience: None,
            oidc_jwks_url: None,
            oidc_hs256_secret: None,
            webhook_slack: None,
            webhook_discord: None,
            webhook_mattermost: None,
            webhook_dedup_secs: 30,
            log_format: LogFormat::Json,
            otlp_endpoint: None,
        }
    }
}

impl HubConfig {
    /// Validate configuration invariants before starting network listeners or connecting to backends.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.lease_ttl_secs == 0 {
            return Err(ConfigError::Invalid(
                "--lease-ttl-secs must be >= 1".to_string(),
            ));
        }
        if self.reaper_interval_secs == 0 {
            return Err(ConfigError::Invalid(
                "--reaper-interval-secs must be >= 1".to_string(),
            ));
        }

        match self.storage {
            StorageBackend::Postgres => {
                if self
                    .database_url
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .is_empty()
                {
                    return Err(ConfigError::Invalid(
                        "--database-url is required when --storage postgres".to_string(),
                    ));
                }
            }
            StorageBackend::Redis => {
                if self
                    .redis_url
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .is_empty()
                {
                    return Err(ConfigError::Invalid(
                        "--redis-url is required when --storage redis".to_string(),
                    ));
                }
            }
            StorageBackend::Memory | StorageBackend::Sqlite => {}
        }

        match self.pubsub {
            PubSubBackend::Redis => {
                if self
                    .redis_url
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .is_empty()
                {
                    return Err(ConfigError::Invalid(
                        "--redis-url is required when --pubsub redis".to_string(),
                    ));
                }
            }
            PubSubBackend::Nats => {
                if self
                    .nats_url
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .is_empty()
                {
                    return Err(ConfigError::Invalid(
                        "--nats-url is required when --pubsub nats".to_string(),
                    ));
                }
            }
            PubSubBackend::Memory => {}
        }

        match self.auth_mode {
            AuthMode::None => {}
            AuthMode::Mtls => {
                if self.tls_cert.is_none()
                    || self.tls_key.is_none()
                    || self.tls_client_ca.is_none()
                {
                    return Err(ConfigError::Invalid(
                        "--tls-cert, --tls-key, and --tls-client-ca are all required when --auth-mode mtls"
                            .to_string(),
                    ));
                }
            }
            AuthMode::Oidc => {
                let has_jwks = self
                    .oidc_jwks_url
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty());
                let has_secret = self
                    .oidc_hs256_secret
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty());
                if !has_jwks && !has_secret {
                    return Err(ConfigError::Invalid(
                        "--oidc-jwks-url or --oidc-hs256-secret is required when --auth-mode oidc"
                            .to_string(),
                    ));
                }
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_valid() {
        let cfg = HubConfig::default();
        assert!(cfg.validate().is_ok());
        assert_eq!(cfg.mode, HubMode::Team);
        assert_eq!(cfg.storage, StorageBackend::Memory);
        assert_eq!(cfg.pubsub, PubSubBackend::Memory);
        assert_eq!(cfg.auth_mode, AuthMode::None);
        assert_eq!(cfg.lease_ttl_secs, 60);
        assert_eq!(cfg.reaper_interval_secs, 5);
    }

    #[test]
    fn cli_parser_parses_all_flags() {
        let cfg = HubConfig::try_parse_from([
            "wt-radar-hub",
            "--grpc-addr",
            "127.0.0.1:50052",
            "--http-addr",
            "127.0.0.1:9091",
            "--mode",
            "fleet",
            "--storage",
            "postgres",
            "--database-url",
            "postgres://localhost/wtradar",
            "--pubsub",
            "nats",
            "--nats-url",
            "nats://localhost:4222",
            "--lease-ttl-secs",
            "90",
            "--reaper-interval-secs",
            "10",
            "--auth-mode",
            "oidc",
            "--oidc-issuer",
            "https://issuer.example.com",
            "--oidc-audience",
            "wt-radar-hub",
            "--oidc-hs256-secret",
            "dev-secret",
            "--webhook-slack",
            "https://hooks.slack.com/services/T/B/X",
            "--webhook-discord",
            "https://discord.com/api/webhooks/1/2",
            "--webhook-mattermost",
            "https://mm.example.com/hooks/abc",
            "--log-format",
            "pretty",
            "--otlp-endpoint",
            "http://localhost:4318/v1/traces",
        ])
        .expect("parse flags");

        assert!(cfg.validate().is_ok());
        assert_eq!(cfg.mode, HubMode::Fleet);
        assert_eq!(cfg.storage, StorageBackend::Postgres);
        assert_eq!(cfg.pubsub, PubSubBackend::Nats);
        assert_eq!(cfg.auth_mode, AuthMode::Oidc);
        assert_eq!(cfg.lease_ttl_secs, 90);
        assert_eq!(cfg.reaper_interval_secs, 10);
        assert_eq!(cfg.log_format, LogFormat::Pretty);
    }

    #[test]
    fn validation_catches_missing_backend_and_auth_params() {
        let mut cfg = HubConfig {
            storage: StorageBackend::Postgres,
            ..Default::default()
        };
        assert!(cfg.validate().is_err());

        cfg.storage = StorageBackend::Memory;
        cfg.pubsub = PubSubBackend::Redis;
        assert!(cfg.validate().is_err());

        cfg.pubsub = PubSubBackend::Nats;
        assert!(cfg.validate().is_err());

        cfg.pubsub = PubSubBackend::Memory;
        cfg.auth_mode = AuthMode::Mtls;
        assert!(cfg.validate().is_err());

        cfg.auth_mode = AuthMode::Oidc;
        assert!(cfg.validate().is_err());
    }
}
