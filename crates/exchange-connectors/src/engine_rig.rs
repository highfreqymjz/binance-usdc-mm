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

impl Rig {
    pub(crate) fn binding(&self) -> &crate::execution::Binding {
        &self.session.binding
    }

    /// `GET /fapi/v1/exchangeInfo` for the rig's symbol: the bound grid,
    /// GTX/IOC limits and MARKET, MAX_NUM_ORDERS 200, and the venue's
    /// documented request-weight and order rate limits.
    pub(crate) fn exchange_info() -> serde_json::Value {
        json!({
            "rateLimits": [
                { "rateLimitType": "REQUEST_WEIGHT", "interval": "MINUTE", "intervalNum": 1, "limit": 2400 },
                { "rateLimitType": "ORDERS", "interval": "MINUTE", "intervalNum": 1, "limit": 1200 },
                { "rateLimitType": "ORDERS", "interval": "SECOND", "intervalNum": 10, "limit": 300 }
            ],
            "symbols": [{
                "symbol": SYMBOL, "status": "TRADING", "contractType": "PERPETUAL", "underlyingType": "COIN",
                "baseAsset": "TEST", "quoteAsset": "USDC", "marginAsset": "USDC",
                "timeInForce": ["GTC", "IOC", "FOK", "GTX"], "orderTypes": ["LIMIT", "MARKET"],
                "filters": [
                    { "filterType": "PRICE_FILTER", "tickSize": "1", "minPrice": "1", "maxPrice": "1000" },
                    { "filterType": "LOT_SIZE", "stepSize": "1", "minQty": "1", "maxQty": "10" },
                    { "filterType": "MIN_NOTIONAL", "notional": "0" },
                    { "filterType": "MAX_NUM_ORDERS", "limit": 200 }
                ]
            }]
        })
    }

    /// The exchangeInfo reply committed through `Session::official_rules_at`.
    pub(crate) fn official_rules(&mut self, body: serde_json::Value, receive_ns: u64, valid_until_ns: Option<u64>) -> RigResult<u64> {
        let raw = body.to_string();
        let rules = crate::instrument::official_rules(self.binding(), &Ok(body));
        Ok(self.session.official_rules_at(&mut self.engine, &rules, crate::hash(raw.as_bytes()), receive_ns, valid_until_ns)?)
    }

    /// One measured `/fapi/v1/time` round trip committed as the clock
    /// proof (`clock_check::clock_observation`): the request left at
    /// `request_started_ns` (wall `sent_ms`) and its reply `{"serverTime"}`
    /// arrived at `receive_ns` (wall `received_ms`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn server_time(
        &mut self, server_ms: u64, sent_ms: u64, received_ms: u64, request_started_ns: u64, receive_ns: u64,
        validity_ns: u64, uncertainty_ms: u64,
    ) -> RigResult<u64> {
        let body = json!({ "serverTime": server_ms }).to_string();
        let offset = crate::rest::binance_clock_offset(sent_ms, received_ms, body.as_bytes())?;
        let observation = crate::clock_check::clock_observation(
            &self.engine.state().config.contract, body.as_bytes(), receive_ns, request_started_ns,
            received_ms * 1_000_000, request_started_ns.checked_add(validity_ns), offset, uncertainty_ms,
            std::time::Duration::from_millis(50), std::time::Duration::from_millis(1_000),
        )?;
        Ok(self.engine.apply(mm_core::engine::Event::AuthorityObservation(observation))?)
    }
}

/// The rig's standard market cut (`Rig::standard_market`): exchange ms of
/// its first message and the receive clock (ns) after its last.
pub(crate) const MARKET_MS: u64 = 1_700_000_000_000;
pub(crate) const MARKET_READY_NS: u64 = 1_042_000_000;

impl Rig {
    /// A valid market cut through the production session, from raw venue
    /// messages: the depth snapshot (bids 100×5, 99×5; asks 102×5, 103×5)
    /// and a bridging update (bid 100 → 6), one aggressive buy of 1 at 102,
    /// the book ticker 100×6 / 102×4, the Mark 101 with Funding forecast
    /// 0.0001 due an hour later, the exchangeInfo rules and a measured
    /// server time. Returns the receive clock after the last message
    /// (`MARKET_READY_NS`). The fixture of every Core-level end-to-end test
    /// (#406): later facts are committed after it on the same clock.
    pub(crate) fn standard_market(&mut self) -> RigResult<u64> {
        let ms = MARKET_MS;
        self.depth_snapshot(json!({
            "lastUpdateId": 100, "E": ms, "T": ms,
            "bids": [["100", "5"], ["99", "5"]], "asks": [["102", "5"], ["103", "5"]]
        }), 1_000_000_000)?;
        self.stream("testusdc@depth@0ms", json!({
            "e": "depthUpdate", "E": ms + 10, "T": ms + 10, "s": SYMBOL,
            "U": 99, "u": 101, "pu": 98, "b": [["100", "6"]], "a": []
        }), 1_010_000_000)?;
        self.stream("testusdc@aggTrade", json!({
            "e": "aggTrade", "E": ms + 20, "a": 1, "s": SYMBOL, "p": "102", "q": "1",
            "f": 1, "l": 1, "T": ms + 20, "m": false
        }), 1_020_000_000)?;
        self.stream("testusdc@bookTicker", json!({
            "e": "bookTicker", "u": 102, "s": SYMBOL, "b": "100", "B": "6", "a": "102", "A": "4",
            "T": ms + 30, "E": ms + 30
        }), 1_030_000_000)?;
        self.stream("testusdc@markPrice@1s", json!({
            "e": "markPriceUpdate", "E": ms + 35, "s": SYMBOL, "p": "101", "i": "101",
            "r": "0.0001", "T": ms + 3_600_000
        }), 1_035_000_000)?;
        self.official_rules(Rig::exchange_info(), 1_040_000_000, Some(100_000_000_000))?;
        self.server_time(ms + 41, ms + 40, ms + 42, 1_040_000_000, MARKET_READY_NS, 60_000_000_000, 5)?;
        Ok(MARKET_READY_NS)
    }

    /// The account fact of the venue's account read at `observed_ns`
    /// (`Fact::Health` as the account adapter commits it): equity, free
    /// margin and the isolated position equity in money atoms, the venue
    /// Mark in price atoms, valid for `valid_ns`. The reconciled position is
    /// the ledger's, the book cut the Core's current one, and the facts
    /// version the next one, so the fact describes this Core cut; the
    /// public, private and transport validity are the same window. For
    /// capital, used-quota and risk counterexamples (#410) on a real Core.
    pub(crate) fn account_health(
        &mut self, observed_ns: u64, valid_ns: u64, mark_price: i64, equity: i128, free_margin: i128,
        position_equity: Option<i128>,
    ) -> RigResult<u64> {
        let state = self.engine.state();
        let valid_until_ns = observed_ns.checked_add(valid_ns).ok_or("account validity overflow")?;
        let health = mm_core::engine::AccountHealth {
            observed_ns, valid_until_ns, mark_price, equity, free_margin, position_equity,
            reconciled_position: state.ledger.position,
            facts_version: state.health.as_ref().map_or(1, |health| health.facts_version + 1),
            public_valid_until_ns: valid_until_ns,
            private_valid_until_ns: valid_until_ns,
            transport_valid_until_ns: valid_until_ns,
            book_epoch: state.book.epoch,
            book_sequence: state.book.sequence,
        };
        Ok(self.engine.apply(mm_core::engine::Event::Health(health))?)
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
    /// follows it keeps it valid, a trade and a book ticker commit their
    /// public sources, the Mark stream commits the Official Mark and the
    /// Funding forecast, and the exchangeInfo reply and a measured server
    /// time commit the rules' rate limits and the venue clock proof.
    /// An account read then commits on that cut.
    #[test]
    fn venue_messages_through_the_session_form_a_valid_book() -> RigResult {
        let mut rig = Rig::new("book")?;
        assert!(rig.engine.state().book.invalid.is_some());
        rig.standard_market()?;
        let state = rig.engine.state();
        assert_eq!(state.book.invalid, None);
        assert_eq!(state.book.bids.get(&100), Some(&6));
        assert!(state.official_mark.is_some());
        assert!(state.funding_forecast.as_ref().is_some_and(|forecast| forecast.next_funding_ms == MARKET_MS + 3_600_000));
        let state = rig.engine.state();
        let rules = &state.authority_sources["/fapi/v1/exchangeInfo"];
        assert!(rules.rate_limits.contains_key("x-mbx-used-weight-1m"));
        let clock = &state.authority_sources["/fapi/v1/time"];
        assert_eq!(clock.clock_offset_ms, Some((-1, 1)));
        assert!(clock.accounting_time_policy.is_some());
        assert!(state.last_public_trade.is_some());
        assert!(state.last_ticker.as_ref().is_some_and(|ticker| ticker.bid == 100 && ticker.ask == 102));
        rig.account_health(MARKET_READY_NS + 1_000_000, 1_000_000_000, 101, 50, 50, None)?;
        let health = rig.engine.state().health.as_ref().ok_or("no account fact")?;
        assert_eq!((health.equity, health.reconciled_position, health.facts_version), (50, 0, 1));
        Ok(())
    }
}
