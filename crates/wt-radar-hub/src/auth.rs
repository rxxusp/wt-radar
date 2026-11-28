//! Authentication middleware for `wt-radar-hub`:
//! - `none`: Open local / Team Box mode.
//! - `mtls`: Mutual TLS server configuration with client CA root verification.
//! - `oidc`: JWT `Authorization: Bearer <token>` validation via JWKS (cached with refresh)
//!   or HS256 shared secret, verifying `iss`, `aud`, and `exp` claims.

use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, Validation};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::{watch, Notify};
use tonic::service::Interceptor;
use tonic::transport::{Certificate, Identity, ServerTlsConfig};
use tonic::{Request, Status};

use crate::config::{AuthMode, HubConfig};

/// Authentication setup and token validation errors.
#[derive(Debug, Error)]
pub enum AuthError {
    #[error("failed to read TLS credential file {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("missing or malformed Authorization bearer token")]
    MissingToken,
    #[error("JWT validation failed: {0}")]
    InvalidToken(String),
    #[error("JWKS fetch failed: {0}")]
    JwksFetch(String),
    #[error("auth configuration error: {0}")]
    Config(String),
}

/// Authenticated caller identity attached to incoming gRPC request extensions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthenticatedIdentity {
    pub subject: String,
    pub email: Option<String>,
    pub issuer: Option<String>,
    pub auth_mode: AuthMode,
}

impl AuthenticatedIdentity {
    pub fn anonymous() -> Self {
        Self {
            subject: "anonymous".to_string(),
            email: None,
            issuer: None,
            auth_mode: AuthMode::None,
        }
    }

    pub fn mtls_peer(subject: String) -> Self {
        Self {
            subject,
            email: None,
            issuer: None,
            auth_mode: AuthMode::Mtls,
        }
    }
}

/// Build a tonic [`ServerTlsConfig`] configured for mutual TLS (mTLS) from PEM files on disk.
pub fn load_mtls_config(
    cert_path: &Path,
    key_path: &Path,
    client_ca_path: &Path,
) -> Result<ServerTlsConfig, AuthError> {
    let cert = std::fs::read(cert_path).map_err(|source| AuthError::Io {
        path: cert_path.display().to_string(),
        source,
    })?;
    let key = std::fs::read(key_path).map_err(|source| AuthError::Io {
        path: key_path.display().to_string(),
        source,
    })?;
    let ca = std::fs::read(client_ca_path).map_err(|source| AuthError::Io {
        path: client_ca_path.display().to_string(),
        source,
    })?;
    build_mtls_config_from_pem(&cert, &key, &ca)
}

/// Build a tonic [`ServerTlsConfig`] configured for mutual TLS (mTLS) from raw PEM bytes.
pub fn build_mtls_config_from_pem(
    cert_pem: &[u8],
    key_pem: &[u8],
    client_ca_pem: &[u8],
) -> Result<ServerTlsConfig, AuthError> {
    if cert_pem.is_empty() || key_pem.is_empty() || client_ca_pem.is_empty() {
        return Err(AuthError::Config(
            "TLS cert, key, and client CA PEM contents must be non-empty".to_string(),
        ));
    }
    let identity = Identity::from_pem(cert_pem, key_pem);
    let client_ca = Certificate::from_pem(client_ca_pem);
    Ok(ServerTlsConfig::new()
        .identity(identity)
        .client_ca_root(client_ca))
}

/// OIDC / JWT validation settings.
#[derive(Debug, Clone)]
pub struct OidcConfig {
    pub issuer: Option<String>,
    pub audience: Option<String>,
    pub jwks_url: Option<String>,
    pub hs256_secret: Option<String>,
    pub jwks_refresh_interval: Duration,
}

impl OidcConfig {
    pub fn from_hub_config(cfg: &HubConfig) -> Self {
        Self {
            issuer: cfg.oidc_issuer.clone(),
            audience: cfg.oidc_audience.clone(),
            jwks_url: cfg.oidc_jwks_url.clone(),
            hs256_secret: cfg.oidc_hs256_secret.clone(),
            jwks_refresh_interval: Duration::from_secs(300),
        }
    }
}

#[derive(Debug, Deserialize)]
struct JwtClaims {
    sub: String,
    #[serde(default)]
    iss: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    exp: u64,
}

#[derive(Debug)]
struct CachedJwks {
    keyset: JwkSet,
    fetched_at: Instant,
}

/// Thread-safe OIDC/JWT validator supporting cached JWKS (with background/on-miss refresh)
/// and HS256 shared secrets for local dev/testing.
#[derive(Debug)]
pub struct OidcValidator {
    config: OidcConfig,
    jwks_cache: RwLock<Option<CachedJwks>>,
    http_client: reqwest::Client,
    refresh_notify: Notify,
}

impl OidcValidator {
    /// Construct a new validator from [`OidcConfig`].
    pub fn new(config: OidcConfig) -> Result<Self, AuthError> {
        let http_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| AuthError::Config(format!("failed to build HTTP client: {e}")))?;
        Ok(Self {
            config,
            jwks_cache: RwLock::new(None),
            http_client,
            refresh_notify: Notify::new(),
        })
    }

    /// Construct a validator pre-populated with a static [`JwkSet`] (useful for unit tests).
    pub fn with_static_jwks(config: OidcConfig, keyset: JwkSet) -> Result<Self, AuthError> {
        let validator = Self::new(config)?;
        {
            let mut guard = validator.jwks_cache.write().expect("jwks lock poisoned");
            *guard = Some(CachedJwks {
                keyset,
                fetched_at: Instant::now(),
            });
        }
        Ok(validator)
    }

    /// Fetch JWKS from the configured `--oidc-jwks-url` and update the in-memory cache.
    pub async fn refresh_jwks(&self) -> Result<usize, AuthError> {
        let url = self
            .config
            .jwks_url
            .as_deref()
            .ok_or_else(|| AuthError::Config("oidc_jwks_url is not configured".to_string()))?;

        let resp = self
            .http_client
            .get(url)
            .send()
            .await
            .map_err(|e| AuthError::JwksFetch(e.to_string()))?;

        if !resp.status().is_success() {
            return Err(AuthError::JwksFetch(format!(
                "JWKS endpoint returned HTTP {}",
                resp.status()
            )));
        }

        let keyset: JwkSet = resp
            .json()
            .await
            .map_err(|e| AuthError::JwksFetch(format!("invalid JWKS JSON: {e}")))?;
        let key_count = keyset.keys.len();

        let mut guard = self.jwks_cache.write().expect("jwks lock poisoned");
        *guard = Some(CachedJwks {
            keyset,
            fetched_at: Instant::now(),
        });
        Ok(key_count)
    }

    /// Spawn a background task that refreshes the JWKS cache periodically and on key-ID misses.
    pub fn spawn_refresh_task(
        self: &Arc<Self>,
        mut shutdown: watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        let validator = Arc::clone(self);
        tokio::spawn(async move {
            if validator.config.jwks_url.is_none() {
                return;
            }
            let interval_dur = validator
                .config
                .jwks_refresh_interval
                .max(Duration::from_secs(5));
            let mut ticker = tokio::time::interval(interval_dur);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Skip immediate first tick since startup already fetched JWKS.
            ticker.tick().await;

            loop {
                tokio::select! {
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() {
                            break;
                        }
                    }
                    _ = ticker.tick() => {
                        if let Err(err) = validator.refresh_jwks().await {
                            tracing::warn!(error = %err, "periodic JWKS refresh failed");
                        }
                    }
                    _ = validator.refresh_notify.notified() => {
                        // Rate-limit on-miss refreshes to at most once every 10 seconds.
                        let should_refresh = {
                            let guard = validator.jwks_cache.read().expect("jwks lock poisoned");
                            guard
                                .as_ref()
                                .map(|c| c.fetched_at.elapsed() >= Duration::from_secs(10))
                                .unwrap_or(true)
                        };
                        if should_refresh {
                            if let Err(err) = validator.refresh_jwks().await {
                                tracing::warn!(error = %err, "on-miss JWKS refresh failed");
                            }
                        }
                    }
                }
            }
        })
    }

    /// Validate a raw JWT string against configured JWKS or HS256 secret and claim expectations.
    pub fn validate_token(&self, token: &str) -> Result<AuthenticatedIdentity, AuthError> {
        let header = decode_header(token)
            .map_err(|e| AuthError::InvalidToken(format!("malformed JWT header: {e}")))?;

        let decoding_key = self.resolve_decoding_key(header.alg, header.kid.as_deref())?;

        let mut validation = Validation::new(header.alg);
        validation.validate_exp = true;
        validation.leeway = 5;

        if let Some(ref iss) = self.config.issuer {
            validation.set_issuer(&[iss.as_str()]);
        }
        if let Some(ref aud) = self.config.audience {
            validation.set_audience(&[aud.as_str()]);
        } else {
            validation.validate_aud = false;
        }

        let token_data = decode::<JwtClaims>(token, &decoding_key, &validation)
            .map_err(|e| AuthError::InvalidToken(e.to_string()))?;

        if token_data.claims.sub.trim().is_empty() {
            return Err(AuthError::InvalidToken("missing 'sub' claim".to_string()));
        }

        Ok(AuthenticatedIdentity {
            subject: token_data.claims.sub,
            email: token_data.claims.email,
            issuer: token_data.claims.iss,
            auth_mode: AuthMode::Oidc,
        })
    }

    fn resolve_decoding_key(
        &self,
        alg: Algorithm,
        kid: Option<&str>,
    ) -> Result<DecodingKey, AuthError> {
        if matches!(alg, Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512) {
            if let Some(ref secret) = self.config.hs256_secret {
                return Ok(DecodingKey::from_secret(secret.as_bytes()));
            }
            return Err(AuthError::InvalidToken(
                "symmetric HMAC token rejected: no HS256 secret configured".to_string(),
            ));
        }

        let guard = self.jwks_cache.read().expect("jwks lock poisoned");
        let cached = match guard.as_ref() {
            Some(c) => c,
            None => {
                self.refresh_notify.notify_one();
                return Err(AuthError::InvalidToken(
                    "JWKS keyset not loaded yet".to_string(),
                ));
            }
        };

        let jwk = if let Some(kid) = kid {
            cached.keyset.find(kid)
        } else {
            cached.keyset.keys.first()
        };

        match jwk {
            Some(jwk) => DecodingKey::from_jwk(jwk)
                .map_err(|e| AuthError::InvalidToken(format!("invalid JWK material: {e}"))),
            None => {
                self.refresh_notify.notify_one();
                Err(AuthError::InvalidToken(format!(
                    "no matching JWK found for kid={kid:?}"
                )))
            }
        }
    }
}

/// Tonic gRPC interceptor enforcing the configured [`AuthMode`].
#[derive(Clone)]
pub struct AuthInterceptor {
    mode: AuthMode,
    oidc: Option<Arc<OidcValidator>>,
}

impl AuthInterceptor {
    /// Open / unauthenticated local mode.
    pub fn none() -> Self {
        Self {
            mode: AuthMode::None,
            oidc: None,
        }
    }

    /// Mutual TLS mode (client certificates verified by tonic transport TLS; interceptor attaches mTLS identity).
    pub fn mtls() -> Self {
        Self {
            mode: AuthMode::Mtls,
            oidc: None,
        }
    }

    /// OIDC bearer JWT validation mode.
    pub fn oidc(validator: Arc<OidcValidator>) -> Self {
        Self {
            mode: AuthMode::Oidc,
            oidc: Some(validator),
        }
    }
}

impl Interceptor for AuthInterceptor {
    fn call(&mut self, mut request: Request<()>) -> Result<Request<()>, Status> {
        match self.mode {
            AuthMode::None => {
                request
                    .extensions_mut()
                    .insert(AuthenticatedIdentity::anonymous());
                Ok(request)
            }
            AuthMode::Mtls => {
                // Tonic validates the client certificate chain at the TLS handshake layer.
                // We attach a normalized mTLS identity marker on the request extensions.
                let subject = request
                    .metadata()
                    .get("x-wt-radar-client-id")
                    .and_then(|v| v.to_str().ok())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| "mtls-verified-peer".to_string());
                request
                    .extensions_mut()
                    .insert(AuthenticatedIdentity::mtls_peer(subject));
                Ok(request)
            }
            AuthMode::Oidc => {
                let validator = self
                    .oidc
                    .as_ref()
                    .ok_or_else(|| Status::internal("OIDC validator not initialized"))?;

                let auth_header = request
                    .metadata()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| Status::unauthenticated("missing Authorization header"))?;

                let token = extract_bearer_token(auth_header)
                    .ok_or_else(|| Status::unauthenticated("expected 'Bearer <jwt>' header"))?;

                let identity = validator
                    .validate_token(token)
                    .map_err(|e| Status::unauthenticated(e.to_string()))?;

                request.extensions_mut().insert(identity);
                Ok(request)
            }
        }
    }
}

fn extract_bearer_token(header: &str) -> Option<&str> {
    let trimmed = header.trim();
    if trimmed.len() <= 7 {
        return None;
    }
    let (scheme, rest) = trimmed.split_at(7);
    if scheme.eq_ignore_ascii_case("bearer ") {
        let token = rest.trim();
        if !token.is_empty() {
            return Some(token);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::{encode, EncodingKey, Header};
    use serde::Serialize;

    #[derive(Serialize)]
    struct TestClaims {
        sub: String,
        iss: String,
        aud: String,
        exp: usize,
        email: Option<String>,
    }

    fn sign_hs256(secret: &str, claims: &TestClaims) -> String {
        encode(
            &Header::new(Algorithm::HS256),
            claims,
            &EncodingKey::from_secret(secret.as_bytes()),
        )
        .expect("sign jwt")
    }

    fn future_ts(offset_secs: i64) -> usize {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock after unix epoch")
            .as_secs() as i64;
        (now + offset_secs).max(0) as usize
    }

    #[test]
    fn oidc_interceptor_accepts_valid_token_and_attaches_identity() {
        let secret = "super-secret-dev-key-1234";
        let validator = Arc::new(
            OidcValidator::new(OidcConfig {
                issuer: Some("https://idp.acme.test".into()),
                audience: Some("wt-radar-hub".into()),
                jwks_url: None,
                hs256_secret: Some(secret.into()),
                jwks_refresh_interval: Duration::from_secs(60),
            })
            .unwrap(),
        );

        let token = sign_hs256(
            secret,
            &TestClaims {
                sub: "user-alice".into(),
                iss: "https://idp.acme.test".into(),
                aud: "wt-radar-hub".into(),
                exp: future_ts(300),
                email: Some("alice@acme.test".into()),
            },
        );

        let mut interceptor = AuthInterceptor::oidc(validator);
        let mut req = Request::new(());
        req.metadata_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());

        let authed = interceptor.call(req).expect("valid token accepted");
        let id = authed
            .extensions()
            .get::<AuthenticatedIdentity>()
            .expect("identity attached");
        assert_eq!(id.subject, "user-alice");
        assert_eq!(id.email.as_deref(), Some("alice@acme.test"));
        assert_eq!(id.auth_mode, AuthMode::Oidc);
    }

    #[test]
    fn oidc_interceptor_rejects_missing_expired_and_wrong_audience_tokens() {
        let secret = "super-secret-dev-key-1234";
        let validator = Arc::new(
            OidcValidator::new(OidcConfig {
                issuer: Some("https://idp.acme.test".into()),
                audience: Some("wt-radar-hub".into()),
                jwks_url: None,
                hs256_secret: Some(secret.into()),
                jwks_refresh_interval: Duration::from_secs(60),
            })
            .unwrap(),
        );
        let mut interceptor = AuthInterceptor::oidc(validator);

        // Missing Authorization header
        let err = interceptor.call(Request::new(())).unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unauthenticated);

        // Expired token
        let expired = sign_hs256(
            secret,
            &TestClaims {
                sub: "user-alice".into(),
                iss: "https://idp.acme.test".into(),
                aud: "wt-radar-hub".into(),
                exp: future_ts(-120),
                email: None,
            },
        );
        let mut req = Request::new(());
        req.metadata_mut().insert(
            "authorization",
            format!("Bearer {expired}").parse().unwrap(),
        );
        assert_eq!(
            interceptor.call(req).unwrap_err().code(),
            tonic::Code::Unauthenticated
        );

        // Wrong audience
        let wrong_aud = sign_hs256(
            secret,
            &TestClaims {
                sub: "user-alice".into(),
                iss: "https://idp.acme.test".into(),
                aud: "wrong-service".into(),
                exp: future_ts(300),
                email: None,
            },
        );
        let mut req = Request::new(());
        req.metadata_mut().insert(
            "authorization",
            format!("Bearer {wrong_aud}").parse().unwrap(),
        );
        assert_eq!(
            interceptor.call(req).unwrap_err().code(),
            tonic::Code::Unauthenticated
        );

        // Wrong issuer
        let wrong_iss = sign_hs256(
            secret,
            &TestClaims {
                sub: "user-alice".into(),
                iss: "https://evil.test".into(),
                aud: "wt-radar-hub".into(),
                exp: future_ts(300),
                email: None,
            },
        );
        let mut req = Request::new(());
        req.metadata_mut().insert(
            "authorization",
            format!("Bearer {wrong_iss}").parse().unwrap(),
        );
        assert_eq!(
            interceptor.call(req).unwrap_err().code(),
            tonic::Code::Unauthenticated
        );
    }

    #[test]
    fn mtls_builder_rejects_empty_pem_and_accepts_non_empty() {
        assert!(build_mtls_config_from_pem(b"", b"key", b"ca").is_err());
        assert!(build_mtls_config_from_pem(b"cert", b"key", b"ca").is_ok());
    }
}
