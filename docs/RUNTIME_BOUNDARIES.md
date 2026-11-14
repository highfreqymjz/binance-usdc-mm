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

The connector `offline-tools` feature exposes Binance recording decoding,
evidence inspection, WAL benchmarking, and release artifact verification.
Recorded event replay and offline diagnostics live behind the explicit
`mm-sim/offline-replay` feature. Artificial-market generation and the
standalone simulated-market runner require the separate
`mm-sim/legacy-synthetic` feature. Neither feature is part of the default
workspace target or deployment package.

| Entry/module | Callers and purpose | Classification |
| --- | --- | --- |
| `mm-sim-replay markout-estimate/markout-validate/paired-baseline` → `mm_sim::passive_replay` | Counterfactual passive-order fills, costs, and diagnostics on recorded feeds | OPT_IN_OFFLINE; not execution or PnL evidence |
| `mm-sim-replay calibrate-release` → `mm_sim::release_calibration` | Fit canonical `ReleaseBuild` inputs from exported records | KEEP_OFFLINE in `mm-sim`; shared mathematics remains in Core |
| `mm-sim-replay export-training` → `mm_sim::training_export` + connector `Session` / `binance_recording` | Replay through production Session and export observed batches | KEEP_OFFLINE in `mm-sim`; recording decoder remains in connector |
| `mm-sim-replay` → `production_replay::run` | Captured L2 data through production `Session` / `Engine`; virtual execution remains explicitly counterfactual | OPT_IN_OFFLINE replay/diagnostics |
| `mm-sim-replay sim-generate` → `production_replay::run_generated` | Artificial Binance-shaped facts plus an L3 virtual venue | LEGACY_SYNTHETIC; explicit feature required |
| `WalVerify`, `WalCheckpoint`, `EvidenceReport`, `WalBench` | Offline WAL validation/checkpointing, evidence inspection, and storage benchmark | KEEP_OFFLINE |
| `exchange-offline` binary | `src/bin/offline.rs` delegates to the connector CLI with `offline-tools`; exposes gated release, WAL, evidence, and storage operations | KEEP_OFFLINE for connector operations |
| `account-economics` binary | `mm-sim/src/bin/account_economics.rs`; bounded file-in/file-out economic evaluation, does not call connector APIs | KEEP_OFFLINE in `mm-sim` |
| `core-model` binary | `mm-core/src/bin/core-model.rs`; requires `mm-core/offline-model-tools`, used for offline model compilation diagnostics and research jobs | KEEP_OFFLINE |
| `core-kernel` binary | `mm-core/src/bin/core-kernel.rs`; requires `mm-core/offline-model-tools`, normalized-frame/WAL command-line harness | KEEP_OFFLINE |
| `mm-core::joint::{fitting,observed_training,observable,smdp,job}` and QVI solve/release build APIs | gated by `offline-model-tools`; no live connector caller | KEEP_OFFLINE |
| `mm-sim` binary | Standalone artificial-market runner | LEGACY_SYNTHETIC; explicit feature required |
| `mm-sim-replay` binary | Recorded-data replay and offline diagnostics; `offline-replay` feature | OPT_IN_OFFLINE |
| `mm-sim::runner` and `mm-sim::strategy` | Standalone L3 baseline/reference experiments (`NoTrade`, fixed maker rules) | LEGACY_SYNTHETIC; not production or economic evidence |
| `mm_sim::passive_replay::BinanceFeed` | Hypothetical queue and markout analysis over the shared Binance recording reader and production market adapter | KEEP_OFFLINE in `mm-sim`; retain connector decoder and adapter |
| `market_replay` example | Capture-format per-event Session/observation diagnostics; public-only live mode is short-duration and read-only | KEEP_OFFLINE_DIAGNOSTIC |
| `mm-sim::book` and `mm-sim::recorded` | Independent simulated matching, latency, and account oracle | LEGACY_SYNTHETIC; isolated from default runtime |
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
`Session::private_at`. Initial recovery cash/position, subsequent account
health, and reconciliation all read the independent L3 execution account;
Core ledger values are not used to manufacture those account observations.
Accepted post/cancel/amend/reduce reports
use the production order-status parser and `Session::confirm_order`. Known
post-only and no-op amendment rejections pass through the same Binance outcome
classifier as live writes. The L3 report bridge rejects normalized L2 fills or
rejection receipts, so a virtual execution cannot bypass the Binance private
decoder or REST outcome classifier. Outcomes that classifier marks uncertain time out
into the Core UNKNOWN state and retain their risk reservation. An optional
deterministic fault setting drops every Nth accepted receipt; recovery backfills
missing private fills from the virtual venue's exact fill history, confirms the
command through the production order-status parser, then reconciles independent
cash, position, and active orders. Missing or mismatched evidence fails closed.
This fault covers lost accepted receipts, not corrupted venue history or
arbitrary private-stream loss. The L3 path reports its declared fee, latency,
and generated-process assumptions. Release
reports count every command handed to the virtual venue and retain a bounded
trace of command identity, action, Core proposal linkage, decision value and
advantage, error bound, and Core sequence; truncation is explicit. It does not
establish live Binance queue position, fees, structural error, or real PnL; its
recovery snapshot is simulator evidence, not live account evidence.


## Source-size accounting

At baseline `efcc513`, `exchange-connectors` had a normal dependency on
`mm-sim`. At the 2026-11-14 working-tree snapshot, `mm-sim/src` contains 22 Rust files and
19,365 physical lines, including tests and opt-in offline targets; none
are in the default connector dependency graph. The three connector modules
behind `offline-tools` contain 1,918 physical Rust lines. These are separate
directory counts, not a claim that they account for every source line excluded
from the live build: feature-gated parts of shared files are not counted here.
They include comments and test code, and are not machine-instruction counts.
At committed source state `fe47789`, across `crates/`, `scripts/`, `tools/`, and `deploy/`,
the source tree contains 229 `.rs`, `.py`, `.sh`, and `.toml` files with 122,584
physical lines (116,939 Rust lines); these counts include committed tests and
fixtures, and exclude build output, Git metadata, and uncommitted worktree edits.
`cargo tree -p exchange-connectors -e normal --no-default-features` and
`cargo metadata --no-deps --offline` confirm that the default connector does
not depend on `mm-sim`; `mm-sim` depends on the connector's explicit offline
interfaces.

Order transport is additionally feature-gated. `exchange-connectors` enables
`live-orders` by default for production builds. The `mm-sim` dependency sets
`default-features = false`, so its connector instance does not compile the
synchronous sender or asynchronous socket handoff; the shared dispatch
contracts return an explicit disabled error in that build. The recorded replay
graph check is `cargo tree -p mm-sim --features offline-replay -e features`;
generated replay additionally requires `--features offline-replay,legacy-synthetic`.

Offline model fitting, observed-training scoring, finite reference solvers,
and research jobs use `mm-core/offline-model-tools`. The live connector depends
on `mm-core` with default features disabled, and `exchange-connectors` only
enables that feature through `offline-tools`; `mm-sim` explicitly enables it.
The production `Engine` still contains the released runtime evaluator and
artifact validator, while full QVI solving, release compilation/rebuild,
fitting, and reference jobs are absent from the connector's normal dependency
graph. Verify with `cargo tree -p exchange-connectors -e normal,features` (no
`offline-model-tools`) and `cargo tree -p mm-sim -e normal,features` (contains
`offline-model-tools`, omits `live-orders`).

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
