//! The engine rig: a Core journal on a temporary directory driven through
//! the production Binance session (`Session` over `Engine`) by raw venue
//! messages, decoded by the same `protocol::market::Scope` the stream
//! workers use. Test-only; it never opens a connection or sends anything.

use crate::session::Session;
use mm_core::engine::{Config, Engine};
use serde_json::json;

pub(crate) type RigResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

pub(crate) const SYMBOL: &str = "TESTUSDC";

/// A complete, valid test authorization for the rig's contract
/// (`RiskMandate::complete`): T and T_g set, both sides quoted, gross from
/// account resources, an exit policy; account-equity capital with loss
/// reference 100, nothing protected, maximum loss 10 (money atoms), and no
/// operating authorization (`Rig::with_mandate` sets one). Test fixture
/// constants, not production values.
pub(crate) fn mandate() -> mm_core::risk::RiskMandate {
    mm_core::risk::RiskMandate {
        loss_reference_equity_product_atoms: 100,
        capital_authorization: mm_core::risk::CapitalAuthorization::AccountEquity,
        protected_product_atoms: 0,
        maximum_loss_product_atoms: 10,
        operating: None,
        operating_start_not_before_ns: None,
        max_absolute_quantity_atoms: None,
        provenance: "engine rig".into(),
        expires_ns: Some(1_000_000_000_000_000_000),
        disposal_cutoff_ns: Some(1_000_000_000_000_000_000),
        quote_sides: Some(mm_core::risk::QuoteSides { bid: true, ask: true }),
        max_gross_quantity_atoms: mm_core::risk::GrossQuantityLimit::AccountResources,
        exit_policy: Some("authorized reduce-only disposal".into()),
    }
}

/// The rig's Core configuration under `mandate`: a one-tick, one-lot USDC
/// perpetual.
pub(crate) fn config_with(mandate: mm_core::risk::RiskMandate) -> RigResult<Config> {
    mandate.validate()?;
    let requests = mm_core::request_budget::ManagedRequests {
        budget: mm_core::request_budget::RequestBudget::new(
            1, [("requests".into(), mm_core::request_budget::Limit { window_ms: 1_000, capacity: 10 })].into(), 1, 1,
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
            "maintenance": [{ "floor": 0, "cap": 1_000_000_000, "rate_numerator": 0, "rate_denominator": 1, "cumulative": 0 }],
            "exit_reserve_numerator": 0, "exit_reserve_denominator": 1,
            "fee_schedule": {
                "venue": "binance", "instrument": SYMBOL, "account": "rig", "source": "test",
                "version": 1, "effective_ms": 1, "expires_ms": null, "maker_fee_millibp": 0,
                "taker_fee_millibp": 0, "fee_currency": "USDC", "eligible": true, "rounding_scale": 2
            }
        },
        "mandate": mandate,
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
        Self::with_mandate(name, mandate())
    }

    /// A rig under `mandate` (capital basis, protected equity, maximum
    /// loss, loss reference, operating authorization with its stress, …),
    /// e.g. `Rig::with_mandate("cap", RiskMandate { capital_authorization:
    /// DedicatedAmount(60), ..mandate() })`.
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

/// `quoting_rig` under an adjusted authorization (`edit` runs on the
/// quoting rig's mandate before the rig is built: an operating stress, a
/// capital basis, …).
pub(crate) fn quoting_rig_with(
    name: &str, edit: impl FnOnce(&mut mm_core::risk::RiskMandate),
) -> RigResult<(Rig, std::sync::Arc<mm_core::control::model::Model>, u64)> {
    let mut mandate = mandate();
    mandate.expires_ns = Some(600_000_000_000);
    mandate.disposal_cutoff_ns = Some(900_000_000_000);
    // A small net inventory cap keeps the funded lattice (−3..=3 lots) and
    // the release solve small (test fixture constant). Disposals of more
    // than one lot reach the touch-limit fills across levels (#817): the
    // two-sided, partial-fill and in-flight tests verify them end to end.
    mandate.max_absolute_quantity_atoms = Some(3);
    mandate.operating = Some(mm_core::risk::OperatingAuthorization {
        risk_preference: mm_core::risk::RiskPreference::Absolute { mu: 0.0 },
        request_price: 0.0, capital_seconds_price: 0.0, operating_stress: None,
    });
    edit(&mut mandate);
    let mut rig = Rig::with_mandate(name, mandate)?;
    let now = rig.standard_market()?;
    // Where this chain can turn Unknown, by the code (not run):
    // - `funding_horizon_from_facts` needs the settled Funding history
    //   (committed below) and, for a settlement before T_g, a Learner
    //   prediction of its cash; with none, the next settlement (an hour
    //   after the cut) must lie after T_g;
    // - the conditional price response must cover T − cut
    //   (`PriceResponse::maximum_seconds`, A6's fixture);
    // - `local_continuation_from_facts`: a flat funded lattice gives the
    //   exact settled flat policy (no release, the decision Keeps);
    // - `release_from_facts`: any law of `Model::test_quoting` a row
    //   needs and finds Unknown leaves that row unavailable;
    // - `decide`: Keep when no plan has a positive certified B.
    rig.cash(MARKET_MS + 50, "DEPOSIT", "10000", "10000", now + 1_000_000)?;
    // The deposit moves the ledger's cash (`Ledger::cash_flow`); the
    // venue's equivalent cash is reconciled against it.
    let cash = rig.engine.state().ledger.cash_product_atoms;
    rig.reconcile_private(now + 2_000_000, now + 3_000_000, 0, cash)?;
    rig.funding_history(MARKET_MS - 86_400_000, MARKET_MS, &[
        (MARKET_MS - 57_600_000, "0.0001", "100"), (MARKET_MS - 28_800_000, "0.0001", "101"),
    ], now + 3_500_000)?;
    let at = now + 4_000_000;
    rig.account_health(at, 60_000_000_000, 101, 10_000, 10_000, None)?;
    let (sequence, chain_sha256) = rig.engine.committed_watermark();
    let through = mm_core::control::model::Watermark { sequence, chain_sha256 };
    let state = rig.engine.state();
    let contract_sha256 = mm_core::joint::controller::fingerprint(&state.config.contract)?;
    let expires_ns = state.config.mandate.expires_ns.ok_or("rig mandate has no T")?;
    let units = *state.config.contract.units();
    let model = std::sync::Arc::new(mm_core::control::model::Model::test_quoting(
        contract_sha256, &state.config.contract.identity.instrument, 1, expires_ns, through.clone(), units.tick, units.lot,
    )?);
    rig.engine.install_model(&mm_core::engine::Encoded::of(std::sync::Arc::clone(&model))?, at, None)?;
    let constraints = rig.engine.state().config.mandate.operating.as_ref().ok_or("no operating authorization")?.constraints(Some(10_000.0))?;
    let (continuation, _, _, through) = solve_quoting_release(&rig, &model, constraints.clone(), None)?;
    let continuation = std::sync::Arc::new(continuation);
    let state = rig.engine.state();
    let snapshot = state.control_snapshot(&model, continuation, constraints, through)?;
    let clock = state.clock_ns;
    rig.engine.install_control(&mm_core::engine::Encoded::of(std::sync::Arc::new(snapshot))?, clock)?;
    Ok((rig, model, clock))
}

/// The quoting rig's Value release solved at the rig's committed cut
/// (`State::local_continuation_from_facts`): its Official Mark evidence
/// with the quoting price response over T − cut and one receipt pair, the
/// Funding horizon, the constraint prices `constraints` and the release in
/// force offered for reuse (`incumbent`). Returns the continuation, the
/// solve its table came from, how the incumbent was refreshed and the cut.
#[allow(clippy::type_complexity)]
pub(crate) fn solve_quoting_release(
    rig: &Rig, model: &mm_core::control::model::Model,
    constraints: mm_core::control::reward::OperatingConstraints,
    incumbent: Option<mm_core::engine::IncumbentRelease<'_>>,
) -> RigResult<(
    mm_core::control::snapshot::LocalContinuation, Option<mm_core::engine::ReleaseSolve>,
    Option<mm_core::engine::RefreshOutcome>, mm_core::control::model::Watermark,
)> {
    let (sequence, chain_sha256) = rig.engine.committed_watermark();
    let through = mm_core::control::model::Watermark { sequence, chain_sha256 };
    let state = rig.engine.state();
    let units = *state.config.contract.units();
    let expires_ns = state.config.mandate.expires_ns.ok_or("rig mandate has no T")?;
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
                closing_bbo_atoms: Some([100, 102]),
            };
            Some(mm_core::control::mark_risk::MarkUpdateStatistics {
                weight: 1.0, seconds: pair.seconds(), bases: vec![(pair.basis()?.ok_or("rig basis")?, 1.0)],
                without_basis: 0.0, forgetting_per_second: 0.0, through_sequence: through.sequence,
            })
        },
        price_response: Some(mm_core::joint::response::PriceResponse::test_quoting(
            model.market.parameters_sha256.clone(), expires_ns.saturating_sub(state.clock_ns) as f64 / 1e9,
        )?),
        price_response_unavailable: None,
    };
    let funding = state.funding_horizon_from_facts(model, &through, &[]);
    let inputs = mm_core::control::snapshot::ContinuationInputs {
        official_mark: Ok(mark_evidence),
        funding,
        constraints: Ok(constraints),
        solver: mm_core::control::snapshot::ContinuationSolverSettings::for_review()?,
    };
    let (continuation, solve, refresh) = state.local_continuation_from_facts(
        model, state.clock_ns, &through, inputs, std::time::Instant::now(), |_| Ok(()), incumbent,
    )?;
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
    let (state, cut) = rig.engine.shared_cut()?;
    let record = std::sync::Arc::new(state.decide(now, cut, |_| Ok(()))?);
    rig.engine.commit_decision(&mm_core::engine::Encoded::of(std::sync::Arc::clone(&record))?, now)?;
    let accounting = accounting_at(now);
    let mut posts = Vec::new();
    for command in &record.plan.commands {
        rig.engine.take_command(command.id, now, accounting)?;
        if let mm_core::joint::control::Action::Post { key, side, price, lots } = command.action {
            posts.push((command.id, key.id, if side > 0 { "BUY" } else { "SELL" }, price, lots));
        }
    }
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
        let mut pager = crate::binance_history::FundingPager::new(SYMBOL.into(), since_ms, before_ms, 1)?;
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
        let mut mandate = mandate();
        mandate.operating = Some(mm_core::risk::OperatingAuthorization {
            risk_preference: mm_core::risk::RiskPreference::Absolute { mu: 0.0 },
            request_price: 0.0, capital_seconds_price: 0.0, operating_stress: None,
        });
        let mut config = config_with(mandate)?;
        adjust(&mut config);
        let mut rig = Rig::with_config(name, config)?;
        let now = rig.standard_market()?;
        rig.cash(MARKET_MS + 50, "DEPOSIT", "0", "0", now + 1_000_000)?;
        rig.reconcile_private(now + 2_000_000, now + 3_000_000, 0, 0)?;
        rig.account_health(now + 4_000_000, 10_000_000_000, 101, 0, 0, None)?;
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
        let expires_ns = state.config.mandate.expires_ns.ok_or("rig mandate has no T")?;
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
        let constraints = state.config.mandate.operating.as_ref().ok_or("no operating authorization")?.constraints(None)?;
        let inputs = mm_core::control::snapshot::ContinuationInputs {
            official_mark: Err("flat: not read".into()),
            funding: Err("flat: not read".into()),
            constraints: Ok(constraints.clone()),
            solver: mm_core::control::snapshot::ContinuationSolverSettings::for_review()?,
        };
        let continuation = std::sync::Arc::new(state.local_continuation_from_facts(
            model, state.clock_ns, &through, inputs, std::time::Instant::now(), |_| Ok(()), None,
        )?.0);
        let snapshot = state.control_snapshot(model, std::sync::Arc::clone(&continuation), constraints, through)?;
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
        assert_eq!(installed.active_model_sha256(), model.sha256()?.as_str());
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
        let constraints = state.config.mandate.operating.as_ref().ok_or("no operating authorization")?.constraints(None)?;
        let refused = state.control_snapshot(
            &model, std::sync::Arc::new(other), constraints, mm_core::control::model::Watermark { sequence, chain_sha256 },
        );
        let reason = refused.err().ok_or("a release with another operating end was published")?;
        assert_eq!(reason.to_string(), "Unknown: the continuation values another authorized end than its model");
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

    /// The decision's market applicability ends one nanosecond after the
    /// last instant Core still takes the cut's oldest market fact as fresh
    /// (now − received ≤ age): Core reads the market at `until − 1` and
    /// refuses it as stale at `until`.
    #[test]
    fn market_applicability_ends_one_nanosecond_after_cores_freshness() -> RigResult {
        let (mut rig, now) = flat_release_rig("freshness")?;
        let age = 1_000_000_000;
        let model = install_test_model_with(&mut rig, now, |model| model.support.maximum_market_age_ns = age)?;
        let state = rig.engine.state();
        let mut oldest = state.book.receive_ns;
        oldest = oldest.min(state.official_mark.as_ref().ok_or("no Mark")?.receive_ns);
        oldest = oldest.min(state.funding_forecast.as_ref().ok_or("no Funding forecast")?.receive_ns);
        let until = state.market_applicable_until_ns(&model);
        assert_eq!(until, oldest + age + 1);
        assert!(state.control_inputs(until - 1).is_ok());
        let stale = state.control_inputs(until).err().ok_or("a stale market was read")?;
        assert!(stale.to_string().contains("freshness"), "{stale}");
        Ok(())
    }

    /// Request windows Core cannot read (a priced dimension without a
    /// server-counter baseline) make the decision Unknown before its search,
    /// never a decision that ignores them.
    #[test]
    fn unreadable_request_windows_make_the_decision_unknown() -> RigResult {
        let (mut rig, now) = flat_release_rig_with("windows", |config| {
            config.requests.command_costs.insert("place".into(), [("requests".to_string(), 1u64)].into());
        })?;
        let model = install_test_model(&mut rig, now)?;
        let (_, snapshot) = release_at(&rig, &model)?;
        rig.engine.install_control(&mm_core::engine::Encoded::of(std::sync::Arc::new(snapshot))?, now)?;
        let (state, cut) = rig.engine.shared_cut()?;
        // The search's first memory admission fails: were the window check
        // after the search, this decision would end there instead.
        let refused = state.decide(state.clock_ns, cut, |_| Err("the search ran before the window check".into()))
            .err().ok_or("a decision ignored its request windows")?;
        assert!(refused.to_string().starts_with("Unknown: request windows unavailable"), "{refused}");
        Ok(())
    }

    /// #406 positive opportunity, both sides: the quoting model at a 2-tick
    /// spread chooses a two-sided Post with a positive certified B, and the
    /// Core takes both commands to its durable send boundary.
    #[test]
    fn a_positive_two_sided_opportunity_is_decided_and_attempted() -> RigResult {
        let (mut rig, _, now) = quoting_rig("two-sided")?;
        let (record, posts) = decide_and_attempt(&mut rig, now)?;
        // The published release consumed (A2, publication level): a
        // certified positive B (advantage less its error, the bound's lower
        // end) for Posts on both sides, not the baseline Keep/Wait.
        let bound = record.decision.advantage.ok_or("no positive advantage was certified")?;
        assert!(bound.lower_bound > 0.0, "{bound:?}");
        assert!(record.certificate.is_some());
        assert_eq!(posts.len(), 2, "{:?}", record.plan.commands);
        assert_ne!(posts[0].2, posts[1].2);
        Ok(())
    }

    /// #406 partial fill, the fee later: a Post acknowledged by the venue
    /// (`NEW`), then one lot executed reported first without its fee
    /// (`TRADE_LITE`) and then with it (`ORDER_TRADE_UPDATE`, same trade
    /// id): the position moves once and the fee is booked once.
    #[test]
    fn a_partial_fill_is_booked_once_and_its_fee_later() -> RigResult {
        let (mut rig, _, now) = quoting_rig("partial")?;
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
        rig.order_update(ms + 2, order_id, 9_001, side, &price, &total, "1", "TRADE", status,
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
        let (mut rig, _, now) = quoting_rig("in-flight")?;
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

    /// #406 no opportunity: an authorized request price above anything one
    /// lot at half the 2-tick spread can earn (1 000 USDC per request)
    /// leaves no plan with a positive certified B, so the decision sends
    /// nothing (Keep, Wait with no order). Paired control: the same rig
    /// with only the request price at 0 decides Posts with a certified
    /// positive B, so the Keep comes from the request price and not from
    /// an earlier Unknown in the chain (`quoting_rig`).
    #[test]
    fn no_positive_opportunity_keeps() -> RigResult {
        let decide_at = |request_price: f64, name: &str| -> RigResult<mm_core::engine::DecisionRecord> {
            let (rig, _, now) = quoting_rig_with(name, |mandate| {
                if let Some(operating) = mandate.operating.as_mut() {
                    operating.request_price = request_price;
                }
            })?;
            let (state, cut) = rig.engine.shared_cut()?;
            Ok(state.decide(now, cut, |_| Ok(()))?)
        };
        let control = decide_at(0.0, "edge")?;
        assert!(control.plan.commands.iter().any(|command| matches!(command.action, mm_core::joint::control::Action::Post { .. })),
            "{:?}", control.plan.commands);
        assert!(control.decision.advantage.is_some_and(|bound| bound.lower_bound > 0.0), "{:?}", control.decision.advantage);
        let record = decide_at(1_000.0, "no-edge")?;
        assert!(record.plan.commands.is_empty(), "{:?}", record.plan.commands);
        assert!(record.certificate.is_none());
        Ok(())
    }

    /// #406 ordinary Funding: with T after the next Funding settlement
    /// (the Mark stream's `T`, an hour after the cut) the release must
    /// price that settlement's cash. The rig has no Learner prediction of
    /// it (`LocalFundingPrediction`), so by the code the Funding horizon is
    /// refused (no signed cash evidence) and no release is published: the
    /// release that carries the settlement needs the Learner's prediction
    /// (gap, A6 private).
    #[test]
    fn a_release_across_a_funding_settlement_needs_its_cash_prediction() -> RigResult {
        let refused = quoting_rig_with("funding", |mandate| {
            mandate.expires_ns = Some(4_000_000_000_000);
            mandate.disposal_cutoff_ns = Some(5_000_000_000_000);
        }).err().ok_or("a release priced a settlement without its cash prediction")?;
        assert!(refused.to_string().contains("cash evidence"), "{refused}");
        Ok(())
    }


    /// #407 A2 publication level (a): the installed release values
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
        let (rig, _, now) = quoting_rig("classes")?;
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
        let summary = table.reduction_summary();
        assert!(summary.nonzeros_after <= summary.nonzeros_before, "{summary:?}");
        assert!(summary.structural_error_max.is_finite() && summary.structural_error_max >= 0.0, "{summary:?}");
        assert!(summary.reduced_pieces == 0 || summary.fast_rows + summary.slow_rows > 0, "{summary:?}");
        // This rig's rows are few (−3..=3 lots), so a piece may well be
        // cheaper unreduced; but no piece is left unreduced for a failed
        // check, an Unknown read or exhausted resources.
        assert!(summary.refusals.keys().all(|refusal| matches!(refusal.as_str(),
            "NotApplicable" | "CheaperUnreduced" | "NoTimeScaleEvidence" | "NoTransientBlock" | "NotEconomic")),
            "{summary:?}");
        Ok(())
    }

    /// #406 terminal: after T only disposal is sent. A two-sided quote,
    /// the buy filled in full (with its fee) and the sell resting; at T
    /// the Driver's protection round (`driver::journal_exit_step`, the
    /// function the Driver's safe exit runs) journals the Core's exit:
    /// - no ordinary Post/Amend is decided after T;
    /// - round 1 cancels the resting sell first and reduces nothing, the
    ///   whole position kept as the residual;
    /// - with that cancel in flight the sell is still an obligation on the
    ///   reducing side: the disposal is cut to |q| − its remaining lots
    ///   (`disposal_available`), nothing when that is below one lot;
    /// - once the cancel is acknowledged and the account reconciled, one
    ///   reduce-only sell of the whole position at the touch.
    /// The reduce-only capability is the venue's limit reduce-only order.
    #[test]
    fn after_t_only_disposal_is_sent_and_cut_by_own_obligations() -> RigResult {
        let (mut rig, _, now) = quoting_rig("terminal")?;
        let (_, posts) = decide_and_attempt(&mut rig, now)?;
        let &(_, buy, _, buy_price, buy_lots) = posts.iter().find(|post| post.2 == "BUY").ok_or("no buy Post")?;
        let &(_, sell, _, sell_price, sell_lots) = posts.iter().find(|post| post.2 == "SELL").ok_or("no sell Post")?;
        let ms = MARKET_MS + 60;
        let (bp, bl, sp, sl) = (buy_price.to_string(), buy_lots.to_string(), sell_price.to_string(), sell_lots.to_string());
        rig.order_update(ms, buy, 9_101, "BUY", &bp, &bl, "0", "NEW", "NEW", None, now + 1_000_000)?;
        rig.order_update(ms + 1, sell, 9_102, "SELL", &sp, &sl, "0", "NEW", "NEW", None, now + 2_000_000)?;
        rig.order_update(ms + 2, buy, 9_101, "BUY", &bp, &bl, &bl, "TRADE", "FILLED",
            Some((88, &bl, &bp, Some("0"))), now + 3_000_000)?;
        let position = rig.engine.state().ledger.position;
        assert_eq!(position, buy_lots);
        assert_eq!(rig.engine.state().ledger.missing_fees(), 0);

        let end = rig.engine.state().config.mandate.expires_ns.ok_or("no T")?;
        let admission_ns = 1_000_000;
        // The book usable through the rounds below: a book ticker within
        // the health TTL (1 s) before them.
        rig.stream("testusdc@bookTicker", json!({
            "e": "bookTicker", "u": 103, "s": SYMBOL, "b": "100", "B": "6", "a": "102", "A": "4",
            "T": ms + 4, "E": ms + 4
        }), end - 500_000_000)?;
        // No ordinary command after T: the Value release ends at T, so the
        // decision has no release to read (`State::current_publication`).
        let after = end + 1_000_000;
        let (state, cut) = rig.engine.shared_cut()?;
        let refused = state.decide(after, cut, |_| Ok(())).err().ok_or("a decision was made after T")?;
        assert!(refused.contains("local operating publication expired"), "{refused}");

        // Round 1: cancels first, nothing reduced, the position kept.
        let first = rig.engine.state().next_command_id()?;
        let step = crate::driver::journal_exit_step(&mut rig.engine, after, admission_ns)?.ok_or("no exit step at T")?;
        assert_eq!(step.exit.tier, mm_core::engine::ExitTier::Reduce);
        assert!(step.exit.reasons.iter().any(|reason| reason == "session_expired"), "{:?}", step.exit.reasons);
        assert_eq!(step.exit.residual_position, position);
        assert_eq!(step.exit.residual_reason.as_deref(), Some("cancelling_own_orders_first"));
        let cancels: Vec<_> = (first..first + step.commands as u64).collect();
        for &id in &cancels {
            let action = &rig.engine.state().commands.get(&id).ok_or("exit command missing")?.command.action;
            assert!(matches!(action, mm_core::joint::control::Action::Cancel { key } if key.id == sell), "{action:?}");
        }
        assert_eq!(cancels.len(), 1);
        rig.engine.take_command(cancels[0], after, accounting_at(after))?;

        // The cancel in flight: the sell still obligates its lots on the
        // reducing side; the disposal is cut by them.
        let later = after + 1_000_000;
        let id = rig.engine.state().next_command_id()?;
        let (exit, plan) = rig.engine.state().exit_plan(later, id)?.ok_or("no exit plan")?;
        let available = (position - sell_lots).max(0);
        if available == 0 {
            assert!(plan.commands.is_empty(), "{:?}", plan.commands);
            assert_eq!(exit.residual_position, position);
            assert_eq!(exit.residual_reason.as_deref(), Some("below_one_lot_or_covered_by_own_orders"));
        } else {
            assert!(matches!(plan.commands.as_slice(),
                [mm_core::joint::control::Command { action: mm_core::joint::control::Action::Reduce { side: -1, lots, .. }, .. }]
                if *lots == available), "{:?}", plan.commands);
            assert_eq!(exit.residual_position, position - available);
        }

        // The cancel acknowledged and the account reconciled: the whole
        // position is disposed of in one reduce-only sell at the touch.
        rig.order_update(ms + 3, sell, 9_102, "SELL", &sp, &sl, "0", "CANCELED", "CANCELED", None, later + 1_000_000)?;
        let cash = rig.engine.state().ledger.cash_product_atoms;
        rig.reconcile_private(later + 2_000_000, later + 3_000_000, position, cash)?;
        let last = later + 4_000_000;
        let first = rig.engine.state().next_command_id()?;
        let (exit, plan) = rig.engine.state().exit_plan(last, first)?.ok_or("no exit plan after the cancel")?;
        assert_eq!(plan.commands.len(), 1, "{exit:?}");
        let step = crate::driver::journal_exit_step(&mut rig.engine, last, admission_ns)?.ok_or("no disposal step")?;
        assert_eq!(step.commands, 1);
        assert_eq!(step.exit.residual_position, 0);
        assert_eq!(step.exit.residual_reason, None);
        let action = &rig.engine.state().commands.get(&first).ok_or("reduce missing")?.command.action;
        assert!(matches!(action, mm_core::joint::control::Action::Reduce { side: -1, lots, limit: Some(100) } if *lots == position),
            "{action:?}");
        Ok(())
    }


    /// #485 §6.2 refresh, both ways. The quoting release is solved at the
    /// rig's cut; the cut then moves 1 ms on (a fresh account fact).
    /// - Same model and constraint prices: the refresh either bounds no
    ///   change of the decision (Reused: the table in force is returned as
    ///   it is) or finds it may change (MayChange: solved anew, its pieces
    ///   starting at the new cut, a different table); never anything else.
    /// - Another request price (the economics the table was scored with):
    ///   `refresh_evidence` compares the constraint prices and gives no
    ///   bound (Unbounded), so the release is solved anew.
    #[test]
    fn a_release_is_reused_only_while_the_refresh_bounds_its_change() -> RigResult {
        use mm_core::engine::RefreshOutcome;
        let (mut rig, model, now) = quoting_rig("refresh")?;
        let operating = rig.engine.state().config.mandate.operating.clone().ok_or("no operating authorization")?;
        let constraints = operating.constraints(Some(10_000.0))?;
        let (first, solve, _, _) = solve_quoting_release(&rig, &model, constraints.clone(), None)?;
        let solve = solve.ok_or("the quoting release is the flat policy")?;
        let table = first.released.clone().ok_or("no released table")?;
        rig.account_health(now + 1_000_000, 60_000_000_000, 101, 10_000, 10_000, None)?;
        let incumbent = || mm_core::engine::IncumbentRelease { model: &model, solve: &solve, table: &table };
        let (again, _, refresh, _) = solve_quoting_release(&rig, &model, constraints, Some(incumbent()))?;
        assert!(matches!(refresh, Some(RefreshOutcome::Reused | RefreshOutcome::MayChange)), "{refresh:?}");
        assert_eq!(refresh == Some(RefreshOutcome::Reused), again.released.as_ref() == Some(&table), "{refresh:?}");
        let priced = mm_core::risk::OperatingAuthorization { request_price: 1.0, ..operating };
        let (resolved, _, refresh, _) = solve_quoting_release(&rig, &model, priced.constraints(Some(10_000.0))?, Some(incumbent()))?;
        assert_eq!(refresh, Some(RefreshOutcome::Unbounded));
        assert!(resolved.released.as_ref().is_some_and(|released| released != &table));
        Ok(())
    }

}
