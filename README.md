# Kraken / Binance unified market-making workspace

A unified, extensible exchange connection and market-making core. The default application is `exchange-connectors`. The target is one extensible exchange contract, implemented first by Kraken Futures and Binance USDC perpetual adapters. Both use the shared `mm-core` model, risk, accounting and durable execution kernel. Venue-specific code exists today; the extensible adapter contract and complete production integration are still open work, not accepted capabilities.

See the [system architecture diagram](docs/architecture.mmd) for a full picture of every crate, module, adapter and data path.

## 1. Purpose and boundaries

The system targets one shared core contract across venues:

- **One execution kernel** (`mm-core`): WAL-backed single-writer state, order FSM, ledger, risk, fencing, request budgets, recovery.
- **One observation/model path**: canonical facts → observation bridge → joint model → bounded QVI/SMDP decision → Proposal.
- **Extensible venue adapters** (`adapter.rs` / `registry.rs`): Kraken and Binance built in; a third synthetic adapter for conformance and fault-injection tests. The core never imports venue protocol, auth or endpoint code; venue differences are explicit, versioned rules/capabilities.
- **Offline model work only**: fit, compile and solve run in offline jobs; the live service loads a fixed, versioned model release and never trains online.

Production boundary (from `FINAL_SYSTEM_DESIGN.md` §1.1): the live program keeps market reconstruction, private fills, account state, order entry/cancel, deadman, recovery and accounting. Model fitting, structure selection, backtests, ablation and prequential scoring live in offline tools. No online training, no automatic model replacement, no second strategy.

Real-money execution and economic acceptance require explicit account and budget authorization; offline checks passing is not a live-trading certification. See §16 Q0–Q4 and `docs/EXECUTION_SAFETY_ACCEPTANCE.md`.

## 2. Quick start

```sh
# Build the whole workspace (locked, offline)
cargo build --locked --workspace

# Public discovery against Kraken Futures (demo default)
cargo run -- --venue kraken --environment live --symbol PF_XBTUSD query instruments

# Capture 5 seconds of public book evidence
cargo run -- --venue kraken --environment live --symbol PF_XBTUSD capture --seconds 5 --output /tmp/kraken-book.ndjson

# Offline replay of captured evidence into canonical facts
cargo run -- --venue kraken --symbol PF_XBTUSD replay \
  --input examples/kraken-connection.ndjson \
  --binding examples/kraken-connection.json \
  --output /tmp/kraken-facts.ndjson

# Run the long-running single-writer evidence service
cargo run -- --venue kraken --symbol PF_XBTUSD serve --config examples/kraken-service.json
# From another terminal: touch /tmp/kraken-service.stop
```

The examples use synthetic rules and disable every trading capability. Their default environment is `demo`. Do not change only the hostname and use synthetic account rules for trading. Public-only mode does not load credentials; private mode uses `KRAKEN_API_KEY` / `KRAKEN_API_SECRET` or the corresponding `BINANCE_` variables.

## 3. CLI commands

| Command | Purpose |
|---|---|
| `query` | Public discovery or authenticated read (instruments, book, mark, account, positions, open-orders, fills, order) |
| `capture` | Bounded public/private WebSocket evidence collection |
| `serve` | Long-running single-writer evidence service (WALs, checkpoints, group commit, overload, clock-jump) |
| `control` | Typed owner request over a local control socket (status, frame, event, order_evidence) |
| `model` | Offline model job (fit/compile/solve via mm-core `Job`) |
| `replay` | Offline replay of evidence into canonical facts, optionally into a core WAL |
| `watchdog` | Independent emergency takeover into separate emergency WALs |
| `wal-verify` / `wal-checkpoint` | Offline WAL hash-chain verification and checkpoint writing |
| `evidence-report` | Offline data-quality report of an evidence WAL |
| `wal-bench` | WAL write benchmark under the service's journal path |

All commands bind explicitly to `--venue`, `--environment` and `--symbol`; default environment is `demo`. Unreachable venues are not silently swapped to live.

## 4. Workspace layout

| Crate | Responsibility |
|---|---|
| `crates/exchange-connectors` | Production connection application, venue adapters, single-writer evidence service, daemon, driver, execution, session, stream, broker, recovery, watchdog, control |
| `crates/mm-core` | Shared kernel: engine, WAL/journal, ledger, orders, contracts, risk, safety, fencing, request budget, health, joint model (QVI/SMDP/Hawkes/filter) |
| `crates/trading-types` | Exact integer atoms, `Units` (tick/lot/decimals), neutral rules, `PriceBand`, `LimitRules` |
| `crates/binance-protocol` | Binance wire decoding used by the Binance adapter |
| `crates/mm-sim` | Synthetic market simulation and fault-injection tools (test-only) |

The old `binance-mm` / `joint-model` executable entry points and duplicate main worktree have been removed. Remaining regression tests live under `crates/exchange-connectors/tests/` and `crates/mm-core/tests/`.

## 5. Architecture at a glance

```
External venues (Kraken Futures / Binance USDC-M)
          │ TLS / DNS / event-driven I/O (mio::Poll)
          ▼
┌─────────────────────────────────────────────┐
│  exchange-connectors (default binary)       │
│  ┌─────────┐  ┌─────────────────────────┐   │
│  │   CLI   │  │   Daemon service        │   │
│  │ query/  │  │  ConfigFile, WALs,      │   │
│  │ capture │  │  checkpoints, overload  │   │
│  │ serve…  │  │  clock-jump, stop-file  │   │
│  └────┬────┘  └───────────┬─────────────┘   │
│       │                   │                 │
│  Session ◄──── AdapterRegistry ◄─ adapters  │
│  (atomic   │   Kraken / Binance / Synthetic│
│   ingest)  │   ExecutionAdapter trait     │
│       │                   │                 │
│  Driver ◄─ Execution ◄─ Broker/Service ◄─┐ │
│  (scheduler)   (send gate)      (budget)  │ │
│       │                   │               │ │
│  MarketAdapter ◄─ observation_bridge ◄────┘ │
│  (canonical book)  (canonical → Delivered) │ │
│       │                   │                 │ │
│  mm-core shared kernel (exchange-neutral)  │ │
│  Engine · Journal · Ledger · Orders · Risk │ │
│  Safety · Fencing · Request budget · Joint │ │
│  model (Hawkes · Filter · QVI · SMDP)     │ │
└─────────────────────────────────────────────┘
```

Read `docs/architecture.mmd` for the complete diagram including every module, data path, control plane and tooling.

## 6. Key design contracts

These come from `docs/FINAL_SYSTEM_DESIGN.md` and are implemented progressively (see `docs/IMPLEMENTATION_STATUS.md`):

- **Q0 — Goal & fact contract**: state/units, rewards, risk, boundaries, capability/data dictionary, source and gaps.
- **Q1 — Joint process & observation**: QR-Hawkes observation-scale model, common marks/queues, latency, observation and inference.
- **Q2 — Control & numerics**: offline bounded Bellman/continuation-value construction, online finite-candidate comparison, single Proposal.
- **Q3 — Real execution calibration**: public + own-lifecycle evidence, frozen release package with restricted config.
- **Q4 — Economics & capacity**: continuous account reporting, baseline/ablation, scale and failure assessment.

Six P0/P1 acceptance contracts (design §16): observable belief state, action-dependent generator, decision identifiability, value-preserving compression, mark–book–execution/path risk, operator/policy certificate.

Execution safety acceptance (design §13, §15–16, `docs/EXECUTION_SAFETY_ACCEPTANCE.md`): public market, observation/time, private/accounting, command state, dual-venue protocol, request budget, send gate, recovery, scheduling, deadman, risk/model, WAL/disk, independent watchdog, shutdown/exit, release/ops.

## 7. Configuration

`daemon::ConfigFile` (in `crates/exchange-connectors/src/daemon.rs`) rejects unknown fields. Key sections:

- `binding` / `core`: venue, environment, deployment, market rules identity; core holds risk mandate, state capacity, budget/costs, protection policy.
- `core_wal` / `evidence_wal`: distinct paths; shared-fact transaction and raw evidence persisted separately; startup/resume validates binding.
- `stop_file`: must not exist at start; appearing ends service and invalidates health.
- `queue_capacity` / `maximum_record_bytes`: bounded queue and record bytes; no unbounded buffering.
- `private`: whether the private worker is enabled (public examples are `false`).
- `execution`: optional driver; normal execution requires `private` and a control socket; emergency-only allows no control socket.
- `control_socket`: optional local owner socket (mode 0600).
- `fee_schedule`: versioned, bound to product/account, with source, effective/expiry and maker/taker rates. Expired schedules block new risk; cancel and safe exit remain available.
- `price_band_gate`: Binance `PERCENT_PRICE` band check around the official mark.
- `requests`: shared IP/account/connection budget dimensions, command costs (place/cancel/amend/reduce/query/deadman), throttle.

Two checked-in service configs are public-only: `examples/kraken-service.json` and `examples/binance-service.json` (`private: false`, all capabilities `false`, not tradable). `stop_file` and WAL paths are per-venue and bound to `contract.identity`.

## 8. Build, test and lint

```sh
cargo build --locked --workspace
cargo test --locked --workspace
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
cargo doc -D warnings
cargo build --locked --release --workspace
cargo audit                    # zero vulnerabilities
scripts/smoke.sh target/debug/exchange-connectors   # CLI smoke
```

Engineering gates (all currently green on `main`): fmt, all-target clippy with `-D warnings`, workspace tests, release build, CLI smoke, `cargo doc -D warnings`, `cargo audit` zero findings. MSRV declared 1.94 (verified in CI, not necessarily locally).

Real-venue and real-account acceptance is separate from engineering green and requires explicit authorization. Kraken demo returned HTTP 301 and Binance demo HTTP 451 in past checks; neither was bypassed. Read-only Kraken public smoke returned HTTP 200.

## 9. Documentation

| Document | Purpose |
|---|---|
| `docs/FINAL_SYSTEM_DESIGN.md` | Target architecture, math, risk, economics, delivery contract (§1–19) |
| `docs/IMPLEMENTATION_STATUS.md` | Current state, gaps, stage progress, evidence levels |
| `docs/AGENT_COORDINATION.md` | Task ownership, dependencies, merge gates |
| `docs/COLLABORATION.md` | Collaboration and acceptance flow |
| `docs/EXCHANGE_CONNECTIONS.md` | Configuration and CLI usage boundary |
| `docs/EXECUTION_SAFETY_ACCEPTANCE.md` | Failure-matrix acceptance for execution and recovery |
| `docs/architecture.mmd` | Full system architecture diagram (this document's visual) |
| `docs/VALIDATION_LOG.md` | Dated historical validation records |
| `docs/DESIGN_REVIEW_20261110.md` | Historical design review |
| `docs/DOCUMENTATION_AUDIT.md` | Documentation audit scope |

## 10. Safety statement

This is a work in progress. The shared core, adapters and service exist as source wiring; complete production links (private execution, full recovery, real-account economics, live exchange acceptance) remain open. Do not treat offline test passes, file presence or mocks as production-link completion evidence. Real-money trading requires explicit account authorization, a verified fee schedule, proven safe-exit capability, and independent review per `COLLABORATION.md` and `AGENT_COORDINATION.md`.
