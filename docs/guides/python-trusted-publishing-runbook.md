# Python Trusted Publishing Runbook (TestPyPI -> PyPI)

This page separates two things that are easy to conflate:

| Stage | Owner | Status in this repository |
| --- | --- | --- |
| Artifact preparation and qualification | repository automation | implemented and locally proven: manylinux wheel, Windows wheel, sdist, metadata audit, abi3 interpreter matrix |
| Upload authorization | a human with PyPI/TestPyPI account access | **not performed by this repository or by local tooling**; no upload, no token, no tag is created here |

Nothing in this runbook is executed automatically. The workflows in
`.github/workflows/python-*.yml` are manual (`workflow_dispatch`) and default to
non-publishing rehearsals.

## What is already enforced in code

- TestPyPI upload job: `permissions.id-token: write`, `environment: testpypi`
  (`.github/workflows/python-testpypi.yml`).
- PyPI upload job: `permissions.id-token: write`, `environment: pypi`
  (`.github/workflows/python-pypi.yml`).
- Upload action pinned to an immutable commit:
  `pypa/gh-action-pypi-publish@cef221092ed1bacb1cc03d23a2d87d1d172e277b`
  (v1.14.0). `cargo run -p xtask -- check-python-publish-policy` fails if the
  pin is changed to a tag or another SHA without updating `xtask`.
- No token secrets are read. The policy rejects `PYPI_API_TOKEN`,
  `TEST_PYPI_API_TOKEN`, `TWINE_*`, and `secrets.` in publish jobs.
- Same-SHA gate: `python-pypi.yml` refuses to publish unless
  `testpypi_proof_url` points at a successful `python-testpypi.yml` run whose
  `head_sha` equals the release run's `GITHUB_SHA`, whose file path is
  `.github/workflows/python-testpypi.yml`, and whose `Publish to TestPyPI` and
  `Install from TestPyPI and smoke` jobs both succeeded.
- Publication is only possible with `publish_to_testpypi=true` /
  `publish_to_pypi=true` from `refs/heads/main`.

## Human-only checklist

Complete this checklist in the PyPI/TestPyPI and GitHub UIs. It cannot be done
from a checkout.

### 1. TestPyPI trusted publisher

On <https://test.pypi.org/manage/account/publishing/> create a *pending
publisher* (the project does not need to exist yet):

| TestPyPI field | Value |
| --- | --- |
| PyPI Project Name | `hl7v2` |
| Owner | `EffortlessMetrics` |
| Repository name | `hl7v2-rs` |
| Workflow name | `python-testpypi.yml` |
| Environment name | `testpypi` |

- [ ] Pending publisher created with exactly those five values.
- [ ] No API token was created for this repository.

### 2. Production PyPI trusted publisher

On <https://pypi.org/manage/account/publishing/> create a pending publisher:

| PyPI field | Value |
| --- | --- |
| PyPI Project Name | `hl7v2` |
| Owner | `EffortlessMetrics` |
| Repository name | `hl7v2-rs` |
| Workflow name | `python-pypi.yml` |
| Environment name | `pypi` |

- [ ] Pending publisher created with exactly those five values.
- [ ] Project owner confirms the `hl7v2` name is acceptable to publish.

### 3. GitHub environments

In *Settings -> Environments* create `testpypi` and `pypi`.

- [ ] Deployment branch policy limited to `main` (and tags only if tags are
      ever introduced; this lane does not create tags).
- [ ] Optional but recommended: required reviewers on `pypi` and
      "prevent self-review" so a second human authorizes the production upload.
- [ ] No environment secrets are required or configured for this lane.

### 4. Repository Actions settings

- [ ] *Settings -> Actions -> General -> Workflow permissions* stays at
      "Read repository contents"; the publish jobs request `id-token: write`
      per job and nothing else.
- [ ] OpenID Connect is available (it is on by default for public repositories;
      GitHub Enterprise Server needs an admin check).
- [ ] The workflow files on `main` are the ones that will publish. A dispatch
      from another branch is rejected by the `Validate publish ref` step.

### 5. Dry-run proof (no upload)

- [ ] Run **Python TestPyPI Proof** from `main` with
      `publish_to_testpypi=false`, `diagnose_trusted_publisher=true`.
- [ ] Confirm the step summary shows
      `sub = repo:EffortlessMetrics/hl7v2-rs:environment:testpypi` and the
      expected `repository`, `ref`, and `environment` claims.
- [ ] If it fails with `invalid-publisher`, reconcile the five TestPyPI fields
      above; do not add tokens as a workaround.

### 6. TestPyPI upload and install-back

- [ ] Run **Python TestPyPI Proof** from `main` with
      `publish_to_testpypi=true`.
- [ ] Confirm `Publish to TestPyPI` succeeded and
      `Install from TestPyPI and smoke` installed `hl7v2==<version>` back from
      TestPyPI and passed the three smoke scripts.
- [ ] Record the run URL; it is the required `testpypi_proof_url` input for the
      production workflow.

### 7. Production PyPI

- [ ] Run **Python PyPI Release Proof** from `main` with
      `publish_to_pypi=true` and `testpypi_proof_url=<run URL from step 6>`.
- [ ] Confirm the preflight accepted the same commit SHA, the workflow path,
      and both TestPyPI jobs.
- [ ] Confirm `Install from PyPI and smoke` passed.

## Failure playbook

| Symptom | Meaning | Action |
| --- | --- | --- |
| `invalid-publisher` | OIDC claims do not match a pending/trusted publisher | Re-check owner, repo, workflow filename, environment name on the index UI |
| `403` / `invalid token` | OIDC token audience or job permission mismatch | Confirm `id-token: write` is on the publish job only |
| `File already exists` | The version was already uploaded | Bump the workspace version; PyPI versions are immutable |
| Wheel rejected for platform tag | A `linux_x86_64` wheel reached the upload | The `Assert manylinux wheel tag` step must fail first; fix the build, never upload |
| Environment review pending | GitHub environment protection is waiting | A reviewer must approve the deployment |

## Local qualification receipts (no registry involved)

The following are reproducible locally and are not release authorizations:

```powershell
# Windows / Linux wheel + smoke proof
cargo +1.95.0 run -p xtask -- python-local-wheel-proof

# Policy rail (workflow shape, OIDC usage, pin, no tokens)
cargo run -p xtask -- check-python-publish-policy
```

```bash
# manylinux wheel, matching the CI container
docker run --rm -v "$PWD:/src" -v "$PWD/dist:/out" -w /src \
  quay.io/pypa/manylinux2014_x86_64@sha256:87d00d62fe5a878c2ac82a1b6dd025b930ff665db6204298eff11f5d13cd0c35 \
  bash -lc 'curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain 1.95.0 --no-modify-path && export PATH="/root/.cargo/bin:$PATH" && /opt/python/cp313-cp313/bin/python -m pip install -q "maturin==1.13.1" && cd /src && /opt/python/cp313-cp313/bin/python -m maturin build --release --out dist --compatibility manylinux2014 --target-dir /tmp/target && auditwheel show /out/*.whl'
```

A local `maturin build` on a normal Linux host produces
`linux_x86_64`/`manylinux_2_39` wheels and is **not** releasable. Only the
container build above, or the CI `manylinux-wheel` job, produces the
`cp310-abi3-manylinux2014_x86_64` artifact.

See also [python-testpypi-release-proof.md](python-testpypi-release-proof.md)
and [python-pypi-release.md](python-pypi-release.md).
