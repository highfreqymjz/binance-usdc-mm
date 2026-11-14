# Offline evidence tools

This crate is excluded from the live executable and deployment default. The
live service consumes real Binance market data; its public read-only Shadow
configuration is the default deployment mode. Shadow runs the available
production state path without submitting orders. It cannot establish queue
position, fills, cancel races, inventory effects, or profitability.

## Recorded event replay

The opt-in `mm-sim-replay` command accepts captured Binance public recordings
and routes them through the production Session and Engine. It is useful for
reproducing deterministic market-data processing and model decisions. Public
recordings alone cannot reproduce the original private order lifecycle or
account state, so any inferred execution is counterfactual and is not evidence
of realized PnL. A valid order-race replay must include the original requests,
private reports, account facts, receive-time ordering, gaps, initial state, and
the exact model release.

Build the recorded-data tool explicitly:

```sh
cargo run --release -p mm-sim --features offline-replay --bin mm-sim-replay -- --help
```

## Archived synthetic research

Artificial order-flow generation and generated-world virtual execution are
opt-in legacy research only. To expose the `sim-generate` replay subcommand,
enable both `offline-replay,legacy-synthetic`. Results describe declared model
assumptions and must not be used as evidence of real execution quality or
profitability. They are not built by the default workspace target or installed
by deployment tooling.

Small deterministic unit and fault-injection checks remain useful for code
contracts. They do not establish market-model accuracy or economic value.
