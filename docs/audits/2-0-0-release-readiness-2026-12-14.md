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

## Remaining blockers (unchanged)

1. Commit the tree; re-run `gate --check`, `check-features`, workspace and
   doc tests, and `cargo package --list` for all four publishable crates on
   the clean tree (prior receipts used `--allow-dirty`).
2. PyPI/TestPyPI Trusted Publisher setup plus wheel+sdist upload and
   install-back (blocked on #563); sdist install-back is unproven.
3. Nix flake evaluation, Docker image build/push, K8s apply (unproven here;
   `nix` is not installed on this host).
4. crates.io publish in dependency order, tag `v2.0.0`, GitHub release —
   explicitly not authorized in this round.
5. Debt paydown: the renewed clippy-debt/CI-lane receipts expire
   2027-06-30 with original reasons; per-lane review evidence is still owed.
