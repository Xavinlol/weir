use std::collections::HashMap;
use std::fmt::Write;
use std::pin::pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use tokio::sync::Notify;

use crate::bucket::Bucket;
use crate::global::GlobalRateLimit;
use crate::invalid::InvalidRequestCounter;
use crate::protection::{TokenHealth, WebhookHealth};
use crate::route::BucketKey;

/// Result of a rate limit acquire check.
#[derive(Debug)]
pub enum AcquireResult {
    Allowed,
    CloudflareLimited { retry_after: Duration },
    GlobalLimited { retry_after: Duration },
    BucketLimited { retry_after: Duration },
    TokenDisabled,
    WebhookDisabled,
}

/// Events returned by `report_response` for the proxy to log.
#[derive(Debug, PartialEq, Eq)]
pub enum HealthEvent {
    None,
    TokenDisabled,
    WebhookDisabled,
    CloudflareBanned,
}

/// How the request is authenticated, determining which rate limit state to use.
#[derive(Debug, Clone)]
pub enum AuthType {
    Bot(String),
    Bearer(String),
    Webhook,
}

/// Cloudflare-level rate limit state (per proxy IP, shared across all tokens).
#[derive(Debug)]
pub struct CloudflareState {
    blocked_until_ms: AtomicU64,
}

impl Default for CloudflareState {
    fn default() -> Self {
        Self::new()
    }
}

impl CloudflareState {
    pub fn new() -> Self {
        Self {
            blocked_until_ms: AtomicU64::new(0),
        }
    }

    #[inline]
    pub fn is_blocked(&self) -> Option<Duration> {
        let until = self.blocked_until_ms.load(Ordering::Acquire);
        if until == 0 {
            return None;
        }
        let now = crate::elapsed_millis();
        if now < until {
            Some(Duration::from_millis(until - now))
        } else {
            None
        }
    }

    pub fn set_blocked(&self, retry_after: Duration) {
        #[allow(clippy::cast_possible_truncation)]
        let until = crate::elapsed_millis() + retry_after.as_millis() as u64;
        self.blocked_until_ms.fetch_max(until, Ordering::Release);
    }
}

#[derive(Debug)]
pub struct BucketEntry {
    pub bucket: Bucket,
    released: Notify,
}

impl BucketEntry {
    fn new(hash: String) -> Self {
        Self {
            bucket: Bucket::new(hash),
            released: Notify::new(),
        }
    }

    /// Waits until a token is free, either released early or by the bucket resetting.
    async fn acquire(&self) {
        loop {
            let mut released = pin!(self.released.notified());
            released.as_mut().enable();
            if self.bucket.try_acquire() {
                return;
            }
            let _ = tokio::time::timeout(self.bucket.reset_in(), released).await;
        }
    }
}

/// Per-token rate limit state.
pub struct TokenState {
    pub global: GlobalRateLimit,
    pub health: TokenHealth,
    /// Maps a route key to the Discord bucket hash learned from response headers.
    pub route_map: DashMap<BucketKey, String>,
    /// Maps `bucket_hash:major_id` to the bucket entry.
    pub buckets: DashMap<String, Arc<BucketEntry>>,
}

impl TokenState {
    pub fn new(global_limit: u32) -> Self {
        Self {
            global: GlobalRateLimit::new(global_limit),
            health: TokenHealth::new(),
            route_map: DashMap::new(),
            buckets: DashMap::new(),
        }
    }

    fn bucket(&self, hash_key: &str) -> Arc<BucketEntry> {
        let entry = self
            .buckets
            .entry(hash_key.to_owned())
            .or_insert_with(|| Arc::new(BucketEntry::new(hash_key.to_owned())));
        Arc::clone(entry.value())
    }

    /// Evicts expired buckets along with the routes that point at them. Returns the eviction count.
    fn prune(&self, ttl: Duration) -> u64 {
        let before = self.buckets.len();
        self.buckets.retain(|_, e| !e.bucket.is_expired(ttl));
        let evicted = before.saturating_sub(self.buckets.len()) as u64;

        let mut bucket_key = String::new();
        self.route_map.retain(|route, hash| {
            bucket_key.clear();
            let _ = write!(bucket_key, "{hash}:{}", route.major_id);
            self.buckets.contains_key(&bucket_key)
        });

        evicted
    }
}

impl std::fmt::Debug for TokenState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenState")
            .field("global_limit", &self.global.limit())
            .field("routes", &self.route_map.len())
            .field("buckets", &self.buckets.len())
            .finish_non_exhaustive()
    }
}

/// Configuration for `MemoryRateLimiter`.
pub struct ManagerConfig {
    pub global_limit_default: u32,
    pub queue_timeout_ms: u64,
    pub overrides: HashMap<String, u32>,
    pub token_error_threshold: u32,
    pub webhook_404_threshold: u32,
}

impl Default for ManagerConfig {
    fn default() -> Self {
        Self {
            global_limit_default: 50,
            queue_timeout_ms: 5000,
            overrides: HashMap::new(),
            token_error_threshold: 5,
            webhook_404_threshold: 10,
        }
    }
}

/// In-memory rate limit manager.
pub struct MemoryRateLimiter {
    pub(crate) cloudflare: Arc<CloudflareState>,
    pub(crate) invalid_requests: InvalidRequestCounter,
    pub(crate) webhook_health: WebhookHealth,
    tokens: DashMap<String, Arc<TokenState>>,
    /// Shared state for unauthenticated requests (webhooks with token in URL).
    ip_state: Arc<TokenState>,
    global_limit_default: u32,
    queue_timeout: Duration,
    overrides: HashMap<String, u32>,
    token_error_threshold: u32,
    webhook_404_threshold: u32,
}

impl MemoryRateLimiter {
    pub fn new(config: ManagerConfig) -> Self {
        Self {
            cloudflare: Arc::new(CloudflareState::new()),
            invalid_requests: InvalidRequestCounter::new(),
            webhook_health: WebhookHealth::new(),
            tokens: DashMap::new(),
            ip_state: Arc::new(TokenState::new(config.global_limit_default)),
            global_limit_default: config.global_limit_default,
            queue_timeout: Duration::from_millis(config.queue_timeout_ms),
            overrides: config.overrides,
            token_error_threshold: config.token_error_threshold,
            webhook_404_threshold: config.webhook_404_threshold,
        }
    }

    /// Get or create the token state for the given auth type.
    fn get_state(&self, auth: &AuthType) -> Arc<TokenState> {
        match auth {
            AuthType::Bot(id) | AuthType::Bearer(id) => {
                if let Some(state) = self.tokens.get(id) {
                    return Arc::clone(state.value());
                }
                let limit = self
                    .overrides
                    .get(id)
                    .copied()
                    .unwrap_or(self.global_limit_default);
                let entry = self
                    .tokens
                    .entry(id.clone())
                    .or_insert_with(|| Arc::new(TokenState::new(limit)));
                Arc::clone(entry.value())
            }
            AuthType::Webhook => Arc::clone(&self.ip_state),
        }
    }

    /// Check rate limits before forwarding a request to Discord.
    pub async fn acquire(&self, auth: &AuthType, key: &BucketKey) -> AcquireResult {
        if let Some(retry_after) = self.cloudflare.is_blocked() {
            return AcquireResult::CloudflareLimited { retry_after };
        }

        if key.is_interaction() {
            return AcquireResult::Allowed;
        }

        let state = self.get_state(auth);

        if !matches!(auth, AuthType::Webhook) && state.health.is_disabled() {
            return AcquireResult::TokenDisabled;
        }

        if matches!(auth, AuthType::Webhook)
            && key.is_webhook()
            && self.webhook_health.is_disabled(&key.major_id)
        {
            return AcquireResult::WebhookDisabled;
        }

        if !key.bypasses_global() && !state.global.try_acquire() {
            let retry_after = Duration::from_secs(1);
            return AcquireResult::GlobalLimited { retry_after };
        }

        let hash_key = match state.route_map.get(key) {
            Some(hash) => format!("{}:{}", hash.value(), key.major_id),
            None => return AcquireResult::Allowed, // Unknown route: fail open
        };

        let entry = state.bucket(&hash_key);

        if entry.bucket.try_acquire() {
            return AcquireResult::Allowed;
        }

        match tokio::time::timeout(self.queue_timeout, entry.acquire()).await {
            Ok(()) => AcquireResult::Allowed,
            Err(_) if entry.bucket.try_acquire() => AcquireResult::Allowed,
            Err(_) => AcquireResult::BucketLimited {
                retry_after: entry.bucket.reset_in(),
            },
        }
    }

    /// Run periodic cleanup of expired buckets.
    pub async fn run_cleanup(&self, interval: Duration, ttl: Duration) {
        let mut tick = tokio::time::interval(interval);
        tick.tick().await;
        loop {
            tick.tick().await;
            self.cleanup_expired(ttl);
        }
    }

    /// Evict buckets that haven't been used within the given TTL.
    /// Also prunes stale `route_map` entries and empty token states.
    /// Returns the number of evicted bucket entries.
    pub fn cleanup_expired(&self, ttl: Duration) -> u64 {
        let mut evicted = self.ip_state.prune(ttl);
        self.tokens.retain(|_, state| {
            evicted += state.prune(ttl);
            !state.buckets.is_empty() || !state.route_map.is_empty() || state.health.is_disabled()
        });
        self.webhook_health.cleanup_idle();
        evicted
    }

    /// Update rate limit state from Discord response headers.
    pub fn update_from_response(
        &self,
        auth: &AuthType,
        key: &BucketKey,
        bucket_hash: Option<&str>,
        remaining: Option<u32>,
        limit: Option<u32>,
        reset_after: Option<f64>,
    ) {
        if key.is_interaction() {
            return;
        }

        let state = self.get_state(auth);

        // Learn bucket hash for this route
        if let Some(hash) = bucket_hash {
            let known = state.route_map.get(key).is_some_and(|h| *h == hash);
            if !known {
                state.route_map.insert(key.clone(), hash.to_owned());
            }

            let hash_key = format!("{hash}:{}", key.major_id);
            let entry = state.bucket(&hash_key);

            if let (Some(rem), Some(lim), Some(reset)) = (remaining, limit, reset_after) {
                entry.bucket.update(rem, lim, reset);
                entry.released.notify_waiters();
            }
        }
    }

    /// Handle a 429 response from Discord.
    pub fn handle_rate_limit(
        &self,
        auth: &AuthType,
        key: &BucketKey,
        is_global: bool,
        is_cloudflare: bool,
        retry_after: Duration,
    ) {
        if is_cloudflare {
            self.cloudflare.set_blocked(retry_after);
            return;
        }

        let state = self.get_state(auth);

        if is_global {
            state.global.set_blocked(retry_after);
            return;
        }

        let Some(hash_key) = state
            .route_map
            .get(key)
            .map(|hash| format!("{}:{}", hash.value(), key.major_id))
        else {
            return;
        };
        let Some(entry) = state.buckets.get(&hash_key) else {
            return;
        };
        entry
            .bucket
            .update(0, entry.bucket.limit(), retry_after.as_secs_f64());
    }

    /// Report a Discord response for health tracking. Returns a `HealthEvent`
    /// if a state transition occurred (token disabled, webhook disabled, etc.).
    pub fn report_response(
        &self,
        auth: &AuthType,
        key: &BucketKey,
        status: u16,
        has_via: bool,
    ) -> HealthEvent {
        if status == 403 && !has_via {
            self.cloudflare.set_blocked(Duration::from_mins(1));
            return HealthEvent::CloudflareBanned;
        }

        if key.is_interaction() {
            return HealthEvent::None;
        }

        match auth {
            AuthType::Bot(_) | AuthType::Bearer(_) => {
                let state = self.get_state(auth);
                if (200..300).contains(&status) {
                    state.health.report_success();
                } else if has_via
                    && status == 401
                    && state.health.report_error(self.token_error_threshold)
                {
                    return HealthEvent::TokenDisabled;
                }
            }
            AuthType::Webhook if key.is_webhook() => {
                if status == 404 {
                    if self
                        .webhook_health
                        .report_404(&key.major_id, self.webhook_404_threshold)
                    {
                        return HealthEvent::WebhookDisabled;
                    }
                } else {
                    self.webhook_health.report_success(&key.major_id);
                }
            }
            AuthType::Webhook => {}
        }

        HealthEvent::None
    }

    pub fn bucket_count(&self) -> usize {
        let mut total = self.ip_state.buckets.len();
        for token in &self.tokens {
            total += token.value().buckets.len();
        }
        total
    }

    #[inline]
    pub fn is_cloudflare_blocked(&self) -> bool {
        self.cloudflare.is_blocked().is_some()
    }

    #[inline]
    pub fn track_invalid(&self) -> u32 {
        self.invalid_requests.track()
    }

    #[inline]
    pub fn invalid_count(&self) -> u32 {
        self.invalid_requests.count()
    }
}

impl std::fmt::Debug for MemoryRateLimiter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemoryRateLimiter")
            .field("tokens", &self.tokens.len())
            .field("global_limit_default", &self.global_limit_default)
            .field("overrides", &self.overrides.len())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::{Method, Resource};

    fn test_key(method: &str, resource: Resource, major_id: &str) -> BucketKey {
        BucketKey {
            method: Method::from_http(method),
            resource,
            major_id: major_id.to_owned(),
            sub_resource: None,
        }
    }

    #[test]
    fn cloudflare_ban_is_never_shortened() {
        let cf = CloudflareState::new();
        cf.set_blocked(Duration::from_mins(10));
        cf.set_blocked(Duration::from_mins(1));

        let left = cf.is_blocked().expect("still blocked");
        assert!(left > Duration::from_mins(9), "shortened to {left:?}");
    }

    #[test]
    fn cloudflare_blocks_all() {
        let cf = CloudflareState::new();
        assert!(cf.is_blocked().is_none());

        cf.set_blocked(Duration::from_mins(1));
        assert!(cf.is_blocked().is_some());
    }

    #[tokio::test]
    async fn unknown_route_allows() {
        let manager = MemoryRateLimiter::new(ManagerConfig::default());
        let auth = AuthType::Bot("123".to_owned());
        let key = test_key("GET", Resource::Channels, "456");

        let result = manager.acquire(&auth, &key).await;
        assert!(matches!(result, AcquireResult::Allowed));
    }

    #[tokio::test]
    async fn global_limit_enforced() {
        let manager = MemoryRateLimiter::new(ManagerConfig {
            global_limit_default: 2,
            ..Default::default()
        });
        let auth = AuthType::Bot("123".to_owned());
        let key = test_key("GET", Resource::Channels, "456");

        assert!(matches!(
            manager.acquire(&auth, &key).await,
            AcquireResult::Allowed
        ));
        assert!(matches!(
            manager.acquire(&auth, &key).await,
            AcquireResult::Allowed
        ));
        assert!(matches!(
            manager.acquire(&auth, &key).await,
            AcquireResult::GlobalLimited { .. }
        ));
    }

    #[tokio::test]
    async fn interaction_skips_global() {
        let manager = MemoryRateLimiter::new(ManagerConfig {
            global_limit_default: 1,
            ..Default::default()
        });
        let auth = AuthType::Webhook;
        let regular = test_key("POST", Resource::Webhooks, "789");
        let interaction = test_key("POST", Resource::Interactions, "!");

        assert!(matches!(
            manager.acquire(&auth, &regular).await,
            AcquireResult::Allowed
        ));
        assert!(matches!(
            manager.acquire(&auth, &regular).await,
            AcquireResult::GlobalLimited { .. }
        ));
        assert!(matches!(
            manager.acquire(&auth, &interaction).await,
            AcquireResult::Allowed
        ));
    }

    #[tokio::test]
    async fn followup_skips_global_but_keeps_its_bucket() {
        let manager = MemoryRateLimiter::new(ManagerConfig {
            global_limit_default: 1,
            queue_timeout_ms: 50,
            ..Default::default()
        });
        let auth = AuthType::Bot("123".to_owned());
        let regular = test_key("GET", Resource::Channels, "1");
        let followup = test_key("PATCH", Resource::InteractionWebhooks, "111:ab");

        assert!(matches!(
            manager.acquire(&auth, &regular).await,
            AcquireResult::Allowed
        ));
        assert!(matches!(
            manager.acquire(&auth, &followup).await,
            AcquireResult::Allowed
        ));

        manager.update_from_response(&auth, &followup, Some("fh"), Some(0), Some(5), Some(60.0));
        assert!(matches!(
            manager.acquire(&auth, &followup).await,
            AcquireResult::BucketLimited { .. }
        ));
    }

    #[tokio::test]
    async fn interaction_learns_no_bucket() {
        let manager = MemoryRateLimiter::new(ManagerConfig::default());
        let auth = AuthType::Webhook;
        let key = test_key("POST", Resource::Interactions, "!");

        manager.update_from_response(&auth, &key, Some("abc"), Some(0), Some(1), Some(60.0));
        assert_eq!(manager.bucket_count(), 0);
        assert!(matches!(
            manager.acquire(&auth, &key).await,
            AcquireResult::Allowed
        ));
    }

    #[tokio::test]
    async fn interaction_404s_never_disable() {
        let manager = MemoryRateLimiter::new(ManagerConfig {
            webhook_404_threshold: 2,
            ..Default::default()
        });
        let auth = AuthType::Webhook;
        let key = test_key("POST", Resource::Interactions, "!");

        for _ in 0..5 {
            assert_eq!(
                manager.report_response(&auth, &key, 404, true),
                HealthEvent::None
            );
        }
        assert!(matches!(
            manager.acquire(&auth, &key).await,
            AcquireResult::Allowed
        ));
    }

    #[tokio::test]
    async fn non_webhook_404s_never_disable() {
        let manager = MemoryRateLimiter::new(ManagerConfig {
            webhook_404_threshold: 2,
            ..Default::default()
        });
        let auth = AuthType::Webhook;
        let missing = test_key("GET", Resource::Invites, "!");
        let other = test_key("GET", Resource::Unknown, "!");

        for _ in 0..5 {
            assert_eq!(
                manager.report_response(&auth, &missing, 404, true),
                HealthEvent::None
            );
        }
        assert!(matches!(
            manager.acquire(&auth, &other).await,
            AcquireResult::Allowed
        ));
    }

    #[tokio::test]
    async fn cloudflare_still_blocks_interactions() {
        let manager = MemoryRateLimiter::new(ManagerConfig::default());
        let auth = AuthType::Webhook;
        let key = test_key("POST", Resource::Interactions, "!");

        manager.cloudflare.set_blocked(Duration::from_mins(1));
        assert!(matches!(
            manager.acquire(&auth, &key).await,
            AcquireResult::CloudflareLimited { .. }
        ));
    }

    #[tokio::test]
    async fn cloudflare_blocks_request() {
        let manager = MemoryRateLimiter::new(ManagerConfig::default());
        let auth = AuthType::Bot("123".to_owned());
        let key = test_key("GET", Resource::Channels, "456");

        manager.cloudflare.set_blocked(Duration::from_mins(1));

        let result = manager.acquire(&auth, &key).await;
        assert!(matches!(result, AcquireResult::CloudflareLimited { .. }));
    }

    #[tokio::test]
    async fn bucket_learning_and_enforcement() {
        let manager = MemoryRateLimiter::new(ManagerConfig {
            queue_timeout_ms: 100,
            ..Default::default()
        });
        let auth = AuthType::Bot("123".to_owned());
        let key = test_key("GET", Resource::Channels, "456");

        // First request: unknown route, allowed
        assert!(matches!(
            manager.acquire(&auth, &key).await,
            AcquireResult::Allowed
        ));

        // Simulate Discord response: learn hash, 1 remaining
        manager.update_from_response(&auth, &key, Some("abc"), Some(1), Some(5), Some(5.0));

        // Second request: known route, bucket has 1 remaining
        assert!(matches!(
            manager.acquire(&auth, &key).await,
            AcquireResult::Allowed
        ));

        // Third request: bucket exhausted, will queue and timeout
        let result = manager.acquire(&auth, &key).await;
        assert!(matches!(result, AcquireResult::BucketLimited { .. }));
    }

    #[tokio::test]
    async fn separate_tokens_separate_state() {
        let manager = MemoryRateLimiter::new(ManagerConfig {
            global_limit_default: 1,
            ..Default::default()
        });
        let auth1 = AuthType::Bot("111".to_owned());
        let auth2 = AuthType::Bot("222".to_owned());
        let key = test_key("GET", Resource::Channels, "456");

        // Token 1 exhausts its global limit
        assert!(matches!(
            manager.acquire(&auth1, &key).await,
            AcquireResult::Allowed
        ));
        assert!(matches!(
            manager.acquire(&auth1, &key).await,
            AcquireResult::GlobalLimited { .. }
        ));

        // Token 2 is independent
        assert!(matches!(
            manager.acquire(&auth2, &key).await,
            AcquireResult::Allowed
        ));
    }

    #[tokio::test]
    async fn webhook_uses_ip_state() {
        let manager = MemoryRateLimiter::new(ManagerConfig {
            global_limit_default: 1,
            ..Default::default()
        });
        let auth = AuthType::Webhook;
        let key = test_key("POST", Resource::Webhooks, "789");

        assert!(matches!(
            manager.acquire(&auth, &key).await,
            AcquireResult::Allowed
        ));
        assert!(matches!(
            manager.acquire(&auth, &key).await,
            AcquireResult::GlobalLimited { .. }
        ));
    }

    #[test]
    fn handle_global_429() {
        let manager = MemoryRateLimiter::new(ManagerConfig::default());
        let auth = AuthType::Bot("123".to_owned());
        let key = test_key("GET", Resource::Channels, "456");

        manager.handle_rate_limit(&auth, &key, true, false, Duration::from_secs(5));

        // The global should now be blocked
        let state = manager.get_state(&auth);
        assert!(!state.global.try_acquire());
    }

    #[test]
    fn handle_cloudflare_429() {
        let manager = MemoryRateLimiter::new(ManagerConfig::default());
        let auth = AuthType::Bot("123".to_owned());
        let key = test_key("GET", Resource::Channels, "456");

        manager.handle_rate_limit(&auth, &key, false, true, Duration::from_secs(30));

        assert!(manager.cloudflare.is_blocked().is_some());
    }

    #[test]
    fn cleanup_evicts_expired_buckets() {
        let manager = MemoryRateLimiter::new(ManagerConfig::default());
        let auth = AuthType::Bot("123".to_owned());
        let key = test_key("GET", Resource::Channels, "456");

        manager.update_from_response(&auth, &key, Some("abc"), Some(5), Some(10), Some(1.0));

        let state = manager.get_state(&auth);
        assert_eq!(state.buckets.len(), 1);

        let evicted = manager.cleanup_expired(Duration::ZERO);
        assert_eq!(evicted, 1);
        assert_eq!(state.buckets.len(), 0);
    }

    #[test]
    fn cleanup_preserves_fresh_buckets() {
        let manager = MemoryRateLimiter::new(ManagerConfig::default());
        let auth = AuthType::Bot("123".to_owned());
        let key = test_key("GET", Resource::Channels, "456");

        manager.update_from_response(&auth, &key, Some("abc"), Some(5), Some(10), Some(1.0));

        let state = manager.get_state(&auth);
        assert_eq!(state.buckets.len(), 1);

        let evicted = manager.cleanup_expired(Duration::from_hours(1));
        assert_eq!(evicted, 0);
        assert_eq!(state.buckets.len(), 1);
    }

    #[test]
    fn cleanup_drops_routes_of_evicted_buckets() {
        let manager = MemoryRateLimiter::new(ManagerConfig::default());
        let auth = AuthType::Bot("123".to_owned());
        let live = test_key("GET", Resource::Channels, "1");
        let gone = test_key("GET", Resource::Channels, "2");

        manager.update_from_response(&auth, &live, Some("abc"), Some(5), Some(10), Some(1.0));
        manager.update_from_response(&auth, &gone, Some("abc"), Some(5), Some(10), Some(1.0));
        let state = manager.get_state(&auth);
        state.buckets.remove("abc:2");

        manager.cleanup_expired(Duration::from_hours(1));
        assert!(state.route_map.contains_key(&live));
        assert!(!state.route_map.contains_key(&gone));
    }

    #[test]
    fn cleanup_releases_idle_tokens() {
        let manager = MemoryRateLimiter::new(ManagerConfig::default());
        let auth = AuthType::Bearer("user".to_owned());
        let key = test_key("GET", Resource::Channels, "1");

        manager.update_from_response(&auth, &key, Some("abc"), Some(5), Some(10), Some(1.0));
        manager.cleanup_expired(Duration::ZERO);
        assert!(manager.tokens.is_empty());
    }

    #[tokio::test]
    async fn override_applies_custom_global_limit() {
        let mut overrides = HashMap::new();
        overrides.insert("bot1".to_owned(), 500);
        let manager = MemoryRateLimiter::new(ManagerConfig {
            global_limit_default: 1,
            overrides,
            ..Default::default()
        });
        let auth_overridden = AuthType::Bot("bot1".to_owned());
        let auth_default = AuthType::Bot("bot2".to_owned());
        let key = test_key("GET", Resource::Channels, "456");

        let state = manager.get_state(&auth_overridden);
        assert_eq!(state.global.limit(), 500);

        let state = manager.get_state(&auth_default);
        assert_eq!(state.global.limit(), 1);

        assert!(matches!(
            manager.acquire(&auth_overridden, &key).await,
            AcquireResult::Allowed
        ));
        assert!(matches!(
            manager.acquire(&auth_default, &key).await,
            AcquireResult::Allowed
        ));
        assert!(matches!(
            manager.acquire(&auth_default, &key).await,
            AcquireResult::GlobalLimited { .. }
        ));
    }

    #[tokio::test]
    async fn disabled_token_rejected() {
        let manager = MemoryRateLimiter::new(ManagerConfig {
            token_error_threshold: 2,
            ..Default::default()
        });
        let auth = AuthType::Bot("ban_me".to_owned());
        let key = test_key("GET", Resource::Channels, "456");

        manager.report_response(&auth, &key, 401, true);
        assert_eq!(
            manager.report_response(&auth, &key, 401, true),
            HealthEvent::TokenDisabled
        );

        assert!(matches!(
            manager.acquire(&auth, &key).await,
            AcquireResult::TokenDisabled
        ));
    }

    #[tokio::test]
    async fn webhook_disabled_rejected() {
        let manager = MemoryRateLimiter::new(ManagerConfig {
            webhook_404_threshold: 2,
            ..Default::default()
        });
        let auth = AuthType::Webhook;
        let key = test_key("POST", Resource::Webhooks, "dead_hook");

        manager.report_response(&auth, &key, 404, true);
        assert_eq!(
            manager.report_response(&auth, &key, 404, true),
            HealthEvent::WebhookDisabled
        );

        assert!(matches!(
            manager.acquire(&auth, &key).await,
            AcquireResult::WebhookDisabled
        ));
    }

    #[test]
    fn report_cloudflare_403_blocks() {
        let manager = MemoryRateLimiter::new(ManagerConfig::default());
        let auth = AuthType::Bot("123".to_owned());
        let key = test_key("GET", Resource::Channels, "456");

        assert_eq!(
            manager.report_response(&auth, &key, 403, false),
            HealthEvent::CloudflareBanned
        );
        assert!(manager.cloudflare.is_blocked().is_some());
    }

    #[test]
    fn report_success_resets_token_health() {
        let manager = MemoryRateLimiter::new(ManagerConfig {
            token_error_threshold: 3,
            ..Default::default()
        });
        let auth = AuthType::Bot("123".to_owned());
        let key = test_key("GET", Resource::Channels, "456");

        manager.report_response(&auth, &key, 401, true);
        manager.report_response(&auth, &key, 401, true);
        manager.report_response(&auth, &key, 200, true);
        assert_eq!(
            manager.report_response(&auth, &key, 401, true),
            HealthEvent::None
        );
    }

    #[tokio::test]
    async fn webhook_health_skip_for_bot_auth() {
        let manager = MemoryRateLimiter::new(ManagerConfig::default());
        let auth = AuthType::Bot("123".to_owned());
        let key = test_key("GET", Resource::Channels, "456");

        manager.webhook_health.report_404(&key.major_id, 1);
        assert!(matches!(
            manager.acquire(&auth, &key).await,
            AcquireResult::Allowed
        ));
    }

    #[tokio::test]
    async fn forbidden_never_disables_token() {
        let manager = MemoryRateLimiter::new(ManagerConfig {
            token_error_threshold: 2,
            ..Default::default()
        });
        let auth = AuthType::Bot("123".to_owned());
        let key = test_key("POST", Resource::Channels, "456");

        for _ in 0..5 {
            assert_eq!(
                manager.report_response(&auth, &key, 403, true),
                HealthEvent::None
            );
        }
        assert!(matches!(
            manager.acquire(&auth, &key).await,
            AcquireResult::Allowed
        ));
    }

    #[tokio::test]
    async fn cleanup_keeps_disabled_tokens() {
        let manager = MemoryRateLimiter::new(ManagerConfig {
            token_error_threshold: 1,
            ..Default::default()
        });
        let auth = AuthType::Bot("123".to_owned());
        let key = test_key("GET", Resource::Channels, "456");

        manager.report_response(&auth, &key, 401, true);
        manager.cleanup_expired(Duration::ZERO);
        assert!(matches!(
            manager.acquire(&auth, &key).await,
            AcquireResult::TokenDisabled
        ));
    }

    #[tokio::test]
    async fn waiter_acquires_after_reset() {
        let manager = MemoryRateLimiter::new(ManagerConfig {
            queue_timeout_ms: 5_000,
            ..Default::default()
        });
        let auth = AuthType::Bot("123".to_owned());
        let key = test_key("GET", Resource::Channels, "456");

        manager.update_from_response(&auth, &key, Some("abc"), Some(1), Some(1), Some(0.3));
        let _ = manager.acquire(&auth, &key).await;

        let start = std::time::Instant::now();
        assert!(matches!(
            manager.acquire(&auth, &key).await,
            AcquireResult::Allowed
        ));
        assert!(start.elapsed() < Duration::from_millis(1_500));
    }

    #[tokio::test]
    async fn waiter_acquires_after_drained_reset() {
        let manager = MemoryRateLimiter::new(ManagerConfig {
            queue_timeout_ms: 5_000,
            ..Default::default()
        });
        let auth = AuthType::Bot("123".to_owned());
        let key = test_key("GET", Resource::Channels, "456");

        manager.update_from_response(&auth, &key, Some("abc"), Some(0), Some(1), Some(0.3));

        let start = std::time::Instant::now();
        assert!(matches!(
            manager.acquire(&auth, &key).await,
            AcquireResult::Allowed
        ));
        assert!(start.elapsed() < Duration::from_millis(1_500));
    }

    #[tokio::test]
    async fn waiter_follows_earlier_reset() {
        let manager = Arc::new(MemoryRateLimiter::new(ManagerConfig {
            queue_timeout_ms: 5_000,
            ..Default::default()
        }));
        let auth = AuthType::Bot("123".to_owned());
        let key = test_key("GET", Resource::Channels, "456");

        manager.update_from_response(&auth, &key, Some("abc"), Some(0), Some(1), Some(60.0));

        let waiter = {
            let (manager, auth, key) = (Arc::clone(&manager), auth.clone(), key.clone());
            tokio::spawn(async move { manager.acquire(&auth, &key).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        manager.update_from_response(&auth, &key, Some("abc"), Some(0), Some(1), Some(0.1));

        let result = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("waiter kept sleeping on the stale reset")
            .unwrap();
        assert!(matches!(result, AcquireResult::Allowed));
    }

    #[tokio::test]
    async fn waiter_released_by_fresh_capacity() {
        let manager = Arc::new(MemoryRateLimiter::new(ManagerConfig {
            queue_timeout_ms: 5_000,
            ..Default::default()
        }));
        let auth = AuthType::Bot("123".to_owned());
        let key = test_key("GET", Resource::Channels, "456");

        manager.update_from_response(&auth, &key, Some("abc"), Some(0), Some(1), Some(60.0));

        let waiter = {
            let (manager, auth, key) = (Arc::clone(&manager), auth.clone(), key.clone());
            tokio::spawn(async move { manager.acquire(&auth, &key).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        manager.update_from_response(&auth, &key, Some("abc"), Some(1), Some(1), Some(60.0));

        let result = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("waiter not released")
            .unwrap();
        assert!(matches!(result, AcquireResult::Allowed));
    }
}
