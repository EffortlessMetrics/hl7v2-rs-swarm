//! End-to-end tests for bounded graceful shutdown on the HTTP and gRPC
//! transports.
//!
//! The tests bind ephemeral ports, drive raw HTTP/1.1 and tonic clients, and
//! use deterministic shutdown triggers instead of process signals.

#![expect(
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "shutdown tests use fixed fixtures and explicit assertions"
)]

use axum::body::Body;
use axum::http::{Request as HttpRequest, StatusCode};
use hl7v2_server::grpc::proto::hl7_service_client::Hl7ServiceClient;
use hl7v2_server::grpc::proto::{HealthCheckRequest, ParseStreamRequest};
use hl7v2_server::{AppState, DrainState, Server, ServerConfig, with_drain};
use http_body_util::BodyExt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use tokio_stream::wrappers::ReceiverStream;
use tonic::Request;
use tower::ServiceExt;

const SAMPLE_MSG: &str = "MSH|^~\\&|SENDAPP|SENDFAC|RECVAPP|RECVFAC|202605030101||ADT^A01|CTRL123|P|2.5\rPID|1||123456^^^HOSP^MR||Doe^John||19700101|M\r";

type ServerTask = tokio::task::JoinHandle<hl7v2_server::Result<()>>;

async fn start_http_server(
    shutdown_timeout: Duration,
) -> (SocketAddr, oneshot::Sender<()>, ServerTask) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("HTTP test listener should bind");
    let addr = listener
        .local_addr()
        .expect("HTTP test listener should have a local address");
    let server = Server::builder()
        .bind(addr.to_string())
        .shutdown_timeout(shutdown_timeout)
        .build();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        server
            .serve_with_listener_and_shutdown(listener, async move {
                let _received = shutdown_rx.await;
            })
            .await
    });
    (addr, shutdown_tx, task)
}

async fn start_grpc_server(
    shutdown_timeout: Duration,
) -> (SocketAddr, oneshot::Sender<()>, ServerTask) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("gRPC test listener should bind");
    let addr = listener
        .local_addr()
        .expect("gRPC test listener should have a local address");
    let server = Server::builder()
        .bind(addr.to_string())
        .shutdown_timeout(shutdown_timeout)
        .build();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        server
            .serve_grpc_with_listener_and_shutdown(listener, async move {
                let _received = shutdown_rx.await;
            })
            .await
    });
    (addr, shutdown_tx, task)
}

async fn connect_grpc(
    addr: SocketAddr,
) -> Result<Hl7ServiceClient<tonic::transport::Channel>, tonic::transport::Error> {
    let endpoint = format!("http://{addr}");
    let mut last_error = None;
    for _ in 0..40 {
        match Hl7ServiceClient::connect(endpoint.clone()).await {
            Ok(client) => return Ok(client),
            Err(error) => last_error = Some(error),
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    Err(last_error.expect("at least one connection attempt should have failed"))
}

async fn write_http_parse_head(stream: &mut TcpStream, addr: SocketAddr, content_length: usize) {
    let head = format!(
        "POST /hl7/parse HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {content_length}\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(head.as_bytes())
        .await
        .expect("HTTP request head should be written");
}

async fn read_http_response_head(
    stream: &mut TcpStream,
    limit: Duration,
) -> std::io::Result<String> {
    timeout(limit, async {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 512];
        while buffer.len() < 64 * 1024 {
            let read = stream.read(&mut chunk).await?;
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
            if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        Ok(String::from_utf8_lossy(&buffer).into_owned())
    })
    .await
    .map_err(|_error| {
        std::io::Error::new(std::io::ErrorKind::TimedOut, "HTTP response head timed out")
    })?
}

fn parse_body() -> String {
    serde_json::json!({
        "message": SAMPLE_MSG,
        "mllp_framed": false,
    })
    .to_string()
}

/// (a) An HTTP request that reached the router before shutdown is allowed to
/// finish, even though its body arrives after the shutdown signal.
#[tokio::test]
async fn http_in_flight_request_completes_after_shutdown_signal() {
    let (addr, shutdown_tx, task) = start_http_server(Duration::from_secs(5)).await;

    let mut stream = TcpStream::connect(addr)
        .await
        .expect("HTTP client should connect");
    let body = parse_body();
    write_http_parse_head(&mut stream, addr, body.len()).await;

    // Let the request reach the router and start reading its body.
    tokio::time::sleep(Duration::from_millis(150)).await;

    shutdown_tx
        .send(())
        .expect("shutdown receiver should be alive");
    tokio::time::sleep(Duration::from_millis(150)).await;

    stream
        .write_all(body.as_bytes())
        .await
        .expect("in-flight request body should still be accepted");

    let response = read_http_response_head(&mut stream, Duration::from_secs(3))
        .await
        .expect("in-flight request should receive a response");
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "in-flight request should complete with 200, got: {response}"
    );

    let result = timeout(Duration::from_secs(3), task)
        .await
        .expect("server should finish after draining")
        .expect("server task should not panic");
    assert!(result.is_ok(), "server returned an error: {result:?}");
}

/// (b) A request that never finishes is aborted at the deadline, and shutdown
/// itself returns close to the deadline instead of waiting forever.
#[tokio::test]
async fn http_request_longer_than_deadline_is_aborted() {
    let deadline = Duration::from_millis(400);
    let (addr, shutdown_tx, task) = start_http_server(deadline).await;

    let mut stream = TcpStream::connect(addr)
        .await
        .expect("HTTP client should connect");
    // Promise a body that is never sent so the request is still in flight when
    // the deadline fires.
    write_http_parse_head(&mut stream, addr, 64 * 1024).await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    let started = Instant::now();
    shutdown_tx
        .send(())
        .expect("shutdown receiver should be alive");

    let result = timeout(deadline + Duration::from_secs(2), task)
        .await
        .expect("shutdown must return within the deadline plus slack")
        .expect("server task should not panic");
    let elapsed = started.elapsed();

    assert!(
        elapsed >= Duration::from_millis(250),
        "shutdown should wait for the drain window, returned after {elapsed:?}"
    );
    assert!(result.is_ok(), "server returned an error: {result:?}");
    println!("forced-abort shutdown latency: {elapsed:?}");

    let aborted = read_http_response_head(&mut stream, Duration::from_secs(2))
        .await
        .expect("aborted connection should either respond or close");
    assert!(
        aborted.is_empty() || aborted.starts_with("HTTP/1.1 503"),
        "aborted request should receive 503 or a closed connection, got: {aborted}"
    );
}

/// (c) While shutdown is draining, the listener no longer accepts new
/// connections.
#[tokio::test]
async fn http_new_connections_are_refused_after_shutdown_begins() {
    let deadline = Duration::from_secs(2);
    let (addr, shutdown_tx, task) = start_http_server(deadline).await;

    // Keep one request in flight so the drain phase is still active while we
    // probe for new connections.
    let mut hung = TcpStream::connect(addr)
        .await
        .expect("HTTP client should connect");
    write_http_parse_head(&mut hung, addr, 64 * 1024).await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    shutdown_tx
        .send(())
        .expect("shutdown receiver should be alive");
    tokio::time::sleep(Duration::from_millis(200)).await;

    // The accept loop is gone while the hung request is still draining. A live
    // listener completes loopback connects immediately; a closed one fails or
    // hangs in SYN retry, so a short attempt timeout is also evidence of
    // refusal.
    let attempt = timeout(Duration::from_millis(500), TcpStream::connect(addr)).await;
    let refused = match attempt {
        Err(_) => true,
        Ok(Ok(_)) => false,
        Ok(Err(_)) => true,
    };
    assert!(
        refused,
        "new connections should be refused once shutdown begins (address {addr})"
    );

    let result = timeout(deadline + Duration::from_secs(2), task)
        .await
        .expect("draining server should return within the deadline plus slack")
        .expect("server task should not panic");
    assert!(result.is_ok(), "server returned an error: {result:?}");

    drop(hung);
}

/// (d) A unary gRPC call that was already sent when shutdown fires completes.
#[tokio::test]
async fn grpc_unary_in_flight_call_completes_after_shutdown_signal() {
    let (addr, shutdown_tx, task) = start_grpc_server(Duration::from_secs(5)).await;
    let mut client = connect_grpc(addr)
        .await
        .expect("gRPC server should accept connections");

    let call = client.health_check(Request::new(HealthCheckRequest {}));
    tokio::pin!(call);

    // Poll the call at least once so its HEADERS reach the server, then fire
    // shutdown while the response is still outstanding.
    let early = timeout(Duration::from_millis(25), &mut call).await;
    shutdown_tx
        .send(())
        .expect("shutdown receiver should be alive");

    let response = match early {
        Ok(result) => result.expect("health check should succeed"),
        Err(_) => timeout(Duration::from_secs(3), call)
            .await
            .expect("unary in-flight call should complete after shutdown")
            .expect("unary in-flight call should succeed"),
    };
    assert!(!response.into_inner().version.is_empty());

    let result = timeout(Duration::from_secs(3), task)
        .await
        .expect("gRPC server should finish after draining")
        .expect("server task should not panic");
    assert!(result.is_ok(), "server returned an error: {result:?}");
}

/// (e) A long-lived bidi stream keeps shutdown blocked only until the deadline,
/// then the connection is terminated.
#[tokio::test]
async fn grpc_open_stream_is_terminated_at_the_deadline() {
    let deadline = Duration::from_millis(500);
    let (addr, shutdown_tx, task) = start_grpc_server(deadline).await;
    let mut client = connect_grpc(addr)
        .await
        .expect("gRPC server should accept connections");

    let (request_tx, request_rx) = mpsc::channel(4);
    request_tx
        .send(ParseStreamRequest {
            message: SAMPLE_MSG.as_bytes().to_vec(),
            mllp_framed: false,
            options: None,
        })
        .await
        .expect("stream request should be queued");

    let response = client
        .parse_stream(Request::new(ReceiverStream::new(request_rx)))
        .await
        .expect("bidi stream should open");
    let mut responses = response.into_inner();

    let first = timeout(Duration::from_secs(3), responses.message())
        .await
        .expect("first streamed response should arrive")
        .expect("first streamed response should be successful");
    assert!(first.is_some(), "stream should yield a parsed message");

    let started = Instant::now();
    shutdown_tx
        .send(())
        .expect("shutdown receiver should be alive");

    let result = timeout(deadline + Duration::from_secs(2), task)
        .await
        .expect("streaming shutdown must return within the deadline plus slack")
        .expect("server task should not panic");
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(300),
        "shutdown should wait for the stream drain window, returned after {elapsed:?}"
    );
    assert!(result.is_ok(), "server returned an error: {result:?}");
    println!("streaming forced-abort shutdown latency: {elapsed:?}");

    let terminated = timeout(Duration::from_secs(2), responses.message()).await;
    assert!(
        !matches!(terminated, Ok(Ok(Some(_)))),
        "stream should be terminated after the shutdown deadline"
    );

    drop(request_tx);
}

/// (f) `/ready` flips to 503 as soon as draining begins, while `/health` keeps
/// reporting liveness.
#[tokio::test]
async fn readiness_flips_while_draining() {
    let router = readiness_router();
    let drain = DrainState::new();
    let app = with_drain(router, drain.clone());

    let ready = app
        .clone()
        .oneshot(readiness_request("/ready"))
        .await
        .expect("ready request should complete");
    assert_eq!(ready.status(), StatusCode::OK);

    drain.begin_drain();

    let ready = app
        .clone()
        .oneshot(readiness_request("/ready"))
        .await
        .expect("draining ready request should complete");
    assert_eq!(ready.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = ready
        .into_body()
        .collect()
        .await
        .expect("ready body should be readable")
        .to_bytes();
    let parsed: serde_json::Value =
        serde_json::from_slice(&body).expect("ready response should be JSON");
    assert_eq!(parsed["ready"], false);
    assert_eq!(parsed["status"], "not_ready");
    assert!(
        parsed["checks"]
            .as_array()
            .expect("checks should be an array")
            .iter()
            .any(|check| check["name"] == "shutdown" && check["status"] == "fail"),
        "draining readiness should expose the shutdown check: {parsed}"
    );

    let health = app
        .oneshot(readiness_request("/health"))
        .await
        .expect("health request should complete");
    assert_eq!(health.status(), StatusCode::OK);
}

fn readiness_router() -> axum::Router {
    let metrics_handle = hl7v2_server::metrics::init_metrics_recorder();
    let state = Arc::new(AppState {
        max_body_size: 10 * 1024 * 1024,
        start_time: Instant::now(),
        metrics_handle: Arc::new(metrics_handle),
        api_key: None,
        cors_allowed_origins: Default::default(),
        readiness_checks: ServerConfig::default().readiness_checks(),
        bundle_output_root: None,
        ack_policy: Default::default(),
        quarantine: Default::default(),
    });
    hl7v2_server::routes::build_router(state)
}

fn readiness_request(uri: &str) -> HttpRequest<Body> {
    HttpRequest::builder()
        .extension(axum::extract::ConnectInfo(SocketAddr::from((
            [127, 0, 0, 1],
            8080,
        ))))
        .uri(uri)
        .body(Body::empty())
        .expect("readiness request should build")
}
