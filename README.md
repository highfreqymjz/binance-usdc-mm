# Kraken / Binance unified market-making workspace

The default application is `exchange-connectors`. It provides the same public/private connection service for Kraken Futures and Binance USDC perpetuals. Exchange-specific wire formats live outside the shared `mm-core` risk, accounting, model and durable execution kernel.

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

The service runs bounded public/private stream workers, journals raw evidence before applying canonical facts, resubscribes after protocol gaps, and invalidates health on disconnect or shutdown. Existing account state remains reconciliation-locked after restart. The service does not manufacture account coverage, model calibration or trading permits. An optional owner control socket and execution driver connect `Session::step` to this coordinator. Complete recovery coverage and verified counter/model/clock inputs are still required; autonomous bootstrap recovery and an independent watchdog remain unfinished.

Owner control socket (typed request, no direct transport admission):

```sh
cargo run -- --venue kraken --symbol PF_XBTUSD control --socket /tmp/kraken-service.sock --input examples/control-request.json
```

Graceful watchdog (separate emergency WALs, bounded source records):

```sh
cargo run -- --venue kraken --symbol PF_XBTUSD watchdog \
  --config examples/kraken-service.json \
  --emergency-wal /tmp/kraken-emergency.wal \
  --emergency-evidence /tmp/kraken-emergency-evidence.wal \
  --maximum-source-records 100000 --seconds 60
```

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

See [system design](docs/FINAL_SYSTEM_DESIGN.md), [connection guide](docs/EXCHANGE_CONNECTIONS.md), [implementation status](docs/IMPLEMENTATION_STATUS.md), and [validation log](docs/VALIDATION_LOG.md). Real private-account and execution acceptance is still required; passing offline checks is not a live trading certification.
