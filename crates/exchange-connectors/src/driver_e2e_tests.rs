//! End-to-end runs of the whole service (`daemon::run_stoppable`, the real
//! `Driver`, `Session`, stream workers and recovery) against the
//! protocol-level Binance double (`venue_double::binance`), with random fake
//! credentials and no environment read.
//!
//! NOT PRODUCTION EVIDENCE, NOT VERIFIED AGAINST THE LIVE VENUE: the double
//! and the client come from the same reading of the documentation, so a
//! misreading of the wire format is copied into both. These tests prove
//! only our own state machine, fault handling and safety invariants. Every
//! response body is a documentation example with variables substituted
//! (`tests/fixtures/binance/README.md`).
//!
//! The service runs on the real monotonic and wall clocks: a run is waited
//! on by polling for an observable condition with a generous bound, never
//! by sleeping a fixed time, and comparisons use the values observed.
use crate::{
    daemon::ConfigFile,
    Result,
    adapter::ExecutionAdapter,
    execution::{Binding, WireRequest},
    rest::{Client, Query},
    stream::{self, Options, Record},
    venue_double::binance::Binance,
};
use mm_core::{contracts::Capabilities, joint::control::Command};
use std::{path::Path, sync::Arc, time::Duration};

/// Ledger cash of the example core config: 1000.0000 USDC.
const INITIAL_WALLET: i128 = 1_000 * 100_000_000;

/// The Binance stream worker on the double's stream host: the production
/// session loop (`stream::run_with_clock`) with the double's REST client,
/// fake credentials and loopback dialer.
#[derive(Debug)]
struct LoopbackBinance(Arc<VenueRef>);
struct VenueRef(Arc<Binance>);
impl std::fmt::Debug for VenueRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("binance double")
    }
}
impl ExecutionAdapter for LoopbackBinance {
    fn key(&self) -> &str {
        "binance"
    }
    fn run_stream(
        &self,
        options: Options,
        callback: &mut dyn FnMut(Record) -> Result<()>,
    ) -> Result<()> {
        let venue = self.0.0.clone();
        let client = venue.client(
            Duration::from_millis(options.timeout_ms),
            options.maximum_bytes,
        );
        let credentials = options.private.then(|| venue.credentials());
        let tuning = options.tuning;
        stream::run_with_clock(
            options,
            tuning,
            &stream::SystemClock,
            client,
            credentials,
            |host, path, timeout, maximum| venue.ws.dial(host, path, timeout, maximum),
            |client: &Client, symbol: &str| {
                client.query(Query::Book, symbol, None, wall_ms(), None)
            },
            callback,
        )
    }
    fn prepare(
        &self,
        binding: &Binding,
        state: &mm_core::engine::State,
        command: &Command,
    ) -> Result<WireRequest> {
        crate::adapters::binance::BinanceAdapter.prepare(binding, state, command)
    }
    fn query_request(
        &self,
        binding: &Binding,
        client: &Client,
        query: Query,
        client_id: Option<&str>,
    ) -> Result<(WireRequest, bool)> {
        crate::adapters::binance::BinanceAdapter.query_request(binding, client, query, client_id)
    }
    fn capabilities(&self, binding: &Binding) -> Result<Capabilities> {
        crate::adapters::binance::BinanceAdapter.capabilities(binding)
    }
}

fn wall_ms() -> u64 {
    u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

/// Configuration for the loopback Binance double test environment.
pub(crate) fn config(dir: &Path) -> ConfigFile {
    let mut v: serde_json::Value =
        serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
    let demo: serde_json::Value =
        serde_json::from_str(include_str!("../../../examples/kraken-demo-execution.json")).unwrap();
    for contract in ["/binding/contract", "/core/contract"] {
        let contract = v.pointer_mut(contract).unwrap();
        let capabilities = &mut contract["capabilities"];
        capabilities["cancel"] = true.into();
        capabilities["reduce_only_limit"] = true.into();
        // commissionRate.json: maker 0.0002 (2 bp), taker 0.0004 (4 bp).
        contract["fee_schedule"]["maker_fee_millibp"] = 2_000.into();
        contract["fee_schedule"]["taker_fee_millibp"] = 4_000.into();
    }
    v["execution"] = demo["execution"].clone();
    v["execution"]["authority"] = dir.join("authority").to_str().unwrap().into();
    // health_ttl_ms (5000) must exceed refresh + cycle + ping (500) + 2 ×
    // admission (1000): 1000 + 1400 + 500 + 2000 = 4900.
    v["execution"]["recovery"]["refresh_ms"] = 1_000.into();
    v["execution"]["recovery"]["maximum_cycle_ms"] = 1_400.into();
    for key in [
        "private",
        "timeout_ms",
        "ping_interval_ms",
        "silence_timeout_ms",
    ] {
        v[key] = demo[key].clone();
    }
    for key in ["requests", "safety_policy"] {
        v["core"][key] = demo["core"][key].clone();
    }
    // The example's one-minute request window, scaled to two seconds at the
    // same rate (2400 per minute): the startup bootstrap waits for the
    // window to roll over, and a test should not wait a minute for it.
    v["core"]["requests"]["budget"]["limits"]["account"] =
        serde_json::json!({"window_ms": 2_000, "capacity": 80});
    for kind in ["public_read", "listen_key"] {
        v["core"]["requests"]["command_costs"][kind] = serde_json::json!({"account": 1});
    }
    // WebSocket connects and messages are not REST request weight: they
    // are charged to their own window, so recovery reads never starve a
    // ping (a refused ping ends its connection).
    v["core"]["requests"]["budget"]["limits"]["ws"] =
        serde_json::json!({"window_ms": 2_000, "capacity": 1_000});
    v["execution"]["bootstrap"]["exclusive_scopes"] = serde_json::json!(["account", "ws"]);
    for kind in ["ws_connect", "ws_message"] {
        v["core"]["requests"]["command_costs"][kind] = serde_json::json!({"ws": 1});
    }
    v["core_wal"] = dir.join("core.wal").to_str().unwrap().into();
    v["evidence_wal"] = dir.join("raw.wal").to_str().unwrap().into();
    v["stop_file"] = dir.join("stop").to_str().unwrap().into();
    v["runlog"] = serde_json::json!({"directory": dir.join("runlog")});
    serde_json::from_value(v).unwrap()
}

/// `config` with quoting: post-only, cancel, amend and reduce-only limit
/// capabilities, no `emergency_only`, and the synthetic release that bids
/// one lot at `price` ticks (`venue_double::release`).
pub(crate) fn quoting_config(dir: &Path, _price: i64) -> ConfigFile {
    let mut config = config(dir);
    for contract in [&mut config.binding.contract, &mut config.core.contract] {
        contract.capabilities.post_only = true;
        contract.capabilities.cancel = true;
        contract.capabilities.amend_loses_priority = true;
        contract.capabilities.reduce_only_limit = true;
        contract.capabilities.reduce_only_market = false;
    }
    // The synthetic release bids one lot at `price` ticks on the buy side.
    config.binding.contract.capabilities.post_only = true;
    config.binding.contract.capabilities.cancel = true;
    config.binding.contract.capabilities.amend_loses_priority = true;
    config.binding.contract.capabilities.reduce_only_limit = true;
    config.binding.contract.capabilities.reduce_only_market = false;
    config
}


