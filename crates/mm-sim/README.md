# Offline evidence tools

This crate is excluded from the live executable and deployment default. The
default operating mode is a public-data Shadow service: it consumes real
Binance market data and runs the available production state path without
submitting orders. Shadow does not establish queue position, fills, cancel
races, inventory changes, or profitability.

## Recorded event processing

Build the offline replay and diagnostics binary explicitly:

```sh
cargo run --release -p mm-sim --features offline-replay --bin mm-sim-replay -- --help
```

`export-training` replays recorded Binance messages or an evidence WAL through
the production Session and Engine to export observed batches. It can support
deterministic input and state-processing checks. It does not synthesize fills
or recreate original private order events from public market data. Reproducing
an order/cancel race requires the recorded order requests, private reports,
account facts, receive-time order, gaps, initial state, and exact model
release. The full order-lifecycle Event Replay contract is still being built.

`markout-estimate` and `markout-validate` are opt-in, data-backed diagnostics.
Any queue or fill estimate is counterfactual and cannot be counted as own fills
or realized PnL. Synthetic market generation, virtual venue execution, and
paired simulated strategy/PnL comparisons have been removed from this crate.

Small deterministic Core tests and event fault-injection checks remain code
contract checks; they do not establish market-model accuracy or economic value.
