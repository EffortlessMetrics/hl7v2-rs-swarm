//! Server mode implementation for the HL7 v2 CLI.
//!
//! This module provides the `hl7v2 serve` subcommand functionality, supporting:
//! - HTTP REST API server using Axum
//! - gRPC server (optional, behind feature flag)
//! - Bounded graceful shutdown on SIGTERM/SIGINT (CTRL_C on Windows): stop
//!   accepting new connections, drain in-flight work until
//!   `HL7V2_SHUTDOWN_TIMEOUT_SECS` (default 25 seconds) elapses, then abort
//!   whatever is left.

use std::ffi::OsString;
use std::path::Path;

use tracing::{error, info};

use hl7v2_server::{Server, ServerConfig, shutdown_signal};

/// Server mode from CLI
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ServerMode {
    /// HTTP REST API server
    Http,
    /// gRPC server
    Grpc,
}

impl From<crate::ServerMode> for ServerMode {
    fn from(mode: crate::ServerMode) -> Self {
        match mode {
            crate::ServerMode::Http => ServerMode::Http,
            crate::ServerMode::Grpc => ServerMode::Grpc,
        }
    }
}

/// Run the server with the given configuration.
///
/// This function starts the HTTP or gRPC server. SIGTERM/SIGINT (CTRL_C on
/// Windows) stops new connections, drains in-flight work up to
/// `HL7V2_SHUTDOWN_TIMEOUT_SECS` (default 25 seconds), and then aborts
/// anything still running.
pub async fn run_server(
    mode: &crate::ServerMode,
    port: u16,
    host: &str,
    max_body_size: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    let server_mode = ServerMode::from(*mode);
    let bind_address = format!("{}:{}", host, port);

    match server_mode {
        ServerMode::Http => run_http_server(&bind_address, max_body_size).await,
        ServerMode::Grpc => run_grpc_server(&bind_address, max_body_size).await,
    }
}

/// Run the HTTP REST API server.
async fn run_http_server(
    bind_address: &str,
    max_body_size: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    info!("Starting HL7 v2 HTTP server on {}", bind_address);

    let config = server_config_from_cli_args(bind_address, max_body_size)?;
    let shutdown_secs = config.shutdown_timeout.as_secs();
    let server = Server::new(config);

    info!("Server configuration:");
    info!("  Bind address: {}", bind_address);
    info!("  Max body size: {} bytes", max_body_size);
    info!("  Graceful shutdown deadline: {}s", shutdown_secs);
    info!("  Endpoints:");
    info!("    GET  /health  - Health check");
    info!("    GET  /ready   - Readiness check");
    info!("    GET  /metrics - Prometheus metrics");
    info!("    POST /hl7/parse   - Parse HL7 message");
    info!("    POST /hl7/validate - Validate HL7 message");
    info!("");
    info!("Press Ctrl+C to stop the server (bounded graceful drain)");

    match server.serve_with_shutdown(shutdown_signal()).await {
        Ok(()) => info!("Server stopped after graceful shutdown"),
        Err(e) => {
            error!("Server error: {}", e);
            return Err(e.into());
        }
    }

    Ok(())
}

/// Run the gRPC server.
async fn run_grpc_server(
    bind_address: &str,
    max_body_size: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    info!("Starting HL7 v2 gRPC server on {}", bind_address);

    let config = server_config_from_cli_args(bind_address, max_body_size)?;
    let shutdown_secs = config.shutdown_timeout.as_secs();
    let server = Server::new(config);

    info!("Server configuration:");
    info!("  Bind address: {}", bind_address);
    info!("  Transport: gRPC");
    info!("  Graceful shutdown deadline: {}s", shutdown_secs);
    info!("  RPCs:");
    info!("    Parse, ParseStream, Validate, ProfileLint, ProfileExplain, ProfileTest");
    info!("    ValidateRedacted (redaction receipt and configured quarantine output)");
    info!("    CreateEvidenceBundle, ReplayEvidenceBundle");
    info!("    CorpusSummarize, CorpusFingerprint, CorpusDiff");
    info!("    GenerateAck, Normalize, HealthCheck");
    info!("");
    info!("Press Ctrl+C to stop the server (bounded graceful drain)");

    match server.serve_grpc_with_shutdown(shutdown_signal()).await {
        Ok(()) => info!("gRPC server stopped after graceful shutdown"),
        Err(e) => {
            error!("gRPC server error: {}", e);
            return Err(e.into());
        }
    }

    Ok(())
}

fn server_config_from_cli_args(
    bind_address: &str,
    max_body_size: usize,
) -> Result<ServerConfig, Box<dyn std::error::Error>> {
    let config_path = std::env::var_os("HL7V2_CONFIG").map(std::path::PathBuf::from);
    server_config_from_cli_sources(
        CliServerConfigSources {
            config_path: config_path.as_deref(),
            api_key: std::env::var("HL7V2_API_KEY").ok(),
            cors_allowed_origins: std::env::var("HL7V2_CORS_ALLOWED_ORIGINS").ok(),
            profile_paths: std::env::var_os("HL7V2_PROFILE_PATHS"),
            bundle_output_root: std::env::var_os("HL7V2_BUNDLE_OUTPUT_ROOT"),
        },
        bind_address,
        max_body_size,
    )
}

struct CliServerConfigSources<'a> {
    config_path: Option<&'a Path>,
    api_key: Option<String>,
    cors_allowed_origins: Option<String>,
    profile_paths: Option<OsString>,
    bundle_output_root: Option<OsString>,
}

fn server_config_from_cli_sources(
    sources: CliServerConfigSources<'_>,
    bind_address: &str,
    max_body_size: usize,
) -> Result<ServerConfig, Box<dyn std::error::Error>> {
    let mut config = ServerConfig::from_sources(
        sources.config_path,
        None,
        sources.api_key,
        sources.cors_allowed_origins,
        sources.profile_paths,
        sources.bundle_output_root,
    )?;
    // Rate limiting is environment-driven for both the standalone server and
    // the `hl7v2 serve` entry point, so both surfaces share one policy.
    config.rate_limit = hl7v2_server::RateLimitConfig::from_env()?;
    let mut config = apply_cli_server_args(config, bind_address, max_body_size);
    if let Some(shutdown_timeout) = hl7v2_server::server::shutdown_timeout_from_env()? {
        config.shutdown_timeout = shutdown_timeout;
    }
    Ok(config)
}

fn apply_cli_server_args(
    mut config: ServerConfig,
    bind_address: &str,
    max_body_size: usize,
) -> ServerConfig {
    config.bind_address = bind_address.to_string();
    config.max_body_size = max_body_size;
    config
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_server_mode_conversion() {
        assert_eq!(ServerMode::from(crate::ServerMode::Http), ServerMode::Http);
        assert_eq!(ServerMode::from(crate::ServerMode::Grpc), ServerMode::Grpc);
    }

    #[test]
    fn test_bind_address_format() {
        let host = "127.0.0.1";
        let port = 8080;
        let bind_address = format!("{}:{}", host, port);
        assert_eq!(bind_address, "127.0.0.1:8080");
    }

    #[tokio::test]
    async fn test_grpc_invalid_bind_address_fails_before_serving()
    -> Result<(), Box<dyn std::error::Error>> {
        let result = run_grpc_server("not-a-bind-address", 1024).await;
        let Err(error) = result else {
            return Err("invalid bind address should fail before serving".into());
        };
        if error.to_string().contains("Invalid bind address") {
            Ok(())
        } else {
            Err(format!("expected invalid bind address error, got: {error}").into())
        }
    }

    #[test]
    fn test_cli_server_args_preserve_security_and_evidence_config() {
        let config = ServerConfig {
            api_key: Some("grpc-secret".to_string()),
            bundle_output_root: Some(std::path::PathBuf::from("bundle-root")),
            quarantine: hl7v2_server::models::QuarantineConfig {
                enabled: true,
                path: Some(std::path::PathBuf::from("quarantine-root")),
                write_redacted: true,
                write_report: true,
                write_bundle: true,
            },
            ..ServerConfig::default()
        };

        let config = apply_cli_server_args(config, "127.0.0.1:50051", 65_536);

        assert_eq!(config.bind_address, "127.0.0.1:50051");
        assert_eq!(config.max_body_size, 65_536);
        assert_eq!(config.api_key.as_deref(), Some("grpc-secret"));
        assert_eq!(
            config.bundle_output_root,
            Some(std::path::PathBuf::from("bundle-root"))
        );
        assert!(config.quarantine.enabled);
        assert_eq!(
            config.quarantine.path,
            Some(std::path::PathBuf::from("quarantine-root"))
        );
    }

    #[test]
    #[expect(
        clippy::expect_used,
        reason = "legacy CLI server config test uses static fixture expects; tracked in policy/clippy-debt.toml"
    )]
    fn test_cli_server_sources_load_security_and_evidence_config_before_cli_bind_override() {
        let dir = tempfile::tempdir().expect("tempdir should be created");
        let config_path = dir.path().join("server.toml");
        std::fs::write(
            &config_path,
            r#"
[server]
host = "0.0.0.0"
port = 18080
api_key = "file-secret"
bundle_output_root = "file-bundles"

[quarantine]
enabled = true
path = "file-quarantine"
write_redacted = true
write_report = true
write_bundle = true
"#,
        )
        .expect("config should be written");

        let config = server_config_from_cli_sources(
            CliServerConfigSources {
                config_path: Some(&config_path),
                api_key: Some("env-secret".to_string()),
                cors_allowed_origins: Some("https://example.test".to_string()),
                profile_paths: None,
                bundle_output_root: Some(OsString::from("env-bundles")),
            },
            "127.0.0.1:50051",
            65_536,
        )
        .expect("config sources should load");

        assert_eq!(config.bind_address, "127.0.0.1:50051");
        assert_eq!(config.max_body_size, 65_536);
        assert_eq!(config.api_key.as_deref(), Some("env-secret"));
        assert_eq!(
            config.bundle_output_root,
            Some(std::path::PathBuf::from("env-bundles"))
        );
        assert!(config.quarantine.enabled);
        assert_eq!(
            config.quarantine.path,
            Some(std::path::PathBuf::from("file-quarantine"))
        );
        assert_eq!(
            config.cors_allowed_origins,
            hl7v2_server::server::CorsAllowedOrigins::list(["https://example.test"])
        );
    }
}
