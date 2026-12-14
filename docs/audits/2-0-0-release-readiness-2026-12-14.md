# 2.0.0 Release Readiness — Independent Review 2026-12-14

Continuation of the `release-readiness-audit-r2` synthesis (verdict: NOT
READY for a whole-release 2.0.0 publish). This note dispositions that
audit's findings against the current tree, records what was fixed in this
round, and lists the remaining blockers. No publish, tag, or deployment was
performed; no registry claim is made here.

## Baseline receipts (this round, dirty tree)

- `cargo run -p xtask -- gate --check --only fmt` — exit 0 (full policy
  preamble plus formatting).
- `cargo run -p xtask -- check-features` — passed (feature matrix).
- `cargo package --list -p hl7v2 --locked --allow-dirty` — `LICENSE` and
  `README.md` both listed.
- `cargo test -p hl7v2 --lib oversized` — 3 passed (new batch/file-batch
  oversize tests plus the existing parse test).
- `cargo test -p hl7v2 --lib --features batch facade_parse_batch` — 1 passed.
- `cargo test -p hl7v2 --features stream --test stream_facade` — 9 passed,
  including the new `buffer_size(0)` clamp contract test.
- `cargo test -p hl7v2-test-utils --lib fixtures` — 20 passed, including the
  new exact-bytes drift-guard test.
- `cargo test -p hl7v2-e2e-tests --test e2e
  test_full_pipeline_oru_r01_from_disk_fixture` — 1 passed with all-OBX
  tail comparison.
- `cargo test --workspace --all-features` — exit 0; 38 suites, every suite
  `ok`, 0 failed in any suite (log: `target/workspace-test.log`; the one
  `0 passed / 78 ignored` doctest suite carries pre-existing `ignore`
  attributes).
- `cargo test -p hl7v2 --features profile --test conformance_facade` —
  15 passed, including the constructor test below.
- `cargo clippy -p hl7v2 --all-targets --all-features`,
  `-p hl7v2-test-utils`, `-p hl7v2-e2e-tests`, `-p hl7v2-cli` (all with
  `-- -D warnings`) — clean.
- `cargo fmt --all -- --check` — clean.

## Disposition of the prior audit

- Core fixes (ACK `MSH-9`/`MSH-10`, MSH field-0 guard, 32/256 MiB bounds,
  stream `MessageTooLarge` wiring, cache clamp): CONFIRMED, no
  delimiter/escape/null/repetition regressions. Residual notes: ACK ID
  entropy is timestamp-plus-counter (fine for uniqueness within a process,
  not a UUID); `StreamError::ChannelError` removal is a public-API break
  now listed in `CHANGELOG.md`.
- 2.0.0 major bump: DEFENSIBLE (struct fields, new `Error` variant on an
  exhaustive enum, ACK wire change, `ChannelError` removal). The
  unverifiable `cargo semver-checks` wording was replaced with a manual
  review claim.
- Server hardening: CONFIRMED. gRPC per-IP rate limiting stays absent by
  decision: the tonic builder now carries a comment stating that
  internet-facing gRPC relies on ingress/LB rate limiting. Revisit only if
  gRPC is exposed without one.
- Policy weakening kept visible, not hidden: 28 clippy-debt and ~20 CI-lane
  blanket renewals to 2027-06-30 with unchanged reasons; nested
  `LICENSE`/`NOTICE` auto-allow is now documented in `docs/FILE_POLICY.md`
  instead of contradicting it; the dead `RUSTSEC-2023-0071` ignore was
  removed from `deny.toml` and `security.yml` after `sqlx`/`rsa` left the
  lockfile. Known gate gaps (`check_features` outside `gate`, `--only`
  preamble scope, `--no-run` test lane, empty-`--changed` early `Ok`,
  `CI_TODAY` override) remain open and are accepted as documented behavior,
  not fixed here.
- Test gaps closed: exact-bytes fixture guard (CR-only, no BOM, trailing
  CR), all-OBX round-trip comparison, `buffer_size(0)` clamp contract,
  oversize tests for `parse_batch`/`parse_file_batch`/facade.
  `CARGO_TARGET_DIR` is now honored by both CLI binary locators.
- Docs/packaging fixes: `CHANGELOG.md` entries relocated into `[2.0.0]`
  (Breaking gains `ChannelError`; Fixed/Added regain the five/six misfiled
  bullets); `release-readiness.yml` now says 2.0.0 with primary-graph
  language; digest template labels are 2.0.0; `non-rust-allowlist.toml`
  smoke version is 2.0.0; `AllPublishable` documented as inventory order;
  new `docs/guides/migration-2-0.md` with constructors
  (`SegmentSpec::new`, `ValueSet::new`, `ProfileExplainSegment::new`)
  closing the `#[non_exhaustive]` ergonomics gap. The constructors are
  covered by `profile_non_exhaustive_structs_build_through_constructors`
  in `conformance_facade.rs`; the all-OBX test additionally asserts
  `OBX[1].5 != OBX[2].5` first so a broken indexer cannot pass vacuously.

## Release candidate: `04dc2a6` (2026-12-14, tree clean)

Eleven local commits on `main` since `161b93c`, all building in sequence
(commit subjects in `git log`; full list: core limits/ACK/profile API,
server hardening, test-utils assertions/fixtures, e2e/CLI discovery, 2.0.0
version + dep upgrades, xtask/policy, per-crate LICENSE, 2.0.0
docs/migration/audit, debt elimination + audit sync, saturating timing +
ExitCode + bounded casts + gate feature-matrix wiring, ingress docs +
migration corrections, test-scaffold comment, `HL7V2_MAX_BODY_SIZE` env
knob + shutdown honesty, guide corrections + binding `# Errors` docs,
lint fix).

SHA-pinned receipts (`target/rc-sha.txt`, `target/rc-gate.log`,
`target/rc-workspace-test.log`):

- `cargo run -p xtask -- gate --check` — exit 0 (fmt, clippy
  `--all-targets`, lint/no-panic/file/evidence/doc-link/python/deployment
  policies, test-compile, **and** the feature matrix, now wired into the
  full gate).
- `cargo test --workspace --all-features` — exit 0; 38 suites, every suite
  `ok`, 0 failed in any suite.
- `cargo package --list -p {hl7v2,hl7v2-server,hl7v2-cli,hl7v2-python}
  --locked` (clean tree, no `--allow-dirty`) — `LICENSE` + `README` in all
  four.
- `cargo run -p xtask -- publish-dry-run --surface {primary,bindings,all-publishable} --workspace-patches` — all passed (order `hl7v2 →
  hl7v2-server → hl7v2-cli`, bindings separate).
- Python `python-local-wheel-proof` — passed (wheel
  `hl7v2-2.0.0-cp310-abi3-win_amd64`, 3/3 smokes, fresh-venv API + PHI
  no-leak checks green).
- From-source loopback exercise — `/health` 200, `/ready` 200 (6/6 checks),
  auth 401 without key, redaction byte-verified, 413 over 10 MiB, gRPC h2c
  handshake at frame level, no-drain shutdown confirmed.
- Downstream install + dual-crate probe — `cargo install --path`
  succeeds, `hl7v2-cli 2.0.0` runs the guide workflow; consumer crates pass
  on both path-dep 2.0.0 (constructors, exhaustive `MessageTooLarge` match)
  and crates.io `=1.5.0` (old literals compile).

Policy-exception disposition (not blanket acceptance): eliminated D1
(python lint inheritance + 19 documented `# Errors`), D3 (saturating
timing), D5 (stale grpc receipt), D6 usize casts + both cast receipts, D2
(ExitCode main), unchecked-time receipt, dead sqlx ignore; narrowed L1
metadata; synced nightly audit flags with security.yml; wired `xtask
audit` to the same four ignores; short-fuse D4 decision receipt to
2027-03-31. Retained scoped: generated-proto allows, remaining test/unwrap
debt (still 2027-06-30, review owed), `CI_TODAY` + `--changed` + `--no-run`
as documented local-only behavior. gRPC fairness: ingress requirements
documented in DEPLOYMENT.md as the enforcement point; in-app per-IP
interceptor remains a follow-up, not a release condition.

## Remaining actions (credentials / infrastructure / decision only)

1. **Credentials:** TestPyPI Trusted Publisher setup (#563, source repo,
   stale since 2026-08) → TestPyPI upload + install-back → PyPI (gated in
   workflow on same-SHA TestPyPI receipt) → crates.io publish in order
   (`hl7v2`, then server, then cli; token required) → `v2.0.0` annotated
   tag + GitHub release.
2. **External infra:** manylinux pipeline (no `--compatibility` anywhere;
   CI Ubuntu wheel tag unverified; add container/auditwheel step, validate
   in CI) → Nix flake eval/build → Docker build/push + digest receipt →
   K8s apply + smoke receipt → OIDC diagnostic run.
3. **Unproven-but-scoped:** full gRPC RPC round-trip (no grpcurl/CLI
   client), sdist install-back, `hl7v2-bench` `publish=false` re-confirm.
4. **Decisions:** D4 config.rs wire-or-delete by 2027-03-31; gRPC in-app
   interceptor follow-up; remaining 2027-06-30 debt review; file the three
   proposed tracking issues (rate-limit, K8s/digest, debt burn-down);
   `hl7v2` vs `hl7v2-cli` version-string naming (kept as-is; clap product
   name, harmless).
5. **Docs drift to watch:** first-10-minutes examples were corrected to
   observed 2.0.0 behavior; any behavior change must update them (the
   `xtask` guide-proof command covers execution, not example text).

## Follow-up resolution (policy debt round)

- **D4 resolved by deletion, not wiring.** The dead module was
  `crates/hl7v2-cli/src/config.rs` (the audit shorthand said "config.rs"). It
  parsed a `[server]`/`[cli]`/`[logging]` shape from `HL7_*` variables, had no
  caller outside its own tests, and duplicated a real loader: the server
  binary and `hl7v2 serve` both use `hl7v2_server::ServerConfig::from_sources`
  with `HL7V2_CONFIG`, `[server]`/`[ack]`/`[quarantine]`, `BIND_ADDRESS`, and
  `HL7V2_API_KEY`, covered by `server.rs` config-source tests and the
  `--print-config` contract test. The example file and JSON schema also
  advertised `[cli]`/`[logging]` sections that no binary read, and
  `DEPLOYMENT.md` told operators to set `[logging].level` even though logging
  is governed by `RUST_LOG`. The module, its receipts, and the phantom schema
  sections are removed; `config.example.toml` now documents only the
  implemented server sections and is guarded by an `xtask` test.
- **Debt receipts reviewed individually.** Nine receipts are gone: three for
  the deleted CLI config module, one for the now test-only `get_metric`
  accessor, and five for sites fixed in this round (`clippy::string_slice` in
  two server tests, `manual_let_else` in auth middleware,
  `unnecessary_debug_formatting` in CLI summaries/BDD assertions, and
  `missing_panics_doc` on the metrics/router entry points).
  `clippy::error_impl_error` moved to
  `policy/clippy-exceptions.toml` as an intentional public-API exception; the
  rest keep per-item expiries (the broad test-suites and docs sweeps by
  2027-03-31, generated-proto and checked-arithmetic/design items by
  2027-06-30) with site counts in each reason.
- **Gate discrimination.** `check-lint-policy` now rejects expired receipts,
  receipts whose path no longer exists, receipts naming a lint outside the
  enforced surface, and duplicate lint/path receipts; `policy-report` prints
  remaining lifetime and actionable problems. The no-panic checker already
  enforced both expiry and stale-entry rejection.
