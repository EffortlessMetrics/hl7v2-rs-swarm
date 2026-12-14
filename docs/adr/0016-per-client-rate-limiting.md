# ADR-016: Per-Client Rate Limiting for HTTP and gRPC

**Date**: 2026-12-14
**Status**: Accepted
**Deciders**: Project Team

## Context

ADR-012 chose global concurrency limiting as the only in-app admission
control. That bounds total in-flight work but leaves per-client fairness
unsolved: a single client can consume every concurrency slot and starve
legitimate callers.

The gap was transport-specific:

- HTTP had a `tower_governor` per-IP layer with compiled-in values
  (2 requests/second, burst 20) that could not be configured.
- gRPC (`serve_grpc_with_listener`) had no per-client limiter at all; the
  deployment guide deferred one to ingress and documented an ingress
  requirement as the only mitigation.

Two things changed the calculus:

1. Exposed gRPC deployments without compensating ingress controls were
   non-compliant. Relying on an external control for a documented product
   guarantee is fragile.
2. ADR-012 already noted that a per-client limiter could be added later
   "as a separate layer without removing concurrency limiting".

## Decision

Add one in-app token-bucket rate limiter, shared by both transports.

### Algorithm

- Token bucket per client. A bucket starts full (`burst` tokens), refills
  continuously at `per_second` tokens per second, and each request costs one
  token. Integer micro-token accounting avoids floats.
- HTTP middleware rejects with `429 Too Many Requests`, a `Retry-After` header
  in whole seconds, and a fixed JSON body (`rate_limit_exceeded`) that carries
  no request data, PHI, or client identity.
- gRPC `Interceptor` rejects with `RESOURCE_EXHAUSTED` and a `retry-after`
  metadata hint. The status message is fixed text; rejections are logged at
  debug without the peer address.
- The limiter runs before authentication on both transports, so unauthenticated
  floods are shed before key comparison or handler work.
- `/health`, `/ready` and `/metrics` are outside the rate-limited HTTP subtree.
  Probes and scrapers must keep working while a client is throttled.

### Keying

- HTTP: the socket peer IP from `ConnectInfo<SocketAddr>` by default.
- gRPC: the socket peer IP from `Request::remote_addr()`.
- Requests with no identifiable peer share a single `Shared` bucket, so an
  unknown client cannot bypass the limit by being unidentifiable.

### Trust model

`X-Forwarded-For` is client-controlled unless a proxy rewrites it. The default
is therefore to ignore it and key on the socket peer ("fail closed"). Trust is
opt-in per server via `HL7V2_TRUST_PROXY_HEADERS=true`, and only the
**right-most** well-formed entry is used: that value is the one appended by the
directly connected, trusted proxy, whereas leading entries are client-supplied
and spoofable. Enabling the flag with more than one untrusted hop in front of
the server invalidates this assumption, so it is documented as "exactly one
trusted reverse proxy".

### Eviction

The bucket table is bounded by `max_clients` (default 10,000). When it is full,
the limiter evicts the least recently used entry among a small arbitrary sample
of the table. Sampling makes eviction O(1); an exact LRU would scan the table on
every new client once the cap is reached, which is itself a CPU amplification
vector. Eviction only resets a client to a full bucket, so it cannot be used to
deny a specific client. Without a bound, distinct source addresses would be a
memory denial-of-service vector against the limiter itself.

### Configuration and defaults

| Variable | Default | Meaning |
| --- | --- | --- |
| `HL7V2_RATE_LIMIT_ENABLED` | `true` | Master switch |
| `HL7V2_RATE_LIMIT_PER_SECOND` | `2` | Sustained tokens per second per client |
| `HL7V2_RATE_LIMIT_BURST` | `20` | Bucket capacity per client |
| `HL7V2_RATE_LIMIT_MAX_CLIENTS` | `10000` | Bound on tracked clients |
| `HL7V2_TRUST_PROXY_HEADERS` | `false` | Trust `X-Forwarded-For` from one proxy |

Defaults are enabled and equal the internet-facing profile already documented
in `DEPLOYMENT.md` (~120 requests/minute, burst 20). Rationale: keep the
existing HTTP protection unchanged, close the gRPC gap without requiring extra
configuration, and make the policy observable. High-volume batch or corpus
clients raise the values explicitly; nothing is silently unlimited.

Effective settings are printed by `hl7v2-server --print-config` (no secrets)
and logged at startup. Invalid values fail startup with a
`Configuration error:` message rather than silently disabling the limiter.

## Consequences

### Positive

- One client can no longer monopolize the shared concurrency budget on either
  transport.
- One configuration and one mental model for HTTP and gRPC.
- The limiter's own memory is bounded.
- Rejections are cheap, deterministic, and leak no client or payload data.

### Negative

- gRPC traffic that previously ran unlimited is throttled by default. Bulk
  gRPC users must raise `HL7V2_RATE_LIMIT_PER_SECOND` / `BURST`.
- Per-instance limits do not aggregate across replicas; ingress still owns the
  cluster-wide quota.
- The HTTP `tower_governor` layer is removed: values that were compiled in are
  now configuration, and `build_router` (the embedding entry point) no longer
  installs an implicit limiter.

### Ingress responsibilities that remain

TLS termination, L3/L4 DDoS absorption, global quotas, and IP reputation stay
at the ingress. The app limiter guarantees a floor of per-client fairness even
when ingress limits are absent or misconfigured.

## Alternatives Not Chosen

- **Ingress-only limiting**: keeps the product guarantee dependent on
  deployment configuration and leaves in-cluster callers unprotected.
- **Reusing `tower_governor` for gRPC**: tonic cannot use a tower HTTP layer;
  two implementations would drift and duplicate configuration.
- **Unbounded per-client map**: a trivial memory DoS.

## Related Decisions

- ADR-012: Rate Limiting and Backpressure (global concurrency stays as-is; this
  ADR adds the per-client layer ADR-012 anticipated).
- ADR-013: Authentication Strategy (rate limiting precedes authentication).
- ADR-014: Observability Architecture (bounded metric labels; the limiter emits
  `hl7v2_rate_limit_rejected_total`, `hl7v2_rate_limit_clients_evicted_total`
  and `hl7v2_rate_limit_tracked_clients`).

## Revision History

- **2026-12-14**: Initial version - ACCEPTED
