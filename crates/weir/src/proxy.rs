use std::borrow::Cow;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderValue, Request, Response, StatusCode};
use metrics::{counter, histogram};
use tracing::{debug, error, warn};
use weir_ratelimit::memory::{AcquireResult, AuthType, HealthEvent};
use weir_ratelimit::route::parse_bucket_key;

use crate::request::Auth;
use crate::response::{has_via_header, RateLimitHeaders, RateLimitScope, MAX_RESET_AFTER_SECS};
use crate::server::AppState;

const DISCORD_BASE: &str = "https://discord.com";

/// Walks `std::error::Error::source` so reqwest/hyper causes surface in logs.
struct ErrorChain<'a>(&'a dyn std::error::Error);

impl std::fmt::Display for ErrorChain<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)?;
        let mut source = self.0.source();
        while let Some(err) = source {
            write!(f, " / caused by: {err}")?;
            source = err.source();
        }
        Ok(())
    }
}

/// Discord 429 response body with `retry_after` field.
#[derive(serde::Deserialize)]
struct RateLimitBody {
    retry_after: Option<f64>,
}

#[allow(clippy::too_many_lines, clippy::result_large_err)]
pub async fn handle(
    State(state): State<AppState>,
    req: Request<Body>,
) -> Result<Response<Body>, Response<Body>> {
    let (parts, body) = req.into_parts();
    let method = parts.method;
    let uri = parts.uri;
    let path = uri.path();
    let method_str: Cow<'static, str> = match method.as_str() {
        "GET" => Cow::Borrowed("GET"),
        "POST" => Cow::Borrowed("POST"),
        "PUT" => Cow::Borrowed("PUT"),
        "PATCH" => Cow::Borrowed("PATCH"),
        "DELETE" => Cow::Borrowed("DELETE"),
        "HEAD" => Cow::Borrowed("HEAD"),
        "OPTIONS" => Cow::Borrowed("OPTIONS"),
        other => Cow::Owned(other.to_owned()),
    };

    debug!(%method, %path, "proxying request");

    let request_start = Instant::now();
    let auth_type = extract_auth_type(&parts.headers);
    let bucket_key = parse_bucket_key(&method_str, path);

    let (auth_label, bot_id) = match &auth_type {
        AuthType::Bot(id) => ("bot", id.as_str()),
        AuthType::Bearer(_) => ("bearer", ""),
        AuthType::Webhook => ("webhook", ""),
    };
    let route_label = metrics_route(path);

    match state.rate_limiter.acquire(&auth_type, &bucket_key).await {
        AcquireResult::Allowed => {}
        AcquireResult::CloudflareLimited { retry_after } => {
            warn!("cloudflare rate limited");
            counter!("weir_rate_limited_total", "kind" => "cloudflare").increment(1);
            record_request(
                method_str,
                Cow::Borrowed("429"),
                auth_label,
                bot_id,
                route_label,
                request_start,
            );
            return Err(rate_limit_response(retry_after, LimitKind::Cloudflare));
        }
        AcquireResult::GlobalLimited { retry_after } => {
            debug!("global rate limited");
            counter!("weir_rate_limited_total", "kind" => "global").increment(1);
            record_request(
                method_str,
                Cow::Borrowed("429"),
                auth_label,
                bot_id,
                route_label,
                request_start,
            );
            return Err(rate_limit_response(retry_after, LimitKind::Global));
        }
        AcquireResult::BucketLimited { retry_after } => {
            debug!(bucket = %bucket_key, "bucket rate limited");
            counter!("weir_rate_limited_total", "kind" => "bucket").increment(1);
            record_request(
                method_str,
                Cow::Borrowed("429"),
                auth_label,
                bot_id,
                route_label,
                request_start,
            );
            return Err(rate_limit_response(retry_after, LimitKind::Bucket));
        }
        AcquireResult::QueueTimeout => {
            debug!(bucket = %bucket_key, "queue timeout");
            counter!("weir_rate_limited_total", "kind" => "queue_timeout").increment(1);
            record_request(
                method_str,
                Cow::Borrowed("429"),
                auth_label,
                bot_id,
                route_label,
                request_start,
            );
            return Err(rate_limit_response(
                Duration::from_secs(1),
                LimitKind::Bucket,
            ));
        }
        AcquireResult::TokenDisabled => {
            warn!("token disabled due to consecutive errors");
            counter!("weir_rate_limited_total", "kind" => "token_disabled").increment(1);
            record_request(
                method_str,
                Cow::Borrowed("403"),
                auth_label,
                bot_id,
                route_label,
                request_start,
            );
            return Err(error_response(StatusCode::FORBIDDEN, "token disabled"));
        }
        AcquireResult::WebhookDisabled => {
            debug!(webhook_id = %bucket_key.major_id, "webhook auto-disabled");
            counter!("weir_rate_limited_total", "kind" => "webhook_disabled").increment(1);
            record_request(
                method_str,
                Cow::Borrowed("404"),
                auth_label,
                bot_id,
                route_label,
                request_start,
            );
            return Err(error_response(StatusCode::NOT_FOUND, "webhook disabled"));
        }
    }

    let target_url = build_target_url(&uri);

    let mut outgoing = state
        .http_client
        .request(method, &target_url)
        .body(reqwest::Body::wrap_stream(body.into_data_stream()))
        .build()
        .map_err(|e| {
            warn!(error = %ErrorChain(&e), "failed to build outgoing request");
            record_request(
                method_str.clone(),
                Cow::Borrowed("500"),
                auth_label,
                bot_id,
                route_label.clone(),
                request_start,
            );
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "failed to build request")
        })?;

    for (name, value) in &parts.headers {
        if !is_hop_by_hop(name.as_str()) {
            outgoing.headers_mut().insert(name.clone(), value.clone());
        }
    }

    let discord_start = Instant::now();
    let response = state.http_client.execute(outgoing).await.map_err(|e| {
        warn!(error = %ErrorChain(&e), "discord request failed");
        record_request(
            method_str.clone(),
            Cow::Borrowed("502"),
            auth_label,
            bot_id,
            route_label.clone(),
            request_start,
        );
        error_response(StatusCode::BAD_GATEWAY, "discord request failed")
    })?;
    histogram!("weir_discord_latency_seconds", "route" => route_label.clone())
        .record(discord_start.elapsed().as_secs_f64());

    let status = response.status();
    let headers = response.headers().clone();

    let rl_headers = RateLimitHeaders::from_headers(&headers);
    let has_via = has_via_header(&headers);

    match state
        .rate_limiter
        .report_response(&auth_type, &bucket_key, status.as_u16(), has_via)
        .await
    {
        HealthEvent::TokenDisabled => {
            warn!("token auto-disabled due to consecutive errors");
            counter!("weir_protection_events_total", "event" => "token_disabled").increment(1);
        }
        HealthEvent::WebhookDisabled => {
            warn!(webhook_id = %bucket_key.major_id, "webhook auto-disabled");
            counter!("weir_protection_events_total", "event" => "webhook_disabled").increment(1);
        }
        HealthEvent::CloudflareBanned => {
            warn!("cloudflare ban detected (403 without via header)");
            counter!("weir_protection_events_total", "event" => "cloudflare_banned").increment(1);
        }
        HealthEvent::None => {}
    }

    let is_invalid = has_via
        && (matches!(status.as_u16(), 401 | 403)
            || (status == StatusCode::TOO_MANY_REQUESTS
                && rl_headers.scope != Some(RateLimitScope::Shared)));
    if is_invalid {
        counter!("weir_invalid_requests_total").increment(1);
        let count = state.rate_limiter.track_invalid().await;
        if count >= 9500 {
            error!(count, "approaching invalid request limit (10000/10min)");
        } else if count >= 8000 {
            warn!(count, "high invalid request count (10000/10min)");
        }
    }

    // Buffer body only for 401 (forensic log) and 429 (retry_after parsing);
    // stream everything else directly to the client.
    let needs_body = status == StatusCode::TOO_MANY_REQUESTS || status == StatusCode::UNAUTHORIZED;

    let (response_body, is_429) = if needs_body {
        let body_bytes = response.bytes().await.map_err(|e| {
            warn!(error = %ErrorChain(&e), "failed to read discord response body");
            record_request(
                method_str.clone(),
                Cow::Borrowed("502"),
                auth_label,
                bot_id,
                route_label.clone(),
                request_start,
            );
            error_response(StatusCode::BAD_GATEWAY, "failed to read response body")
        })?;

        if status == StatusCode::UNAUTHORIZED {
            let resp_body = String::from_utf8_lossy(&body_bytes);
            let safe_url = redact_url_tokens(&target_url);
            let req_headers: Vec<String> = parts
                .headers
                .iter()
                .map(|(name, value)| {
                    let v = if name.as_str() == "authorization" {
                        let s = value.to_str().unwrap_or("<binary>");
                        if s.len() > 20 {
                            format!("{}...{}", &s[..10], &s[s.len() - 5..])
                        } else {
                            "<short>".into()
                        }
                    } else {
                        value.to_str().unwrap_or("<binary>").to_owned()
                    };
                    format!("{name}: {v}")
                })
                .collect();
            warn!(
                method = %method_str,
                url = %safe_url,
                auth_type = %auth_label,
                response = %resp_body,
                headers = ?req_headers,
                "401 UNAUTHORIZED from Discord"
            );
        }

        let is_429 = status == StatusCode::TOO_MANY_REQUESTS;
        if is_429 {
            handle_429(
                &state,
                &auth_type,
                &bucket_key,
                &rl_headers,
                has_via,
                &body_bytes,
            )
            .await;
        }

        (Body::from(body_bytes), is_429)
    } else {
        (Body::from_stream(response.bytes_stream()), false)
    };

    if !is_429 {
        state
            .rate_limiter
            .update_from_response(
                &auth_type,
                &bucket_key,
                rl_headers.bucket.as_deref(),
                rl_headers.remaining,
                rl_headers.limit,
                rl_headers.reset_after,
            )
            .await;
    }

    let status_cow = status_to_cow(status);

    if status.is_server_error()
        || (status.is_client_error() && status != StatusCode::TOO_MANY_REQUESTS)
    {
        counter!("weir_discord_errors_total", "status" => status_cow.clone()).increment(1);
    }

    record_request(
        method_str,
        status_cow,
        auth_label,
        bot_id,
        route_label,
        request_start,
    );

    let mut builder = Response::builder().status(status.as_u16());
    for (name, value) in &headers {
        builder = builder.header(name, value);
    }
    builder = builder.header("x-sent-by-proxy", "weir");

    builder.body(response_body).map_err(|e| {
        warn!(error = %ErrorChain(&e), "failed to build proxy response");
        error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed to build response",
        )
    })
}

fn record_request(
    method: Cow<'static, str>,
    status: Cow<'static, str>,
    auth_label: &'static str,
    bot_id: &str,
    route: String,
    start: Instant,
) {
    counter!("weir_requests_total",
        "method" => method.clone(),
        "status" => status,
        "auth_type" => auth_label,
        "bot_id" => bot_id.to_owned(),
        "route" => route.clone()
    )
    .increment(1);
    histogram!("weir_request_duration_seconds",
        "method" => method,
        "route" => route
    )
    .record(start.elapsed().as_secs_f64());
}

#[inline]
fn status_to_cow(status: StatusCode) -> Cow<'static, str> {
    match status.as_u16() {
        200 => Cow::Borrowed("200"),
        201 => Cow::Borrowed("201"),
        204 => Cow::Borrowed("204"),
        304 => Cow::Borrowed("304"),
        400 => Cow::Borrowed("400"),
        401 => Cow::Borrowed("401"),
        403 => Cow::Borrowed("403"),
        404 => Cow::Borrowed("404"),
        429 => Cow::Borrowed("429"),
        500 => Cow::Borrowed("500"),
        502 => Cow::Borrowed("502"),
        503 => Cow::Borrowed("503"),
        _ => Cow::Owned(status.as_str().to_owned()),
    }
}

fn extract_auth_type(headers: &axum::http::HeaderMap) -> AuthType {
    if let Some(auth_header) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
        let auth = Auth::from_header(auth_header);
        match auth {
            Auth::Bot { bot_id } if !bot_id.is_empty() => AuthType::Bot(bot_id),
            Auth::Bot { .. } => {
                warn!("bot token has no decodable id, treating as unauthenticated");
                AuthType::Webhook
            }
            Auth::Bearer { token_key } => AuthType::Bearer(token_key),
            Auth::None => AuthType::Webhook,
        }
    } else {
        AuthType::Webhook
    }
}

async fn handle_429(
    state: &AppState,
    auth: &AuthType,
    key: &weir_ratelimit::route::BucketKey,
    rl_headers: &RateLimitHeaders,
    has_via: bool,
    body: &[u8],
) {
    let is_global = rl_headers.is_global;
    let is_cloudflare = !has_via;
    let retry_after_secs = retry_after_secs(rl_headers, body);

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let retry_after = Duration::from_millis((retry_after_secs * 1000.0) as u64);

    if is_cloudflare {
        warn!(
            retry_after_ms = retry_after.as_millis(),
            "cloudflare 429 detected (no via header)"
        );
        counter!("weir_discord_429_total", "scope" => "cloudflare").increment(1);
    } else if is_global {
        warn!(
            retry_after_ms = retry_after.as_millis(),
            "global 429 from discord"
        );
        counter!("weir_discord_429_total", "scope" => "global").increment(1);
    } else {
        debug!(bucket = %key, retry_after_ms = retry_after.as_millis(), "per-route 429 from discord");
        counter!("weir_discord_429_total", "scope" => "per_route").increment(1);
    }

    state
        .rate_limiter
        .handle_rate_limit(auth, key, is_global, is_cloudflare, retry_after)
        .await;

    state
        .rate_limiter
        .update_from_response(
            auth,
            key,
            rl_headers.bucket.as_deref(),
            Some(0),
            rl_headers.limit,
            Some(retry_after_secs),
        )
        .await;
}

fn retry_after_secs(rl_headers: &RateLimitHeaders, body: &[u8]) -> f64 {
    let body_retry = serde_json::from_slice::<RateLimitBody>(body)
        .ok()
        .and_then(|b| b.retry_after);
    [
        rl_headers.reset_after,
        body_retry.or(rl_headers.retry_after),
    ]
    .into_iter()
    .flatten()
    .reduce(f64::max)
    .unwrap_or(1.0)
    .clamp(0.0, MAX_RESET_AFTER_SECS)
}

#[inline]
fn build_target_url(uri: &axum::http::Uri) -> String {
    let path = uri.path();
    match uri.query() {
        Some(q) => format!("{DISCORD_BASE}{path}?{q}"),
        None => format!("{DISCORD_BASE}{path}"),
    }
}

#[inline]
fn is_hop_by_hop(name: &str) -> bool {
    matches!(
        name,
        "host"
            | "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "content-length"
    )
}

/// Webhook and interaction tokens live in the path and are credentials.
pub(crate) fn redact_path(path: &str) -> Cow<'_, str> {
    if !path.split('/').any(|seg| seg.len() >= 60) {
        return Cow::Borrowed(path);
    }
    Cow::Owned(
        path.split('/')
            .map(|seg| if seg.len() >= 60 { "<redacted>" } else { seg })
            .collect::<Vec<_>>()
            .join("/"),
    )
}

/// Redact long path segments (tokens) from URLs before logging.
fn redact_url_tokens(url: &str) -> String {
    // Split at the path portion after the host
    let (prefix, path_and_query) = if let Some(pos) = url.find("discord.com") {
        let host_end = pos + "discord.com".len();
        (&url[..host_end], &url[host_end..])
    } else {
        return url.to_owned();
    };

    let (path, query) = match path_and_query.find('?') {
        Some(pos) => (&path_and_query[..pos], Some(&path_and_query[pos..])),
        None => (path_and_query, None),
    };

    let redacted_path = redact_path(path);

    match query {
        Some(q) => format!("{prefix}{redacted_path}{q}"),
        None => format!("{prefix}{redacted_path}"),
    }
}

fn error_response(status: StatusCode, message: &str) -> Response<Body> {
    let body = format!(r#"{{"error":"{message}","proxy":"weir"}}"#);

    Response::builder()
        .status(status)
        .header("content-type", HeaderValue::from_static("application/json"))
        .header("x-sent-by-proxy", HeaderValue::from_static("weir"))
        .body(Body::from(body))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

/// Normalize a Discord API path into a bounded-cardinality metrics label.
///
/// Replaces snowflake IDs with `{id}`, long tokens (webhook/interaction) with
/// `{token}`, and other variable segments (emoji, etc.) with `{val}`.
/// Keeps keywords like `messages`, `@me`, `@original` intact.
fn metrics_route(path: &str) -> String {
    let path = path.trim_start_matches('/');
    // Strip query string
    let path = path.split('?').next().unwrap_or(path);
    // Strip /api/v{N}/ prefix
    let path = if let Some(rest) = path.strip_prefix("api/") {
        if rest.starts_with('v') && rest.as_bytes().get(1).is_some_and(u8::is_ascii_digit) {
            rest.split_once('/').map_or(rest, |(_, after)| after)
        } else {
            rest
        }
    } else {
        path
    };

    let mut result = String::with_capacity(path.len());

    for segment in path.split('/') {
        if segment.is_empty() {
            continue;
        }
        result.push('/');

        if segment.starts_with('@') || segment.starts_with("%40") {
            result.push('@');
            let name = segment
                .strip_prefix('@')
                .or_else(|| segment.strip_prefix("%40"))
                .unwrap_or(segment);
            result.push_str(name);
        } else if !segment.is_empty() && segment.bytes().all(|b| b.is_ascii_digit()) {
            result.push_str("{id}");
        } else if segment.len() >= 60 {
            result.push_str("{token}");
        } else if is_api_keyword(segment) {
            result.push_str(segment);
        } else {
            result.push_str("{val}");
        }
    }

    if result.is_empty() {
        result.push('/');
    }

    result
}

/// Returns true for segments that are fixed Discord API path keywords.
/// Matches lowercase alpha with optional hyphens (e.g., `messages`, `auto-moderation`).
#[inline]
fn is_api_keyword(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty()
        && bytes[0].is_ascii_lowercase()
        && bytes.iter().all(|&b| b.is_ascii_lowercase() || b == b'-')
}

/// Crafted 429 flavor. `Cloudflare` deliberately omits the `via` header:
/// clients (e.g. JDA) read a via-less 429 as an upstream Cloudflare ban.
#[derive(Clone, Copy, PartialEq)]
enum LimitKind {
    Cloudflare,
    Global,
    Bucket,
}

fn rate_limit_response(retry_after: Duration, kind: LimitKind) -> Response<Body> {
    let retry_secs = retry_after.as_secs_f64();
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let retry_header = format!("{}", retry_secs.ceil() as u64);
    let is_global = kind == LimitKind::Global;
    let body = format!(
        r#"{{"message":"You are being rate limited.","retry_after":{retry_secs:.3},"global":{is_global},"proxy":"weir"}}"#
    );

    let mut builder = Response::builder()
        .status(StatusCode::TOO_MANY_REQUESTS)
        .header("content-type", HeaderValue::from_static("application/json"))
        .header(
            "retry-after",
            HeaderValue::from_str(&retry_header).unwrap_or(HeaderValue::from_static("1")),
        )
        .header("x-sent-by-proxy", HeaderValue::from_static("weir"));

    if kind != LimitKind::Cloudflare {
        builder = builder.header("via", HeaderValue::from_static("1.1 weir"));
    }
    if is_global {
        builder = builder.header("x-ratelimit-global", HeaderValue::from_static("true"));
    }

    builder
        .body(Body::from(body))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderMap;

    use super::*;

    #[test]
    fn bucket_429_carries_via() {
        let resp = rate_limit_response(Duration::from_secs(1), LimitKind::Bucket);
        assert_eq!(resp.headers().get("via").unwrap(), "1.1 weir");
        assert!(resp.headers().get("x-ratelimit-global").is_none());
    }

    #[test]
    fn global_429_carries_via_and_global_header() {
        let resp = rate_limit_response(Duration::from_secs(1), LimitKind::Global);
        assert_eq!(resp.headers().get("via").unwrap(), "1.1 weir");
        assert_eq!(resp.headers().get("x-ratelimit-global").unwrap(), "true");
    }

    #[test]
    fn cloudflare_429_omits_via() {
        let resp = rate_limit_response(Duration::from_secs(30), LimitKind::Cloudflare);
        assert!(resp.headers().get("via").is_none());
        assert_eq!(resp.headers().get("retry-after").unwrap(), "30");
    }

    #[test]
    fn retry_after_prefers_precise_sources() {
        let mut headers = HeaderMap::new();
        headers.insert("x-ratelimit-reset-after", "0.25".parse().unwrap());
        headers.insert("retry-after", "1".parse().unwrap());
        let route = RateLimitHeaders::from_headers(&headers);

        let mut headers = HeaderMap::new();
        headers.insert("retry-after", "65".parse().unwrap());
        let cloudflare = RateLimitHeaders::from_headers(&headers);

        let bare = RateLimitHeaders::from_headers(&HeaderMap::new());

        for (rl, body, want) in [
            (&route, &br#"{"retry_after": 0.3}"#[..], 0.3),
            (&route, b"<html>", 1.0),
            (&cloudflare, b"<html>", 65.0),
            (&bare, br#"{"retry_after": 70.2}"#, 70.2),
            (&bare, b"", 1.0),
        ] {
            let got = retry_after_secs(rl, body);
            assert!((got - want).abs() < f64::EPSILON, "{got} != {want}");
        }
    }

    #[test]
    fn metrics_route_channels_messages() {
        assert_eq!(
            metrics_route("/api/v10/channels/123456789012345678/messages/987654321098765432"),
            "/channels/{id}/messages/{id}"
        );
    }

    #[test]
    fn metrics_route_channels_messages_no_api_prefix() {
        assert_eq!(
            metrics_route("/channels/123456789012345678/messages"),
            "/channels/{id}/messages"
        );
    }

    #[test]
    fn metrics_route_webhooks_with_token() {
        let token = "abcdefghijklmnopqrstuvwxyz1234567890ABCDEFGHIJKLMNOPQRSTUVWXYZ1234567890";
        let path = format!("/api/v10/webhooks/123456789012345678/{token}/messages/@original");
        assert_eq!(
            metrics_route(&path),
            "/webhooks/{id}/{token}/messages/@original"
        );
    }

    #[test]
    fn metrics_route_interactions_callback() {
        let token = "aW50ZXJhY3Rpb246MTIzNDU2Nzg5MDEyMzQ1Njc4OjE2OTk5OTk5OTk6dGVzdA";
        let path = format!("/api/v10/interactions/123456789012345678/{token}/callback");
        assert_eq!(metrics_route(&path), "/interactions/{id}/{token}/callback");
    }

    #[test]
    fn metrics_route_users_me() {
        assert_eq!(metrics_route("/api/v10/users/@me"), "/users/@me");
    }

    #[test]
    fn metrics_route_gateway_bot() {
        assert_eq!(metrics_route("/api/v10/gateway/bot"), "/gateway/bot");
    }

    #[test]
    fn metrics_route_applications_commands() {
        assert_eq!(
            metrics_route("/api/v10/applications/123456789012345678/commands"),
            "/applications/{id}/commands"
        );
    }

    #[test]
    fn metrics_route_guilds_channels() {
        assert_eq!(
            metrics_route("/api/v10/guilds/123456789012345678/channels"),
            "/guilds/{id}/channels"
        );
    }

    #[test]
    fn metrics_route_webhook_execute() {
        let token = "abcdefghijklmnopqrstuvwxyz1234567890ABCDEFGHIJKLMNOPQRSTUVWXYZ1234567890";
        let path = format!("/api/v10/webhooks/123456789012345678/{token}");
        assert_eq!(metrics_route(&path), "/webhooks/{id}/{token}");
    }

    #[test]
    fn metrics_route_reaction_emoji() {
        assert_eq!(
            metrics_route("/api/v10/channels/123456789012345678/messages/987654321098765432/reactions/%F0%9F%91%8D/@me"),
            "/channels/{id}/messages/{id}/reactions/{val}/@me"
        );
    }

    #[test]
    fn metrics_route_unversioned_api() {
        assert_eq!(
            metrics_route("/api/channels/123456789012345678/messages"),
            "/channels/{id}/messages"
        );
    }

    #[test]
    fn metrics_route_auto_moderation() {
        assert_eq!(
            metrics_route("/api/v10/guilds/123456789012345678/auto-moderation/rules"),
            "/guilds/{id}/auto-moderation/rules"
        );
    }

    #[test]
    fn metrics_route_empty_path() {
        assert_eq!(metrics_route("/"), "/");
    }

    #[test]
    fn metrics_route_query_string_stripped() {
        assert_eq!(
            metrics_route("/api/v10/channels/123456789012345678/messages?limit=50"),
            "/channels/{id}/messages"
        );
    }

    #[test]
    fn metrics_route_api_non_version_v_prefix() {
        assert_eq!(metrics_route("/api/voice/regions"), "/voice/regions");
    }

    #[test]
    fn metrics_route_url_encoded_at_original() {
        let token = "abcdefghijklmnopqrstuvwxyz1234567890ABCDEFGHIJKLMNOPQRSTUVWXYZ1234567890";
        let path = format!("/api/v10/webhooks/123456789012345678/{token}/messages/%40original");
        assert_eq!(
            metrics_route(&path),
            "/webhooks/{id}/{token}/messages/@original"
        );
    }
}
