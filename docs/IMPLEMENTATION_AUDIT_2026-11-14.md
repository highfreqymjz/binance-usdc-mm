# 2026-11-14 model, Shadow and cleanup audit

## Scope and verdict

Audited repository: `highfreqymjz/binance-usdc-mm`. GitHub reports the integration branch is based on `main@0ede86467ae41c4219d54bcdc9da7f4728048360`. The integration branch is the existing cleanup PR #99. Source cleanup is `67ed11d`; the first audit snapshot is `6305d21`. PR #100 is the documentation-only Real-Data-First boundary. This audit does not represent a live server run.

**Priority 1: FAIL / incomplete.** There is one authoritative production state and order-decision owner (`mm-core::Engine`), but no complete, evidenced QR-Hawkes + queue/execution-belief + QVI release is connected to the deployed Shadow. The current `mm-shadow-run` rejects `model_release`; `examples/binance-shadow.json` consequently performs public observation/recording only. Do not call it a Decision Shadow. Production order execution requires private evidence, a fixed release, and the execution gateway; those conditions are intentionally absent from the public Shadow.

**Release admission hardening (`0a4171b`):** production `Session::configure_model` refuses a single-state fixture, empty QR-Hawkes memory, absent QR-Hawkes/queue terms, missing execution catalog, missing calibration identity, unknown value-error terms, or missing/invalid risk-value gates. This structural floor is not empirical calibration evidence. Synthetic fixtures use an explicitly named debug-only test installer; they cannot pass through the production installer or service configuration.

**Priority 2: PARTIAL.** Synthetic market generation, virtual execution/PnL, duplicate runner/strategy, the passive queue/own-fill estimator, and its public-data adverse-selection calibration path have been removed. Minimal recorded observation export, WAL replay, numerical oracles, and test-only venue fault doubles remain. An obsolete test that still invokes the deleted connector `replay` CLI is removed in this audit. The complete incident replay format is still absent.

**Priority 3: NOT STARTED / NOT AUTHORIZED.** No full Decision Shadow evidence or experiment runbook is accepted here. No account, credential, transfer, order, or live-trading permission is inferred.

## Follow-up review: security and mathematical blockers

Against the audited `main@0ede86467ae41c4219d54bcdc9da7f4728048360` baseline, the cleanup branch removed 25 files and 19,740 lines while adding 1,364, for a net reduction of 18,376 lines. Twenty-four deleted files were in `mm-sim`; the remaining deletion was the unconnected `mm-core::joint::execution_lift` prototype. The current Rust source under `crates/` totals 98,490 lines, including tests and offline tooling; this is a physical line count, not a measure of active production code.

The follow-up review confirmed and addressed two concrete defects: `live-orders` is no longer a default Cargo feature, and the installer now requires the explicit `--with-live-orders` switch to build a sender-capable connector; fail-closed cancel planning/application errors now propagate to the caller rather than returning success; and fixed QVI solve times reject non-finite and duplicate values before using `total_cmp`, removing the NaN panic. The fixed-time regression and connector `model_liveness` target passed (1 and 17 tests respectively); `cargo fmt --all` and `git diff --check` passed. No error-path injection test yet forces the cancel planner/application itself to fail.

The following remain open and must not be represented as solved:

1. QVI's online residual allowance is still allocated per review and stateless. The source itself notes that residuals across states/reviews can accumulate beyond the total budget. A session ledger is not a safe patch until its discounted/stochastic-path interpretation and release contract are proved.
2. Error provenance is validated for schema, hash shape, and consistency with recorded/recomputed inputs; empirical estimates and declared evidence are not independent proof. The release type still lacks an explicit Proven Bound / Empirical Bound / Unknown classification and independent acceptance policy.
3. Conditioned observation propagation versus the offline value generator needs a mathematical consistency review where latent state and price innovations are dependent.
4. Full joint-state release construction, resource/capacity limits, and online evaluation latency have not been demonstrated for the target deployment.
5. The model language can express more actions than the standard complete production release/build path currently demonstrates. Generic template support is not evidence that every optimized action maps to a live-executable command.
6. The minimal `mm-sim` inventory remains `accounting`, `book`, `oracle`, `release_calibration`, `stats`, `training_export`, and an opt-in recorded-data `replay` binary. `account-economics` is diagnostic; none of these provide a virtual matching engine or simulated strategy PnL. Full order-lifecycle incident Replay is still absent.

These open items keep the complete Release-to-Decision-Shadow acceptance at FAIL. The edits in this follow-up do not establish model calibration, mathematical error guarantees, full action coverage, or live profitability.

## Current entry-point and ownership inventory

| Entry or component | Callers and reachability | Calibration / evidence | Current owner → target owner | Decision |
|---|---|---|---|---|
| `exchange-connectors Serve` → Binance adapter → `Session` → `Engine` (`crates/exchange-connectors/src/{daemon,driver,session}.rs`) | Only live service path. Canonical market/private facts are committed to the Core; `Session::configure_model` installs a supplied release. | Runtime observations are real when connected. No current complete production Release or end-to-end Decision Shadow trace was supplied. | `exchange-connectors` owns I/O; `mm-core` owns state/decision → same | KEEP; one live state/decision owner. |
| `mm-shadow-run` and `examples/binance-shadow.json` | Deployed launcher remains public `serve` Recorder and refuses model-release config; separate `exchange-connectors shadow` refuses `private`, `execution`, `control_socket`, and missing/invalid ModelRelease. Session computes proposals without preparing commands or changing order/account state. | No standard complete joint release or target-host end-to-end decision trace is evidenced. A loaded candidate is diagnostic and never authorized to send. | `deploy` Recorder + `exchange-connectors` no-send Core Decision Shadow seam | KEEP; runtime seam implemented, complete release/deployment acceptance remains open. |
| `Engine::decide_continuous` / `qvi_runtime::Artifact::propose` | Reachable from `Session` only after `configure_model` installs a `ModelRelease`; driver routes resulting plan through existing risk/FSM/WAL/send gates. A model-less run has no proposal. | Release is precomputed; no online training. The current release contract verifies internal program/artifact/support/hash consistency, not empirical completeness of the desired joint model. | `mm-core::Engine` → same | KEEP as the single decision seam, but reject claims of full-model acceptance until a complete calibrated Release is proven. |
| `joint::belief_qvi::Model`, `queue_lift`, `hawkes`, `compile::Program`, `qvi_runtime::Artifact` | Shared model representation, queue propagation, optional Hawkes memory attachments, compiler and online proposal evaluator. `compile::Program::memory` can add memory coordinates; no canonical complete production template is present in the deployed Shadow. | Generic mathematical implementation; no accepted production calibration evidence for the complete combined model. | `mm-core::joint` → same Core only | KEEP only as the candidate canonical model implementation; absent its full release, production must remain unavailable. |
| `joint::execution_lift` | Was exported as a public module but had no caller anywhere else in `crates/`; it was not attached to `compile::Program` / `ModelRelease`. | Isolated prototype/tests, no production calibration or release connection. | `mm-core::joint` → none | DELETE in this audit follow-up; see SHA below. |
| `joint::qvi::solve` / `belief_qvi` solvers, `parametric::Template/Catalog`, `joint::job`, `core-model`, `core-kernel` | Offline model construction, jobs and normalized-fact diagnostics; not alternate live executables. QVI solver/reference code is distinct from the compiled online artifact evaluator. | Offline inputs only; a successfully solved fixture is not market calibration. | `mm-core` offline feature → offline-only | KEEP only for narrowly scoped reproducible model work / math validation; never describe as a second production model. Remove any job that lacks a specified use/evidence. |
| `mm-sim-replay export-training` / `release_calibration` | Opt-in offline path reads public recordings/evidence WAL through production Session/Engine and exports observations; calibration fits only declared targets. | Public data can inform public observables/Hawkes counts; cannot calibrate own queue, ACK/cancel/fill lifecycle or realized adverse selection. | `mm-sim` → minimal recorded-data tools | KEEP with explicit public-data limits. Not a full Replay or complete Release chain. |
| `exchange-offline build-release` / `verify-release`; `ReleaseBuild::build`, `ModelRelease::validate/verify_rebuild` | Offline pack/verify and live loader validation. Verify rebuild binds artifact to Program/error inputs and checks hashes/support. | Hash/provenance integrity is implemented. No current calibrated complete Release file plus trace demonstrating it loads in Shadow. | builder in connector offline CLI, contract in Core → one offline builder + Core verifier | KEEP integrity boundary; end-to-end release acceptance FAIL. |
| `joint::controller` | Shared identity, fingerprints and legal candidate compilation; no independent price/quote controller. | No calibration role. | `mm-core` → same | KEEP; naming does not mean a second decision controller. |
| `mm-sim::{oracle,accounting,book,stats}` and Core solver/oracle tests | Offline numerical cross-checks and accounting/statistical primitives; not called by production decision path. | Deterministic mathematical fixtures, not market PnL evidence. | `mm-sim` / Core tests → minimal Oracle | KEEP independent Oracle only. |
| `exchange-connectors::venue_double`, `driver_e2e_tests` | `#[cfg(test)]` protocol/execution double used by cancel/fill/UNKNOWN/recovery tests; absent from normal production build. | Synthetic controlled events only test code contracts, not venue execution performance. | test-only connector support → minimum targeted safety double | KEEP only scenarios needed for safety; never a market simulator. |

### Why the source looked like multiple models

The tree contains (1) the authoritative Engine/Core state machine, (2) offline belief/QVI solvers that produce a precomputed artifact, (3) a runtime evaluator for that artifact, (4) independent numerical oracles, and (5) test-only protocol doubles. These are different layers, not five production strategies. A second fixed `runner`/`strategy` and a full virtual execution replay previously blurred this boundary; the cleanup commits removed them. The remaining `joint::execution_lift` looked like a model layer but had no consumer, so it is removed below.

## Release → Shadow evidence

**End-to-end status: FAIL (not demonstrated).** The public-only launcher remains a Recorder. A separate no-send QVI proposal command exists and requires a hash/size-validated ModelRelease, but the system does not yet have a standard complete joint model builder/calibration package. No complete real-data-fitted Release, accepted support/error manifest, target-host causal decision trace, or latency/support/error capture is present in the repository evidence inspected here. Recorder output proves ingestion/recording only, and proposal logs do not prove real execution or economic value. The generic API's ability to load an internally valid artifact is not proof that it contains QR-Hawkes memory, joint queue/execution belief (including no-message/ACK/pending-cancel/partial-fill/UNKNOWN), action-conditioned size/price/cancel/TTL and terminal inventory handling.

If required model fields or evidence are absent, do not substitute a one-state fixture or empty memory. Keep decision unavailable and report it as such; hard risk, accounting, WAL, fencing, recovery and cancel behavior remain independent safety requirements.

## Cleanup migration ledger

| Before → After | Coverage retained / removed | Commit |
|---|---|---|
| Synthetic market, generator, virtual venue/L3 matching, paired simulated strategy PnL, duplicate `runner`/`strategy` and full synthetic execution loop → no production or default offline synthetic profitability workflow | Removed synthetic PnL acceptance suites. Retain focused Core/QVI math and connector execution safety tests; these prove code contracts only. | `13ff7dc` |
| Full `production_replay`, recorded virtual execution and old recording/runner scaffolding → production Session/Engine observation export plus independent numerical Oracle | Retain Binance recording exporter and deterministic Core/WAL replay coverage. Full private order-lifecycle replay remains absent. | `13ff7dc`, `fd7644d` |
| Public-market assumed queue position/own fills/markout estimator plus adverse-selection calibration from those inferred fills → no assumed own-fill estimator and no such calibration CLI path | Keep actual fill statistical primitives only where supplied evidence exists; the old estimator-specific tests were removed. Current tests do not establish own-fill economics. | `fd7644d`, `b51915d` |
| Unused public `execution_lift` prototype, not referenced by any other source → module removed | No external contract test depended on it; it had only self-tests and no Release/Session caller. | `67ed11d` |
| `connectors` test invoking deleted `exchange-connectors replay` and missing `examples/binance-connection.ndjson` → remove stale test | Active `model_reactor`, `session_ingest`, `engine_tail`, `journal_resume`, Core lifecycle/WAL and safe-exit targets remain; results are listed below. | `67ed11d` |

Historical Kraken test artifacts are not a supported venue path. Current connector boundary test only checks that unsupported `kraken`/other venue identities fail deserialization before filesystem side effects; test-only `venue_double` exercises Binance protocol contracts. Keep the tiny invalid-identity assertion as a negative security test, not as Kraken support.

## Targeted validation

| Command / scope | Result |
|---|---|
| `cargo test -p exchange-connectors --test model_liveness --test model_reactor --test engine_tail --test session_ingest --test journal_resume --test connectors` | PASS: 53 passed across 6 targets (connectors 24, engine_tail 2, journal_resume 2, model_liveness 17, model_reactor 5, session_ingest 3). Synthetic fixture tests call only the explicit debug-only installer; a separate strict production-admission test confirms the same fixture is refused. |
| `cargo test -p exchange-connectors --test observation_content`; `cargo test -p exchange-connectors --test model_lifecycle` | PASS: 2 observation tests and 1 full post/ACK/partial-fill/full-fill/repost/cancel lifecycle test. The release is synthetic and proves code-path behavior only. |
| `cargo test -p exchange-connectors --features offline-tools --lib decision_shadow_admission_tests`; `cargo test -p exchange-connectors --features offline-tools --lib decision_shadow_diagnostics_are_structured_and_bounded`; `cargo test -p exchange-connectors --test model_reactor production_admission_refuses_the_synthetic_fixture_before_install` | PASS: 1 each. Confirms no-release Decision Shadow refusal, structured diagnostic size/category guard, and strict production refusal of the synthetic fixture. |
| `python3 -m unittest deploy.tests.test_decision_shadow_scripts deploy.tests.test_install_preflight deploy.tests.test_shadow_scripts` | PASS: 16 deployment-wrapper, install and Recorder tests. Covers release path/hash/size gates and confirms the dedicated wrapper starts `shadow`, while the Recorder wrapper continues to start `serve`. |
| `cargo test -p mm-core --test catalog_random_walk` | PASS: 1 random order-sequence catalog regression. |
| `cargo test -p mm-core --test decision_runtime_regression --test replay_acceptance --test safe_exit --test scheduled_clock` | PASS: 84 passed, 1 ignored across 4 targets. Includes deterministic next-work/WAL replay, Hawkes memory determinism, receive-time preservation, cancel/fill state, loss/fee gates, UNKNOWN and safe exit. |
| `cargo test -p mm-core --test execution_lifecycle` | PASS: 3 tests, including post/ACK, partial then complete fills, cancel and WAL-preserved decision state. The synthetic Release fixture is a code-path test, not a production model. |
| `cargo test -p mm-core --test release_errors` | PASS: 7 tests for release error provenance, unknown error refusal and rebuild integrity. |
| Initial combined Core batch | `decision_runtime_regression` 2/2, `execution_lifecycle` 3/3, and `release_errors` 7/7 passed. `release_errors_computed` ran one test, then the batch was interrupted during `numerical_error_terms_are_recomputable_and_follow_the_step`; this target is incomplete, not PASS. |
| Loopback service E2E `e2e_fault_cancel_of_a_filled_order_2011_converges_unverified_live` | Sandbox run could not bind localhost (`PermissionDenied`). Escalated local run did not complete within about two minutes and was interrupted without a test result; mark NOT RUN/INCOMPLETE. This is not a venue test. |
| `cargo fmt --all -- --check`; `cargo check --workspace --all-targets --all-features`; `git diff --check` | PASS after the Shadow implementation and fixture/test separation. These checks do not establish target-host runtime or model calibration. |

No live server, real Binance account, API key, order or deployment runtime was used.

## Remaining blockers

1. No structurally complete and empirically calibrated QR-Hawkes + Bayesian queue/execution Release.
2. The no-send QVI Decision Shadow seam now exists; a complete accepted Release plus target-host continuous run, support/error trace and latency evidence remain missing.
3. No full event log/replay joining market receive/apply time, order requests, ACKs, private reports, account facts, initial state, release identity and gaps. Public recording replay cannot reproduce cancel/fill races.
4. No fresh target-host capacity/reconnect/runtime proof; no actual account fee schedule or own fills.
5. No 20 USDC runbook accepted against a real account's exchangeInfo/fees/permissions. Live experiment is expressly unapproved; require the separately named approvals in Issue #101 before any trading action.

## Coordination

Work follows [Real-Data-First architecture PR #100](https://github.com/highfreqymjz/binance-usdc-mm/pull/100) and is tracked in [Issue #101](https://github.com/highfreqymjz/binance-usdc-mm/issues/101), with integration status also recorded under [Issue #91](https://github.com/highfreqymjz/binance-usdc-mm/issues/91). No issue is closed by this audit: implementation and acceptance are not complete.
