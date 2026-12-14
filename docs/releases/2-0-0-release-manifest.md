# 2.0.0 Release Manifest

Status: **release candidate prepared, nothing published**. This document is the
execution plan for the 2.0.0 campaign. It records which surfaces are
independently releasable, the order they must go in, what gates each one, and
what still requires a human or credentials.

Version: `2.0.0` (workspace `[workspace.package].version`).

## Distribution inventory

| Surface | Artifact | Registry | Independently releasable? |
| --- | --- | --- | --- |
| Rust library | `hl7v2` crate | crates.io | Yes (first in the Rust graph) |
| Rust server | `hl7v2-server` crate | crates.io | Only after `hl7v2` is published |
| Rust CLI | `hl7v2-cli` crate | crates.io | Only after `hl7v2-server` |
| Python binding backend | `hl7v2-python` crate | crates.io | **No** — separate binding track, must be published after `hl7v2` and validated with maturin tooling |
| Python distribution | `hl7v2` wheel + sdist | TestPyPI → PyPI | Yes, after TestPyPI install-back proof on the same SHA |
| Container image | `ghcr.io/effortlessmetrics/hl7v2-rs` | GHCR | Yes, by digest, from `main` |
| GitHub release | Release notes + attached artifacts | GitHub | Yes, annotated `v2.0.0` tag |
| Nix package | `nix build .#default` | nixpkgs-style flake output | Not yet releaseable (no `flake.lock`, non-hermetic Swagger UI fetch) |

`hl7v2-bench`, `hl7v2-test-utils`, `hl7v2-e2e-tests`, `xtask`, and the root
`hl7v2-examples` package are `publish = false` and are not release surfaces.

There are **four publishable crates** and **three primary release surfaces**
(`hl7v2`, `hl7v2-server`, `hl7v2-cli`); the Python backend is a fourth track.

## Dependencies between surfaces

- crates.io order is enforced by `xtask publish-plan`: `hl7v2` → `hl7v2-server`
  → `hl7v2-cli`, with retry/backoff for index propagation
  (`xtask/src/publish.rs`). Publishing out of order fails because the dependency
  is not yet resolvable.
- `hl7v2-python` depends on `hl7v2` and must be published after it, separately
  from the primary order.
- The Python distribution is built from `crates/hl7v2-python` but is an
  independent artifact: PyPI publication does **not** require the crates to be
  on crates.io, and crates.io publication does not require PyPI.
- The container image bundles `hl7v2-server` and does not depend on any registry
  publication to be built or smoke-tested.
- **Tagging is not a trigger.** No workflow runs on tags: `publish.yml`,
  `python-testpypi.yml`, `python-pypi.yml`, and `publish-image.yml` are all
  `workflow_dispatch`. The `v2.0.0` tag is therefore a bookkeeping artifact that
  may be created before, between, or after registry publications. Create it only
  from a SHA whose receipts are green.
- The GitHub release is independent of registry state; it should be created
  after the artifacts it describes exist, but it gates nothing technically.

## Gates already green (local, SHA-pinned)

See `docs/audits/2-0-0-release-readiness-2026-12-14.md` for the receipt log.
Summary of the current candidate:

- `cargo run -p xtask -- gate --check` — formatting, clippy `--all-targets`,
  lint/no-panic/file/evidence/doc-link/python/deployment policy rails,
  test-compile, and the feature matrix.
- `cargo test --workspace --all-features` — all suites green.
- `cargo audit` with the CI ignore set — exit 0.
- `cargo package --list` on all four publishable crates from a clean tree.
- `xtask publish-dry-run` for primary, bindings, and all-publishable surfaces.
- Python: manylinux2014 wheel built in the pinned container, `auditwheel show`
  clean, sdist install-back on Windows and Linux, ABI matrix on CPython
  3.10–3.13.
- Deployment: image build, non-root, health/ready/auth/413, bounded shutdown,
  digest receipt, digest-pinned render, Kyverno/K8s schema validation, ephemeral
  `kind` apply with 3/3 pods running.
- gRPC: transport-level qualification over real sockets, including auth,
  malformed requests, limits, streaming, and HTTP/library parity.

## Execution sequence

### 1. Land the release candidate on `main`

1. Push `release/2.0.0` and open the integration PR (the routed CI suite and
   `release-readiness.yml` run on `release/**` pushes).
2. Confirm `release-readiness`, `ci-policy`, `security`, `server-smoke`, and
   `python-wheels` are green on that SHA.
3. Merge to `main` (squash or merge per repository convention).

The registry workflows require `refs/heads/main`, so this step precedes every
publication.

### 2. Rust crates (crates.io)

Requires `CARGO_REGISTRY_TOKEN` in repository secrets.

```bash
# Plan only (safe, no token needed)
cargo run -p xtask -- publish-plan

# Publish, in order, with the workflow's own waiting/retry
gh workflow run publish.yml -f execute=true
```

Verify after each crate:

```bash
cargo install hl7v2-cli --version 2.0.0 --root /tmp/hl7v2-install
/tmp/hl7v2-install/bin/hl7v2-cli doctor --format json
```

### 3. Python distribution (TestPyPI → PyPI)

Requires the pending trusted publisher from
`docs/guides/python-trusted-publishing-runbook.md` (issue #563), which is human
configuration on the registries.

1. `gh workflow run python-testpypi.yml -f publish_to_testpypi=false -f diagnose_trusted_publisher=true`
   and confirm the OIDC subject is
   `repo:EffortlessMetrics/hl7v2-rs:environment:testpypi`.
2. `gh workflow run python-testpypi.yml -f publish_to_testpypi=true`; record the
   run URL.
3. `gh workflow run python-pypi.yml -f publish_to_pypi=true -f testpypi_proof_url=<run URL>`.
   The workflow rejects a proof run whose `head_sha` is not the same SHA.
4. Verify from a clean environment in the same step family:
   `python -m pip install --no-cache-dir hl7v2==2.0.0` then
   `python -c "import hl7v2; print(hl7v2.__version__)"`.

### 4. Container image (GHCR)

Requires `packages: write` (already granted in the workflow) and a run from
`main`.

1. `gh workflow run publish-image.yml -f push=false` — builds and smokes the
   image without publishing.
2. `gh workflow run publish-image.yml -f push=true` — pushes with
   `provenance: mode=max` and an SBOM attestation.
3. Download the `image-digest-<sha>` artifact; it records
   `image_reference: ghcr.io/effortlessmetrics/hl7v2-rs@sha256:…`.
4. Pin deployments to that digest:

```bash
cargo run -p xtask -- record-image-digest \
  --image ghcr.io/effortlessmetrics/hl7v2-rs@sha256:<digest> \
  --out target/deployment/image-digest.json
cargo run -p xtask -- render-digest-deployment \
  --repository ghcr.io/effortlessmetrics/hl7v2-rs
cargo run -p xtask -- check-deployment-provenance
```

### 5. Tag and GitHub release

Only from a SHA whose receipts above are green:

```bash
git tag -a v2.0.0 -m "hl7v2 2.0.0"
git push origin v2.0.0
gh release create v2.0.0 --verify-tag --title "hl7v2 2.0.0" --notes-file <notes>
```

Attach, where available: the wheel/sdist checksums, the image digest receipt,
and the audit document.

## Post-publication verification

| Surface | Check |
| --- | --- |
| crates.io | `cargo install hl7v2-cli --version 2.0.0`; `hl7v2-cli doctor`; parse/validate/ack against `test_data/` |
| Python | fresh venv, `pip install hl7v2==2.0.0`, version + parse + validate + ack + corpus summary |
| Container | `docker pull` by digest, `/health` 200, `/ready` ready, 401 without key, bounded shutdown |
| Docs | `docs/guides/first-10-minutes.md` commands run against the installed CLI |
| Migration | the 1.5.0 → 2.0.0 snippets in `docs/guides/migration-2-0.md` compile on both versions |

## Genuine external blockers

1. crates.io token (`CARGO_REGISTRY_TOKEN`).
2. TestPyPI/PyPI pending trusted publishers (issue #563).
3. GitHub Container Registry publication authorization (a deliberate decision,
   not a technical gap).
4. Nix reproducibility: no committed `flake.lock` and a build-time Swagger UI
   download in `utoipa-swagger-ui` (`curl` unavailable in the sandbox).

Everything else — building, testing, digesting, rendering, and smoke-proving the
artifacts — is implementation work and is covered above.
