//! The engine rig: a Core journal on a temporary directory driven through
//! the production Binance session (`Session` over `Engine`) by raw venue
//! messages, decoded by the same `protocol::market::Scope` the stream
//! workers use. Test-only; it never opens a connection or sends anything.

use crate::session::Session;
use mm_core::engine::{Config, Engine};
use serde_json::json;

pub(crate) type RigResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

pub(crate) const SYMBOL: &str = "TESTUSDC";
/// The economic domain end of the rig's test models (ns).
pub(crate) const RIG_MODEL_END_NS: u64 = 600_000_000_000;

/// Dedicated-account authorization for the in-process fixtures.
pub(crate) fn mandate() -> mm_core::risk::RiskMandate {
    mm_core::risk::RiskMandate {
        operating: None,
        provenance: "engine rig".into(),
        quote_sides: Some(mm_core::risk::QuoteSides { bid: true, ask: true }),
        exit_policy: Some("authorized reduce-only disposal".into()),
    }
}

/// The rig's Core configuration under `mandate`: a one-tick, one-lot USDC
/// perpetual.
pub(crate) fn config_with(mandate: mm_core::risk::RiskMandate) -> RigResult<Config> {
    mandate.validate()?;
    let requests = mm_core::request_budget::ManagedRequests {
        budget: mm_core::request_budget::RequestBudget::new(
            1, [("requests".into(), mm_core::request_budget::Limit { window_ms: 1_000, capacity: 10 })].into(),
        )?,
        // Every command kind the Core can attempt costs one request of the
        // rig's single window (`maximum_command_attempts` needs a cost for
        // each kind).
        command_costs: ["place", "amend", "cancel", "ws_cancel", "reduce"].into_iter()
            .map(|kind| (kind.into(), [("requests".into(), 1)].into()))
            .collect(),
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
                "reduce_only_limit": true, "reduce_only_market": false
            },
            "account_policy": { "leverage": 1, "margin_mode": "isolated", "position_mode": "one_way", "auto_add_margin": false },
            "liquidation_fee_18": 10_000_000_000_000_000_i64,
            "maintenance": [{ "floor": 0, "cap": 1_000_000_000, "rate_numerator": 0, "rate_denominator": 1, "cumulative": 0 }],
            "fee_schedule": {
                "venue": "binance", "instrument": SYMBOL, "account": "rig", "source": "test",
                "version": 1, "effective_ms": 1, "expires_ms": null, "maker_fee_millibp": 0,
                "taker_fee_millibp": 0, "fee_currency": "USDC", "eligible": true, "rounding_scale": 2
            }
        },
        "mandate": mandate,
        "requests": requests,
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
    archive_touch: Option<[i64; 4]>,
    initial_solve: Option<mm_core::engine::ReleaseSolve>,
    release_start: Option<std::time::Instant>,
}

impl Rig {
    pub(crate) fn new(name: &str) -> RigResult<Self> {
        Self::with_mandate(name, mandate())
    }

    /// A rig under the supplied operating mandate.
    pub(crate) fn with_mandate(name: &str, mandate: mm_core::risk::RiskMandate) -> RigResult<Self> {
        Self::with_config(name, config_with(mandate)?)
    }

    /// A rig under a whole Core configuration (`config_with` adjusted, e.g.
    /// its request costs).
    pub(crate) fn with_config(name: &str, config: Config) -> RigResult<Self> {
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
        let directory = std::env::temp_dir()
            .join(format!("mm-rig-{name}-{}-{}", std::process::id(), nonce.as_nanos()));
        std::fs::create_dir(&directory)?;
        let contract = config.contract.clone();
        let engine = Engine::create(&directory.join("core.wal"), config, 16 * 1024 * 1024)?;
        let binding = crate::execution::Binding {
            venue: crate::Venue::Binance, environment: crate::Environment::Live,
            contract: contract.clone(), deployment: format!("rig-{name}"),
        };
        let session = Session::new(binding, &engine)?;
        let scope = crate::protocol::market::Scope::new(&contract.identity, *contract.units());
        Ok(Self { directory, engine, session, scope, connection: 1, archive_touch: None, initial_solve: None, release_start: None })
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
                "baseAsset": "TEST", "quoteAsset": "USDC", "marginAsset": "USDC", "liquidationFee": "0.010000",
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
            received_ms * 1_000_000, request_started_ns.checked_add(validity_ns), offset, Some(uncertainty_ms),
            // Admission (1 s) bounds the venue's acceptance window and
            // covers the write timeout (50 ms): `AccountingTimePolicy::range`.
            std::time::Duration::from_millis(1_000), std::time::Duration::from_millis(50),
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
        let [bid, bq, ask, aq] = self.archive_touch.unwrap_or([100, 6, 102, 4]);
        let mark = ((bid + ask) / 2).to_string();
        let (bid, bq, ask, aq) = (bid.to_string(), bq.to_string(), ask.to_string(), aq.to_string());
        let (bids, asks) = if self.archive_touch.is_some() {
            (json!([[bid, bq]]), json!([[ask, aq]]))
        } else {
            (json!([["100", "5"], ["99", "5"]]), json!([["102", "5"], ["103", "5"]]))
        };
        self.depth_snapshot(json!({
            "lastUpdateId": 100, "E": ms, "T": ms,
            "bids": bids, "asks": asks
        }), 1_000_000_000)?;
        self.stream("testusdc@depth@0ms", json!({
            "e": "depthUpdate", "E": ms + 10, "T": ms + 10, "s": SYMBOL,
            "U": 99, "u": 101, "pu": 98, "b": [[bid, bq]], "a": []
        }), 1_010_000_000)?;
        self.stream("testusdc@aggTrade", json!({
            "e": "aggTrade", "E": ms + 20, "a": 1, "s": SYMBOL, "p": ask, "q": "1",
            "f": 1, "l": 1, "T": ms + 20, "m": false
        }), 1_020_000_000)?;
        self.stream("testusdc@bookTicker", json!({
            "e": "bookTicker", "u": 102, "s": SYMBOL, "b": bid, "B": bq, "a": ask, "A": aq,
            "T": ms + 30, "E": ms + 30
        }), 1_030_000_000)?;
        self.stream("testusdc@markPrice@1s", json!({
            "e": "markPriceUpdate", "E": ms + 35, "s": SYMBOL, "p": mark, "i": mark,
            "r": "0.0001", "T": ms + 3_600_000
        }), 1_035_000_000)?;
        let mut info = Rig::exchange_info();
        info["symbols"][0]["filters"][0]["maxPrice"] = json!(self.engine.state().config.contract.limits.max_price.to_string());
        self.official_rules(info, 1_040_000_000, Some(100_000_000_000))?;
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
        let flat = state.ledger.position == 0 && position_equity.is_none();
        let isolated_account = flat.then_some(mm_core::engine::IsolatedAccountCut {
            wallet: [0; 2], unrealized: [0; 2], other_equity: [equity; 2], position_mark: [mark_price; 2],
        });
        let health = mm_core::engine::AccountHealth {
            observed_ns, valid_until_ns, mark_price, equity, free_margin,
            position_equity: if flat { Some(0) } else { position_equity },
            isolated_account,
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

impl Rig {
    /// One user data stream event (`{"e": .., ..}`) through the production
    /// private path: the stream worker's decode (`protocol::private`,
    /// `private::decode`) and `Session::private_decoded_at` on the rig's
    /// private connection.
    pub(crate) fn user_data(&mut self, event: serde_json::Value, receive_ns: u64) -> RigResult<u64> {
        use crate::protocol::private::{Event, event_text};
        let raw = event.to_string();
        let text = event_text(&raw)?;
        let parsed = Event::parse(text)?;
        let evidence = crate::private::decode(self.binding(), &parsed, text, crate::hash(raw.as_bytes()));
        Ok(self.session.private_decoded_at(&mut self.engine, evidence, receive_ns, receive_ns, None, Some(self.connection))?)
    }

    /// A cash movement of the settlement asset with no order: an
    /// `ACCOUNT_UPDATE` of reason `reason` (`"FUNDING_FEE"` for Funding
    /// income or cost, `"DEPOSIT"`/`"WITHDRAW"` for capital moved in or
    /// out) whose wallet balance goes to `wallet` (decimal text, the
    /// venue's units), with balance change `change`, at exchange `ms`.
    pub(crate) fn cash(&mut self, ms: u64, reason: &str, wallet: &str, change: &str, receive_ns: u64) -> RigResult<u64> {
        self.user_data(json!({
            "e": "ACCOUNT_UPDATE", "E": ms, "T": ms,
            "a": { "m": reason, "B": [{ "a": "USDC", "wb": wallet, "cw": wallet, "bc": change }], "P": [] }
        }), receive_ns)
    }

    /// A reconciliation through the production path (`Session::recover`,
    /// `reconcile::snapshot`, `Event::Reconciliation`) that overlaps every
    /// private source the Core has seen (the recovery's own cursor rule,
    /// `auto_recovery::private_cursors`): complete orders, fills and cash,
    /// the venue `position` (lots) and `equivalent_cash` (money atoms),
    /// with no venue orders. When they agree with the ledger the report
    /// has no issues and the position is confirmed.
    pub(crate) fn reconcile_private(&mut self, started_ns: u64, completed_ns: u64, position: i64, equivalent_cash: i128) -> RigResult<mm_core::recovery::Report> {
        let watermarks: std::collections::BTreeMap<String, u64> = self.engine.state().source_sequences.iter()
            .filter(|(source, _)| source.starts_with("private/") && source.as_str() != "private/history")
            .map(|(source, (sequence, _))| (source.clone(), *sequence))
            .collect();
        let coverage = crate::reconcile::Coverage {
            started_ns, completed_ns, private_watermarks: watermarks,
            fills_complete: true, fill_history_ms: None, cash_complete: true, cash_history: None,
            orders_complete: true, equivalent_cash, equivalent_cash_tolerance: 0, position,
            evidence_hashes: vec![crate::hash(b"engine rig reconciliation")],
        };
        Ok(self.session.recover(&mut self.engine, coverage, &[])?)
    }
}

impl Rig {
    /// The venue's client order id of Core order `order_id` (the id the
    /// Core's send carries, `Binding::client_id`).
    pub(crate) fn client_id(&self, order_id: u64) -> RigResult<String> {
        Ok(self.session.binding.client_id(order_id)?)
    }

    /// One `ORDER_TRADE_UPDATE` of a Core order through the production
    /// private path: `execution` ("NEW", "TRADE", "CANCELED", …) and
    /// `status` ("NEW", "PARTIALLY_FILLED", "FILLED", …), total quantity
    /// `quantity` and cumulative `filled` (decimal text in the venue's
    /// units), and for a TRADE its execution: trade id, last quantity, last
    /// price and, when the venue reported it, its fee (`None`: no `n`, the
    /// fee comes later).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn order_update(
        &mut self, ms: u64, order_id: u64, exchange_order_id: u64, side: &str, price: &str, quantity: &str,
        filled: &str, execution: &str, status: &str, trade: Option<(u64, &str, &str, Option<&str>)>, receive_ns: u64,
    ) -> RigResult<u64> {
        let mut order = json!({
            "s": SYMBOL, "c": self.client_id(order_id)?, "S": side, "o": "LIMIT", "f": "GTX",
            "q": quantity, "p": price, "ap": "0", "sp": "0", "x": execution, "X": status,
            "i": exchange_order_id, "l": "0", "z": filled, "L": "0", "T": ms, "t": 0,
            "b": "0", "a": "0", "m": true, "R": false, "wt": "CONTRACT_PRICE", "ot": "LIMIT",
            "ps": "BOTH", "cp": false, "rp": "0", "pP": false, "si": 0, "ss": 0, "V": "NONE", "pm": "NONE", "gtd": 0,
        });
        if let Some((trade_id, last_quantity, last_price, fee)) = trade {
            order["t"] = json!(trade_id);
            order["l"] = json!(last_quantity);
            order["L"] = json!(last_price);
            if let Some(fee) = fee {
                order["n"] = json!(fee);
                order["N"] = json!("USDC");
            }
        }
        self.user_data(json!({ "e": "ORDER_TRADE_UPDATE", "E": ms, "T": ms, "o": order }), receive_ns)
    }

    /// One `TRADE_LITE` of a Core order's execution: the fill without its
    /// fee (`Ledger::trade` books the position; the fee is added once by
    /// the full `ORDER_TRADE_UPDATE` of the same trade id).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn trade_lite(
        &mut self, ms: u64, order_id: u64, exchange_order_id: u64, side: &str, last_quantity: &str,
        last_price: &str, trade_id: u64, receive_ns: u64,
    ) -> RigResult<u64> {
        self.user_data(json!({
            "e": "TRADE_LITE", "E": ms, "T": ms, "s": SYMBOL, "q": last_quantity, "p": "0", "m": true,
            "c": self.client_id(order_id)?, "S": side, "L": last_price, "l": last_quantity,
            "t": trade_id, "i": exchange_order_id,
        }), receive_ns)
    }
}

/// A rig the test quoting model can quote in (#406): T ten minutes
/// after the cut and T_g five after it, before the next Funding
/// settlement; an operating authorization with no risk, request or
/// capital price; 10 000 USDC of account equity (at 1× leverage one lot
/// at the 101 Mark needs 101 of margin, so the funded lattice is not
/// flat); the quoting model
/// (`Model::test_quoting`) installed; its Official Mark evidence with
/// the quoting price response (`PriceResponse::test_quoting`) and one
/// receipt pair over the market cut; and the release solved from it,
/// published by `State::control_snapshot` and installed. Returns the
/// rig, the model and the decision clock.
pub(crate) fn quoting_rig(name: &str) -> RigResult<(Rig, std::sync::Arc<mm_core::control::model::Model>, u64)> {
    quoting_rig_with(name, |_| {})
}

/// Positive-flow counterexample for transport tests requiring real
/// Attempt records. No plan is supplied. The live reader can still Wait.
pub(crate) fn active_quoting_rig(name: &str) -> RigResult<(Rig, std::sync::Arc<mm_core::control::model::Model>, u64)> {
    market_rig(name, |_| {}, true, true)
}

/// `quoting_rig` under an adjusted authorization (`edit` runs on the
/// quoting rig's mandate before the rig is built: an operating stress, a
/// capital basis, …).
pub(crate) fn quoting_rig_with(
    name: &str, edit: impl FnOnce(&mut mm_core::risk::RiskMandate),
) -> RigResult<(Rig, std::sync::Arc<mm_core::control::model::Model>, u64)> {
    quoting_rig_configured(name, edit, true)
}

/// Same official costs with or without a counter baseline.
pub(crate) fn quoting_rig_configured(
    name: &str, edit: impl FnOnce(&mut mm_core::risk::RiskMandate), observe_counters: bool,
) -> RigResult<(Rig, std::sync::Arc<mm_core::control::model::Model>, u64)> {
    market_rig(name, edit, observe_counters, false)
}

// Independent synthetic stress case, never fitted to the real tape.
// Both regimes use the same account, book, costs, control and risk checks.
fn market_rig(
    name: &str, edit: impl FnOnce(&mut mm_core::risk::RiskMandate), observe_counters: bool, busy: bool,
) -> RigResult<(Rig, std::sync::Arc<mm_core::control::model::Model>, u64)> {
    market_rig_at(name, edit, observe_counters, busy, None, 0)
}

fn market_rig_at(
    name: &str, edit: impl FnOnce(&mut mm_core::risk::RiskMandate), observe_counters: bool, busy: bool,
    archive_touch: Option<[i64; 4]>, taker_millibp: i64,
) -> RigResult<(Rig, std::sync::Arc<mm_core::control::model::Model>, u64)> {
    let mut mandate = mandate();
    mandate.operating = Some(mm_core::risk::OperatingAuthorization {});
    edit(&mut mandate);
    let mut config = config_with(mandate)?;
    config.contract.fee_schedule.as_mut().ok_or("missing rig schedule")?.taker_fee_millibp = taker_millibp;
    // Use the same dimensions as the exchangeInfo reply and the WS pool.
    use mm_core::request_budget::{Limit, ManagedRequests};
    let mut limits = crate::binance_request_load::parse_limits(&Rig::exchange_info())?;
    let ws = "ws-fapi-used-weight-1m";
    limits.insert(ws.into(), Limit { window_ms: 60_000, capacity: 2400 });
    let rest = "x-mbx-used-weight-1m";
    let mut costs = std::collections::BTreeMap::new();
    for kind in ["place", "amend", "reduce"] {
        costs.insert(kind.into(), limits.keys().filter(|k| k.starts_with("x-mbx-order-count-"))
            .map(|k| (k.clone(), 1)).collect());
    }
    for (kind, pool, cost) in [("deadman", rest, 10), ("public_read", rest, 20), ("listen_key", rest, 1),
        ("ws_connect", rest, 1), ("ws_message", rest, 1), ("query", rest, 1), ("ws_cancel", ws, 1), ("ws_command_handshake", ws, 5), ("ws_command_logon", ws, 2),
        ("ws_order_status", ws, 1), ("ws_account_read", ws, 5)] {
        costs.insert(kind.into(), [(pool.into(), cost)].into());
    }
    costs.insert("cancel".into(), [(rest.into(), 1), (ws.into(), 1)].into());
    config.requests = ManagedRequests::new(1, limits, costs)?;
    let (mark, equity) = if let Some([bid, _, ask, _]) = archive_touch {
        config.contract.limits.max_price = 1_000_000;
        ((bid + ask) / 2, 10_000_000)
    } else { (101, 10_000) };
    let mut rig = Rig::with_config(name, config)?;
    rig.archive_touch = archive_touch;
    let now = rig.standard_market()?;
    // Where this chain can turn Unknown, by the code (not run):
    // - `funding_horizon_from_facts` needs the settled Funding history
    //   (committed below) and, for a settlement before T_g, a Learner
    //   prediction of its cash; with none, the next settlement (an hour
    //   after the cut) must lie after T_g;
    // - the conditional price response must cover T − cut
    //  (`PriceResponse::maximum_seconds`, the learner's fixture);
    // - `local_continuation_from_facts`: a flat funded lattice gives the
    //   exact settled flat policy (no release, the decision Keeps);
    // - `release_from_facts`: any law of `Model::test_quoting` a row
    //   needs and finds Unknown leaves that row unavailable;
    // - `decide`: Keep when no plan has a positive certified B.
    rig.cash(MARKET_MS + 50, "DEPOSIT", &equity.to_string(), &equity.to_string(), now + 1_000_000)?;
    // The deposit moves the ledger's cash (`Ledger::cash_flow`); the
    // venue's equivalent cash is reconciled against it.
    let cash = rig.engine.state().ledger.cash_product_atoms;
    rig.reconcile_private(now + 2_000_000, now + 3_000_000, 0, cash)?;
    rig.funding_history(MARKET_MS - 86_400_000, MARKET_MS, &[
        (MARKET_MS - 57_600_000, "0.0001", "100"), (MARKET_MS - 28_800_000, "0.0001", "101"),
    ], now + 3_500_000)?;
    let at = now + 4_000_000;
    rig.account_health(at, 60_000_000_000, mark, equity, equity, None)?;
    let state = rig.engine.state();
    let costs = crate::binance_request_load::standing_reserve(&state.config, &state.requests, 2)?;
    let time = accounting_at(at);
    let counters = state.requests.budget.limits.iter().map(|(key, limit)| mm_core::request_budget::CounterSnapshot {
        dimension: key.clone(), window_start_ms: time.lower_ms / limit.window_ms * limit.window_ms, used: 0,
    }).collect();
    rig.engine.apply(mm_core::engine::Event::ProtectRequests { costs })?;
    if observe_counters { rig.engine.apply(mm_core::engine::Event::RequestCounters { time, counters })?; }
    rig.session.refresh_health(&mut rig.engine, at)?;
    if observe_counters {
        // Simulate the venue renewal through the production request ledger
        // and generation checks. No exchange connection in an offline rig.
        let countdown_ms = rig.engine.state().config.safety_policy.countdown_ms;
        let id = rig.engine.state().last_service_id + 1;
        rig.engine.apply(mm_core::engine::Event::ServiceAttempt(mm_core::service::Attempt {
            id, kind: mm_core::service::Kind::Deadman, now_ns: at, accounting_time: time,
            request_hash: mm_core::joint::controller::fingerprint(&(SYMBOL, countdown_ms, id))?,
        }))?;
        rig.engine.apply(mm_core::engine::Event::ServiceRenewed {
            id, now_ns: at, countdown_ms,
            evidence_hash: mm_core::joint::controller::fingerprint(&(id, countdown_ms))?,
        })?;
    }
    let (sequence, chain_sha256) = rig.engine.committed_watermark();
    let through = mm_core::control::model::Watermark { sequence, chain_sha256 };
    let state = rig.engine.state();
    let contract_sha256 = mm_core::joint::controller::fingerprint(&state.config.contract)?;
    let expires_ns = RIG_MODEL_END_NS;
    let units = *state.config.contract.units();
    let mut model = mm_core::control::model::Model::test_quoting(
        contract_sha256, &state.config.contract.identity.instrument, 1, expires_ns, through.clone(), units.tick, units.lot,
    )?;
    if busy {
        for channel in &mut model.market.parameters.channels {
            channel.cap = 300.0;
            channel.mark_scale = 10.0;
            channel.marks.bins[0].lower = 10;
            channel.marks.bins[0].upper = 10;
            channel.marks.tail_start = 11;
        }
        let hash = mm_core::joint::controller::fingerprint(&model.market.parameters)?;
        model.market.parameters_sha256 = hash.clone();
        model.market.conditional_exposure.parameters_sha256 = hash;
    }
    model.market.prehistory_cut = Some(crate::model_lifecycle::learner::prehistory_cut(
        &model.market, &through, at,
    )?);
    let model = std::sync::Arc::new(model);
    let hash = mm_core::journal::parse_hex(&through.chain_sha256).ok_or("invalid rig watermark")?;
    let memory_cut = rig.engine.state_sequence_at(through.sequence, &hash).ok_or("missing durable memory cut")?;
    rig.engine.install_model(&mm_core::engine::Encoded::of(std::sync::Arc::clone(&model))?, at, Some(memory_cut))?;
    let release_start = std::time::Instant::now();
    rig.release_start = Some(release_start);
    let (continuation, solve, _, through) = solve_quoting_release(&rig, &model, None)?;
    rig.initial_solve = solve;
    let continuation = std::sync::Arc::new(continuation);
    let state = rig.engine.state();
    let snapshot = state.control_snapshot(&model, continuation, through)?;
    let clock = state.clock_ns;
    let encode_start = std::time::Instant::now();
    let encoded = mm_core::engine::Encoded::of(std::sync::Arc::new(snapshot))?;
    let install = if std::env::var_os("MM_TEST_WALL_CLOCK").is_some() && name == "busy" {
        clock + release_start.elapsed().as_nanos() as u64
    } else { clock };
    let install_start = std::time::Instant::now();
    rig.engine.install_control(&encoded, install)?;
    eprintln!("encode_ns={} install_commit_ns={}", (install_start - encode_start).as_nanos(), install_start.elapsed().as_nanos());
    Ok((rig, model, clock))
}

/// The quoting rig's Value release solved at the rig's committed cut
/// (`State::local_continuation_from_facts`): its Official Mark evidence
/// with the quoting price response over T − cut and one receipt pair, the
/// Funding horizon and the release in
/// force offered for reuse (`incumbent`). Returns the continuation, the
/// solve its table came from, how the incumbent was refreshed and the cut.
#[allow(clippy::type_complexity)]
pub(crate) fn solve_quoting_release(
    rig: &Rig, model: &mm_core::control::model::Model,
    incumbent: Option<mm_core::engine::IncumbentRelease<'_>>,
) -> RigResult<(
    mm_core::control::snapshot::LocalContinuation, Option<mm_core::engine::ReleaseSolve>,
    Option<mm_core::engine::RefreshOutcome>, mm_core::control::model::Watermark,
)> {
    let (sequence, chain_sha256) = rig.engine.committed_watermark();
    let through = mm_core::control::model::Watermark { sequence, chain_sha256 };
    let state = rig.engine.state();
    let units = *state.config.contract.units();
    let funding = state.funding_horizon_from_facts(model, &through, &[]);
    let expires_ns = funding.as_ref().map_err(Clone::clone)?.operating_end_ns;
    let mark = state.official_mark.as_ref().ok_or("no Official Mark")?;
    let exact = mark.exact_atoms()?;
    let mark_evidence = mm_core::control::mark_risk::OfficialMarkRiskEvidence {
        through: through.clone(),
        conditional_law_sha256: mm_core::joint::controller::fingerprint(&("rig quoting Mark law", &model.market.parameters_sha256))?,
        future_domain_evidence_sha256: mm_core::joint::controller::fingerprint(&("rig quoting Mark domain", expires_ns))?,
        market_parameters_sha256: model.market.parameters_sha256.clone(),
        tick_atoms: units.tick,
        valid_from_ns: state.clock_ns,
        operating_end_ns: expires_ns,
        mark_updates: {
            let pair = mm_core::control::mark_risk::MarkReceiptPair {
                sequences: [1, through.sequence],
                receive_ns: [mark.receive_ns, state.clock_ns],
                exact_atoms: [exact, exact],
                closing_bbo_atoms: Some(rig.archive_touch.map_or([100, 102], |[b, _, a, _]| [b, a])),
            };
            Some(mm_core::control::mark_risk::MarkUpdateStatistics {
                weight: 1.0, seconds: pair.seconds(), bases: vec![(pair.basis()?.ok_or("rig basis")?, 1.0)],
                without_basis: 0.0, forgetting_per_second: 0.0, through_sequence: through.sequence,
            })
        },
        price_response: Some({
            let mut law = mm_core::joint::response::PriceResponse::test_quoting(
                model.market.parameters_sha256.clone(), expires_ns.saturating_sub(state.clock_ns) as f64 / 1e9,
            )?;
            let lots = model.market.parameters.channels[0].marks.bins[0].upper;
            for class in law.classes.iter_mut().flatten() { class.mean_lots = lots as f64; }
            for class in law.joint_classes.iter_mut().flatten() {
                class.total_upper_lots = Some(lots);
                class.ordinary_upper_lots = Some(lots);
                class.aligned_marks[0].0.total_lots = lots;
                class.aligned_marks[0].0.ordinary_lots = Some(lots);
            }
            law
        }),
        price_response_unavailable: None,
    };

    // The Tokyo host ceiling is a bound on cumulative solver admissions
    // in this fixture. This is not process RSS or host isolation.
    const SOLVER_BYTES: u64 = 1_998_577_664;
    thread_local! { static AVAILABLE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) }; }
    let inputs = mm_core::control::snapshot::ContinuationInputs {
        publication_reserve_ns: 0,
        memory_headroom: Some(|| Some(AVAILABLE.get())),
        official_mark: Ok(mark_evidence),
        funding,
        solver: mm_core::control::snapshot::ContinuationSolverSettings::for_review()?,
    };
    AVAILABLE.set(SOLVER_BYTES);
    let started = std::time::Instant::now();
    let (continuation, solve, refresh) = state.local_continuation_from_facts(
        model, state.clock_ns, &through, inputs, std::time::Instant::now(), |n| {
            AVAILABLE.set(AVAILABLE.get().checked_sub(n as u64).ok_or("rig solver memory exhausted")?);
            Ok(())
        }, |n| {
            let left = AVAILABLE.get().checked_add(n).expect("scratch return overflow");
            assert!(left <= SOLVER_BYTES, "double scratch release");
            AVAILABLE.set(left);
        }, incumbent,
    )?;
    eprintln!("release elapsed_ns={} admitted_bytes={} {:?}", started.elapsed().as_nanos(),
        SOLVER_BYTES - AVAILABLE.get(), solve.as_ref().map(|s| s.metrics()));
    Ok((continuation, solve, refresh, through))
}

/// The venue accounting time of a send at rig clock `now`: the measured
/// server time of the market cut carried forward on the rig clock.
pub(crate) fn accounting_at(now: u64) -> mm_core::request_budget::TimeRange {
    mm_core::request_budget::TimeRange {
        lower_ms: MARKET_MS + 40 + (now - MARKET_READY_NS) / 1_000_000,
        upper_ms: MARKET_MS + 44 + (now - MARKET_READY_NS) / 1_000_000,
    }
}

/// The decision at the rig's current cut, committed, and the Attempts of
/// the commands it prepares (`Engine::take_command`, the Core's durable
/// send boundary): (record, the Post commands' (command id, order id,
/// side text, price ticks, lots)).
#[allow(clippy::type_complexity)]
pub(crate) fn decide_and_attempt(rig: &mut Rig, now: u64) -> RigResult<(std::sync::Arc<mm_core::engine::DecisionRecord>, Vec<(u64, u64, &'static str, i64, i64)>)> {
    decide_with_clock(rig, || now)
}

#[allow(clippy::type_complexity)]
fn decide_with_clock(rig: &mut Rig, clock: impl Fn() -> u64) -> RigResult<(std::sync::Arc<mm_core::engine::DecisionRecord>, Vec<(u64, u64, &'static str, i64, i64)>)> {
    let started = std::time::Instant::now();
    let (state, cut) = rig.engine.shared_cut()?;
    let record = std::sync::Arc::new(state.decide(clock(), cut, |_| Ok(()))?);
    let decided = std::time::Instant::now();
    let encoded = mm_core::engine::Encoded::of(std::sync::Arc::clone(&record))?;
    rig.engine.commit_decision(&encoded, clock())?;
    let _ = rig.engine.take_journal_fsync_ns();
    let committed = std::time::Instant::now();
    let asynchronous = std::env::var_os("MM_TEST_ASYNC_ATTEMPT").is_some();
    let mut last_sequence = None;
    let mut posts = Vec::new();
    for command in &record.plan.commands {
        let now = clock();
        let attempt = if asynchronous {
            rig.engine.stage_command_attempt(command.id, now, accounting_at(now)).map(Some)
        } else {
            rig.engine.take_command(command.id, now, accounting_at(now)).map(|_| None)
        };
        last_sequence = attempt.map_err(|error| {
            let state = rig.engine.state();
            let intent = state.commands.get(&command.id).map(|i| {
                (i.status, i.expires_ns, i.rule_version)
            });
            let rules = state.config.contract.identity.rules_version;
            let syncs = rig.engine.take_journal_fsync_ns();
            format!("{error}, id={} async={asynchronous} now={now} (status, expiry, rule)={intent:?} rules={rules} decision_commit_ns={} attempts_ns={} completed_write_sync_ns={syncs:?}",
                command.id, (committed-decided).as_nanos(), committed.elapsed().as_nanos())
        })?;
        if let mm_core::joint::control::Action::Post { key, side, price, lots } = command.action {
            posts.push((command.id, key.id, if side > 0 { "BUY" } else { "SELL" }, price, lots));
        }
    }
    let staged = std::time::Instant::now();
    if let Some(last) = last_sequence {
        // A contiguous durable prefix covers every earlier attempt. Do
        // not expose any command before the WAL worker has confirmed it.
        rig.engine.commit_pending()?;
        assert!(rig.engine.command_attempt_durable(last)?);
    }
    let durable = std::time::Instant::now();
    let syncs = rig.engine.take_journal_fsync_ns();
    eprintln!("attempt_stage_ns={} attempt_wait_ns={} attempt_write_sync_ns={} attempt_sync_count={}",
        (staged - committed).as_nanos(), (durable - staged).as_nanos(),
        syncs.iter().sum::<u64>(), syncs.len());
    eprintln!("decision_compute_ns={} decision_commit_ns={} attempts_ns={}",
        (decided - started).as_nanos(), (committed - decided).as_nanos(), committed.elapsed().as_nanos());
    Ok((record, posts))
}


impl Rig {
    /// The venue's settled Funding history through the production path:
    /// one `/fapi/v1/fundingRate` page read by the recovery's pager
    /// (`binance_history::FundingPager`) and committed as AutoRecovery
    /// commits it (`Fact::FundingHistory` in an evidence frame of
    /// `auto_recovery::CHECKPOINT_SOURCE`). `rows`: (fundingTime ms, rate,
    /// Mark) of Regular settlements, ascending, inside [since_ms, before_ms].
    pub(crate) fn funding_history(
        &mut self, since_ms: u64, before_ms: u64, rows: &[(u64, &str, &str)], receive_ns: u64,
    ) -> RigResult<u64> {
        let mut pager = crate::binance_history::FundingPager::new(SYMBOL.into(), since_ms, before_ms)?;
        let body = serde_json::to_vec(&rows.iter().map(|&(time, rate, mark)| json!({
            "symbol": SYMBOL, "fundingTime": time, "fundingRate": rate, "markPrice": mark, "rateType": "Regular",
        })).collect::<Vec<_>>())?;
        pager.accept(&crate::rest::Response {
            complete: true, status: 200, body, retry_after_seconds: None, counters: Default::default(), derived: None,
        })?;
        let binding = self.binding().clone();
        Ok(self.engine.apply(mm_core::engine::Event::EvidenceFrame(std::sync::Arc::new(mm_core::input::Frame {
            epoch: 1,
            run_id: binding.deployment.clone(),
            identity: binding.contract.identity.clone(),
            source: crate::auto_recovery::CHECKPOINT_SOURCE.into(),
            sequence: before_ms,
            receive_ns,
            wall_time_ns: 0,
            exchange_time_ns: None,
            evidence_hash: crate::hash(format!("rig funding history {since_ms} {before_ms}").as_bytes()),
            facts: vec![mm_core::input::Fact::FundingHistory(pager.history())],
        })))?)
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
    /// An account read then commits on that cut, after a complete account
    /// reconciliation (health never bypasses one).
    #[test]
    fn venue_messages_through_the_session_form_a_valid_book() -> RigResult {
        let mut rig = Rig::new("book")?;
        assert!(rig.engine.state().book.invalid.is_some());
        let now = rig.standard_market()?;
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
        let refused = rig.account_health(now + 1_000_000, 1_000_000_000, 101, 50, 50, None)
            .err().ok_or("health committed without a reconciliation")?;
        assert!(refused.to_string().contains("reconciliation"), "{refused}");
        // A deposit opens the private source the reconciliation overlaps.
        rig.cash(MARKET_MS + 50, "DEPOSIT", "50", "50", now + 1_500_000)?;
        let cash = rig.engine.state().ledger.cash_product_atoms;
        rig.reconcile_private(now + 2_000_000, now + 3_000_000, 0, cash)?;
        rig.account_health(now + 4_000_000, 1_000_000_000, 101, 50, 50, None)?;
        let health = rig.engine.state().health.as_ref().ok_or("no account fact")?;
        assert_eq!((health.equity, health.reconciled_position, health.facts_version), (50, 0, 1));
        Ok(())
    }

    /// Private evidence through the production private path: a Funding
    /// cash event is committed from its user data message, its private
    /// source is then a cursor the reconciliation overlaps, and the
    /// reconciliation commits as `Event::Reconciliation`.
    #[test]
    fn private_cash_and_reconciliation_through_the_session() -> RigResult {
        let mut rig = Rig::with_mandate("private", mandate())?;
        let now = rig.standard_market()?;
        rig.cash(MARKET_MS + 50, "FUNDING_FEE", "100.01", "0.01", now + 1_000_000)?;
        assert!(rig.engine.state().source_sequences.keys().any(|source| source.starts_with("private/")));
        let report = rig.reconcile_private(now + 2_000_000, now + 3_000_000, 0, 0)?;
        assert_eq!(rig.engine.state().recovery.as_ref().map(|recovery| recovery.issues.clone()), Some(report.issues));
        Ok(())
    }

    /// The flat account of the release chain: the standard market, a cash
    /// event so a private source exists, a clean reconciliation of a flat,
    /// cashless position, and an account read with nothing to fund.
    fn flat_release_rig(name: &str) -> RigResult<(Rig, u64)> {
        flat_release_rig_with(name, |_| {})
    }

    fn flat_release_rig_with(name: &str, adjust: impl FnOnce(&mut Config)) -> RigResult<(Rig, u64)> {
        account_rig_with(name, 0, adjust)
    }

    /// The flat account holding `deposit` USDC of reconciled wealth. A
    /// cashless account (`flat_release_rig`) has no funded inventory beyond
    /// 0 (the exact settled flat policy) and no positive wealth to scale
    /// the utility u(C/W): its decisions are Unknown. A decision read needs
    /// positive wealth, and then a funded lattice whose release needs the
    /// Official Mark and Funding evidence (`quoting_rig`).
    fn account_rig_with(name: &str, deposit: i128, adjust: impl FnOnce(&mut Config)) -> RigResult<(Rig, u64)> {
        let mut mandate = mandate();
        mandate.operating = Some(mm_core::risk::OperatingAuthorization {});
        let mut config = config_with(mandate)?;
        adjust(&mut config);
        let mut rig = Rig::with_config(name, config)?;
        let now = rig.standard_market()?;
        let text = deposit.to_string();
        rig.cash(MARKET_MS + 50, "DEPOSIT", &text, &text, now + 1_000_000)?;
        let cash = rig.engine.state().ledger.cash_product_atoms;
        rig.reconcile_private(now + 2_000_000, now + 3_000_000, 0, cash)?;
        rig.account_health(now + 4_000_000, 10_000_000_000, 101, deposit, deposit, None)?;
        Ok((rig, now + 4_000_000))
    }

    /// The model of the release chain at the committed cut, installed.
    fn install_test_model(rig: &mut Rig, now: u64) -> RigResult<std::sync::Arc<mm_core::control::model::Model>> {
        install_test_model_with(rig, now, |_| {})
    }

    fn install_test_model_with(
        rig: &mut Rig, now: u64, adjust: impl FnOnce(&mut mm_core::control::model::Model),
    ) -> RigResult<std::sync::Arc<mm_core::control::model::Model>> {
        let (sequence, chain_sha256) = rig.engine.committed_watermark();
        let through = mm_core::control::model::Watermark { sequence, chain_sha256 };
        let state = rig.engine.state();
        let contract_sha256 = mm_core::joint::controller::fingerprint(&state.config.contract)?;
        let expires_ns = RIG_MODEL_END_NS;
        let mut model = mm_core::control::model::Model::test_minimal(contract_sha256, &state.config.contract.identity.instrument, 1, expires_ns, through)?;
        adjust(&mut model);
        model.validate()?;
        let model = std::sync::Arc::new(model);
        rig.engine.install_model(&mm_core::engine::Encoded::of(std::sync::Arc::clone(&model))?, now, None)?;
        Ok(model)
    }

    /// The Value release of the installed model at the current cut: the
    /// continuation `local_continuation_from_facts` solves (the exact
    /// settled flat policy here) and the snapshot `State::control_snapshot`
    /// publishes from it.
    fn release_at(
        rig: &Rig, model: &mm_core::control::model::Model,
    ) -> RigResult<(std::sync::Arc<mm_core::control::snapshot::LocalContinuation>, mm_core::control::snapshot::ControlSnapshot)> {
        let (sequence, chain_sha256) = rig.engine.committed_watermark();
        let through = mm_core::control::model::Watermark { sequence, chain_sha256 };
        let state = rig.engine.state();
        let inputs = mm_core::control::snapshot::ContinuationInputs {
            publication_reserve_ns: 0,
        memory_headroom: None,
            official_mark: Err("flat: not read".into()),
            funding: Err("flat: not read".into()),
            solver: mm_core::control::snapshot::ContinuationSolverSettings::for_review()?,
        };
        let continuation = std::sync::Arc::new(state.local_continuation_from_facts(
            model, state.clock_ns, &through, inputs, std::time::Instant::now(), |_| Ok(()), |_| {}, None,
        )?.0);
        let snapshot = state.control_snapshot(model, std::sync::Arc::clone(&continuation), through)?;
        Ok((continuation, snapshot))
    }

    /// Learner release → snapshot → Core install → the one compatible
    /// release a decision reads: the snapshot built by `State::control_snapshot`
    /// from the continuation solved for the installed model is accepted by
    /// `InstallControl` on the same state and is then the applicable
    /// control of that model.
    #[test]
    fn a_value_release_is_published_and_read_as_the_compatible_release() -> RigResult {
        let (mut rig, now) = flat_release_rig("release")?;
        let model = install_test_model(&mut rig, now)?;
        let (_, snapshot) = release_at(&rig, &model)?;
        assert_eq!(snapshot.schema_version, mm_core::control::snapshot::SNAPSHOT_SCHEMA_VERSION);
        assert_eq!(snapshot.model_sha256, model.sha256()?);
        let encoded = mm_core::engine::Encoded::of(std::sync::Arc::new(snapshot))?;
        rig.engine.install_control(&encoded, now)?;
        let state = rig.engine.state();
        let installed = state.applicable_installed_control(state.clock_ns)?;
        assert_eq!(installed.sha256()?, encoded.value().sha256()?);
        assert_eq!(installed.model_sha256.as_str(), model.sha256()?.as_str());
        Ok(())
    }

    /// A continuation that values another authorized end than its model is
    /// not published: Err, never a snapshot.
    #[test]
    fn a_release_with_another_operating_end_is_refused() -> RigResult {
        let (mut rig, now) = flat_release_rig("end")?;
        let model = install_test_model(&mut rig, now)?;
        let (continuation, _) = release_at(&rig, &model)?;
        let mut other = (*continuation).clone();
        other.operating_end_ns -= 1;
        let (sequence, chain_sha256) = rig.engine.committed_watermark();
        let state = rig.engine.state();
        let refused = state.control_snapshot(
            &model, std::sync::Arc::new(other), mm_core::control::model::Watermark { sequence, chain_sha256 },
        );
        let reason = refused.err().ok_or("a release with another operating end was published")?;
        assert_eq!(reason.to_string(), "invalid local continuation evidence");
        Ok(())
    }

    /// Renewal: a release built at a later cut is published later and
    /// replaces the incumbent on install. (Whether to build, and whether a
    /// refused build keeps the incumbent, is the Learner's decision,
    /// `snapshot::next_publication`, tested on its own.)
    #[test]
    fn a_renewed_release_is_published_later_and_replaces_the_incumbent() -> RigResult {
        let (mut rig, now) = flat_release_rig("renewal")?;
        let model = install_test_model(&mut rig, now)?;
        let (_, first) = release_at(&rig, &model)?;
        let first = mm_core::engine::Encoded::of(std::sync::Arc::new(first))?;
        rig.engine.install_control(&first, now)?;
        // A later cut: a fresh account read.
        let later = now + 1_000_000_000;
        rig.account_health(later, 10_000_000_000, 101, 0, 0, None)?;
        let (_, renewed) = release_at(&rig, &model)?;
        assert!(renewed.published_at_ns > first.value().published_at_ns);
        assert_eq!(rig.engine.state().applicable_installed_control(later)?.sha256()?, first.value().sha256()?);
        let renewed = mm_core::engine::Encoded::of(std::sync::Arc::new(renewed))?;
        rig.engine.install_control(&renewed, later)?;
        assert_eq!(rig.engine.state().applicable_installed_control(later)?.sha256()?, renewed.value().sha256()?);
        Ok(())
    }

    /// The decision's market applicability is the earliest per-source
    /// validity it read (the Mark's publication continuity, depth transport
    /// health): Core reads the market at `until − 1` and refuses it at
    /// `until`.
    #[test]
    fn market_applicability_ends_at_the_earliest_source_validity() -> RigResult {
        let (mut rig, now) = account_rig_with("freshness", 10_000, |_| {})?;
        install_test_model(&mut rig, now)?;
        let state = rig.engine.state();
        let mark = state.current_mark_until_ns(now).ok_or("no current Mark deadline")?;
        let depth = state.current_depth_until_ns(now).ok_or("no depth health")?;
        let until = state.market_applicable_until_ns(now);
        assert_eq!(until, depth.min(mark));
        assert!(state.control_inputs(until - 1).is_ok());
        let stale = state.control_inputs(until).err().ok_or("a stale market was read")?;
        assert!(stale.to_string().contains("freshness"), "{stale}");
        Ok(())
    }

    /// A missing observation gives every charged dimension zero
    /// spendable capacity. Keep remains readable without a command.
    #[test]
    fn missing_counters_never_authorize_an_economic_command() -> RigResult {
        let (rig, _, now) = quoting_rig_configured("windows", |_| {}, false)?;
        let (state, cut) = rig.engine.shared_cut()?;
        let windows = state.requests.budget.window_states(|_| true)?;
        assert!(!windows.is_empty() && windows.iter().all(|w| w.remaining == 0));
        let record = state.decide(now, cut, |_| Ok(()))?;
        assert!(record.plan.commands.is_empty() && record.certificate.is_none());
        assert!(record.decision.live_scan.is_some_and(|scan| scan.plans_quota_refused > 0));
        Ok(())
    }

    #[test]
    fn expired_second_attempt_cannot_follow_a_slow_first_write() -> RigResult {
        let (mut rig, _, now) = active_quoting_rig("attempt-expiry")?;
        let (state, cut) = rig.engine.shared_cut()?;
        let decision = std::sync::Arc::new(state.decide(now, cut, |_| Ok(()))?);
        assert_eq!(decision.plan.commands.len(), 2);
        let first = decision.plan.commands[0].id;
        let second = decision.plan.commands[1].id;
        rig.engine.commit_decision(&mm_core::engine::Encoded::of(decision)?, now)?;
        rig.engine.take_command(first, now, accounting_at(now))?;
        let expiry = rig.engine.state().commands[&second].expires_ns;
        let before = rig.engine.wal_sequence();
        let result = rig.engine.take_command(second, expiry, accounting_at(expiry));
        assert_eq!(result.unwrap_err(), "stale or already attempted intent");
        assert_eq!(rig.engine.wal_sequence(), before);
        assert_eq!(rig.engine.state().commands[&second].status, mm_core::engine::CommandStatus::Prepared);
        assert!(rig.engine.state().attempt_still_admissible(first, expiry).is_err());
        Ok(())
    }

    #[test]
    fn busy_flow_reconciles_and_requotes() -> RigResult {
        let (mut rig, model, now) = active_quoting_rig("busy")?;
        // In measured mode neither numerical work nor WAL latency is free.
        // Exchange events are still synthetic. Never retry an expired send.
        let measured = std::env::var_os("MM_TEST_WALL_CLOCK").is_some();
        let start = rig.release_start.ok_or("missing release clock")?;
        let clock = |base: u64, started: std::time::Instant| move || {
            base + if measured { started.elapsed().as_nanos() as u64 } else { 0 }
        };
        let first_clock = clock(now, start);
        let first = rig.engine.state().control.as_ref().ok_or("no first control")?.clone();
        let opening = rig.engine.state().ledger.cash_product_atoms;
        let account = rig.engine.state().health.as_ref().ok_or("missing opening account")?;
        let (equity, free) = (account.equity, account.free_margin);
        let (record, posts) = decide_with_clock(&mut rig, first_clock)?;
        assert!(record.decision.advantage.is_some_and(|bound| bound.lower_bound > 0.0));
        assert_eq!(posts.len(), 2);
        for &(command_id, ..) in &posts {
            let now = first_clock();
            rig.engine.state().attempt_still_admissible(command_id, now)?;
            rig.engine.apply(mm_core::engine::Event::Sent { command_id, sent_ns: now })?;
        }
        let delay = first_clock() - now;
        eprintln!("first_through_send_ns={delay}");
        let now = now + delay;
        let mut expected = opening;
        for (i, &(_, order, side, price, lots)) in posts.iter().enumerate() {
            let id = 9001 + i as u64;
            let trade = 77 + i as u64;
            let ms = MARKET_MS + 60 + delay / 1_000_000 + 3 * i as u64;
            let t = now + 3_000_000 * i as u64;
            let (p, q) = (price.to_string(), lots.to_string());
            rig.order_update(ms, order, id, side, &p, &q, "0", "NEW", "NEW", None, t+1_000_000)?;
            rig.trade_lite(ms+1, order, id, side, &q, &p, trade, t+2_000_000)?;
            assert!(rig.engine.state().ledger.missing_fees() > 0);
            expected += i128::from(price)*i128::from(lots)*if side=="BUY" { -1 } else { 1 };
            rig.order_update(ms+1, order, id, side, &p, &q, &q, "TRADE", "FILLED",
                Some((trade, &q, &p, Some("0"))), t+3_000_000)?;
            assert_eq!(rig.engine.state().ledger.missing_fees(), 0);
            assert_eq!(rig.engine.state().ledger.cash_product_atoms, expected);
        }
        assert_eq!(rig.engine.state().ledger.position, 0);
        assert!(expected > opening);
        let report = rig.reconcile_private(now+7_000_000, now+8_000_000, 0, expected)?;
        assert!(report.issues.is_empty(), "{:?}",report.issues);
        rig.stream("testusdc@depth@0ms", json!({
            "e":"depthUpdate","E":MARKET_MS+67+delay/1_000_000,"T":MARKET_MS+67+delay/1_000_000,"s":SYMBOL,
            "U":102,"u":102,"pu":101,"b":[["100","6"]],"a":[["102","5"]]
        }), now + 8_500_000)?;
        let at = (now + 9_000_000).max(first_clock());
        // Flat to flat, no transfers or open-order reserves. The ledger
        // change is P&L, distinct from the venue's starting collateral.
        let pnl = expected - opening;
        rig.account_health(at, 60_000_000_000, 101, equity + pnl, free + pnl, None)?;
        rig.session.refresh_health(&mut rig.engine, at)?;
        rig.engine.state().check_risk(at)?;
        let incumbent = mm_core::engine::IncumbentRelease {
            model: &model,
            solve: rig.initial_solve.as_ref().ok_or("missing initial solve")?,
            table: first.continuation.released.as_ref().ok_or("missing initial table")?,
        };
        let refill_clock = clock(at, std::time::Instant::now());
        let (next, solve, _, through) = solve_quoting_release(&rig, &model, Some(incumbent))?;
        let stages = solve.ok_or("no refill solve")?.metrics().stages;
        assert!(stages.reused_exit_proofs > 0, "{stages:?}");
        let snapshot = rig.engine.state().control_snapshot(&model, std::sync::Arc::new(next), through)?;
        let encode_start = std::time::Instant::now();
        let encoded = mm_core::engine::Encoded::of(std::sync::Arc::new(snapshot))?;
        let install_start = std::time::Instant::now();
        rig.engine.install_control(&encoded, refill_clock())?;
        eprintln!("encode_ns={} install_commit_ns={}", (install_start - encode_start).as_nanos(), install_start.elapsed().as_nanos());
        let (again, refill) = decide_with_clock(&mut rig, refill_clock)?;
        assert!(again.decision.advantage.is_some_and(|bound| bound.lower_bound > 0.0), "{:?}", again.decision);
        assert_eq!(refill.len(), 2);
        for &(command_id, ..) in &refill {
            let at = refill_clock();
            rig.engine.state().attempt_still_admissible(command_id, at)?;
            rig.engine.apply(mm_core::engine::Event::Sent { command_id, sent_ns: at })?;
        }
        eprintln!("refill_through_send_ns={}", refill_clock() - at);
        assert!(refill.iter().all(|new| posts.iter().all(|old| old.0 != new.0 && old.1 != new.1)));
        Ok(())
    }

    #[test]
    fn first_rolling_release_prices_both_legs_and_the_pair_at_the_live_cut() -> RigResult {
        let started = std::time::Instant::now();
        let (rig, _, now) = quoting_rig("local-first-release")?;
        let installed = started.elapsed();
        let (state, cut) = rig.engine.shared_cut()?;
        let record = state.decide(now, cut, |_| Ok(()))?;
        let scan = record.decision.live_scan.ok_or("missing decision coverage")?;
        eprintln!("fixture_install_ns={} decision_scan_ns={} domain={} valued={} pairs={} positive={}",
            installed.as_nanos(), scan.elapsed_ns, scan.plans_domain, scan.quantities_valued,
            scan.pair_quantities_valued, record.decision.advantage.is_some());
        assert!(scan.quantities_valued >= 3 && scan.pair_quantities_valued > 0, "{scan:?}");
        assert!(record.decision.advantage.is_none());
        assert!(record.plan.commands.is_empty());
        assert!(record.certificate.is_none());
        Ok(())
    }

    /// #406 positive opportunity, both sides: the quoting model at a 2-tick
    /// spread chooses a two-sided Post with a positive certified B, and the
    /// Core takes both commands to its durable send boundary.
    #[test]
    fn a_positive_two_sided_opportunity_is_decided_and_attempted() -> RigResult {
        let (mut rig, _, now) = active_quoting_rig("two-sided")?;
        let (record, posts) = decide_and_attempt(&mut rig, now)?;
        // The published release consumed (publication level): a
        // certified positive B (advantage less its error, the bound's lower
        // end) for Posts on both sides, not the baseline Keep/Wait.
        let bound = record.decision.advantage.ok_or("no positive advantage was certified")?;
        assert!(bound.lower_bound > 0.0, "{bound:?}");
        assert!(record.certificate.is_some());
        assert_eq!(posts.len(), 2, "{:?}", record.plan.commands);
        assert_ne!(posts[0].2, posts[1].2);
        // A sibling attempt alone is harmless. Its venue acknowledgement
        // changes the working cut and must invalidate the unsent leg.
        let (first, order, side, price, lots) = posts[0];
        rig.engine.state().attempt_still_admissible(posts[1].0, now)?;
        rig.engine.apply(mm_core::engine::Event::Sent { command_id: first, sent_ns: now })?;
        rig.order_update(MARKET_MS + 60, order, 9100, side, &price.to_string(),
            &lots.to_string(), "0", "NEW", "NEW", None, now + 1_000_000)?;
        let reason = rig.engine.state().attempt_still_admissible(posts[1].0, now + 1_000_000).unwrap_err();
        assert!(reason.contains("working orders or economic facts changed"), "{reason}");
        Ok(())
    }

    /// #406 partial fill, the fee later: a Post acknowledged by the venue
    /// (`NEW`), then one lot executed reported first without its fee
    /// (`TRADE_LITE`) and then with it (`ORDER_TRADE_UPDATE`, same trade
    /// id): the position moves once and the fee is booked once.
    #[test]
    fn a_partial_fill_is_booked_once_and_its_fee_later() -> RigResult {
        let (mut rig, _, now) = active_quoting_rig("partial")?;
        let (_, posts) = decide_and_attempt(&mut rig, now)?;
        let &(_, order_id, side, price, lots) = posts.first().ok_or("no Post was decided")?;
        assert!(lots >= 1);
        let ms = MARKET_MS + 60;
        let (price, total) = (price.to_string(), lots.to_string());
        rig.order_update(ms, order_id, 9_001, side, &price, &total, "0", "NEW", "NEW", None, now + 1_000_000)?;
        rig.trade_lite(ms + 1, order_id, 9_001, side, "1", &price, 77, now + 2_000_000)?;
        let position = rig.engine.state().ledger.position;
        assert_eq!(position.abs(), 1);
        assert!(rig.engine.state().ledger.missing_fees() > 0);
        let status = if lots > 1 { "PARTIALLY_FILLED" } else { "FILLED" };
        rig.order_update(ms + 1, order_id, 9_001, side, &price, &total, "1", "TRADE", status,
            Some((77, "1", &price, Some("0"))), now + 3_000_000)?;
        let state = rig.engine.state();
        assert_eq!(state.ledger.position, position);
        assert_eq!(state.ledger.missing_fees(), 0);
        Ok(())
    }

    /// #406 in flight: with both Posts attempted and unanswered, the next
    /// decision sends no further command on either side (a side with a
    /// command in flight is not commanded again; `reference::materialize`
    /// and the Core's one-command-per-side rule), so it Keeps.
    #[test]
    fn a_decision_with_both_posts_in_flight_keeps() -> RigResult {
        let (mut rig, _, now) = active_quoting_rig("in-flight")?;
        let (_, posts) = decide_and_attempt(&mut rig, now)?;
        assert_eq!(posts.len(), 2);
        // No new account read: Core refuses one while an Attempt is
        // outstanding; the cut's account fact is still valid.
        let later = now + 1_000_000;
        let (state, cut) = rig.engine.shared_cut()?;
        let record = state.decide(later, cut, |_| Ok(()))?;
        assert!(record.plan.commands.is_empty(), "{:?}", record.plan.commands);
        Ok(())
    }

    /// #407 publication level (a): the installed release values
    /// responsibility classes, not leaves. In some market condition a flat
    /// row with nothing working or in flight and a flat row with an own
    /// order working are different rows whose centered values differ by
    /// more than both reads' span errors (the difference is the order's
    /// value net of its exposure; no lower bound is derived here, so the
    /// test asks for one such pair and prints every pair's reading). The
    /// reduction report is consistent (a reduced piece splits rows into
    /// fast and slow, never adds nonzeros, its structural error is finite)
    /// and no piece is unreduced for a failure.
    #[test]
    fn the_release_values_responsibility_classes_apart() -> RigResult {
        let (rig, _, now) = active_quoting_rig("classes")?;
        let state = rig.engine.state();
        let table = state.control.as_ref().ok_or("no control installed")?
            .continuation.released.as_ref().ok_or("the quoting release was not published")?;
        let rows = table.row_values(now)?;
        let pairs: Vec<_> = rows.iter()
            .filter(|row| row.inventory == 0 && row.working == [false, false] && row.in_flight == [false, false])
            .flat_map(|empty| rows.iter()
                .filter(move |row| row.condition == empty.condition && row.inventory == 0
                    && (row.working[0] || row.working[1]))
                .map(move |working| (empty, working)))
            .collect();
        assert!(!pairs.is_empty(), "no flat row with and without a working order in one condition");
        let readings: Vec<_> = pairs.iter().map(|(empty, working)| (
            empty.row, working.row, (empty.value - working.value).abs(), empty.span_error + working.span_error,
        )).collect();
        assert!(readings.iter().any(|&(a, b, difference, error)| a != b && difference > error),
            "(row, row, |ΔV|, span errors): {readings:?}");
        let summary = table.solve_summary();
        assert!(summary.pieces > 0 && summary.node_span_error_max.is_finite()
            && summary.interpolation_error_max.is_finite(), "{summary:?}");
        Ok(())
    }

    #[test]
    fn translated_book_rechecks_the_monetary_operator() -> RigResult {
        let (r,model,_) = market_rig_at("start-book", |_| {}, true, false, Some([100,6,102,4]), 0)?;
        let (first,solve,_,_) = solve_quoting_release(&r,&model,None)?;
        let prior = mm_core::engine::IncumbentRelease { model: &model,
            solve: solve.as_ref().unwrap(), table: first.released.as_ref().unwrap() };
        let (b,next,_) = market_rig_at("next-book", |_| {}, true, false, Some([101,6,103,4]), 0)?;
        let (second,priced,_,_) = solve_quoting_release(&b,&next,Some(prior))?;
        let prior = mm_core::engine::IncumbentRelease { model: &next,
            solve: priced.as_ref().unwrap(), table: second.released.as_ref().unwrap() };
        let (c,last,_) = market_rig_at("last-book", |_| {}, true, false, Some([102,6,104,4]), 0)?;
        let (_,again,_,_) = solve_quoting_release(&c,&last,Some(prior))?;
        let m = again.unwrap().metrics();
        eprintln!("book shift {} -> {} steps={}", priced.unwrap().metrics().stages.changed_rows,
            m.stages.changed_rows,m.stages.poisson_steps);
        assert!(m.stages.changed_rows > 0);
        Ok(())
    }

    /// An existing value with exact wealth coordinates must be rebuilt
    /// until there is a proof that it covers the new economic cut.
    #[test]
    fn a_release_is_reused_only_while_the_refresh_bounds_its_change() -> RigResult {
        use mm_core::engine::RefreshOutcome;
        let (mut rig, model, now) = quoting_rig("refresh")?;
        let (first, solve, _, _) = solve_quoting_release(&rig, &model, None)?;
        let solve = solve.ok_or("the quoting release is the flat policy")?;
        let table = first.released.clone().ok_or("no released table")?;
        let incumbent = || mm_core::engine::IncumbentRelease { model: &model, solve: &solve, table: &table };
        // The current format has no implicit empty proposal or retired
        // map of reference actions, even if the old payload was well formed.
        fn rejects<T: serde::de::DeserializeOwned>(_: &T, data: serde_json::Value) -> bool {
            serde_json::from_value::<T>(data).is_err()
        }
        let mut encoded = serde_json::to_value(&table)?;
        for key in ["search_start", "disposal_reward", "exposure_ended"] {
            let mut incomplete = encoded.clone();
            incomplete.as_object_mut().unwrap().remove(key).unwrap();
            assert!(rejects(&table, incomplete));
        }
        let proposal = encoded.as_object_mut().unwrap().remove("proposal").unwrap();
        assert!(rejects(&table, encoded.clone()));
        encoded["proposal"] = proposal;
        encoded["reference"] = json!([]);
        assert!(rejects(&table, encoded));
        let (next, warm, _, _) = solve_quoting_release(&rig, &model, Some(incumbent()))?;
        let renewal = warm.ok_or("no warm release")?;
        let warm = renewal.metrics();
        assert!(warm.stages.reused_generator_rows > 0 && warm.stages.residual_rows > 0, "{warm:?}");
        assert!(warm.candidates_total > solve.metrics().candidates_total);
        let prior = mm_core::engine::IncumbentRelease { model: &model, solve: &renewal,
            table: next.released.as_ref().ok_or("missing wider table")? };
        let (_, deeper, _, _) = solve_quoting_release(&rig, &model, Some(prior))?;
        let deep = deeper.ok_or("no frontier renewal")?.metrics();
        eprintln!("incremental reused={} values={} rows={} deeper={} priced={} -> {}",
            warm.stages.reused_generator_rows, warm.stages.residual_rows, warm.canonical_states,
            deep.canonical_states, warm.currently_covered_states, deep.currently_covered_states);
        assert_eq!(deep.candidates_total, warm.candidates_total);
        assert!(deep.stages.reused_generator_rows > 0 && deep.currently_covered_states > warm.currently_covered_states, "{deep:?}");
        let mut shifted = (*model).clone();
        shifted.market.parameters.channels[0].cap *= 1.0 + 1e-9;
        let digest = mm_core::joint::controller::fingerprint(&shifted.market.parameters)?;
        shifted.market.parameters_sha256 = digest.clone();
        shifted.market.conditional_exposure.parameters_sha256 = digest;
        let (updated, repriced, _, _) = solve_quoting_release(&rig, &shifted, Some(incumbent()))?;
        let moved = repriced.ok_or("missing repriced release")?.metrics();
        eprintln!("Hawkes changed={} steps={}", moved.stages.changed_rows, moved.stages.poisson_steps);
        assert_eq!(moved.stages.reused_generator_rows, 0);
        assert!(moved.stages.changed_rows > 0);
        eprintln!("Hawkes retained={} hits={}", moved.stages.retained_predictions, moved.stages.template_hits);
        assert!(moved.stages.retained_predictions > 0 && moved.stages.template_hits > 0);
        // Force an actual support change on the same committed ledger.
        // The next solve must rebuild the original marks from scratch.
        let mut different = shifted.clone();
        for channel in &mut different.market.parameters.channels {
            channel.marks.bins[0].lower = 2;
            channel.marks.bins[0].upper = 2;
            channel.marks.tail_start = 3;
        }
        let hash = mm_core::joint::controller::fingerprint(&different.market.parameters)?;
        different.market.parameters_sha256 = hash.clone();
        different.market.conditional_exposure.parameters_sha256 = hash;
        let (_, alt, _, _) = solve_quoting_release(&rig, &different, None)?;
        assert_eq!(alt.ok_or("no different release")?.metrics().stages.retained_predictions, 0);
        let (rebuilt, fresh, _, _) = solve_quoting_release(&rig, &shifted, Some(incumbent()))?;
        assert_eq!(fresh.ok_or("no rebuilt release")?.metrics().stages.retained_predictions, 0);
        assert!(updated.released.is_some());
        assert!(serde_json::to_vec(&updated.released)? == serde_json::to_vec(&rebuilt.released)?,
            "rebound Hawkes rates changed the release relative to a cold mark rebuild");
        rig.account_health(now + 1_000_000, 60_000_000_000, 101, 10_000, 10_000, None)?;
        let (again, fresh, refresh, _) = solve_quoting_release(&rig, &model, Some(incumbent()))?;
        assert_eq!(fresh.ok_or("no fresh release")?.metrics().stages.reused_generator_rows, 0);
        assert_eq!(refresh, Some(RefreshOutcome::Unbounded));
        assert!(again.released.is_some(), "{refresh:?}");
        Ok(())
    }

}

// First occurrence of each narrow spread (1, 2, 3 price ticks) in the
// checksum-pinned archive of verification/touch_audit.py. Only BBO and
// displayed sizes are observed. All other inputs use the TESTUSDC rig.
#[test]
fn archived_touch_coverage() -> RigResult<()> {
    audit_touches(0)
}

#[test]
fn archived_exit_costs() -> RigResult<()> {
    audit_touches(4_000)
}

fn audit_touches(taker_millibp: i64) -> RigResult<()> {
    for (id, touch) in [
        (4307086438591_u64, [192297, 5, 192298, 391]),
        (4307083483062, [192324, 824, 192326, 5]),
        (4307087092328, [192374, 14, 192377, 312]),
    ] {
        let (rig, _, now) = market_rig_at("archive", |_| {}, true, true, Some(touch), taker_millibp)?;
        assert_eq!(rig.engine.state().config.contract.fee_schedule.as_ref().unwrap().taker_fee_millibp, taker_millibp);
        eprintln!("archive taker millibp={taker_millibp}");
        let metrics = rig.initial_solve.as_ref().ok_or("missing initial solve")?.metrics();
        let (state, cut) = rig.engine.shared_cut()?;
        let record = state.decide(now, cut, |_| Ok(()))?;
        let table = state.control.as_ref().and_then(|c| c.continuation.released.as_ref()).ok_or("no archive table")?;
        let terms = table.enclosure_sources().into_iter().filter(|s| !s.disposal)
            .filter_map(|s| s.term.moment_errors).collect::<Vec<_>>();
        eprintln!("archive errors={terms:?}");
        eprintln!("archive id={id} covered={}/{} lower={:?} unresolved={} positive={} commands={}",
            metrics.candidates_valued, metrics.candidates_total, metrics.stages.best_lower_bound,
            metrics.stages.unresolved_candidates, metrics.stages.positive_candidates, record.plan.commands.len());
        assert!(metrics.baseline_valued && metrics.candidates_valued > 0);
        let [bid, ask, both] = metrics.stages.first_advantages.map(|interval| interval.expect("covered archive"));
        if taker_millibp > 0 {
            // Under this fixture the shallow side and Both pay the
            // protective exit cost too often to beat Keep. Do not
            // silently revert to treating all plans as unresolved.
            let (shallow, deep) = if touch[1] < touch[3] { (bid, ask) } else { (ask, bid) };
            assert!(shallow[1] < 0. && both[1] < 0.);
            assert!(deep[0] < 0. && deep[1] > 0.);
            assert_eq!(metrics.stages.unresolved_candidates, 1);
        }
        assert!(record.plan.commands.is_empty());
        assert!(metrics.stages.shared_inventory_rows > 0);
        assert_eq!(metrics.stages.disposal_states, 0);
    }
    Ok(())
}
