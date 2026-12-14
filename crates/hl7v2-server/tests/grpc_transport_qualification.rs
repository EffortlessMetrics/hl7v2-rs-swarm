//! Transport-level qualification tests for the gRPC server surface.
//!
//! Unlike the contract tests in `grpc_contract_tests.rs`, which mostly call
//! `Hl7ServiceImpl` trait methods directly, every test here exercises a real
//! loopback socket through `Server::serve_grpc_with_listener` and the generated
//! `Hl7ServiceClient`. The tests cover representative RPC workflows, protobuf
//! field content, authentication, malformed requests, configured limits,
//! readiness, streaming, and HTTP/gRPC/library parity.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "transport qualification tests use static fixtures and ephemeral loopback servers"
)]

mod common;

use axum::body::Body;
use axum::http::{Request as HttpRequest, StatusCode};
use bytes::{Buf, BufMut};
use hl7v2_server::grpc::proto::hl7_service_client::Hl7ServiceClient;
use hl7v2_server::grpc::proto::{
    CorpusCount, CorpusMessageInput, CorpusSummarizeRequest, GenerateAckRequest,
    HealthCheckRequest, ParseRequest, ParseStreamRequest, ReplayEvidenceBundleRequest,
    ValidateRequest, generate_ack_request, health_check_response,
};
use hl7v2_server::server::{
    GRPC_MAX_CONCURRENT_REQUESTS, GRPC_MAX_CONCURRENT_STREAMS_PER_CONNECTION, GRPC_REQUEST_TIMEOUT,
    Server,
};
use hl7v2_test_utils::{PHI_LEAK_SENTINEL_MESSAGE, assert_no_phi_leak_sentinels};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;
use tokio::time::sleep;
use tokio_stream::StreamExt;
use tonic::codec::{Codec, DecodeBuf, Decoder, EncodeBuf, Encoder};
use tonic::codegen::Bytes;
use tonic::metadata::MetadataValue;
use tonic::transport::Channel;
use tonic::{Code, Request, Status};
use tower::ServiceExt;

const SAMPLE: &[u8] = b"MSH|^~\\&|SENDAPP|SENDFAC|RECVAPP|RECVFAC|202605030101||ADT^A01|CTRL123|P|2.5\rPID|1||123456^^^HOSP^MR||Doe^John||19700101|M\r";
const SECOND_SAMPLE: &[u8] = b"MSH|^~\\&|SENDAPP|SENDFAC|RECVAPP|RECVFAC|202605030102||ADT^A01|CTRL456|P|2.5\rPID|1||654321^^^HOSP^MR||Roe^Jane||19800101|F\r";
const THIRD_SAMPLE: &[u8] = b"MSH|^~\\&|SENDAPP|SENDFAC|RECVAPP|RECVFAC|202605030103||ADT^A01|CTRL789|P|2.5\rPID|1||987654^^^HOSP^MR||Poe^Edgar||19500101|M\r";
const TINY_SAMPLE: &[u8] = b"MSH|^~\\&|A|B|C|D|20200101||ADT^A01|X|P|2.5\r";

const VALID_PROFILE: &str = r#"
message_structure: "ADT_A01"
version: "2.5"
segments:
  - id: "MSH"
  - id: "PID"
constraints:
  - path: "PID.3"
    required: true
"#;

/// Valid YAML whose required-field constraint is violated by `SAMPLE`.
const PROFILE_REQUIRING_MISSING_FIELD: &str = r#"
message_structure: "ADT_A01"
version: "2.5"
segments:
  - id: "MSH"
constraints:
  - path: "PID.99"
    required: true
"#;

/// Deliberately invalid YAML that embeds the shared PHI sentinel so status
/// messages can be checked for echo of caller-supplied profile text.
fn invalid_profile_with_phi() -> String {
    format!("message_structure: \"ADT_A01\"\n  unexpected_indent: [\n{PHI_LEAK_SENTINEL_MESSAGE}\n")
}

/// A gRPC server bound to an ephemeral loopback port.
struct GrpcHarness {
    addr: SocketAddr,
    task: tokio::task::JoinHandle<hl7v2_server::Result<()>>,
}

impl GrpcHarness {
    async fn start(server: Server) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("gRPC test listener should bind");
        let addr = listener
            .local_addr()
            .expect("gRPC test listener should have a local address");
        let task = tokio::spawn(async move { server.serve_grpc_with_listener(listener).await });
        Self { addr, task }
    }

    fn endpoint(&self) -> String {
        format!("http://{}", self.addr)
    }

    async fn client(&self) -> Hl7ServiceClient<Channel> {
        let endpoint = self.endpoint();
        let mut client = None;
        for _ in 0..40 {
            match Hl7ServiceClient::connect(endpoint.clone()).await {
                Ok(value) => {
                    client = Some(value);
                    break;
                }
                Err(_) => sleep(Duration::from_millis(25)).await,
            }
        }
        client.expect("gRPC test server should accept connections")
    }

    /// Abort the server task and prove it was still alive (i.e. had not
    /// panicked or exited) at the point the test finished exercising it.
    async fn shutdown(self) {
        assert!(
            !self.task.is_finished(),
            "gRPC server task stopped before the test finished"
        );
        self.task.abort();
        match self.task.await {
            Ok(_) | Err(_) => {}
        }
    }
}

fn default_server() -> Server {
    Server::builder().bind("127.0.0.1:0").build()
}

/// Test server with per-client rate limiting switched off, for tests that
/// deliberately exceed it to measure concurrency or transport behavior.
fn server_without_rate_limit() -> Server {
    Server::builder()
        .bind("127.0.0.1:0")
        .rate_limit(hl7v2_server::RateLimitConfig {
            enabled: false,
            ..hl7v2_server::RateLimitConfig::default()
        })
        .build()
}

// ---------------------------------------------------------------------------
// Raw gRPC passthrough codec
//
// The generated client always encodes valid protobuf, so malformed-request and
// unimplemented-method qualification needs a codec that forwards opaque bytes.
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct RawCodec;

impl Codec for RawCodec {
    type Encode = Bytes;
    type Decode = Bytes;
    type Encoder = RawEncoder;
    type Decoder = RawDecoder;

    fn encoder(&mut self) -> Self::Encoder {
        RawEncoder
    }

    fn decoder(&mut self) -> Self::Decoder {
        RawDecoder
    }
}

struct RawEncoder;

impl Encoder for RawEncoder {
    type Item = Bytes;
    type Error = Status;

    fn encode(&mut self, item: Self::Item, dst: &mut EncodeBuf<'_>) -> Result<(), Self::Error> {
        dst.put_slice(&item);
        Ok(())
    }
}

struct RawDecoder;

impl Decoder for RawDecoder {
    type Item = Bytes;
    type Error = Status;

    fn decode(&mut self, src: &mut DecodeBuf<'_>) -> Result<Option<Self::Item>, Self::Error> {
        let remaining = src.remaining();
        Ok(Some(src.copy_to_bytes(remaining)))
    }
}

async fn raw_unary(
    addr: SocketAddr,
    path: &'static str,
    payload: Vec<u8>,
) -> Result<Bytes, Status> {
    let channel = Channel::from_shared(format!("http://{addr}"))
        .expect("raw gRPC endpoint should parse")
        .connect()
        .await
        .expect("raw gRPC client should connect");
    let mut grpc = tonic::client::Grpc::new(channel);
    grpc.ready().await.expect("raw gRPC client should be ready");
    let path = tonic::codegen::http::uri::PathAndQuery::from_static(path);
    grpc.unary(Request::new(Bytes::from(payload)), path, RawCodec)
        .await
        .map(tonic::Response::into_inner)
}

fn corpus_count(counts: &[CorpusCount], value: &str) -> Option<u32> {
    counts
        .iter()
        .find(|entry| entry.value == value)
        .map(|entry| entry.count)
}

struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(name: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after UNIX epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "hl7v2-grpc-transport-{}-{nonce}-{name}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("temporary bundle root should be created");
        Self { path }
    }

    fn path(&self) -> &PathBuf {
        &self.path
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        match std::fs::remove_dir_all(&self.path) {
            Ok(()) | Err(_) => {}
        }
    }
}

// ---------------------------------------------------------------------------
// 1. Representative RPC workflows over the real socket
// ---------------------------------------------------------------------------

#[tokio::test]
async fn grpc_transport_parse_reports_protobuf_field_content() {
    let harness = GrpcHarness::start(default_server()).await;
    let mut client = harness.client().await;

    let response = client
        .parse(Request::new(ParseRequest {
            message: SAMPLE.to_vec(),
            mllp_framed: false,
            options: None,
        }))
        .await
        .expect("Parse should succeed over the socket")
        .into_inner();

    assert!(response.success);
    assert!(response.errors.is_empty());

    let metadata = response.metadata.expect("parse should return metadata");
    assert_eq!(metadata.message_type, "ADT^A01");
    assert_eq!(metadata.version, "2.5");
    assert_eq!(metadata.control_id, "CTRL123");
    assert_eq!(metadata.sending_facility, "SENDFAC");
    assert_eq!(metadata.receiving_facility, "RECVFAC");

    let parsed = response.message.expect("parse should return a message");
    let delimiters = parsed.delimiters.expect("parse should return delimiters");
    assert_eq!(delimiters.field, "|");
    assert_eq!(delimiters.component, "^");
    assert_eq!(delimiters.repetition, "~");
    assert_eq!(delimiters.escape, "\\");
    assert_eq!(delimiters.subcomponent, "&");

    assert_eq!(parsed.segments.len(), 2);
    assert_eq!(parsed.segments[0].id, "MSH");
    assert_eq!(parsed.segments[1].id, "PID");

    // MSH-9 components travel as protobuf component values, not a flat string.
    let msh9 = &parsed.segments[0].fields[7];
    assert_eq!(
        msh9.repetitions[0].components[0].value.as_deref(),
        Some("ADT")
    );
    assert_eq!(
        msh9.repetitions[0].components[1].value.as_deref(),
        Some("A01")
    );

    // PID-5 components prove patient-identifying field structure survives.
    let pid5 = &parsed.segments[1].fields[4];
    assert_eq!(
        pid5.repetitions[0].components[0].value.as_deref(),
        Some("Doe")
    );
    assert_eq!(
        pid5.repetitions[0].components[1].value.as_deref(),
        Some("John")
    );

    harness.shutdown().await;
}

#[tokio::test]
async fn grpc_transport_validate_returns_report_content() {
    let harness = GrpcHarness::start(default_server()).await;
    let mut client = harness.client().await;

    let valid = client
        .validate(Request::new(ValidateRequest {
            message: SAMPLE.to_vec(),
            profile: VALID_PROFILE.to_string(),
            mllp_framed: false,
            options: None,
            report_schema_version: 0,
        }))
        .await
        .expect("Validate should succeed over the socket")
        .into_inner();

    assert!(valid.valid);
    assert!(valid.errors.is_empty());
    assert!(valid.warnings.is_empty());
    let report = valid
        .validation_report
        .expect("validation report should exist");
    assert_eq!(report.message_type, "ADT^A01");
    assert_eq!(report.profile.as_deref(), Some("ADT_A01"));
    assert_eq!(report.segment_count, 2);
    assert_eq!(report.issue_count, 0);
    assert!(report.issues.is_empty());

    let invalid = client
        .validate(Request::new(ValidateRequest {
            message: SAMPLE.to_vec(),
            profile: PROFILE_REQUIRING_MISSING_FIELD.to_string(),
            mllp_framed: false,
            options: None,
            report_schema_version: 0,
        }))
        .await
        .expect("Validate should return a report for constraint failures")
        .into_inner();

    assert!(!invalid.valid);
    assert_eq!(invalid.errors.len(), 1);
    assert_eq!(invalid.errors[0].code, "MISSING_REQUIRED_FIELD");
    let invalid_report = invalid
        .validation_report
        .expect("invalid validation report should exist");
    assert!(!invalid_report.valid);
    assert_eq!(invalid_report.segment_count, 2);
    assert_eq!(invalid_report.issue_count, 1);
    assert_eq!(invalid_report.issues[0].code, "missing_required_field");
    assert_eq!(invalid_report.issues[0].path.as_deref(), Some("PID.99"));

    harness.shutdown().await;
}

#[tokio::test]
async fn grpc_transport_generate_ack_preserves_code_and_control_id() {
    let harness = GrpcHarness::start(default_server()).await;
    let mut client = harness.client().await;

    let response = client
        .generate_ack(Request::new(GenerateAckRequest {
            message: SAMPLE.to_vec(),
            code: generate_ack_request::AckCode::Ar as i32,
            error_message: None,
        }))
        .await
        .expect("GenerateAck should succeed over the socket")
        .into_inner();

    let ack = String::from_utf8(response.ack_message).expect("ACK should be UTF-8");
    assert!(ack.starts_with("MSH|"), "ACK should start with MSH: {ack}");
    assert!(
        ack.contains("MSA|AR|CTRL123"),
        "ACK should preserve the reject code and control id: {ack}"
    );
    assert!(
        ack.contains("ACK^A01^ACK"),
        "ACK should carry an ACK message type: {ack}"
    );

    let parsed_ack = response.parsed_ack.expect("parsed ACK should exist");
    assert_eq!(parsed_ack.segments.len(), 2);
    assert_eq!(parsed_ack.segments[0].id, "MSH");
    assert_eq!(parsed_ack.segments[1].id, "MSA");

    harness.shutdown().await;
}

#[tokio::test]
async fn grpc_transport_corpus_summarize_returns_counts() {
    let harness = GrpcHarness::start(default_server()).await;
    let mut client = harness.client().await;

    let response = client
        .corpus_summarize(Request::new(CorpusSummarizeRequest {
            messages: vec![
                CorpusMessageInput {
                    id: Some("first".to_string()),
                    message: SAMPLE.to_vec(),
                },
                CorpusMessageInput {
                    id: Some("second".to_string()),
                    message: SECOND_SAMPLE.to_vec(),
                },
            ],
            summary_schema_version: 0,
        }))
        .await
        .expect("CorpusSummarize should succeed over the socket")
        .into_inner();

    let summary = response.summary.expect("corpus summary should exist");
    assert_eq!(summary.root, "<inline-corpus>");
    assert_eq!(summary.file_count, 2);
    assert_eq!(summary.message_count, 2);
    assert_eq!(summary.parse_error_count, 0);
    assert!(summary.parse_errors.is_empty());
    assert_eq!(corpus_count(&summary.message_types, "ADT^A01"), Some(2));
    assert_eq!(corpus_count(&summary.segments, "MSH"), Some(2));
    assert_eq!(corpus_count(&summary.segments, "PID"), Some(2));
    assert!(summary.total_bytes >= (SAMPLE.len() + SECOND_SAMPLE.len()) as u64);

    harness.shutdown().await;
}

// ---------------------------------------------------------------------------
// 2. Authentication / authorization
// ---------------------------------------------------------------------------

#[tokio::test]
async fn grpc_transport_rejects_wrong_api_key_without_echoing_it() {
    let api_key = "grpc-secret";
    let harness = GrpcHarness::start(
        Server::builder()
            .bind("127.0.0.1:0")
            .api_key(Some(api_key.to_string()))
            .build(),
    )
    .await;
    let mut client = harness.client().await;

    let mut request = Request::new(ParseRequest {
        message: SAMPLE.to_vec(),
        mllp_framed: false,
        options: None,
    });
    request.metadata_mut().insert(
        "x-api-key",
        MetadataValue::try_from("wrong-key").expect("test API key metadata should be valid"),
    );

    let err = client
        .parse(request)
        .await
        .expect_err("wrong gRPC API key should be rejected");

    assert_eq!(err.code(), Code::Unauthenticated);
    assert_eq!(err.message(), "valid API key required");
    assert!(!err.message().contains("wrong-key"));
    assert!(!err.message().contains(api_key));
    assert_no_phi_leak_sentinels("gRPC wrong-api-key status", err.message());

    harness.shutdown().await;
}

#[tokio::test]
async fn grpc_transport_requires_api_key_for_health_check_when_configured() {
    let api_key = "grpc-secret";
    let harness = GrpcHarness::start(
        Server::builder()
            .bind("127.0.0.1:0")
            .api_key(Some(api_key.to_string()))
            .build(),
    )
    .await;
    let mut client = harness.client().await;

    // The custom HealthCheck RPC sits behind the same interceptor as every
    // other method. This documents that conventional unauthenticated health
    // probes cannot be used when an API key is configured.
    let err = client
        .health_check(Request::new(HealthCheckRequest {}))
        .await
        .expect_err("health check without an API key should be rejected");
    assert_eq!(err.code(), Code::Unauthenticated);
    assert_no_phi_leak_sentinels("gRPC unauthenticated health status", err.message());

    let mut request = Request::new(HealthCheckRequest {});
    request.metadata_mut().insert(
        "x-api-key",
        MetadataValue::try_from(api_key).expect("test API key metadata should be valid"),
    );
    let response = client
        .health_check(request)
        .await
        .expect("health check with the configured API key should succeed")
        .into_inner();
    assert_eq!(
        response.status,
        health_check_response::ServingStatus::Serving as i32
    );
    assert_eq!(response.version, env!("CARGO_PKG_VERSION"));

    harness.shutdown().await;
}

// ---------------------------------------------------------------------------
// 3. Malformed requests and unimplemented methods
// ---------------------------------------------------------------------------

#[tokio::test]
async fn grpc_transport_maps_malformed_protobuf_to_internal_without_echoing_payload() {
    let harness = GrpcHarness::start(default_server()).await;

    // Field 1 (bytes `message`) declares a multi-byte length that overruns the
    // frame, followed by the PHI sentinel bytes. prost rejects the frame before
    // the service ever sees it, so this proves transport-level decode handling.
    let mut payload = vec![0x0a, 0xff];
    payload.extend_from_slice(PHI_LEAK_SENTINEL_MESSAGE.as_bytes());

    let err = raw_unary(harness.addr, "/hl7v2.v1.HL7Service/Parse", payload)
        .await
        .expect_err("undecodable protobuf should be rejected by the transport");

    assert_eq!(
        err.code(),
        Code::Internal,
        "tonic maps prost decode failures to INTERNAL: {err:?}"
    );
    assert!(!err.message().is_empty());
    assert!(!err.message().contains("MSH|"));
    assert_no_phi_leak_sentinels("gRPC malformed-protobuf status", err.message());

    harness.shutdown().await;
}

#[tokio::test]
async fn grpc_transport_unimplemented_method_returns_unimplemented() {
    let harness = GrpcHarness::start(default_server()).await;

    let err = raw_unary(
        harness.addr,
        "/hl7v2.v1.HL7Service/NotAQualifiedRpc",
        Vec::new(),
    )
    .await
    .expect_err("unknown gRPC method should be rejected");

    assert_eq!(err.code(), Code::Unimplemented);
    assert_no_phi_leak_sentinels("gRPC unimplemented-method status", err.message());

    harness.shutdown().await;
}

#[tokio::test]
async fn grpc_transport_invalid_profile_returns_invalid_argument_without_profile_echo() {
    let harness = GrpcHarness::start(default_server()).await;
    let mut client = harness.client().await;

    let err = client
        .validate(Request::new(ValidateRequest {
            message: SAMPLE.to_vec(),
            profile: invalid_profile_with_phi(),
            mllp_framed: false,
            options: None,
            report_schema_version: 0,
        }))
        .await
        .expect_err("invalid profile YAML should fail validation");

    assert_eq!(err.code(), Code::InvalidArgument);
    assert_eq!(
        err.message(),
        "profile could not be loaded; run profile lint for details"
    );
    assert_no_phi_leak_sentinels("gRPC invalid-profile status", err.message());

    harness.shutdown().await;
}

#[tokio::test]
async fn grpc_transport_empty_requests_return_documented_results() {
    let harness = GrpcHarness::start(default_server()).await;
    let mut client = harness.client().await;

    // Parse reports an application-level parse failure in the response body
    // rather than a tonic status.
    let empty_parse = client
        .parse(Request::new(ParseRequest {
            message: Vec::new(),
            mllp_framed: false,
            options: None,
        }))
        .await
        .expect("empty Parse should still be a successful RPC")
        .into_inner();
    assert!(!empty_parse.success);
    assert_eq!(empty_parse.errors.len(), 1);
    assert_eq!(empty_parse.errors[0].code, "PARSE_ERROR");
    assert!(empty_parse.message.is_none());

    // Validate surfaces the parse failure as a status because it cannot build
    // a validation report for an unparsable message.
    let empty_validate = client
        .validate(Request::new(ValidateRequest {
            message: Vec::new(),
            profile: VALID_PROFILE.to_string(),
            mllp_framed: false,
            options: None,
            report_schema_version: 0,
        }))
        .await
        .expect_err("empty Validate message should be a client error");
    assert_eq!(empty_validate.code(), Code::InvalidArgument);
    assert_no_phi_leak_sentinels("gRPC empty-validate status", empty_validate.message());

    // An empty inline profile is not a loadable profile.
    let empty_profile = client
        .validate(Request::new(ValidateRequest {
            message: SAMPLE.to_vec(),
            profile: String::new(),
            mllp_framed: false,
            options: None,
            report_schema_version: 0,
        }))
        .await
        .expect_err("empty profile should be a client error");
    assert_eq!(empty_profile.code(), Code::InvalidArgument);

    harness.shutdown().await;
}

#[tokio::test]
async fn grpc_transport_replay_missing_bundle_returns_not_found() {
    let root = TempRoot::new("bundle-root");
    let harness = GrpcHarness::start(
        Server::builder()
            .bind("127.0.0.1:0")
            .bundle_output_root(root.path())
            .build(),
    )
    .await;
    let mut client = harness.client().await;

    let err = client
        .replay_evidence_bundle(Request::new(ReplayEvidenceBundleRequest {
            bundle_id: "missing-bundle".to_string(),
            replay_report_schema_version: 0,
        }))
        .await
        .expect_err("missing bundle id should return NOT_FOUND");

    assert_eq!(err.code(), Code::NotFound);
    assert_eq!(err.message(), "bundle id was not found");
    assert_no_phi_leak_sentinels("gRPC missing-bundle status", err.message());

    harness.shutdown().await;
}

// ---------------------------------------------------------------------------
// 4. Configured limits
// ---------------------------------------------------------------------------

#[tokio::test]
async fn grpc_transport_enforces_configured_max_message_size_on_responses() {
    // `max_body_size` is applied to both directions of the gRPC codec. The
    // request below fits; its parse response does not.
    let harness = GrpcHarness::start(
        Server::builder()
            .bind("127.0.0.1:0")
            .max_body_size(96)
            .build(),
    )
    .await;
    let mut client = harness.client().await;

    let err = client
        .parse(Request::new(ParseRequest {
            message: TINY_SAMPLE.to_vec(),
            mllp_framed: false,
            options: None,
        }))
        .await
        .expect_err("response larger than the configured limit should be rejected");

    assert_eq!(err.code(), Code::OutOfRange);
    assert!(
        err.message().contains("encoded message length too large"),
        "expected server-side encoding limit, got: {}",
        err.message()
    );
    assert!(err.message().contains("limit is: 96 bytes"));
    assert_no_phi_leak_sentinels("gRPC max-encoding status", err.message());

    // A small response still fits, proving the server itself is healthy and
    // only the oversized response was rejected.
    let health = client
        .health_check(Request::new(HealthCheckRequest {}))
        .await
        .expect("small health response should fit under the limit")
        .into_inner();
    assert_eq!(
        health.status,
        health_check_response::ServingStatus::Serving as i32
    );

    harness.shutdown().await;
}

#[tokio::test]
async fn grpc_transport_serves_concurrent_requests_beyond_the_configured_cap() {
    // The server applies a compiled-in concurrency cap and must provide
    // backpressure rather than dropping or failing excess in-flight requests.
    // Per-client rate limiting is disabled here so this measures concurrency
    // backpressure; the limiter itself is covered by rate_limit_test.
    let harness = GrpcHarness::start(server_without_rate_limit()).await;
    let client = harness.client().await;

    let mut tasks = Vec::with_capacity(GRPC_MAX_CONCURRENT_REQUESTS + 50);
    for _ in 0..(GRPC_MAX_CONCURRENT_REQUESTS + 50) {
        let mut client = client.clone();
        tasks.push(tokio::spawn(async move {
            client
                .parse(Request::new(ParseRequest {
                    message: SAMPLE.to_vec(),
                    mllp_framed: false,
                    options: None,
                }))
                .await
                .map(|response| response.into_inner().success)
        }));
    }

    let mut successes = 0;
    for task in tasks {
        let success = task
            .await
            .expect("concurrent parse task should not panic")
            .expect("concurrent parse request should succeed");
        if success {
            successes += 1;
        }
    }
    assert_eq!(successes, GRPC_MAX_CONCURRENT_REQUESTS + 50);

    harness.shutdown().await;
}

#[test]
fn grpc_transport_limit_contract_is_pinned() {
    // These limits are compiled in and not tunable through ServerBuilder, so
    // the tests pin the shipped values instead of pretending to time them out.
    assert_eq!(GRPC_MAX_CONCURRENT_REQUESTS, 100);
    assert_eq!(GRPC_MAX_CONCURRENT_STREAMS_PER_CONNECTION, 100);
    assert_eq!(GRPC_REQUEST_TIMEOUT, Duration::from_secs(30));
}

// ---------------------------------------------------------------------------
// 5. Health / readiness
// ---------------------------------------------------------------------------

#[tokio::test]
async fn grpc_transport_health_check_reflects_readiness_failure() {
    let root = TempRoot::new("readiness");
    let missing_profile = root.path().join("missing-profile.yaml");
    let harness = GrpcHarness::start(
        Server::builder()
            .bind("127.0.0.1:0")
            .profile_paths([missing_profile.to_string_lossy().to_string()])
            .build(),
    )
    .await;
    let mut client = harness.client().await;

    let response = client
        .health_check(Request::new(HealthCheckRequest {}))
        .await
        .expect("HealthCheck should answer even when not ready")
        .into_inner();

    assert_eq!(
        response.status,
        health_check_response::ServingStatus::NotServing as i32,
        "a missing configured profile must make the gRPC health check report NotServing"
    );
    assert_eq!(response.version, env!("CARGO_PKG_VERSION"));
    assert!(response.uptime_seconds >= 0);

    harness.shutdown().await;
}

// ---------------------------------------------------------------------------
// 6. HTTP / gRPC / library parity
// ---------------------------------------------------------------------------

fn http_request(uri: &str, body: Value) -> HttpRequest<Body> {
    HttpRequest::builder()
        .extension(axum::extract::ConnectInfo(std::net::SocketAddr::from((
            [127, 0, 0, 1],
            8080,
        ))))
        .uri(uri)
        .method("POST")
        .header("Content-Type", "application/json")
        .body(Body::from(serde_json::to_string(&body).unwrap()))
        .unwrap()
}

#[tokio::test]
async fn http_grpc_library_parity_for_parse_and_validate() {
    // Library baseline.
    let library_message = hl7v2::parse(SAMPLE).expect("library parse should succeed");
    let library_segments = library_message.segments.len();
    let library_message_type = format!(
        "{}^{}",
        hl7v2::get(&library_message, "MSH.9.1").expect("library MSH-9.1 should exist"),
        hl7v2::get(&library_message, "MSH.9.2").expect("library MSH-9.2 should exist")
    );
    let library_profile =
        hl7v2::load_profile(PROFILE_REQUIRING_MISSING_FIELD).expect("library profile should load");
    let library_issues = hl7v2::validate(&library_message, &library_profile);
    let library_valid = !library_issues
        .iter()
        .any(|issue| issue.severity == hl7v2::Severity::Error);

    // HTTP surface through the real router.
    let app = common::create_test_router();
    let http_parse_response = app
        .clone()
        .oneshot(http_request(
            "/hl7/parse",
            json!({
                "message": String::from_utf8_lossy(SAMPLE),
                "mllp_framed": false,
                "options": {
                    "include_json": false,
                    "validate_structure": true
                }
            }),
        ))
        .await
        .expect("HTTP parse should return a response");
    assert_eq!(http_parse_response.status(), StatusCode::OK);
    let http_parse_body = http_parse_response
        .into_body()
        .collect()
        .await
        .expect("HTTP parse body should collect")
        .to_bytes();
    let http_parse: Value =
        serde_json::from_slice(&http_parse_body).expect("HTTP parse body should be JSON");

    let http_validate_response = app
        .oneshot(http_request(
            "/hl7/validate",
            json!({
                "message": String::from_utf8_lossy(SAMPLE),
                "profile": PROFILE_REQUIRING_MISSING_FIELD,
                "mllp_framed": false
            }),
        ))
        .await
        .expect("HTTP validate should return a response");
    assert_eq!(http_validate_response.status(), StatusCode::OK);
    let http_validate_body = http_validate_response
        .into_body()
        .collect()
        .await
        .expect("HTTP validate body should collect")
        .to_bytes();
    let http_validate: Value =
        serde_json::from_slice(&http_validate_body).expect("HTTP validate body should be JSON");

    // gRPC surface over the socket.
    let harness = GrpcHarness::start(default_server()).await;
    let mut client = harness.client().await;
    let grpc_parse = client
        .parse(Request::new(ParseRequest {
            message: SAMPLE.to_vec(),
            mllp_framed: false,
            options: None,
        }))
        .await
        .expect("gRPC parse should succeed")
        .into_inner();
    let grpc_validate = client
        .validate(Request::new(ValidateRequest {
            message: SAMPLE.to_vec(),
            profile: PROFILE_REQUIRING_MISSING_FIELD.to_string(),
            mllp_framed: false,
            options: None,
            report_schema_version: 0,
        }))
        .await
        .expect("gRPC validate should succeed")
        .into_inner();

    let grpc_parse_metadata = grpc_parse
        .metadata
        .expect("gRPC parse metadata should exist");
    let grpc_parse_message = grpc_parse.message.expect("gRPC parse message should exist");
    let grpc_report = grpc_validate
        .validation_report
        .expect("gRPC validation report should exist");

    // Segment count parity.
    assert_eq!(library_segments, 2);
    assert_eq!(http_parse["metadata"]["segment_count"], library_segments);
    assert_eq!(grpc_parse_message.segments.len(), library_segments);

    // Message type parity.
    assert_eq!(library_message_type, "ADT^A01");
    assert_eq!(http_parse["metadata"]["message_type"], library_message_type);
    assert_eq!(grpc_parse_metadata.message_type, library_message_type);
    assert_eq!(http_validate["message_type"], library_message_type);
    assert_eq!(grpc_report.message_type, library_message_type);

    // Validation verdict parity.
    assert!(!library_valid);
    assert_eq!(library_issues.len(), 1);
    assert_eq!(http_validate["valid"], library_valid);
    assert_eq!(http_validate["segment_count"], library_segments);
    assert_eq!(http_validate["issue_count"], library_issues.len());
    assert_eq!(grpc_validate.valid, library_valid);
    assert_eq!(
        grpc_report.segment_count,
        i32::try_from(library_segments).expect("segment count should fit in i32")
    );
    assert_eq!(
        grpc_report.issue_count,
        i32::try_from(library_issues.len()).expect("issue count should fit in i32")
    );

    harness.shutdown().await;
}

// ---------------------------------------------------------------------------
// 7. Streaming RPC
// ---------------------------------------------------------------------------

#[tokio::test]
async fn grpc_transport_parse_stream_delivers_messages_in_order() {
    let harness = GrpcHarness::start(default_server()).await;
    let mut client = harness.client().await;

    let requests = vec![
        ParseStreamRequest {
            message: SAMPLE.to_vec(),
            mllp_framed: false,
            options: None,
        },
        ParseStreamRequest {
            message: SECOND_SAMPLE.to_vec(),
            mllp_framed: false,
            options: None,
        },
        ParseStreamRequest {
            message: THIRD_SAMPLE.to_vec(),
            mllp_framed: false,
            options: None,
        },
    ];

    let response = client
        .parse_stream(tokio_stream::iter(requests))
        .await
        .expect("ParseStream should start over the socket");
    let mut stream = response.into_inner();

    let mut control_ids = Vec::new();
    while let Some(item) = stream.next().await {
        let parsed = item.expect("each streamed message should parse");
        assert!(parsed.success);
        control_ids.push(
            parsed
                .metadata
                .expect("streamed parse metadata should exist")
                .control_id,
        );
    }

    assert_eq!(control_ids, vec!["CTRL123", "CTRL456", "CTRL789"]);

    harness.shutdown().await;
}

#[tokio::test]
async fn grpc_transport_parse_stream_client_drop_leaves_server_serving() {
    let harness = GrpcHarness::start(default_server()).await;
    let mut client = harness.client().await;

    let requests = (0..32)
        .map(|_| ParseStreamRequest {
            message: SAMPLE.to_vec(),
            mllp_framed: false,
            options: None,
        })
        .collect::<Vec<_>>();

    let mut stream = client
        .parse_stream(tokio_stream::iter(requests))
        .await
        .expect("ParseStream should start over the socket")
        .into_inner();

    let first = stream
        .next()
        .await
        .expect("first streamed response should exist")
        .expect("first streamed response should parse");
    assert!(first.success);

    // Simulate a client that only consumes one message, then disconnects the
    // stream. The server task must not panic or stop serving.
    drop(stream);

    let after_drop = client
        .parse(Request::new(ParseRequest {
            message: SAMPLE.to_vec(),
            mllp_framed: false,
            options: None,
        }))
        .await
        .expect("unary Parse should still work after the client drops a stream")
        .into_inner();
    assert!(after_drop.success);

    harness.shutdown().await;
}
