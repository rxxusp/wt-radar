//! Async collision webhook dispatcher for Slack (Block Kit), Discord (rich Embeds),
//! and Mattermost (attachments) with deduplication window, exponential backoff retry,
//! and strict zero-code hashed payload safety.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use dashmap::DashMap;
use serde_json::{json, Value};
use wt_radar_proto::{CollisionEvent, Severity};

use crate::config::HubConfig;
use crate::matcher::short_hash;
use crate::metrics;

/// Configuration for outgoing webhook alerting.
#[derive(Debug, Clone)]
pub struct WebhookConfig {
    pub slack_url: Option<String>,
    pub discord_url: Option<String>,
    pub mattermost_url: Option<String>,
    pub dedup_window: Duration,
    pub max_retries: u32,
    pub initial_backoff: Duration,
    pub request_timeout: Duration,
}

impl Default for WebhookConfig {
    fn default() -> Self {
        Self {
            slack_url: None,
            discord_url: None,
            mattermost_url: None,
            dedup_window: Duration::from_secs(30),
            max_retries: 3,
            initial_backoff: Duration::from_millis(150),
            request_timeout: Duration::from_secs(5),
        }
    }
}

impl WebhookConfig {
    pub fn from_hub_config(cfg: &HubConfig) -> Self {
        Self {
            slack_url: cfg.webhook_slack.clone(),
            discord_url: cfg.webhook_discord.clone(),
            mattermost_url: cfg.webhook_mattermost.clone(),
            dedup_window: Duration::from_secs(cfg.webhook_dedup_secs),
            ..Self::default()
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.slack_url.is_some() || self.discord_url.is_some() || self.mattermost_url.is_some()
    }
}

/// Outcome of a webhook delivery attempt for a single provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookDeliveryResult {
    pub provider: &'static str,
    pub delivered: bool,
    pub deduplicated: bool,
    pub attempts: u32,
    pub status_code: Option<u16>,
    pub error: Option<String>,
}

/// Async multi-provider webhook dispatcher with deduplication and exponential backoff retry.
#[derive(Debug)]
pub struct WebhookDispatcher {
    config: WebhookConfig,
    client: reqwest::Client,
    dedup_cache: DashMap<String, Instant>,
}

impl WebhookDispatcher {
    pub fn new(config: WebhookConfig) -> Self {
        let client = reqwest::Client::builder()
            .timeout(config.request_timeout)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            config,
            client,
            dedup_cache: DashMap::new(),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.config.is_enabled()
    }

    /// Dispatch a collision event to all configured webhook targets, respecting the
    /// deduplication window and exponential backoff retries.
    pub async fn dispatch(&self, event: &CollisionEvent) -> Vec<WebhookDeliveryResult> {
        if !self.is_enabled() {
            return Vec::new();
        }

        let key = dedup_key(event);
        if self.is_duplicate_and_record(&key) {
            let mut skipped = Vec::new();
            for (provider, url) in [
                ("slack", &self.config.slack_url),
                ("discord", &self.config.discord_url),
                ("mattermost", &self.config.mattermost_url),
            ] {
                if url.is_some() {
                    metrics::inc_webhook_delivery(provider, "deduplicated");
                    skipped.push(WebhookDeliveryResult {
                        provider,
                        delivered: false,
                        deduplicated: true,
                        attempts: 0,
                        status_code: None,
                        error: None,
                    });
                }
            }
            return skipped;
        }

        let mut results = Vec::new();

        if let Some(ref url) = self.config.slack_url {
            let payload = format_slack_payload(event);
            results.push(self.send_with_retry("slack", url, &payload).await);
        }
        if let Some(ref url) = self.config.discord_url {
            let payload = format_discord_payload(event);
            results.push(self.send_with_retry("discord", url, &payload).await);
        }
        if let Some(ref url) = self.config.mattermost_url {
            let payload = format_mattermost_payload(event);
            results.push(self.send_with_retry("mattermost", url, &payload).await);
        }

        results
    }

    fn is_duplicate_and_record(&self, key: &str) -> bool {
        if self.config.dedup_window.is_zero() {
            return false;
        }
        let now = Instant::now();

        // Opportunistically prune expired entries when the cache grows.
        if self.dedup_cache.len() > 1024 {
            let window = self.config.dedup_window;
            self.dedup_cache
                .retain(|_, seen| now.saturating_duration_since(*seen) < window);
        }

        if let Some(mut entry) = self.dedup_cache.get_mut(key) {
            if now.saturating_duration_since(*entry) < self.config.dedup_window {
                return true;
            }
            *entry = now;
            return false;
        }

        self.dedup_cache.insert(key.to_string(), now);
        false
    }

    async fn send_with_retry(
        &self,
        provider: &'static str,
        url: &str,
        payload: &Value,
    ) -> WebhookDeliveryResult {
        let max_attempts = self.config.max_retries.max(1);
        let mut backoff = self.config.initial_backoff;
        let mut last_status = None;
        let mut last_error = None;

        for attempt in 1..=max_attempts {
            match self.client.post(url).json(payload).send().await {
                Ok(resp) => {
                    let code = resp.status().as_u16();
                    last_status = Some(code);
                    if resp.status().is_success() {
                        metrics::inc_webhook_delivery(provider, "success");
                        return WebhookDeliveryResult {
                            provider,
                            delivered: true,
                            deduplicated: false,
                            attempts: attempt,
                            status_code: Some(code),
                            error: None,
                        };
                    }
                    let retryable = code == 429 || code >= 500;
                    last_error = Some(format!("HTTP {code}"));
                    if !retryable || attempt == max_attempts {
                        break;
                    }
                }
                Err(err) => {
                    last_error = Some(err.to_string());
                    if attempt == max_attempts {
                        break;
                    }
                }
            }

            tokio::time::sleep(backoff).await;
            backoff = backoff.saturating_mul(2);
        }

        metrics::inc_webhook_delivery(provider, "error");
        tracing::warn!(
            provider,
            status_code = ?last_status,
            error = ?last_error,
            "webhook delivery failed after retries"
        );
        WebhookDeliveryResult {
            provider,
            delivered: false,
            deduplicated: false,
            attempts: max_attempts,
            status_code: last_status,
            error: last_error,
        }
    }
}

fn dedup_key(event: &CollisionEvent) -> String {
    let (wt_a, wt_b) = if event.local_worktree_id <= event.remote_worktree_id {
        (&event.local_worktree_id, &event.remote_worktree_id)
    } else {
        (&event.remote_worktree_id, &event.local_worktree_id)
    };
    format!(
        "{}:{}:{}:{}:{}",
        event.repo_hash, event.path_hash, event.tier, wt_a, wt_b
    )
}

fn severity_color_hex(severity: Severity) -> &'static str {
    match severity {
        Severity::Block => "#E01E5A",
        Severity::Warn => "#ECB22E",
        Severity::Info => "#36C5F0",
    }
}

fn severity_color_int(severity: Severity) -> u32 {
    match severity {
        Severity::Block => 0xE01E5A,
        Severity::Warn => 0xECB22E,
        Severity::Info => 0x36C5F0,
    }
}

fn format_ranges(event: &CollisionEvent) -> String {
    if event.overlapping_ranges.is_empty() {
        return "none".to_string();
    }
    event
        .overlapping_ranges
        .iter()
        .map(|r| format!("L{}-L{}", r.start_line, r.end_line))
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_timestamp_iso(ms: u64) -> String {
    let millis = if ms > 0 {
        ms
    } else {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    };
    let secs = (millis / 1000) as i64;
    let subsec_ms = millis % 1000;
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant's civil-from-days algorithm (UTC Gregorian calendar).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{subsec_ms:03}Z")
}

/// Build a Slack Block Kit JSON payload containing ONLY zero-code hashed identifiers.
pub fn format_slack_payload(event: &CollisionEvent) -> Value {
    let repo_short = short_hash(&event.repo_hash);
    let path_short = short_hash(&event.path_hash);
    let ranges = format_ranges(event);
    let rule = event.rule_id.as_deref().unwrap_or("n/a");
    let peer_actor = match &event.remote_agent_id {
        Some(agent) => format!("{} (agent: {})", event.remote_developer_id, agent),
        None => event.remote_developer_id.clone(),
    };

    json!({
        "text": format!(
            "[wt-radar] {} {} collision on path#{} ({} vs {})",
            event.severity.to_string().to_uppercase(),
            event.tier,
            path_short,
            event.local_worktree_id,
            event.remote_worktree_id
        ),
        "blocks": [
            {
                "type": "header",
                "text": {
                    "type": "plain_text",
                    "text": format!("wt-radar Collision Alert ({})", event.severity.to_string().to_uppercase()),
                    "emoji": false
                }
            },
            {
                "type": "section",
                "fields": [
                    { "type": "mrkdwn", "text": format!("*Tier:*\n`{}`", event.tier) },
                    { "type": "mrkdwn", "text": format!("*Severity:*\n`{}`", event.severity) },
                    { "type": "mrkdwn", "text": format!("*Repo Hash:*\n`{}`", repo_short) },
                    { "type": "mrkdwn", "text": format!("*Path Hash:*\n`{}`", path_short) },
                    { "type": "mrkdwn", "text": format!("*Worktrees:*\n`{}` <-> `{}`", event.local_worktree_id, event.remote_worktree_id) },
                    { "type": "mrkdwn", "text": format!("*Peer:*\n{}", peer_actor) },
                    { "type": "mrkdwn", "text": format!("*Overlapping Lines:*\n{}", ranges) },
                    { "type": "mrkdwn", "text": format!("*Rule / Symbols:*\n{} / {}", rule, event.overlapping_symbol_hashes.len()) }
                ]
            },
            {
                "type": "context",
                "elements": [
                    {
                        "type": "mrkdwn",
                        "text": format!("Zero-code privacy mode: hashes only | event_id={} | {}", event.event_id, format_timestamp_iso(event.detected_at_ms))
                    }
                ]
            }
        ]
    })
}

/// Build a Discord rich Embed JSON payload containing ONLY zero-code hashed identifiers.
pub fn format_discord_payload(event: &CollisionEvent) -> Value {
    let repo_short = short_hash(&event.repo_hash);
    let path_short = short_hash(&event.path_hash);
    let ranges = format_ranges(event);
    let rule = event.rule_id.as_deref().unwrap_or("n/a");

    json!({
        "embeds": [
            {
                "title": format!("wt-radar {} collision ({})", event.severity.to_string().to_uppercase(), event.tier),
                "color": severity_color_int(event.severity),
                "timestamp": format_timestamp_iso(event.detected_at_ms),
                "fields": [
                    { "name": "Repo Hash", "value": format!("`{repo_short}`"), "inline": true },
                    { "name": "Path Hash", "value": format!("`{path_short}`"), "inline": true },
                    { "name": "Severity", "value": format!("`{}`", event.severity), "inline": true },
                    { "name": "Worktrees", "value": format!("`{}` <-> `{}`", event.local_worktree_id, event.remote_worktree_id), "inline": false },
                    { "name": "Overlapping Lines", "value": ranges, "inline": true },
                    { "name": "Symbol Matches", "value": event.overlapping_symbol_hashes.len().to_string(), "inline": true },
                    { "name": "Rule", "value": rule, "inline": true }
                ],
                "footer": {
                    "text": format!("Zero-code privacy mode | event_id={}", event.event_id)
                }
            }
        ]
    })
}

/// Build a Mattermost attachment JSON payload containing ONLY zero-code hashed identifiers.
pub fn format_mattermost_payload(event: &CollisionEvent) -> Value {
    let repo_short = short_hash(&event.repo_hash);
    let path_short = short_hash(&event.path_hash);
    let ranges = format_ranges(event);
    let rule = event.rule_id.as_deref().unwrap_or("n/a");

    json!({
        "username": "wt-radar-hub",
        "attachments": [
            {
                "fallback": format!(
                    "wt-radar {} {} collision on path#{} ({} vs {})",
                    event.severity, event.tier, path_short, event.local_worktree_id, event.remote_worktree_id
                ),
                "color": severity_color_hex(event.severity),
                "title": format!("Collision Detected: {} ({})", event.tier, event.severity),
                "fields": [
                    { "short": true, "title": "Repo Hash", "value": format!("`{repo_short}`") },
                    { "short": true, "title": "Path Hash", "value": format!("`{path_short}`") },
                    { "short": true, "title": "Worktrees", "value": format!("`{}` <-> `{}`", event.local_worktree_id, event.remote_worktree_id) },
                    { "short": true, "title": "Peer Developer", "value": event.remote_developer_id },
                    { "short": true, "title": "Overlapping Lines", "value": ranges },
                    { "short": true, "title": "Rule / Symbols", "value": format!("{} ({} symbols)", rule, event.overlapping_symbol_hashes.len()) }
                ],
                "footer": format!("wt-radar zero-code hub | event_id={}", event.event_id)
            }
        ]
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::routing::post;
    use axum::{Json, Router};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::sync::Mutex;
    use wt_radar_proto::{CollisionTier, LineRange, SaltedHasher};

    fn sample_collision() -> CollisionEvent {
        let h = SaltedHasher::from_salt("test-salt");
        CollisionEvent {
            event_id: "evt-123".into(),
            repo_hash: h.hash_repo("git@github.com:acme/secret-repo.git"),
            path_hash: h.hash_path("src/secret_billing.rs"),
            local_path: Some("src/secret_billing.rs".into()), // must NEVER appear in webhook payloads
            tier: CollisionTier::Tier4CriticalAsset,
            severity: Severity::Block,
            local_worktree_id: "wt-alpha".into(),
            remote_worktree_id: "wt-beta".into(),
            remote_developer_id: "dev-bob".into(),
            remote_agent_id: Some("claude-agent".into()),
            overlapping_ranges: vec![LineRange::new(10, 25)],
            overlapping_symbol_hashes: vec!["abcdef1234567890".into()],
            rule_id: Some("builtin:lockfile:cargo".into()),
            summary: "hashed summary".into(),
            detected_at_ms: 1_700_000_000_000,
        }
    }

    #[test]
    fn webhook_payloads_match_provider_schemas_and_preserve_zero_code_privacy() {
        let ev = sample_collision();

        let slack = format_slack_payload(&ev);
        assert!(slack.get("blocks").and_then(Value::as_array).is_some());
        let slack_str = serde_json::to_string(&slack).unwrap();
        assert!(!slack_str.contains("secret_billing.rs"));
        assert!(!slack_str.contains("secret-repo"));
        assert!(slack_str.contains("L10-L25"));

        let discord = format_discord_payload(&ev);
        assert!(discord.get("embeds").and_then(Value::as_array).is_some());
        let discord_str = serde_json::to_string(&discord).unwrap();
        assert!(!discord_str.contains("secret_billing.rs"));
        assert!(discord_str.contains("tier4_critical_asset"));

        let mm = format_mattermost_payload(&ev);
        assert!(mm.get("attachments").and_then(Value::as_array).is_some());
        let mm_str = serde_json::to_string(&mm).unwrap();
        assert!(!mm_str.contains("secret_billing.rs"));
        assert!(mm_str.contains("#E01E5A"));
    }

    #[tokio::test]
    async fn webhook_dispatcher_delivers_retries_and_deduplicates() {
        #[derive(Clone, Default)]
        struct MockState {
            slack_bodies: Arc<Mutex<Vec<Value>>>,
            discord_attempts: Arc<AtomicUsize>,
            mm_bodies: Arc<Mutex<Vec<Value>>>,
        }

        let state = MockState::default();
        let app = Router::new()
            .route(
                "/slack",
                post(
                    |State(s): State<MockState>, Json(body): Json<Value>| async move {
                        s.slack_bodies.lock().await.push(body);
                        StatusCode::OK
                    },
                ),
            )
            .route(
                "/discord",
                post(
                    |State(s): State<MockState>, Json(_body): Json<Value>| async move {
                        // Fail first attempt with 503, succeed on retry
                        let n = s.discord_attempts.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            StatusCode::SERVICE_UNAVAILABLE
                        } else {
                            StatusCode::NO_CONTENT
                        }
                    },
                ),
            )
            .route(
                "/mattermost",
                post(
                    |State(s): State<MockState>, Json(body): Json<Value>| async move {
                        s.mm_bodies.lock().await.push(body);
                        StatusCode::OK
                    },
                ),
            )
            .with_state(state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let dispatcher = WebhookDispatcher::new(WebhookConfig {
            slack_url: Some(format!("http://{addr}/slack")),
            discord_url: Some(format!("http://{addr}/discord")),
            mattermost_url: Some(format!("http://{addr}/mattermost")),
            dedup_window: Duration::from_secs(60),
            max_retries: 3,
            initial_backoff: Duration::from_millis(10),
            request_timeout: Duration::from_secs(2),
        });

        let ev = sample_collision();
        let results = dispatcher.dispatch(&ev).await;
        assert_eq!(results.len(), 3);
        assert!(results.iter().all(|r| r.delivered && !r.deduplicated));
        assert_eq!(
            results
                .iter()
                .find(|r| r.provider == "discord")
                .unwrap()
                .attempts,
            2
        );
        assert_eq!(state.slack_bodies.lock().await.len(), 1);
        assert_eq!(state.mm_bodies.lock().await.len(), 1);

        // Second identical collision within dedup window is deduplicated.
        let deduped = dispatcher.dispatch(&ev).await;
        assert_eq!(deduped.len(), 3);
        assert!(deduped.iter().all(|r| r.deduplicated && !r.delivered));
        assert_eq!(state.slack_bodies.lock().await.len(), 1);

        server.abort();
    }
}
