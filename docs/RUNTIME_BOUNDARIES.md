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
Recorded event export and model calibration live behind the explicit
`mm-sim/offline-replay` feature. Synthetic market generation, virtual venues,
hypothetical own-fill/queue estimation, and simulated PnL workflows have been
removed.

| Entry/module | Callers and purpose | Classification |
| --- | --- | --- |
| `mm-sim-replay calibrate-release` → `mm_sim::release_calibration` | Fit canonical `ReleaseBuild` inputs from exported records | KEEP_OFFLINE in `mm-sim`; shared mathematics remains in Core |
| `mm-sim-replay export-training` → `mm_sim::training_export` + connector `Session` / `binance_recording` | Replay through production Session and export observed batches | KEEP_OFFLINE in `mm-sim`; recording decoder remains in connector |
| `WalVerify`, `WalCheckpoint`, `EvidenceReport`, `WalBench` | Offline WAL validation/checkpointing, evidence inspection, and storage benchmark | KEEP_OFFLINE |
| `exchange-offline` binary | `src/bin/offline.rs` delegates to the connector CLI with `offline-tools`; exposes gated release, WAL, evidence, and storage operations | KEEP_OFFLINE for connector operations |
| `account-economics` binary | `mm-sim/src/bin/account_economics.rs`; bounded file-in/file-out economic evaluation, does not call connector APIs | KEEP_OFFLINE in `mm-sim` |
| `core-model` binary | `mm-core/src/bin/core-model.rs`; requires `mm-core/offline-model-tools`, used for offline model compilation diagnostics and research jobs | KEEP_OFFLINE |
| `core-kernel` binary | `mm-core/src/bin/core-kernel.rs`; requires `mm-core/offline-model-tools`, normalized-frame/WAL command-line harness | KEEP_OFFLINE |
| `mm-core::joint::{fitting,observed_training,observable,smdp,job}` and QVI solve/release build APIs | gated by `offline-model-tools`; no live connector caller | KEEP_OFFLINE |
| `mm-sim-replay` binary | Recorded observation export and model calibration; `offline-replay` feature | OPT_IN_OFFLINE |
| `market_replay` example | Capture-format per-event Session/observation diagnostics; public-only live mode is short-duration and read-only | KEEP_OFFLINE_DIAGNOSTIC |
| `tools/market-census/l2book.py` | Standalone recording quality/rebuild tool used by `record_l2.py` and `replay_check.py` | KEEP_OFFLINE |

Rust recorded-data processing has no second replay book or hypothetical
execution model. Binance recordings use the shared connector reader and
production Session/MarketAdapter; the kernel numerical oracles are separate
offline calculations and do not model queue position or own fills.

## Shared implementation

| Shared owner | Offline consumers | Live consumers | Classification |
| --- | --- | --- | --- |
| `crate::hash` | replay, training export, release reports | daemon release-file identity check | KEEP_LIVE; single SHA-256 entry |
| `Session` | training export from captured Binance records or evidence WAL | service driver and adapters | KEEP_LIVE; offline-only observation tap is feature-gated |
| `mm-core::Engine` and contracts | recorded event processing, calibration/build validation | live service | KEEP_LIVE; one production decision and accounting owner |

## Independent validation implementations

`tools/market-census/l2book.py` remains a Python recording-quality and book
rebuild tool used by `record_l2.py` and `replay_check.py`. Rust recorded-data
export consumes the shared `binance_recording::Reader` and production
`MarketAdapter` through Session; it has no hypothetical order or queue model.
Golden coverage for the shared Binance recording path is in
`tests/binance_recording_export.rs`.
The retained `export-training` path replays captured Binance public messages
or a recorded evidence WAL through production `Session` and `Engine`, then
exports the observations available to the model. Public-only data cannot
reproduce private order/cancel/fill races, account state, or original own-order
queue position. Evidence WAL replay can only reproduce facts present in that
WAL and the matching initial state/release; missing records are not filled
from later market messages. A complete order-lifecycle Event Replay format
remains an implementation gap.

### Replay scope and explicit limits

The old virtual execution loops, generated market path, and public-data
assumed-fill estimator have been removed. `export-training` is the remaining
recorded event-processing entry:
it drives the production Session/Engine with the supplied recording or
evidence WAL and exports observed batches. It does not create fills, infer
cancel confirmations, or calculate simulated PnL. The current public Binance
recording format cannot reconstruct an original private order lifecycle;
full deterministic incident replay still requires a unified log containing
market events, order requests, private reports, account facts, receive-time
order, gaps, initial state, and release identity. That format and its replay
acceptance remain open work.


## Source-size accounting

At committed source state `b51915d`, across `crates/`, `scripts/`, `tools/`,
and `deploy/`, the source tree contains 205 `.rs`, `.py`, `.sh`, and `.toml`
files with 104,146 physical lines (98,500 Rust lines). Within this count,
`crates/mm-sim` has 13 Rust files and 5,103 lines; its `src/` has 9 files and
4,276 lines. Counts include committed tests and fixtures, comments, and blank
lines; they exclude Markdown, JSON/YAML, lockfiles, build output, and Git
metadata. They describe physical source size, not executable code size.

`cargo tree -p exchange-connectors -e normal --no-default-features` and
`cargo metadata --no-deps --offline` confirm that the default connector does
not depend on `mm-sim`; `mm-sim` depends on the connector's explicit offline
interfaces.

Order transport is additionally feature-gated and disabled by default.
`exchange-connectors` needs an explicit `--no-default-features --features
live-orders` build to compile the signed REST sender and asynchronous socket
handoff. The default binary's dispatch contract returns an explicit disabled
error, so public Recorder/Decision Shadow builds cannot transmit orders even if
someone supplies an execution configuration. The public deployment installer
builds without `live-orders`; `mm-install.sh --with-live-orders` is the explicit
opt-in build switch. The `mm-sim` dependency also sets `default-features =
false`. The recorded event processing graph check is `cargo tree -p mm-sim
--features offline-replay -e features`.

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
across time blocks of event-level fills; it remains a reusable statistical
primitive, with no current public-data assumed-fill caller.
`mm-core::joint::statistics::estimate` is for
independent replicate values used by fitting/economic evidence, while
`time_rescaling` is a point-process residual diagnostic. Reports name their
unit, window, and dependence assumption; they are not interchangeable P&L
confidence intervals.
