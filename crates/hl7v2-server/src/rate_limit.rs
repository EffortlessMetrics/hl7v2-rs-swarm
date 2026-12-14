//! Per-client rate limiting shared by the HTTP and gRPC transports.
//!
//! # Design
//!
//! - **Algorithm**: one token bucket per client. A bucket starts full
//!   (`burst` tokens), refills continuously at `per_second` tokens per second,
//!   and each request costs one token. This matches the ingress-parity
//!   defaults documented in `DEPLOYMENT.md` (~120 requests/minute, burst 20).
//! - **Keying**: the client IP address. The HTTP transport uses the socket
//!   peer address unless `HL7V2_TRUST_PROXY_HEADERS=true` explicitly opts in
//!   to `X-Forwarded-For` (see below). The gRPC transport always uses the
//!   socket peer address from `Request::remote_addr()`. Requests with no
//!   identifiable peer share a single bucket, so an unknown client cannot
//!   bypass the limiter.
//! - **Bounded memory and bounded work**: the bucket table is capped at
//!   `max_clients`. When the table is full, the least recently used entry among
//!   a small arbitrary sample of the table is evicted. Sampling keeps eviction
//!   O(1) so a flood of distinct source addresses can neither grow the table
//!   without bound nor turn each new client into an O(max_clients) scan.
//! - **Proxy trust**: `X-Forwarded-For` is client-controlled unless a trusted
//!   reverse proxy rewrites or appends to it. The default is therefore to
//!   ignore it and key on the socket peer address ("fail closed"). When trust
//!   is explicitly enabled, the *right-most* well-formed entry is used because
//!   that is the value appended by the directly connected proxy; trusting
//!   arbitrary left-most entries would let clients spoof their identity.
//!   Enable `HL7V2_TRUST_PROXY_HEADERS` only when exactly one trusted reverse
//!   proxy sits in front of the server and that proxy sets the header.
//!
//! Both transports share the same [`RateLimiter`] type, configuration and
//! eviction policy, so tuning one transport tunes the other.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, Request as HttpRequest, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use tonic::Request as GrpcRequest;
use tonic::Status;
use tonic::metadata::MetadataValue;

/// Default sustained rate, in requests per second, for each client.
pub const DEFAULT_PER_SECOND: u32 = 2;
/// Default burst size (maximum tokens held by one bucket).
pub const DEFAULT_BURST: u32 = 20;
/// Default maximum number of tracked clients.
pub const DEFAULT_MAX_CLIENTS: usize = 10_000;

/// Upper bounds for configured values. They keep the limiter's own arithmetic
/// and memory use bounded even when an operator supplies a typo.
const MAX_PER_SECOND: u32 = 1_000_000;
const MAX_BURST: u32 = 1_000_000;
const MAX_CLIENTS: usize = 1_000_000;

/// Number of entries inspected when choosing an approximate-LRU victim.
///
/// A fixed-size sample keeps eviction O(1); exact LRU would scan the whole
/// table on every new client once the cap is reached.
const EVICTION_SAMPLE: usize = 8;

/// Token accounting precision: one request costs this many units.
const TOKENS_PER_REQUEST: u64 = 1_000_000;

/// Environment variable names understood by [`RateLimitConfig::from_env`].
const ENV_ENABLED: &str = "HL7V2_RATE_LIMIT_ENABLED";
const ENV_PER_SECOND: &str = "HL7V2_RATE_LIMIT_PER_SECOND";
const ENV_BURST: &str = "HL7V2_RATE_LIMIT_BURST";
const ENV_MAX_CLIENTS: &str = "HL7V2_RATE_LIMIT_MAX_CLIENTS";
const ENV_TRUST_PROXY_HEADERS: &str = "HL7V2_TRUST_PROXY_HEADERS";

/// HTTP header carrying a comma-separated chain of client addresses.
const FORWARDED_FOR_HEADER: &str = "x-forwarded-for";

/// Rate limiter configuration.
///
/// The settings are not secret, so they are serialized verbatim in
/// `--print-config` output and in startup logs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RateLimitConfig {
    /// Whether the limiter is enforced. When `false` both transports admit
    /// every request and no client is tracked.
    pub enabled: bool,
    /// Sustained tokens added per second, per client.
    pub per_second: u32,
    /// Maximum tokens a single client bucket can hold (burst allowance).
    pub burst: u32,
    /// Maximum number of client buckets retained in memory.
    pub max_clients: usize,
    /// Trust `X-Forwarded-For` from a directly connected reverse proxy.
    pub trust_proxy_headers: bool,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            per_second: DEFAULT_PER_SECOND,
            burst: DEFAULT_BURST,
            max_clients: DEFAULT_MAX_CLIENTS,
            trust_proxy_headers: false,
        }
    }
}

impl RateLimitConfig {
    /// Build a configuration from raw optional string values.
    ///
    /// `None` means "not configured" and falls back to the default for that
    /// knob. Values are validated eagerly so a typo fails startup instead of
    /// silently disabling the limiter.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::Config`] when a value does not parse or falls
    /// outside the accepted range.
    pub fn from_values(
        enabled: Option<&str>,
        per_second: Option<&str>,
        burst: Option<&str>,
        max_clients: Option<&str>,
        trust_proxy_headers: Option<&str>,
    ) -> crate::Result<Self> {
        let defaults = Self::default();

        let config = Self {
            enabled: match enabled {
                Some(value) => parse_bool(ENV_ENABLED, value)?,
                None => defaults.enabled,
            },
            per_second: match per_second {
                Some(value) => parse_u32(ENV_PER_SECOND, value)?,
                None => defaults.per_second,
            },
            burst: match burst {
                Some(value) => parse_u32(ENV_BURST, value)?,
                None => defaults.burst,
            },
            max_clients: match max_clients {
                Some(value) => parse_usize(ENV_MAX_CLIENTS, value)?,
                None => defaults.max_clients,
            },
            trust_proxy_headers: match trust_proxy_headers {
                Some(value) => parse_bool(ENV_TRUST_PROXY_HEADERS, value)?,
                None => defaults.trust_proxy_headers,
            },
        };

        config.validate()?;

        Ok(config)
    }

    /// Build a configuration from the process environment.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::Config`] when a configured value does not parse
    /// or falls outside the accepted range.
    pub fn from_env() -> crate::Result<Self> {
        let enabled = std::env::var(ENV_ENABLED).ok();
        let per_second = std::env::var(ENV_PER_SECOND).ok();
        let burst = std::env::var(ENV_BURST).ok();
        let max_clients = std::env::var(ENV_MAX_CLIENTS).ok();
        let trust_proxy_headers = std::env::var(ENV_TRUST_PROXY_HEADERS).ok();

        Self::from_values(
            enabled.as_deref(),
            per_second.as_deref(),
            burst.as_deref(),
            max_clients.as_deref(),
            trust_proxy_headers.as_deref(),
        )
    }

    /// Validate the numeric ranges and required relationships.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::Config`] when any value is zero or exceeds the
    /// documented safety ceiling.
    pub fn validate(&self) -> crate::Result<()> {
        if self.per_second == 0 {
            return Err(crate::Error::Config(format!(
                "{ENV_PER_SECOND} must be at least 1 when rate limiting is configured"
            )));
        }
        if self.per_second > MAX_PER_SECOND {
            return Err(crate::Error::Config(format!(
                "{ENV_PER_SECOND} must not exceed {MAX_PER_SECOND}, got {}",
                self.per_second
            )));
        }
        if self.burst == 0 {
            return Err(crate::Error::Config(format!(
                "{ENV_BURST} must be at least 1 when rate limiting is configured"
            )));
        }
        if self.burst > MAX_BURST {
            return Err(crate::Error::Config(format!(
                "{ENV_BURST} must not exceed {MAX_BURST}, got {}",
                self.burst
            )));
        }
        if self.max_clients == 0 {
            return Err(crate::Error::Config(format!(
                "{ENV_MAX_CLIENTS} must be at least 1 when rate limiting is configured"
            )));
        }
        if self.max_clients > MAX_CLIENTS {
            return Err(crate::Error::Config(format!(
                "{ENV_MAX_CLIENTS} must not exceed {MAX_CLIENTS}, got {}",
                self.max_clients
            )));
        }

        Ok(())
    }
}

fn parse_bool(name: &str, value: &str) -> crate::Result<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err(crate::Error::Config(format!(
            "{name} must be a boolean (true/false), got {value:?}"
        ))),
    }
}

fn parse_u32(name: &str, value: &str) -> crate::Result<u32> {
    value.trim().parse::<u32>().map_err(|error| {
        crate::Error::Config(format!("{name} must be an integer, got {value:?}: {error}"))
    })
}

fn parse_usize(name: &str, value: &str) -> crate::Result<usize> {
    value.trim().parse::<usize>().map_err(|error| {
        crate::Error::Config(format!("{name} must be an integer, got {value:?}: {error}"))
    })
}

/// Identity used to select a bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClientKey {
    /// A resolved client IP address.
    Ip(IpAddr),
    /// Traffic whose peer could not be identified; shares one bucket.
    Shared,
}

/// Outcome of a single limiter check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimitDecision {
    /// Whether the request may proceed.
    pub allowed: bool,
    /// How long the client should wait before retrying.
    pub retry_after: Duration,
    /// Tokens still available after this check (0 when rejected).
    pub remaining: u32,
}

struct Bucket {
    tokens: u64,
    last_refill: Instant,
    last_seen: Instant,
}

struct BucketMap {
    buckets: HashMap<ClientKey, Bucket>,
}

/// Shared, bounded per-client token-bucket limiter.
pub struct RateLimiter {
    config: RateLimitConfig,
    buckets: Mutex<BucketMap>,
}

impl RateLimiter {
    /// Build a limiter for `config`.
    ///
    /// Numeric values are clamped to safe minimums here because the builder
    /// API cannot fail; [`RateLimitConfig::from_values`] is the validating path
    /// used for environment configuration.
    pub fn new(mut config: RateLimitConfig) -> Self {
        config.per_second = config.per_second.clamp(1, MAX_PER_SECOND);
        config.burst = config.burst.clamp(1, MAX_BURST);
        config.max_clients = config.max_clients.clamp(1, MAX_CLIENTS);

        Self {
            config,
            buckets: Mutex::new(BucketMap {
                buckets: HashMap::new(),
            }),
        }
    }

    /// Build a limiter that admits every request and tracks no clients.
    pub fn disabled() -> Self {
        Self::new(RateLimitConfig {
            enabled: false,
            ..RateLimitConfig::default()
        })
    }

    /// Effective configuration.
    pub fn config(&self) -> &RateLimitConfig {
        &self.config
    }

    /// Number of client buckets currently retained.
    pub fn tracked_clients(&self) -> usize {
        lock_buckets(&self.buckets).buckets.len()
    }

    /// Resolve the bucket key for a request.
    ///
    /// `peer` is the socket peer address when known. `forwarded_for` is the
    /// raw `X-Forwarded-For` header value, which is ignored unless the
    /// configuration explicitly trusts proxy headers.
    pub fn client_key(&self, peer: Option<IpAddr>, forwarded_for: Option<&str>) -> ClientKey {
        if self.config.trust_proxy_headers
            && let Some(forwarded) = forwarded_for.and_then(parse_rightmost_forwarded_for)
        {
            return ClientKey::Ip(forwarded);
        }

        match peer {
            Some(ip) => ClientKey::Ip(ip),
            None => ClientKey::Shared,
        }
    }

    /// Consume one token for `key`.
    pub fn check(&self, key: ClientKey) -> RateLimitDecision {
        if !self.config.enabled {
            return RateLimitDecision {
                allowed: true,
                retry_after: Duration::ZERO,
                remaining: u32::MAX,
            };
        }

        let now = Instant::now();
        let capacity = u64::from(self.config.burst).saturating_mul(TOKENS_PER_REQUEST);
        let rate_units = u64::from(self.config.per_second).saturating_mul(TOKENS_PER_REQUEST);

        let mut map = lock_buckets(&self.buckets);

        if map.buckets.len() >= self.config.max_clients && !map.buckets.contains_key(&key) {
            bound_table(&mut map.buckets, self.config.max_clients);
        }

        let bucket = map.buckets.entry(key).or_insert_with(|| Bucket {
            tokens: capacity,
            last_refill: now,
            last_seen: now,
        });

        refill(bucket, now, self.config.per_second, capacity);
        bucket.last_seen = now;

        let decision = if bucket.tokens >= TOKENS_PER_REQUEST {
            bucket.tokens = bucket.tokens.saturating_sub(TOKENS_PER_REQUEST);
            RateLimitDecision {
                allowed: true,
                retry_after: Duration::ZERO,
                remaining: remaining_requests(bucket.tokens),
            }
        } else {
            let missing = TOKENS_PER_REQUEST.saturating_sub(bucket.tokens);
            let retry_after_secs = missing.div_ceil(rate_units).max(1);
            RateLimitDecision {
                allowed: false,
                retry_after: Duration::from_secs(retry_after_secs),
                remaining: 0,
            }
        };

        let tracked = u32::try_from(map.buckets.len()).unwrap_or(u32::MAX);
        drop(map);
        metrics::gauge!("hl7v2_rate_limit_tracked_clients").set(f64::from(tracked));

        decision
    }
}

fn lock_buckets(mutex: &Mutex<BucketMap>) -> MutexGuard<'_, BucketMap> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn refill(bucket: &mut Bucket, now: Instant, per_second: u32, capacity: u64) {
    let elapsed = now.saturating_duration_since(bucket.last_refill);
    if elapsed.is_zero() {
        return;
    }

    // tokens = elapsed_nanos * tokens_per_second / 1e9, expressed in
    // TOKENS_PER_REQUEST-scaled units: nanos / 1000 == micro-tokens.
    let refill_units = elapsed
        .as_nanos()
        .saturating_mul(u128::from(per_second))
        .checked_div(1_000)
        .unwrap_or(u128::MAX);
    let refill_units = u64::try_from(refill_units).unwrap_or(u64::MAX);

    bucket.tokens = bucket.tokens.saturating_add(refill_units).min(capacity);
    bucket.last_refill = now;
}

fn remaining_requests(tokens: u64) -> u32 {
    u32::try_from(tokens.checked_div(TOKENS_PER_REQUEST).unwrap_or(0)).unwrap_or(u32::MAX)
}

fn bound_table(buckets: &mut HashMap<ClientKey, Bucket>, max_clients: usize) {
    while buckets.len() >= max_clients {
        // HashMap iteration order is arbitrary (and randomly seeded), so the
        // first few entries are an unbiased sample for approximate-LRU
        // eviction without a full-table scan.
        let oldest = buckets
            .iter()
            .take(EVICTION_SAMPLE)
            .min_by_key(|(_, bucket)| bucket.last_seen)
            .map(|(key, _)| *key);

        let Some(oldest) = oldest else {
            break;
        };

        buckets.remove(&oldest);
        metrics::counter!("hl7v2_rate_limit_clients_evicted_total").increment(1);
    }
}

/// Parse the right-most well-formed address from an `X-Forwarded-For` value.
///
/// The right-most entry is the one appended by the directly connected (and
/// explicitly trusted) proxy, so client-supplied leading entries cannot spoof
/// identity. Entries may carry an optional port; malformed entries are
/// skipped.
fn parse_rightmost_forwarded_for(value: &str) -> Option<IpAddr> {
    value
        .split(',')
        .filter_map(|entry| parse_forwarded_entry(entry.trim()))
        .next_back()
}

fn parse_forwarded_entry(entry: &str) -> Option<IpAddr> {
    if entry.is_empty() {
        return None;
    }

    if let Ok(ip) = entry.parse::<IpAddr>() {
        return Some(ip);
    }

    if let Ok(addr) = entry.parse::<SocketAddr>() {
        return Some(addr.ip());
    }

    // `[2001:db8::1]` style values without a port.
    entry
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .and_then(|inner| inner.parse::<IpAddr>().ok())
}

fn rate_limit_response(decision: RateLimitDecision) -> Response {
    let body = axum::Json(serde_json::json!({
        "error": "rate_limit_exceeded",
        "message": "per-client rate limit exceeded; retry later",
    }));

    let mut response = (StatusCode::TOO_MANY_REQUESTS, body).into_response();
    let retry_after_secs = decision.retry_after.as_secs().max(1);

    if let Ok(value) = HeaderValue::from_str(&retry_after_secs.to_string()) {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }

    response
}

/// Axum middleware enforcing the per-client limit for the HTTP API routes.
///
/// Health, readiness and metrics routes are intentionally mounted outside the
/// rate-limited subtree so probes and scrapers keep working under load.
pub async fn rate_limit_middleware(
    State(limiter): State<Arc<RateLimiter>>,
    request: HttpRequest,
    next: Next,
) -> Response {
    if !limiter.config.enabled {
        return next.run(request).await;
    }

    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip());
    let forwarded_for = request
        .headers()
        .get(FORWARDED_FOR_HEADER)
        .and_then(|value| value.to_str().ok());

    let decision = limiter.check(limiter.client_key(peer, forwarded_for));

    if decision.allowed {
        return next.run(request).await;
    }

    tracing::debug!("HTTP request rejected by per-client rate limiter");
    metrics::counter!("hl7v2_rate_limit_rejected_total", "transport" => "http").increment(1);

    rate_limit_response(decision)
}

/// Tonic interceptor enforcing the per-client limit for the gRPC transport.
#[derive(Clone)]
pub struct GrpcRateLimitInterceptor {
    limiter: Arc<RateLimiter>,
}

impl GrpcRateLimitInterceptor {
    /// Wrap a shared limiter for use as a tonic interceptor.
    pub fn new(limiter: Arc<RateLimiter>) -> Self {
        Self { limiter }
    }
}

impl tonic::service::Interceptor for GrpcRateLimitInterceptor {
    fn call(&mut self, request: GrpcRequest<()>) -> std::result::Result<GrpcRequest<()>, Status> {
        grpc_rate_limit_interceptor(&self.limiter, request)
    }
}

#[expect(
    clippy::result_large_err,
    reason = "tonic interceptor callbacks must return tonic::Status on rate-limit failures"
)]
fn grpc_rate_limit_interceptor(
    limiter: &RateLimiter,
    request: GrpcRequest<()>,
) -> std::result::Result<GrpcRequest<()>, Status> {
    let peer = request.remote_addr().map(|addr| addr.ip());
    let decision = limiter.check(limiter.client_key(peer, None));

    if decision.allowed {
        return Ok(request);
    }

    let retry_after_secs = decision.retry_after.as_secs().max(1);

    // Debug only, and never includes the peer address: rejection logs must not
    // turn into a per-client activity trail at info level.
    tracing::debug!(
        retry_after_secs,
        "gRPC request rejected by per-client rate limiter"
    );
    metrics::counter!("hl7v2_rate_limit_rejected_total", "transport" => "grpc").increment(1);

    let mut status = Status::resource_exhausted("per-client rate limit exceeded; retry later");
    if let Ok(value) = MetadataValue::try_from(retry_after_secs.to_string().as_str()) {
        status.metadata_mut().insert("retry-after", value);
    }

    Err(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(value: &str) -> IpAddr {
        value.parse().expect("test fixture address should parse")
    }

    fn limiter(per_second: u32, burst: u32) -> RateLimiter {
        RateLimiter::new(RateLimitConfig {
            enabled: true,
            per_second,
            burst,
            max_clients: DEFAULT_MAX_CLIENTS,
            trust_proxy_headers: false,
        })
    }

    #[test]
    fn disabled_limiter_admits_without_tracking() {
        let limiter = RateLimiter::disabled();

        for _ in 0..10 {
            assert!(limiter.check(ClientKey::Ip(ip("192.0.2.1"))).allowed);
        }

        assert_eq!(limiter.tracked_clients(), 0);
    }

    #[test]
    fn bucket_allows_burst_then_rejects_with_retry_hint() {
        let limiter = limiter(1, 2);

        assert!(limiter.check(ClientKey::Ip(ip("192.0.2.1"))).allowed);
        assert!(limiter.check(ClientKey::Ip(ip("192.0.2.1"))).allowed);

        let denied = limiter.check(ClientKey::Ip(ip("192.0.2.1")));
        assert!(!denied.allowed);
        assert!(denied.retry_after.as_secs() >= 1);
    }

    #[test]
    fn table_eviction_keeps_bucket_count_capped() {
        let limiter = RateLimiter::new(RateLimitConfig {
            enabled: true,
            per_second: 10,
            burst: 5,
            max_clients: 3,
            trust_proxy_headers: false,
        });

        for host in 1..=20_u8 {
            let _ = limiter.check(ClientKey::Ip(IpAddr::from([198, 51, 100, host])));
        }

        assert_eq!(limiter.tracked_clients(), 3);
    }

    #[test]
    fn forwarded_for_is_ignored_unless_proxy_headers_are_trusted() {
        let limiter = limiter(1, 1);
        let peer = Some(ip("10.0.0.9"));

        assert_eq!(
            limiter.client_key(peer, Some("203.0.113.7")),
            ClientKey::Ip(ip("10.0.0.9"))
        );

        let trusted = RateLimiter::new(RateLimitConfig {
            trust_proxy_headers: true,
            ..RateLimitConfig::default()
        });

        assert_eq!(
            trusted.client_key(peer, Some("203.0.113.7")),
            ClientKey::Ip(ip("203.0.113.7"))
        );
    }

    #[test]
    fn rightmost_forwarded_for_entry_wins() {
        assert_eq!(
            parse_rightmost_forwarded_for("203.0.113.7, 198.51.100.4"),
            Some(ip("198.51.100.4"))
        );
        assert_eq!(
            parse_rightmost_forwarded_for("garbage, 198.51.100.4:1234"),
            Some(ip("198.51.100.4"))
        );
        assert_eq!(
            parse_rightmost_forwarded_for("[2001:db8::1]"),
            Some(ip("2001:db8::1"))
        );
        assert_eq!(parse_rightmost_forwarded_for("garbage"), None);
    }

    #[test]
    fn identical_peer_without_address_shares_one_bucket() {
        let limiter = limiter(1, 1);

        assert_eq!(limiter.client_key(None, None), ClientKey::Shared);
        assert!(limiter.check(ClientKey::Shared).allowed);
        assert!(!limiter.check(ClientKey::Shared).allowed);
    }

    #[test]
    fn config_validation_rejects_bad_values() {
        fn assert_invalid(
            enabled: Option<&str>,
            per_second: Option<&str>,
            burst: Option<&str>,
            max_clients: Option<&str>,
            trust_proxy_headers: Option<&str>,
        ) {
            let _rejected = RateLimitConfig::from_values(
                enabled,
                per_second,
                burst,
                max_clients,
                trust_proxy_headers,
            )
            .expect_err("invalid rate limit configuration should be rejected");
        }

        assert_invalid(Some("nope"), None, None, None, None);
        assert_invalid(None, Some("0"), None, None, None);
        assert_invalid(None, None, Some("0"), None, None);
        assert_invalid(None, None, None, Some("0"), None);
        assert_invalid(None, None, None, None, Some("maybe"));

        let config = RateLimitConfig::from_values(
            Some("false"),
            Some("7"),
            Some("9"),
            Some("11"),
            Some("true"),
        )
        .expect("valid values should parse");
        assert!(!config.enabled);
        assert_eq!(config.per_second, 7);
        assert_eq!(config.burst, 9);
        assert_eq!(config.max_clients, 11);
        assert!(config.trust_proxy_headers);
    }
}
