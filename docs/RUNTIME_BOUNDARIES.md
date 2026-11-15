# Runtime and offline boundaries

Reachability from the executable entry points. A public module by itself does
not make code part of the live runtime. The workspace has two crates,
`mm-core` and `exchange-connectors`; there is no simulator crate.

## Live executable `exchange-connectors` (default features)

| Entry | Runtime path |
| --- | --- |
| `shadow` | `daemon::run_shadow` → `run_stoppable(decision_shadow=true)`: refuses private feeds, execution and control socket, requires a runlog; public stream → Binance adapter → `Session::canonical` → `Engine`; with a `ModelRelease`, `Session::configure_model` + `observe_continuous` (no-send candidates to the runlog), without one `ModelUnavailable` in the runlog and the exit report |
| `real` (alias `serve`) | `daemon::run` → `service` / `driver` → `Session` → `Engine`; private evidence, execution driver, durable send gate, reconciliation |
| `watchdog` | recovery owner and emergency WALs |
| `control` | owner-only service socket |
| `query`, `capture` | REST queries, bounded WebSocket capture |
| compliance / cooldown / operator-halt commands | offline operator releases of persisted halts |

WAL, reconciliation, private recovery, order FSM, risk gates and watchdog
remain on the live path. They are not removed or feature-gated.

## Offline executable `exchange-offline` (`--no-default-features --features offline-tools`)

No order-sending entry. These are the explicit Shadow warm-up / release steps
of design §9.2, never run inside Real's event loop:

| Command | Module | Purpose |
| --- | --- | --- |
| `export-training` | `training_export` + `Session` / `binance_recording` | Read a Shadow evidence WAL (or the former Binance recording format) through the production Session and export observed batches |
| `calibrate-release` | `release_calibration` (fitting in `mm_core::joint::fitting`) | Fit the parameters a `Plan` declares into a `ReleaseBuild` |
| `build-release`, `verify-release` | `mm_core::contracts::ReleaseBuild` / `Program::compile_release` | Build and verify a frozen `ModelRelease` |
| `evidence-report`, `wal-verify`, `wal-checkpoint`, `wal-bench` | evidence/WAL readers | Data quality, WAL integrity and checkpoints, storage throughput |

`mm-core` features: `offline-model-tools` gates the solve/fit/compile APIs
used by the commands above; the live connector depends on `mm-core` with
default features off.

Recorded-data processing has no second book or hypothetical execution model:
it uses the connector reader and the production Session/MarketAdapter, and it
cannot infer own fills from public data.
