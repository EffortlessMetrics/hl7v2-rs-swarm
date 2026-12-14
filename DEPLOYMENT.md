# Deployment Guide

Comprehensive guide for deploying hl7v2-rs in production environments.

## Table of Contents

- [Quick Start](#quick-start)
- [Docker Deployment](#docker-deployment)
- [Kubernetes Deployment](#kubernetes-deployment)
- [Nix Deployment](#nix-deployment)
- [Configuration](#configuration)
- [Monitoring](#monitoring)
- [Security](#security)
- [Performance Tuning](#performance-tuning)
- [High Availability](#high-availability)
- [Troubleshooting](#troubleshooting)

## Quick Start

### Local Development

```bash
# Clone the repository
git clone https://github.com/EffortlessMetrics/hl7v2-rs.git
cd hl7v2-rs

# Build and run
cargo run --bin hl7v2-server

# Server starts on http://localhost:8080
```

### Environment Variables

```bash
export BIND_ADDRESS="0.0.0.0:8080"        # Bind address (default: 0.0.0.0:8080)
export HL7V2_MAX_BODY_SIZE="10485760"     # Max body size in bytes (default: 10485760 = 10 MiB)
export HL7V2_API_KEY="your-secret-key"    # API key for authentication (optional)
export RUST_LOG="info"                    # Log level: trace, debug, info, warn, error
```

Concurrency caps (100 global/connection/stream, 30 s timeout) are compiled
in; per-IP fairness for exposed deployments comes from the ingress layer
(see "Internet-Facing gRPC Requirements" below, which applies to HTTP
through the same values).

## Docker Deployment

### Build and Run the Image Locally

The image is defined at `infrastructure/docker/Dockerfile` (multi-stage,
`debian:bookworm-slim` runtime, non-root `hl7v2` user, HTTP sidecar only):

```bash
# Build the release image from the repository root, recording the commit in the
# image labels
docker build -f infrastructure/docker/Dockerfile \
  --build-arg GIT_REVISION="$(git rev-parse HEAD)" \
  -t hl7v2:2.0.0-local .

# Run it with an API key so /hl7/* routes are authenticated
docker run --rm -p 8080:8080 \
  -e BIND_ADDRESS=0.0.0.0:8080 \
  -e HL7V2_API_KEY="local-dev-key" \
  hl7v2:2.0.0-local

# Prove the runtime identity and sanitized config
docker run --rm --entrypoint id hl7v2:2.0.0-local
docker run --rm -e HL7V2_API_KEY=local-dev-key hl7v2:2.0.0-local --print-config
```

The image serves the HTTP API only. gRPC and MLLP are separate
`hl7v2-cli serve` modes and are not part of this image, so the container
publishes port 8080 and nothing else.

`/health` and `/ready` stay unauthenticated for probes; `/hl7/*` returns 401
without `X-API-Key` when `HL7V2_API_KEY` is set.

Locally verified on a Linux Docker Engine (image `hl7v2:2.0.0-local`,
`linux/amd64`):

| Check | Command | Result |
| --- | --- | --- |
| Non-root runtime | `docker run --rm --entrypoint id hl7v2:2.0.0-local` | `uid=1000(hl7v2) gid=1000(hl7v2)` |
| Health | `curl -i http://127.0.0.1:8080/health` | `200` with `{"status":"healthy",...}` |
| Readiness | `curl -i http://127.0.0.1:8080/ready` | `200` with `"ready":true` and 6 passing checks |
| Auth required | `curl -X POST .../hl7/validate` without key | `401` |
| Body cap | `HL7V2_MAX_BODY_SIZE=2048` plus a 4205-byte body | `413 Failed to buffer the request body: length limit exceeded` |
| Sanitized config | `docker run --rm -e HL7V2_API_KEY=... hl7v2:2.0.0-local --print-config` | `"api_key_configured": true`, key value absent |
| Image healthcheck | `docker inspect --format '{{json .Config.Healthcheck}}'` | `curl -fsS http://localhost:8080/ready`, 30s/3s, 3 retries |
| Server smoke | `python tests/server_smoke/smoke.py` | `hl7v2-server smoke ok ... checks=6` |

### Shutdown Behavior

Verified against `hl7v2:2.0.0-local`: the server has no SIGTERM handler and
runs as PID 1, so SIGTERM is ignored by the kernel (default-disposition signals
are not delivered to PID 1) and the container is SIGKILLed when the grace
period expires (`docker stop -t 30` returned after ~32.7s with exit code 137).

A bounded graceful-shutdown implementation is tracked in a separate lane. Once
it lands, expect SIGTERM to trigger drain-then-exit within the configured
deadline, and set `terminationGracePeriodSeconds` above that deadline (the
shipped manifest uses 30s). Until then, in-flight requests are lost at
termination.

### Using Nix-built Docker Image

*(Flake evaluation verified, image build not verified - see
[Nix Deployment](#nix-deployment) for the exact result and blocker.)*

```bash
# Build with Nix (reproducible, minimal image)
nix build .#docker
docker load < result

# Run
docker run -p 8080:8080 hl7v2-rs:2.0.0
```

### Digest Receipts Before Deployment

A local build only has a digest in the local image store; it is not a registry
reference. Record the digest and the build inputs, then render a pinned
manifest without pushing:

```bash
cargo run -p xtask -- record-image-digest --image hl7v2:2.0.0-local
cargo run -p xtask -- render-digest-deployment \
  --repository ghcr.io/effortlessmetrics/hl7v2-rs
kubectl apply -f target/deployment/deployment.digest.yaml
```

`record-image-digest` writes `target/deployment/image-digest.json` with the image
ID, repo digest, platform, image labels (including the OCI `revision` passed at
build time), `git rev-parse HEAD`, dirty flag, and `"registry_push": false`. It
fails closed when the image has no repo digest.
`render-digest-deployment` pins the sidecar image to `repository@sha256:...` and
fails closed if the rendered manifest is missing a digest or carries a digest
that differs from the receipt. `cargo run -p xtask --
check-deployment-provenance` rejects `*digest*` manifests that still use a tag,
mutable tags pulled with `imagePullPolicy: Always`, and hl7v2 images whose tag
does not match the workspace version.

### Docker Compose

The checked-in Compose file runs the standalone `hl7v2-server` sidecar with
configured bundle and quarantine roots:

```bash
docker compose -f infrastructure/docker/docker-compose.yml up --build -d
python tests/server_smoke/smoke.py
docker compose -f infrastructure/docker/docker-compose.yml down -v
```

The smoke script checks `/health`, `/ready`, `/hl7/validate-redacted`,
`/hl7/bundle`, `/hl7/replay`, and `/hl7/corpus/diff` against the running
sidecar. It uses `HL7V2_SERVER_URL` and `HL7V2_API_KEY` when set, defaulting to
the local Compose values in `infrastructure/docker/sidecar.env.example`.

## Kubernetes Deployment

### Prerequisites

- Kubernetes cluster (1.24+)
- kubectl configured
- Helm 3 (optional, for advanced deployment)

### Basic Deployment

The checked-in manifest ships a `hl7v2-config` ConfigMap (server config with the
bundle root), a `hl7v2-profiles` ConfigMap (the generic profile used by
readiness), the Deployment, a Service, a ServiceAccount, an HPA, and a PDB.

The API key is read from a Secret and the Deployment fails closed without it.
Create the Secret first:

```bash
kubectl create secret generic hl7v2-api-key \
  --from-literal=api-key="$(openssl rand -base64 32)"
```

Apply the manifests:

```bash
kubectl apply -f infrastructure/k8s/deployment.yaml
```

`infrastructure/k8s/deployment.yaml` is a version-tagged example aligned to the
workspace release. For production provenance receipts, record the image digest
and render the pinned manifest before applying:

```bash
cargo run -p xtask -- record-image-digest --image hl7v2:2.0.0-local
cargo run -p xtask -- render-digest-deployment \
  --repository ghcr.io/effortlessmetrics/hl7v2-rs
kubectl apply -f target/deployment/deployment.digest.yaml
```

Rendering fails closed if the manifest keeps a mutable tag or carries a digest
that does not match the receipt. Record a deployment smoke receipt after the
manifest is applied; a rendered manifest alone is not deployment proof.

### Local Manifest Verification

Verified without a production cluster (kubeconform v0.8.0, kubectl v1.36.1,
kind v0.33.0 with Kubernetes v1.37.0):

| Check | Command | Result |
| --- | --- | --- |
| Schema validity | `kubeconform -strict -summary -kubernetes-version 1.34.0 infrastructure/k8s/deployment.yaml` | `7 resources - Valid: 7, Invalid: 0` |
| Server-side validation | `kubectl apply --dry-run=server -f infrastructure/k8s/deployment.yaml` | all 7 resources accepted |
| Rollout | `kubectl apply -f target/deployment/deployment.digest.yaml` then `kubectl rollout status deployment/hl7v2-server` | 3/3 pods Ready |
| Probes | `kubectl exec deploy/hl7v2-server -- curl -s -o /dev/null -w '%{http_code}' http://hl7v2-server/health` | `200` (`/ready` also `200`) |
| Non-root | `kubectl exec deploy/hl7v2-server -- id` | `uid=1000(hl7v2) gid=1000(hl7v2)` |
| Read-only rootfs | `kubectl exec ... -- sh -c 'touch /rootfs-probe'` | `Read-only file system` |
| Writable bundle root | `kubectl exec ... -- touch /var/lib/hl7v2/bundles/probe` | succeeds on the `emptyDir` |
| Auth from Secret | unauth `POST /hl7/validate` vs `X-API-Key` from `hl7v2-api-key` | `401` vs authenticated response |
| Termination | `kubectl delete pod <pod>` | `~31.7s` (SIGTERM ignored, SIGKILL at the 30s grace period) |

The ephemeral cluster cannot pull `ghcr.io/...`, so the kind smoke used the
locally loaded `hl7v2:2.0.0-local` tag by overriding the image after apply. The
digest-pinned manifest itself was validated statically and with
`kubectl apply --dry-run=server`.

### With Ingress

This repository does not ship an Ingress manifest. Terminate TLS at your own
ingress or load balancer and point it at the `hl7v2-server` Service on port 80;
see the nginx example under [TLS/HTTPS](#tlshttps).

### Internet-Facing gRPC Requirements

The gRPC surface enforces global concurrency (100), per-connection (100)
and max-stream (100) caps, a 30 second request timeout, and a 10 MiB
message cap, but it has **no per-IP rate limiter** (HTTP uses a per-IP
GovernorLayer; tonic cannot reuse it directly). Any internet-facing gRPC
deployment without compensating ingress controls is non-compliant: a
single client can otherwise monopolize the shared concurrency slots and
starve legitimate callers.

Required ingress controls for exposed gRPC (mirroring HTTP parity):

- Per-IP token bucket: ~120 requests/minute, burst 20.
- Max concurrent streams 100 per connection, 30 second upstream timeout,
  10 MiB max frame.
- Example (nginx): `limit_req_zone $binary_remote_addr zone=grpc:10m
  rate=2r/s;` with `limit_req zone=grpc burst=20 nodelay;` on the gRPC
  location.

An in-app per-IP token-bucket interceptor is planned as a follow-up; until
it lands, the ingress boundary is the enforcement point.

### Full Stack with Monitoring

```bash
# Apply all manifests
kubectl apply -f infrastructure/k8s/

# Verify deployment (the shipped manifests have no explicit namespace, so they
# land in the current kubectl namespace)
kubectl get pods -l app=hl7v2-server
kubectl get svc hl7v2-server

# Check logs
kubectl logs -l app=hl7v2-server --tail=100 -f

# Port-forward for local testing
kubectl port-forward svc/hl7v2-server 8080:80
```

### Customizing Deployment

Edit `infrastructure/k8s/deployment.yaml`:

```yaml
spec:
  replicas: 3  # Scale to 3 instances
  template:
    spec:
      containers:
      - name: hl7v2
        resources:
          requests:
            memory: "128Mi"
            cpu: "250m"
          limits:
            memory: "512Mi"
            cpu: "1000m"
        env:
        - name: HL7V2_MAX_BODY_SIZE
          value: "10485760"
        - name: RUST_LOG
          value: "info"
```

Concurrency caps are compiled in; there is no environment variable for them.

Apply changes:

```bash
kubectl apply -f infrastructure/k8s/deployment.yaml
```

### Horizontal Pod Autoscaling

Create HPA:

```yaml
apiVersion: autoscaling/v2
kind: HorizontalPodAutoscaler
metadata:
  name: hl7v2-server-hpa
spec:
  scaleTargetRef:
    apiVersion: apps/v1
    kind: Deployment
    name: hl7v2-server
  minReplicas: 2
  maxReplicas: 10
  metrics:
  - type: Resource
    resource:
      name: cpu
      target:
        type: Utilization
        averageUtilization: 70
  - type: Resource
    resource:
      name: memory
      target:
        type: Utilization
        averageUtilization: 80
```

Apply:

```bash
kubectl apply -f hpa.yaml
```

## Nix Deployment

### Using Nix Flakes

```bash
# Enter development environment
nix develop

# Build all packages
nix build

# Run server directly
nix run

# Build Docker image
nix build .#docker
docker load < result
```

Flake evaluation was verified with Nix 2.30.2 on x86_64-linux from a path copy of
this worktree (the git worktree `.git` file holds a Windows `gitdir:` path that
libgit2 inside WSL cannot resolve):

| Command | Result |
| --- | --- |
| `nix flake metadata --no-write-lock-file` | resolves `nixpkgs`, `rust-overlay`, `flake-utils` |
| `nix flake show --no-write-lock-file` | `packages.x86_64-linux.default` = `hl7v2-rs-2.0.0`, `packages.x86_64-linux.docker` = `hl7v2-rs.tar.gz`, checks `build/cargo/format/clippy/test` |
| `nix eval .#packages.x86_64-linux.default.version` | `2.0.0` |
| `nix build .#packages.x86_64-linux.default` | **fails** (see below) |

`nix build` fails in the build sandbox: the `utoipa-swagger-ui` build script
downloads the Swagger UI bundle at build time and needs a network-capable
`curl`, so the derivation aborts with
``failed to download Swagger UI: ... "curl" command not found``. Treat
`nix build`/`nix flake check`/`nix build .#docker` as unverified until that
download becomes a fixed-output prefetch or the crate's vendored assets are
enabled. `cargo build --release --locked` and the Dockerfile path are unaffected.

Two further gaps to close before claiming reproducible Nix images:

- There is no `flake.lock` in the repository, so inputs resolve from
  `nixos-unstable`/`rust-overlay` at build time. Commit a `flake.lock` first.
- A no-sudo single-user Nix install cannot be used on a host where `/nix`
  already exists root-owned; the installer stops with `directory /nix exists,
  but is not writable by you`. On such hosts, run the flake through the existing
  store (for example as root in WSL) or fix ownership first.

### NixOS Module

For NixOS deployments, see [NIX_USAGE.md](NIX_USAGE.md) for complete guide.

## Configuration

### Server Configuration

**Bind Address and Port:**
```bash
BIND_ADDRESS="0.0.0.0:8080"  # Listen on all interfaces
```

**Concurrency Limiting:**

Concurrency caps are compiled in (100 global, 100 per connection, 100 max
streams, 30 s timeout) and are not environment-configurable. Per-IP
fairness for exposed deployments comes from the ingress layer (see
"Internet-Facing gRPC Requirements").

**Request Limits:**
```bash
HL7V2_MAX_BODY_SIZE="10485760"  # 10 MiB in bytes (default)
```

**Authentication (Optional):**
```bash
HL7V2_API_KEY="your-secret-api-key-here"
```

When set, all requests must include `X-API-Key` header:

```bash
curl -H "X-API-Key: your-secret-api-key-here" http://localhost:8080/hl7/parse ...
```

### Logging Configuration

```bash
# Log levels: trace, debug, info, warn, error
export RUST_LOG="info"

# Module-specific logging
export RUST_LOG="hl7v2_server=debug,hl7v2_prof=info"

# JSON structured logging
export RUST_LOG_FORMAT="json"
```

`RUST_LOG_FORMAT=json` emits tracing fields as JSON records. The server's HL7
evidence workflow logs include message type, validation status, issue counts,
redaction status, hashed control/correlation identifiers, and hashed caller
bundle IDs. Raw HL7 payloads, raw `MSH.10` control IDs, profile YAML, redaction
policies, bundle output roots, and quarantine roots are not logged by default.

### Configuration File

Set `HL7V2_CONFIG` to a TOML or YAML file. The server consumes the `[server]`,
`[ack]`, and `[quarantine]` sections; other sections (for example `[logging]`)
are ignored, so set log levels with `RUST_LOG` instead.

Create `config.toml`:

```toml
[server]
host = "0.0.0.0"
port = 8080
bundle_output_root = "/var/lib/hl7v2/bundles"
# api_key = "your-secret-api-key-here"

[ack]
mode = "original"
accept_on = "valid"
reject_on = ["parse_error", "validation_error"]
include_error_text = true

[quarantine]
enabled = false
path = "/var/lib/hl7v2/quarantine"
write_redacted = true
write_report = true
write_bundle = true
```

Environment variables win over file values (`BIND_ADDRESS`, `HL7V2_API_KEY`,
`HL7V2_PROFILE_PATHS`, `HL7V2_BUNDLE_OUTPUT_ROOT`, `HL7V2_MAX_BODY_SIZE`,
`HL7V2_CORS_ALLOWED_ORIGINS`).

Then run:

```bash
HL7V2_CONFIG=/etc/hl7v2/config.toml hl7v2-server --print-config
HL7V2_CONFIG=/etc/hl7v2/config.toml hl7v2-server
```

From a source checkout, use `cargo run -q -p hl7v2-server --` in place of the
`hl7v2-server` binary name.

## Monitoring

### Prometheus Metrics

The server exposes metrics at `/metrics`:

**Key Metrics:**
- `hl7v2_requests_total` - HTTP request count by endpoint and status.
- `hl7v2_request_duration_seconds` - HTTP request latency histogram by endpoint.
- `hl7v2_messages_parsed_total` - Messages parsed by bounded evidence operation.
- `hl7v2_messages_validated_total` - Messages validated by bounded evidence operation.
- `hl7v2_message_size_bytes` - Input HL7 message size histogram.
- `hl7v2_parse_failures_total` - Parse failures by bounded evidence operation.
- `hl7v2_validation_failures_total` - Validation failures by bounded evidence operation.
- `hl7v2_redaction_failures_total` - Redaction failures by bounded evidence operation.
- `hl7v2_bundles_created_total` - Evidence bundles created by the server.
- `hl7v2_replays_total` - Evidence replay attempts.
- `hl7v2_replay_failures_total` - Replay attempts that did not reproduce.
- `hl7v2_corpus_diffs_total` - Inline corpus diff requests completed by the server.

Metric labels are intentionally low-cardinality. The server does not use raw
HL7 payloads, profile YAML, redaction policies, local paths, raw message control
IDs, raw bundle IDs, or patient identifiers as metric labels.

**Prometheus Configuration:**

Create `prometheus.yml`:

```yaml
global:
  scrape_interval: 15s
  evaluation_interval: 15s

scrape_configs:
  - job_name: 'hl7v2-server'
    static_configs:
      - targets: ['hl7v2-server:8080']
    metrics_path: '/metrics'
```

### Grafana Dashboards

Import dashboards from `infrastructure/grafana/`:

1. **HL7v2 Server Overview**: Request rates, latencies, error rates
2. **HL7v2 Validation**: Validation success/failure rates by bounded operation
3. **HL7v2 Performance**: P50/P95/P99 latencies, throughput

### Health Checks

**Health Endpoint:**
```bash
curl http://localhost:8080/health
# {"status":"healthy","uptime_seconds":1234}
```

**Readiness Endpoint:**
```bash
curl http://localhost:8080/ready
# {"ready":true,"status":"ready","version":"2.0.0","checks":[...]}
```

`/ready` returns `503` with `"ready":false` when any check fails (config parse,
bind address, configured profiles, bundle output root writability, quarantine
output, or the validation-report self-check).

**Kubernetes Probes:**

```yaml
startupProbe:
  httpGet:
    path: /health
    port: 8080
  periodSeconds: 2
  timeoutSeconds: 2
  failureThreshold: 30

livenessProbe:
  httpGet:
    path: /health
    port: 8080
  initialDelaySeconds: 30
  periodSeconds: 10
  timeoutSeconds: 5
  failureThreshold: 3

readinessProbe:
  httpGet:
    path: /ready
    port: 8080
  initialDelaySeconds: 5
  periodSeconds: 5
  timeoutSeconds: 3
  failureThreshold: 3
```

## Security

### API Key Authentication

Enable API key authentication:

```bash
export HL7V2_API_KEY="$(openssl rand -base64 32)"
```

Clients must include the key:

```bash
curl -H "X-API-Key: ${HL7V2_API_KEY}" http://localhost:8080/hl7/parse ...
```

### TLS/HTTPS

Use a reverse proxy (nginx, Traefik) for TLS termination:

**nginx example:**

```nginx
server {
    listen 443 ssl http2;
    server_name hl7.example.com;

    ssl_certificate /etc/ssl/certs/hl7.example.com.crt;
    ssl_certificate_key /etc/ssl/private/hl7.example.com.key;

    ssl_protocols TLSv1.2 TLSv1.3;
    ssl_ciphers HIGH:!aNULL:!MD5;

    location / {
        proxy_pass http://hl7v2-server:8080;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
    }
}
```

### Network Policies (Kubernetes)

Restrict network access:

```yaml
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: hl7v2-server-policy
spec:
  podSelector:
    matchLabels:
      app: hl7v2-server
  policyTypes:
  - Ingress
  - Egress
  ingress:
  - from:
    - namespaceSelector:
        matchLabels:
          name: api-gateway
    ports:
    - protocol: TCP
      port: 8080
  egress:
  - to:
    - namespaceSelector:
        matchLabels:
          name: kube-system
    ports:
    - protocol: TCP
      port: 53  # DNS
```

### Security Best Practices

✅ **DO**:
- Use API key authentication in production
- Deploy behind HTTPS/TLS reverse proxy
- Implement rate limiting at API gateway
- Use network policies to restrict access
- Enable audit logging
- Rotate API keys regularly
- Monitor for security events

❌ **DON'T**:
- Expose server directly to public internet
- Use HTTP in production
- Share API keys across environments
- Disable CORS without good reason
- Run as root user

## Performance Tuning

### Concurrency Limit

Concurrency caps are compiled in (100 global, 100 per connection, 100 max
streams, 30 s timeout); there is no environment variable for them. Shed load at
the ingress/LB layer.

See [ADR-012: Rate Limiting and Backpressure Strategy](docs/adr/0012-rate-limiting-and-backpressure.md) for guidance.

### Resource Limits

**Kubernetes:**

```yaml
resources:
  requests:
    memory: "128Mi"
    cpu: "250m"  # 0.25 CPU
  limits:
    memory: "512Mi"
    cpu: "1000m"  # 1 CPU
```

**Docker:**

```bash
docker run --cpus="1.0" --memory="512m" hl7v2:2.0.0-local
```

### Benchmarking

Run performance tests:

```bash
# Install hey (HTTP load generator)
go install github.com/rakyll/hey@latest

# Benchmark parse endpoint
hey -n 10000 -c 100 -m POST \
  -H "Content-Type: application/json" \
  -d '{"message":"MSH|^~\\&|...","mllp_framed":false}' \
  http://localhost:8080/hl7/parse

# Expected results (modern CPU):
# Requests/sec: 5000-10000
# Latency P50: 5-10ms
# Latency P99: 20-50ms
```

### Performance Targets

| Metric | Target | Notes |
|--------|--------|-------|
| Request throughput | ≥5000 req/s | Parse endpoint, 200-byte messages |
| P50 latency | ≤10ms | Parse and validate |
| P99 latency | ≤50ms | Parse and validate |
| Memory per request | ≤10MB | Peak usage (bounded by the 10 MiB body cap) |
| Concurrent requests | ≥100 | With 1 CPU, 512MB RAM |

## High Availability

### Multi-Region Deployment

Deploy in multiple regions with global load balancer:

```
┌─────────────────┐
│ Global Load     │
│ Balancer (DNS)  │
└────────┬────────┘
         │
    ┌────┴─────┐
    │          │
┌───▼────┐ ┌──▼─────┐
│ US-East│ │ EU-West│
│ Region │ │ Region │
└────────┘ └────────┘
```

### Replication

Stateless design enables simple horizontal scaling:

```bash
# Kubernetes: Scale replicas
kubectl scale deployment hl7v2-server --replicas=5

# Verify
kubectl get pods -l app=hl7v2-server
```

### Load Balancing

**Layer 7 (HTTP) Load Balancing:**
- AWS Application Load Balancer
- GCP HTTP(S) Load Balancer
- Azure Application Gateway
- Kubernetes Ingress

**Layer 4 (TCP) Load Balancing:**
- AWS Network Load Balancer
- GCP Network Load Balancer
- HAProxy
- nginx (stream module)

### Disaster Recovery

**Backup:**
- No persistent state to backup
- Version control conformance profiles
- Document configuration as code

**Recovery:**
- Deploy new instances from container image
- Restore configuration from version control
- DNS failover to backup region

**RTO/RPO Targets:**
- Recovery Time Objective (RTO): <5 minutes
- Recovery Point Objective (RPO): 0 (no data loss - stateless)

## Troubleshooting

### Common Issues

**Server won't start:**

```bash
# Check port availability
lsof -i :8080

# Check environment variables
env | grep HL7V2

# Check logs
RUST_LOG=debug cargo run --bin hl7v2-server
```

**High latency:**

```bash
# Check metrics
curl http://localhost:8080/metrics | grep duration

# Check active connections
curl http://localhost:8080/metrics | grep active

# Check for 503 responses (concurrency limit hit)
curl http://localhost:8080/metrics | grep requests_total
```

**Parse errors:**

```bash
# Enable debug logging
RUST_LOG=hl7v2_core=debug cargo run --bin hl7v2-server

# Test with minimal message
curl -X POST http://localhost:8080/hl7/parse \
  -H "Content-Type: application/json" \
  -d '{"message":"MSH|^~\\&|A|B|C|D|20231119120000||ADT^A01|1|P|2.5\r"}'
```

**Memory issues:**

```bash
# Monitor memory usage
docker stats hl7v2-server

# Reduce max body size
export HL7V2_MAX_BODY_SIZE="524288"  # 512KB

# Concurrency caps are compiled in; shed load at the ingress/LB layer
```

### Debug Mode

Enable comprehensive logging:

```bash
export RUST_LOG="trace"
export RUST_BACKTRACE="full"
cargo run --bin hl7v2-server
```

### Support

- **Issues**: https://github.com/EffortlessMetrics/hl7v2-rs/issues
- **Documentation**: [README.md](README.md), [docs/STATUS.md](docs/STATUS.md)
- **API Spec**: [api/openapi/hl7v2-api-v1.yaml](api/openapi/hl7v2-api-v1.yaml)

## Related Documentation

- [README.md](README.md) - Project overview and features
- [docs/STATUS.md](docs/STATUS.md) - Implementation roadmap
- [NIX_USAGE.md](NIX_USAGE.md) - Nix flake usage guide
- [OpenAPI Specification](api/openapi/hl7v2-api-v1.yaml) - Complete API reference
- [Example Profiles](examples/profiles/README.md) - Conformance profile examples

## License

This deployment guide is part of the hl7v2-rs project and licensed under AGPL-3.0-or-later.
