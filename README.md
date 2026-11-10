# Kraken / Binance unified market-making workspace

The default application is `exchange-connectors`. The target is one extensible exchange contract, implemented first by Kraken Futures and Binance USDC perpetual adapters. Both use the shared `mm-core` model, risk, accounting and durable execution kernel. Venue-specific code exists today; the extensible adapter contract and complete production integration are still open work, not accepted capabilities.

```sh
cargo build --workspace
cargo run -- --venue kraken --environment live --symbol PF_XBTUSD query instruments
cargo run -- --venue kraken --environment live --symbol PF_XBTUSD capture --seconds 5 --output /tmp/kraken-book.ndjson
```

Start the long-running, single-writer evidence service with a reviewed configuration:

```sh
cargo run -- --venue kraken --symbol PF_XBTUSD serve --config examples/kraken-service.json
# Request graceful shutdown from another terminal:
touch /tmp/kraken-service.stop
# Remove the stop file before restarting, then use --resume with both original WALs.
```

The examples use synthetic rules and disable every trading capability. Their default environment is demo. Do not change only the hostname and use synthetic account rules for trading. Public-only mode does not load credentials; private mode uses `KRAKEN_API_KEY` / `KRAKEN_API_SECRET` or the corresponding `BINANCE_` variables.

The service has bounded public/private workers, raw evidence journaling, canonical ingestion, reconnection, an optional execution driver, conservative request-budget bootstrap, staged account recovery and a separate watchdog takeover path. These implementations still need end-to-end acceptance. Production observation/model integration, scheduler fairness, nonblocking recovery and complete account coverage remain open; see [implementation status](docs/IMPLEMENTATION_STATUS.md). Stop-file shutdown invalidates health; complete cancellation and inventory exit must not be assumed.

If a reviewed configuration explicitly enables `control_socket`, status is read with:

```sh
cargo run -- --venue kraken --symbol PF_XBTUSD control --socket /tmp/kraken-service.sock
```

The checked-in public-only service examples do not enable a control socket or execution. Watchdog requires a separately reviewed private/execution configuration, fencing authority and independent emergency WAL paths; those public-only examples cannot start it. Configuration fields and current limitations are in the [connection guide](docs/EXCHANGE_CONNECTIONS.md).

Offline replay and model jobs use the same application:

```sh
cargo run -- --venue kraken --symbol PF_XBTUSD replay --input examples/kraken-connection.ndjson --binding examples/kraken-connection.json --output /tmp/kraken-facts.ndjson
cargo run -- --venue binance --symbol BTCUSDC replay --input examples/binance-connection.ndjson --binding examples/binance-connection.json --output /tmp/binance-facts.ndjson
cargo run -- --venue kraken --symbol PF_XBTUSD model --input examples/fit-observed-local.json --output /tmp/fitted-model.json
./scripts/smoke.sh target/debug/exchange-connectors
```

## Workspace layout

- `crates/exchange-connectors`: the production connection application, venue adapters and single-writer evidence service.
- `crates/mm-core`: shared model, controller, risk, ledger, order state, WAL, request budget and fencing.
- `crates/trading-types`: exact quantities and neutral rules.
- `crates/binance-protocol`: Binance wire decoding used by the adapter.
- `tests/legacy-regression`: unpublished regression fixtures for old lifecycle/account protocols; no executable entry point and no production dependency on this package. Its historical Rust import name remains `binance_mm` solely for the retained tests.

The old `binance-mm` / `joint-model` executable entry points and duplicate main worktree have been removed. Useful legacy fault tests and historical WAL fixtures remain under `tests`, rather than being exposed as an alternative trading runtime.

Read the [system design](docs/FINAL_SYSTEM_DESIGN.md) for the target contracts, [agent work plan](docs/AGENT_COORDINATION.md) for ownership and dependencies, [connection guide](docs/EXCHANGE_CONNECTIONS.md) for current CLI behavior, [implementation status](docs/IMPLEMENTATION_STATUS.md) for gaps, and [validation log](docs/VALIDATION_LOG.md) for dated evidence. [GitHub #51](https://github.com/highfreqymjz/binance-usdc-mm/issues/51) coordinates implementation; [PR #59](https://github.com/highfreqymjz/binance-usdc-mm/pull/59) is the unmerged baseline. Real private-account and execution acceptance is still required; passing offline checks is not a live trading certification.
