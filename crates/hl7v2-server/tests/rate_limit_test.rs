//! Integration tests for the shared per-client rate limiter.
//!
//! The HTTP cases drive the real router over a real socket where the transport
//! matters (peer address resolution), and use `oneshot` where injecting a
//! specific `ConnectInfo` peer is the point. The gRPC cases run a real tonic
//! server on an OS-assigned port.

#![expect(
    clippy::expect_used,
    reason = "rate limit tests assert on fixed fixtures and raw HTTP responses"
)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use hl7v2_server::grpc::proto::HealthCheckRequest;
use hl7v2_server::grpc::proto::health_check_response;
use hl7v2_server::grpc::proto::hl7_service_client::Hl7ServiceClient;
use hl7v2_server::{
    AppState, RateLimitConfig, RateLimiter, Server, ServerConfig, build_router_with_rate_limit,
};
use http_body_util::BodyExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tower::ServiceExt;

const PEER_A: [u8; 4] = [10, 0, 0, 1];
const PEER_B: [u8; 4] = [10, 0, 0, 2];

fn limiter_config(per_second: u32, burst: u32, max_clients: usize) -> RateLimitConfig {
    RateLimitConfig {
        enabled: true,
        per_second,
        burst,
        max_clients,
        trust_proxy_headers: false,
    }
}

fn app_state(api_key: Option<String>) -> Arc<AppState> {
    Arc::new(AppState {
        max_body_size: 10 * 1024 * 1024,
        start_time: Instant::now(),
        metrics_handle: Arc::new(hl7v2_server::metrics::init_metrics_recorder()),
        api_key,
        cors_allowed_origins: Default::default(),
        readiness_checks: ServerConfig::default().readiness_checks(),
        bundle_output_root: None,
        ack_policy: Default::default(),
        quarantine: Default::default(),
    })
}

fn router_with(config: RateLimitConfig, api_key: Option<String>) -> Router {
    let limiter = Arc::new(RateLimiter::new(config));
    build_router_with_rate_limit(app_state(api_key), limiter)
}

fn parse_body() -> String {
    serde_json::json!({
        "message": "MSH|^~\\&|SendingApp|SendingFac|ReceivingApp|ReceivingFac|20231119120000||ADT^A01|123456|P|2.5\rPID|1||MRN123^^^Facility^MR||Doe^John^A||19800101|M\r",
        "mllp_framed": false,
        "options": {
            "include_json": true,
            "validate_structure": true
        }
    })
    .to_string()
}

fn connect_info(address: [u8; 4]) -> ConnectInfo<SocketAddr> {
    ConnectInfo(SocketAddr::from((address, 5000)))
}

async fn post_parse_from_peer(app: Router, peer: [u8; 4]) -> StatusCode {
    let request = Request::builder()
        .extension(connect_info(peer))
        .uri("/hl7/parse")
        .method("POST")
        .header("Content-Type", "application/json")
        .body(Body::from(parse_body()))
        .expect("test request should build");

    app.oneshot(request)
        .await
        .expect("router should answer")
        .status()
}

async fn post_parse_with_forwarded_for(
    app: Router,
    peer: [u8; 4],
    forwarded_for: &str,
) -> StatusCode {
    let request = Request::builder()
        .extension(connect_info(peer))
        .uri("/hl7/parse")
        .method("POST")
        .header("Content-Type", "application/json")
        .header("X-Forwarded-For", forwarded_for)
        .body(Body::from(parse_body()))
        .expect("test request should build");

    app.oneshot(request)
        .await
        .expect("router should answer")
        .status()
}

async fn get_with_peer(app: Router, peer: [u8; 4], path: &str) -> StatusCode {
    let request = Request::builder()
        .extension(connect_info(peer))
        .uri(path)
        .body(Body::empty())
        .expect("test request should build");

    app.oneshot(request)
        .await
        .expect("router should answer")
        .status()
}

struct HttpObservation {
    status: u16,
    retry_after: Option<String>,
    body: String,
}

async fn http_post(addr: SocketAddr, path: &str, body: &str) -> HttpObservation {
    let mut stream = TcpStream::connect(addr)
        .await
        .expect("test client should connect");

    let body_len = body.len();
    let mut request = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {body_len}\r\nConnection: close\r\n\r\n"
    );
    request.push_str(body);

    stream
        .write_all(request.as_bytes())
        .await
        .expect("request should be written");
    stream.flush().await.expect("request should be flushed");

    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut response))
        .await
        .expect("response should arrive before the timeout")
        .expect("response should be readable");

    let text = String::from_utf8_lossy(&response).into_owned();
    let (head, response_body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status_line = head.split("\r\n").next().unwrap_or_default();
    let status = status_line
        .split(' ')
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .expect("HTTP status line should carry a numeric code");
    let retry_after = head.split("\r\n").skip(1).find_map(|line| {
        let lower = line.to_ascii_lowercase();
        lower
            .strip_prefix("retry-after:")
            .map(|value| value.trim().to_string())
    });

    HttpObservation {
        status,
        retry_after,
        body: response_body.to_string(),
    }
}

async fn spawn_http_server(
    config: RateLimitConfig,
) -> (SocketAddr, tokio::task::JoinHandle<std::io::Result<()>>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("test listener should bind");
    let addr = listener
        .local_addr()
        .expect("test listener should expose its address");
    let app = router_with(config, None);

    let handle = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
    });

    (addr, handle)
}

#[tokio::test]
async fn http_real_socket_burst_is_allowed_then_429_with_retry_after() {
    let (addr, server_task) = spawn_http_server(limiter_config(1, 3, 100)).await;
    let body = parse_body();

    for request_number in 1..=3 {
        let observed = http_post(addr, "/hl7/parse", &body).await;
        assert_eq!(
            observed.status, 200,
            "request {request_number} inside the burst should succeed"
        );
    }

    let limited = http_post(addr, "/hl7/parse", &body).await;

    assert_eq!(limited.status, 429, "burst-exhausted request should be 429");
    let retry_after = limited
        .retry_after
        .expect("429 should carry a Retry-After header");
    assert!(
        retry_after
            .parse::<u64>()
            .expect("Retry-After should be seconds")
            >= 1,
        "Retry-After should be at least one second, got {retry_after}"
    );
    assert!(
        !limited.body.contains("127.0.0.1"),
        "429 body must not leak the client address"
    );
    assert!(
        !limited.body.contains("MRN123"),
        "429 body must not leak request payload data"
    );

    server_task.abort();
}

#[tokio::test]
async fn http_refill_restores_capacity_after_short_window() {
    // 20 tokens/second means one token every 50 ms; a 150 ms window is enough
    // to refill a burst-1 bucket without a long sleep.
    let limiter = RateLimiter::new(limiter_config(20, 1, 100));
    let peer = hl7v2_server::ClientKey::Ip(PEER_A.into());

    assert!(limiter.check(peer).allowed, "first request should pass");
    assert!(
        !limiter.check(peer).allowed,
        "second immediate request should be limited"
    );

    tokio::time::sleep(Duration::from_millis(150)).await;

    assert!(
        limiter.check(peer).allowed,
        "bucket should have refilled after the short window"
    );
}

#[tokio::test]
async fn http_distinct_client_keys_have_independent_buckets() {
    let app = router_with(limiter_config(1, 1, 100), None);

    assert_ne!(
        post_parse_from_peer(app.clone(), PEER_A).await,
        StatusCode::TOO_MANY_REQUESTS,
        "first client should be admitted"
    );
    assert_eq!(
        post_parse_from_peer(app.clone(), PEER_A).await,
        StatusCode::TOO_MANY_REQUESTS,
        "first client should be limited on its second request"
    );
    assert_ne!(
        post_parse_from_peer(app, PEER_B).await,
        StatusCode::TOO_MANY_REQUESTS,
        "a second client must not inherit the first client's bucket"
    );
}

#[tokio::test]
async fn http_forwarded_for_is_ignored_by_default_and_honoured_when_trusted() {
    let default_app = router_with(limiter_config(1, 1, 100), None);

    assert_ne!(
        post_parse_with_forwarded_for(default_app.clone(), PEER_A, "203.0.113.1").await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        post_parse_with_forwarded_for(default_app, PEER_A, "203.0.113.2").await,
        StatusCode::TOO_MANY_REQUESTS,
        "untrusted X-Forwarded-For must not create a new bucket"
    );

    let trusted_app = router_with(
        RateLimitConfig {
            trust_proxy_headers: true,
            ..limiter_config(1, 1, 100)
        },
        None,
    );

    assert_ne!(
        post_parse_with_forwarded_for(trusted_app.clone(), PEER_A, "203.0.113.1").await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_ne!(
        post_parse_with_forwarded_for(trusted_app, PEER_A, "203.0.113.2").await,
        StatusCode::TOO_MANY_REQUESTS,
        "trusted X-Forwarded-For should key distinct clients separately"
    );
}

#[tokio::test]
async fn http_health_ready_and_metrics_are_not_rate_limited() {
    let app = router_with(limiter_config(1, 1, 100), None);

    assert_ne!(
        post_parse_from_peer(app.clone(), PEER_A).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        post_parse_from_peer(app.clone(), PEER_A).await,
        StatusCode::TOO_MANY_REQUESTS,
        "the API bucket should be exhausted for the following probe checks"
    );

    for path in ["/health", "/ready", "/metrics"] {
        let status = get_with_peer(app.clone(), PEER_A, path).await;
        assert_ne!(
            status,
            StatusCode::TOO_MANY_REQUESTS,
            "{path} must stay reachable while a client is throttled"
        );
    }
}

#[tokio::test]
async fn http_authenticated_parse_succeeds_under_limit() {
    let app = router_with(limiter_config(10, 5, 100), Some("test-api-key".to_string()));

    let request = Request::builder()
        .extension(connect_info(PEER_A))
        .uri("/hl7/parse")
        .method("POST")
        .header("Content-Type", "application/json")
        .header("X-API-Key", "test-api-key")
        .body(Body::from(parse_body()))
        .expect("test request should build");

    let response = app
        .oneshot(request)
        .await
        .expect("router should answer the authenticated request");

    assert_eq!(
        response.status(),
        StatusCode::OK,
        "authenticated request under the limit should still succeed"
    );

    let body = response
        .into_body()
        .collect()
        .await
        .expect("response body should collect")
        .to_bytes();
    let parsed: hl7v2_server::models::ParseResponse =
        serde_json::from_slice(&body).expect("parse response should deserialize");
    assert_eq!(parsed.metadata.message_type, "ADT^A01");
}

#[tokio::test]
async fn http_bucket_table_stays_capped_under_many_clients() {
    let limiter = RateLimiter::new(limiter_config(10, 5, 4));

    for host in 1..=50_u8 {
        let key = hl7v2_server::ClientKey::Ip(std::net::IpAddr::from([198, 51, 100, host]));
        assert!(
            limiter.check(key).allowed,
            "each fresh client should start with a full bucket"
        );
    }

    assert_eq!(
        limiter.tracked_clients(),
        4,
        "tracked client table must stay capped at max_clients"
    );
}

#[tokio::test]
async fn grpc_real_socket_burst_is_allowed_then_resource_exhausted_without_peer_leak() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("test listener should bind");
    let addr = listener
        .local_addr()
        .expect("test listener should expose its address");

    let server = Server::builder()
        .bind(addr.to_string())
        .rate_limit(limiter_config(1, 2, 100))
        .build();
    let server_task = tokio::spawn(async move { server.serve_grpc_with_listener(listener).await });

    let endpoint = format!("http://{addr}");
    let mut client = None;
    for _ in 0..20 {
        match Hl7ServiceClient::connect(endpoint.clone()).await {
            Ok(value) => {
                client = Some(value);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(25)).await,
        }
    }
    let mut client = client.expect("gRPC transport server should accept connections");

    for call in 1..=2 {
        let response = client
            .health_check(tonic::Request::new(HealthCheckRequest {}))
            .await
            .expect("HealthCheck inside the burst should succeed")
            .into_inner();
        assert_eq!(
            response.status,
            health_check_response::ServingStatus::Serving as i32,
            "call {call} inside the burst should be served"
        );
    }

    let status = client
        .health_check(tonic::Request::new(HealthCheckRequest {}))
        .await
        .expect_err("burst-exhausted RPC should be rejected");

    assert_eq!(status.code(), tonic::Code::ResourceExhausted);
    assert!(
        !status.message().contains("127.0.0.1"),
        "resource_exhausted message must not leak the peer address"
    );
    let retry_after = status
        .metadata()
        .get("retry-after")
        .expect("resource_exhausted should carry a retry-after hint");
    assert!(
        retry_after
            .to_str()
            .expect("retry-after should be ASCII")
            .parse::<u64>()
            .expect("retry-after should be seconds")
            >= 1
    );

    server_task.abort();
}

#[test]
fn print_config_exposes_effective_rate_limit_without_secrets() {
    let output = assert_cmd::Command::cargo_bin("hl7v2-server")
        .expect("server binary should be available")
        .arg("--print-config")
        .env_remove("HL7V2_CONFIG")
        .env_remove("HL7V2_PROFILE_PATHS")
        .env("HL7V2_RATE_LIMIT_PER_SECOND", "7")
        .env("HL7V2_RATE_LIMIT_BURST", "9")
        .env("HL7V2_RATE_LIMIT_MAX_CLIENTS", "11")
        .env("HL7V2_TRUST_PROXY_HEADERS", "true")
        .output()
        .expect("print-config should run");

    assert!(
        output.status.success(),
        "print-config should exit successfully: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let config: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("print-config should emit JSON");
    let rate_limit = config
        .get("rate_limit")
        .expect("print-config should include the effective rate limit block");

    assert_eq!(
        rate_limit.get("enabled"),
        Some(&serde_json::Value::Bool(true))
    );
    assert_eq!(
        rate_limit
            .get("per_second")
            .and_then(serde_json::Value::as_u64),
        Some(7)
    );
    assert_eq!(
        rate_limit.get("burst").and_then(serde_json::Value::as_u64),
        Some(9)
    );
    assert_eq!(
        rate_limit
            .get("max_clients")
            .and_then(serde_json::Value::as_u64),
        Some(11)
    );
    assert_eq!(
        rate_limit.get("trust_proxy_headers"),
        Some(&serde_json::Value::Bool(true))
    );
}

#[test]
fn invalid_rate_limit_env_fails_fast() {
    let output = assert_cmd::Command::cargo_bin("hl7v2-server")
        .expect("server binary should be available")
        .arg("--print-config")
        .env_remove("HL7V2_CONFIG")
        .env("HL7V2_RATE_LIMIT_PER_SECOND", "not-a-number")
        .output()
        .expect("print-config should run");

    assert!(
        !output.status.success(),
        "invalid rate limit configuration must fail startup"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("HL7V2_RATE_LIMIT_PER_SECOND"),
        "failure should name the offending variable, got: {stderr}"
    );
}
