# Recorded-data tools

This crate is excluded from the live executable and deployment default. It
provides offline evidence tools and a recorded-input Adapter for the
production no-send Decision Shadow. The default operating mode is a
public-data Shadow service: it consumes real Binance market data and runs the
available production state path without submitting orders. Shadow does not
establish queue position, fills, cancel races, inventory changes, or
profitability.

## Recorded event processing

Build the offline replay and diagnostics binary explicitly:

```sh
cargo run --release -p mm-sim --features offline-replay --bin mm-sim-replay -- --help
```

`export-training` replays recorded Binance messages or an evidence WAL through
the production Session and Engine to export observed batches. It can support
deterministic input and state-processing checks. It does not synthesize fills
or recreate original private order events from public market data.

`shadow-recorded` registers `RecordingInputAdapter` on the input route and
`LocalComputeShadowOutput` on the independent Shadow output route. It feeds
the `bn`/`bnm` files through the standard stream record, evidence WAL, Session,
and Core path:

```sh
cargo run --release -p mm-sim --features offline-replay --bin mm-sim-replay -- shadow-recorded \
  --service /absolute/path/service.json \
  --public /absolute/path/bn-recording.ndjson \
  --market /absolute/path/bnm-recording.ndjson
```

The service configuration must include a valid calibrated `ModelRelease` and
must pass the ordinary Shadow checks (`private=false`, no execution or control
socket). The adapter is public-only, preserves recorded event spacing, records
source gaps, and ends the service cleanly at end of input. This command is a
real-input pipeline/diagnostic mode; it does not run a local fill engine and
its Proposal consumer only checks output structure and wiring. It does not
execute Core commands, synthesize private replies, close the account loop, or
provide evidence of execution or strategy capability.

The Core WAL already provides deterministic order-lifecycle state replay:
`exchange-offline wal-verify --wal <core-wal> --full-replay` reapplies the
recorded `Prepare`, `Attempt`, `Receipt`, `Timeout`, `Fill`, cash, reconciliation,
model-decision and restart events through the same `mm-core` reducer; a
continuous decision is recomputed and compared with its recorded proposal.
The full replay must have all source segments in place. This verifies the
canonical Core state, not the original WebSocket decoder. Raw market/private
frames and transport diagnostics live in the separate evidence WAL. A
cross-WAL incident view that correlates both chains and reports lifecycle
transitions in one causal timeline is still missing.

The crate does not infer own-order queue position or fills from public market
data. Synthetic market generation, virtual venue execution, paired simulated
strategy/PnL comparisons, and hypothetical queue/markout estimation have been
removed. Recorded-data export is not full order-lifecycle incident replay.

Small deterministic Core tests and event fault-injection checks remain code
contract checks; they do not establish market-model accuracy or economic value.
