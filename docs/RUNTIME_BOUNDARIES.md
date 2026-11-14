# Runtime and offline boundaries

This map describes reachability from the executable entry points. A public
module by itself does not make code part of the live runtime.

## Live executable (default features)

The live executable target `exchange-connectors` builds without
`offline-tools`; `mm-sim` is not in its dependency graph. In
`exchange-connectors/src/main.rs`, the default-feature command arms are
`Serve`, `Watchdog`, `Control`, `Query`, `Capture`, and compliance, cooldown,
and operator-halt operations. WAL verification and checkpointing are compiled
only with `offline-tools`; they are not live CLI commands. The relevant live
call paths are:

| Entry | Runtime path | Classification |
| --- | --- | --- |
| `Serve` | `main::run` → `daemon::load` / `daemon::run` → `service` / `driver` → `Session` → `Engine` | KEEP_LIVE |
| `Watchdog` | `main::run` → `watchdog` → recovery owner and emergency WALs | KEEP_LIVE |
| `Control` | `main::run` → `control` → owner-only service socket | KEEP_LIVE |
| `Query` | `main::run` → REST `Client` / `Query` | KEEP_LIVE |
| `Capture` | `main::run` → `stream::Record` and bounded network capture | KEEP_LIVE |
| Service market/private input | adapter registry → Binance adapter → canonical `Session::canonical` → `Engine` | KEEP_LIVE |
| Production model bytes | `daemon::load` → shared `crate::hash` → `ModelRelease::validate` | KEEP_LIVE |
| Core release contract | `Session` validation and production admission | KEEP_LIVE |

WAL, reconciliation, private recovery, order FSM, risk gates, and watchdog
remain on the live path. They are not removed or feature-gated.

## Explicit offline feature

Connector-only research modules and CLI variants compile only with
`--features offline-tools`. The production replay CLI belongs to `mm-sim`;
`mm-sim` depends on the connector's offline interfaces, while the connector
does not depend on or import `mm-sim`.

| Entry/module | Callers and purpose | Classification |
| --- | --- | --- |
| `MarkoutEstimate`, `MarkoutValidate`, `PairedBaseline` → `passive_replay` | Hypothetical passive-order fills, costs, and diagnostics on recorded feeds | KEEP_OFFLINE |
| `CalibrateRelease` → `release_calibration` | Fit the canonical `ReleaseBuild` inputs from exported records | KEEP_OFFLINE |
| `ExportTraining` → `training_export` / `binance_recording` | Replay through production `Session` and export observed batches | KEEP_OFFLINE |
| `mm-sim-replay` → `production_replay::run` | Captured L2 data, production `Session` / `Engine`, and the bounded L2 counterfactual venue | KEEP_OFFLINE |
| `mm-sim-replay` → `production_replay::run_generated` | Generated Binance public facts feed the production `Session` / `Engine`; commands reach an L3 venue whose public depth changes and delayed canonical reports return to Core | KEEP_OFFLINE |
| `WalVerify`, `WalCheckpoint`, `EvidenceReport`, `WalBench` | Offline WAL validation/checkpointing, evidence inspection, and storage benchmark | KEEP_OFFLINE |
| `exchange-offline` binary | `src/bin/offline.rs` delegates to the shared CLI with `offline-tools`; exposes the gated release, WAL, evidence, calibration, export, markout, and replay-analysis commands | KEEP_OFFLINE |
| `account-economics` binary | `scripts/account_economics.rs`; standalone bounded file-in/file-out accounting, with no connector dependency | KEEP_OFFLINE |
| `core-model`, `core-kernel` binaries | `mm-core/src/bin`; offline model job dispatch and finite reference solver, not called by `exchange-connectors` | KEEP_OFFLINE |
| `mm-sim`, `mm-sim-replay` binaries | `mm-sim` simulation and shared production-kernel replay CLIs; `mm-sim` enables connector `offline-tools` | KEEP_OFFLINE |
| `mm-sim::runner` and `mm-sim::strategy` | Standalone L3 baseline/reference experiments (`NoTrade`, fixed maker rules) with their own delivered-information view; not called by `production_replay` and not an alternate production Core/FSM | KEEP_OFFLINE_BASELINE |
| `BinanceFeed` in `passive_replay` | Hypothetical queue and markout analysis over the shared Binance recording reader and production market adapter | KEEP_OFFLINE |
| `market_replay` example | Capture-format per-event Session/observation diagnostics; public-only live mode is short-duration and read-only | KEEP_OFFLINE_DIAGNOSTIC |
| `mm-sim::book` and `mm-sim::recorded` | Independent simulated world, matching, latency, and account oracle | KEEP_OFFLINE; intentionally independent |
| `tools/market-census/l2book.py` | Standalone recording quality/rebuild tool used by `record_l2.py` and `replay_check.py` | KEEP_OFFLINE |

The passive replay book is a research view over canonical session-decoded
events, expressed in ticks and floating quantities for hypothetical queue and
markout calculations. It is not the authoritative production book and cannot
be imported in a default live build. `mm-sim`'s book is the independent
virtual matching world; it must remain distinct from the production book.

## Shared implementation

| Shared owner | Offline consumers | Live consumers | Classification |
| --- | --- | --- | --- |
| `crate::hash` | replay, training export, release reports | daemon release-file identity check | KEEP_LIVE; single SHA-256 entry |
| `Session` | `mm-sim::production_replay` and training export | service driver and adapters | KEEP_LIVE; offline-only observation tap is feature-gated |
| `mm-core::Engine` and contracts | `mm-sim` replay, calibration/build validation | live service | KEEP_LIVE; one production decision and accounting owner |

## Independent validation implementations

`tools/market-census/l2book.py` remains a Python recording-quality and book
rebuild tool used by `record_l2.py` and `replay_check.py`. The Rust passive
replay no longer has its own raw-record parser: it consumes the shared
`binance_recording::Reader` and production `MarketAdapter`, then keeps a
floating-point tick/quantity view only for hypothetical queue and markout
calculations. This view is not a second canonical book. Golden coverage for
the shared Binance recording path is in `tests/binance_recording_export.rs`.
The separate `mm-sim::book` is the independent virtual matching world and
must remain independent to serve as the execution oracle.
The L3 `runner`/`strategy` pair is a separate offline baseline experiment: its
local order view is updated only from simulated delivery messages and is never
used by `production_replay` or the live connector. Release decisions continue
through the production `Session` and `mm-core::Engine` path.

### Replay scope and explicit limits

`production_replay::run` is the captured-data, no-impact counterfactual path:
its execution model is `mm-sim::recorded::Venue`, and its front/back queue
bounds are hypotheses over observed L2. `run_generated` is the generated-world
closed loop: `GeneratedMarket` advances the same L3 book used by
`L3Execution`; public Binance-shaped depth/trade/mark frames enter the
production `Session` and `Engine`; Core commands arrive at that L3 book. L3
fills are encoded as Binance `ORDER_TRADE_UPDATE` frames, decoded through
`Session::private_at`, and followed by account recovery from independent L3
position, cash, and open-order state. Accepted post/cancel/amend/reduce reports
use the production order-status parser and `Session::confirm_order`. Known
post-only and no-op amendment rejections pass through the same Binance outcome
classifier as live writes. Outcomes that classifier marks uncertain time out
into the Core UNKNOWN state and retain their risk reservation. The L3 path
reports its declared fee, latency, and
generated-process assumptions. It does not establish live Binance queue
position, fees, structural error, or real PnL; its recovery snapshot is
simulator evidence, not live account evidence.


## Source-size accounting

At baseline `efcc513`, `exchange-connectors` had a normal dependency on
`mm-sim`. In the current worktree, `mm-sim/src` contains 25 Rust files and
14,142 physical lines, including tests and the standalone simulator CLI; none
are in the default connector dependency graph. Six offline-only connector
modules add 6,516 physical lines behind `offline-tools`. Together 20,658
physical Rust source lines are outside the default live compile graph,
including comments and test code; this is a source count, not a count of
machine instructions or non-test Rust statements. In this worktree snapshot,
`crates/`, `scripts/`, `tools/`, and `deploy/` contain 229 `.rs`, `.py`, `.sh`,
and `.toml` files with 120,680 physical lines (115,048 Rust lines); these
counts include tests and fixtures and exclude build output and Git metadata.
`cargo tree -p exchange-connectors -e normal --no-default-features` and
`cargo metadata --no-deps --offline` confirm that the default connector does
not depend on `mm-sim`; `mm-sim` depends on the connector's explicit offline
interfaces.

Order transport is additionally feature-gated. `exchange-connectors` enables
`live-orders` by default for production builds. The `mm-sim` dependency sets
`default-features = false`, so its connector instance does not compile the
synchronous sender or asynchronous socket handoff; the shared dispatch
contracts return an explicit disabled error in that build. The simulation
dependency graph check is `cargo tree -p mm-sim -e features --no-default-features`;
it should list `offline-tools` without `live-orders`.

## Statistical reports

The shared definitions do not treat different sampling units as interchangeable.
`mm-core::joint::adverse_selection::block_standard_error` estimates uncertainty
across time blocks of event-level fills; passive replay uses that same function
for its per-cell error and its single circular block bootstrap for temporal
comparisons. `mm-sim::stats` handles independent simulated path outcomes and
its skew-aware one-sided bounds. `mm-core::joint::statistics::estimate` is for
independent replicate values used by fitting/economic evidence, while
`time_rescaling` is a point-process residual diagnostic. Reports name their
unit, window, and dependence assumption; they are not interchangeable P&L
confidence intervals.
