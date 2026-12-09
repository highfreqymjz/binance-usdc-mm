//! The engine rig: a Core journal on a temporary directory driven through
//! the production Binance session (`Session` over `Engine`) by raw venue
//! messages, decoded by the same `protocol::market::Scope` the stream
//! workers use. Test-only; it never opens a connection or sends anything.

use crate::session::Session;
use mm_core::engine::{Config, Engine};
use serde_json::json;

pub(crate) type RigResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

pub(crate) const SYMBOL: &str = "TESTUSDC";

/// The rig's Core configuration: a one-tick, one-lot USDC perpetual.
pub(crate) fn config() -> RigResult<Config> {
    let requests = mm_core::request_budget::ManagedRequests {
        budget: mm_core::request_budget::RequestBudget::new(
            1, [("requests".into(), mm_core::request_budget::Limit { window_ms: 1_000, capacity: 10 })].into(), 1, 1,
        )?,
        command_costs: Default::default(),
    };
    Ok(serde_json::from_value(json!({
        "contract": {
            "identity": {
                "venue": "binance", "account": "rig", "instrument": SYMBOL,
                "settlement_currency": "USDC", "rules_version": 1, "model_version": 1, "mandate_version": 1
            },
            "limits": {
                "symbol": SYMBOL, "version": 1,
                "units": { "price_decimals": 0, "quantity_decimals": 0, "tick": 1, "lot": 1 },
                "min_price": 1, "max_price": 1000, "min_quantity": 1, "max_quantity": 10,
                "min_notional_product_atoms": 0
            },
            "multiplier_numerator": 1, "multiplier_denominator": 1, "money_decimals": 0,
            "capabilities": {
                "post_only": true, "cancel": true, "amend_loses_priority": false,
                "reduce_only_limit": false, "reduce_only_market": false
            },
            "account_policy": { "leverage": 1, "margin_mode": "isolated", "position_mode": "one_way", "auto_add_margin": false },
            "maintenance": [{ "floor": 0, "cap": 1_000_000_000, "rate_numerator": 0, "rate_denominator": 1, "cumulative": 0 }],
            "exit_reserve_numerator": 0, "exit_reserve_denominator": 1,
            "fee_schedule": {
                "venue": "binance", "instrument": SYMBOL, "account": "rig", "source": "test",
                "version": 1, "effective_ms": 1, "expires_ms": null, "maker_fee_millibp": 0,
                "taker_fee_millibp": 0, "fee_currency": "USDC", "eligible": true, "rounding_scale": 2
            }
        },
        "mandate": {
            "loss_reference_equity_product_atoms": 100,
            "capital_authorization": mm_core::risk::CapitalAuthorization::AccountEquity,
            "protected_product_atoms": 0, "maximum_loss_product_atoms": 10, "provenance": "engine rig",
            "expires_ns": u64::MAX, "quote_sides": null, "exit_policy": null
        },
        "maximum_orders": 2, "maximum_book_levels": 20, "maximum_frame_facts": 8,
        "maximum_sources": 32, "maximum_commands": 4, "requests": requests,
        "safety_policy": { "provenance": "engine rig", "health_ttl_ms": 1_000, "countdown_ms": 10_000, "delivery_budget_ms": 10 }
    }))?)
}

/// A Core journal and the production session over it.
pub(crate) struct Rig {
    directory: std::path::PathBuf,
    pub(crate) engine: Engine,
    pub(crate) session: Session,
    scope: crate::protocol::market::Scope,
    connection: u32,
}

impl Rig {
    pub(crate) fn new(name: &str) -> RigResult<Self> {
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
        let directory = std::env::temp_dir()
            .join(format!("mm-rig-{name}-{}-{}", std::process::id(), nonce.as_nanos()));
        std::fs::create_dir(&directory)?;
        let config = config()?;
        let contract = config.contract.clone();
        let engine = Engine::create(&directory.join("core.wal"), config, 16 * 1024 * 1024)?;
        let binding = crate::execution::Binding {
            venue: crate::Venue::Binance, environment: crate::Environment::Live,
            contract: contract.clone(), deployment: format!("rig-{name}"),
        };
        let session = Session::new(binding, &engine)?;
        let scope = crate::protocol::market::Scope::new(&contract.identity, *contract.units());
        Ok(Self { directory, engine, session, scope, connection: 1 })
    }

    /// The REST depth snapshot `GET /fapi/v1/depth`, as the stream worker
    /// hands it to the session.
    pub(crate) fn depth_snapshot(&mut self, body: serde_json::Value, receive_ns: u64) -> RigResult<Option<u64>> {
        let frame = self.scope.snapshot(body.to_string().as_bytes())?;
        Ok(self.session.public_decoded_at(&mut self.engine, frame, receive_ns, receive_ns, Some(self.connection), None, None)?)
    }

    /// One combined-stream message `{"stream": .., "data": ..}`.
    pub(crate) fn stream(&mut self, stream: &str, data: serde_json::Value, receive_ns: u64) -> RigResult<Option<u64>> {
        let raw = json!({ "stream": stream, "data": data }).to_string();
        let frame = self.scope.frame(&raw, receive_ns)?;
        Ok(self.session.public_decoded_at(&mut self.engine, frame, receive_ns, receive_ns, Some(self.connection), None, None)?)
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        // Only the files this rig's journal wrote, then its own (now empty)
        // directory; nothing is removed recursively.
        if let Ok(entries) = std::fs::read_dir(&self.directory) {
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|kind| kind.is_file()) {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
        let _ = std::fs::remove_dir(&self.directory);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Raw venue messages through the production session: the REST depth
    /// snapshot makes the Core book valid, a bridging depth update that
    /// follows it keeps it valid, and a trade and a book ticker commit
    /// their public sources.
    #[test]
    fn venue_messages_through_the_session_form_a_valid_book() -> RigResult {
        let mut rig = Rig::new("book")?;
        assert!(rig.engine.state().book.invalid.is_some());
        let ms = 1_700_000_000_000u64;
        rig.depth_snapshot(json!({
            "lastUpdateId": 100, "E": ms, "T": ms,
            "bids": [["100", "5"], ["99", "5"]], "asks": [["102", "5"], ["103", "5"]]
        }), 1_000_000_000)?;
        rig.stream("testusdc@depth@0ms", json!({
            "e": "depthUpdate", "E": ms + 10, "T": ms + 10, "s": SYMBOL,
            "U": 99, "u": 101, "pu": 98, "b": [["100", "6"]], "a": []
        }), 1_010_000_000)?;
        let state = rig.engine.state();
        assert_eq!(state.book.invalid, None);
        assert_eq!(state.book.bids.get(&100), Some(&6));
        rig.stream("testusdc@aggTrade", json!({
            "e": "aggTrade", "E": ms + 20, "a": 1, "s": SYMBOL, "p": "102", "q": "1",
            "f": 1, "l": 1, "T": ms + 20, "m": false
        }), 1_020_000_000)?;
        rig.stream("testusdc@bookTicker", json!({
            "e": "bookTicker", "u": 102, "s": SYMBOL, "b": "100", "B": "6", "a": "102", "A": "4",
            "T": ms + 30, "E": ms + 30
        }), 1_030_000_000)?;
        let state = rig.engine.state();
        assert!(state.last_public_trade.is_some());
        assert!(state.last_ticker.as_ref().is_some_and(|ticker| ticker.bid == 100 && ticker.ask == 102));
        Ok(())
    }
}
