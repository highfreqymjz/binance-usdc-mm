//! Bounded, incremental account recovery (#54 / audit g1-31, g2-32, g3-02).
//! Synthetic in-process venue only; no network or credentials.

use exchange_connectors::{
    Environment, Result, Venue,
    auto_recovery::{Io, Policy, Progress, Recovery, Refresh, RefreshProgress},
    execution::Binding,
    history::Pager,
    rest::{Query, Response},
    session::{self, Session},
};
use mm_core::{
    contracts::{Capabilities, Contract},
    engine::{Config, Engine, Event},
    input::Frame,
    joint::identity::Identity,
    request_budget::{Limit, ManagedRequests},
    risk::RiskMandate,
    safety::Policy as SafetyPolicy,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use tempfile::TempDir;
use trading_types::Units;

const T0: u64 = 1_700_000_000_000;
const HOUR: u64 = 3_600_000;
const DAY: u64 = 24 * HOUR;
const SEVEN_DAYS: u64 = 7 * DAY;

fn binding() -> Binding {
    Binding {
        venue: Venue::Binance,
        environment: Environment::Demo,
        deployment: "synthetic-test-only".into(),
        contract: Contract {
            identity: Identity {
                venue: "binance".into(),
                account: "synthetic".into(),
                instrument: "BTCUSDC".into(),
                settlement_currency: "USDC".into(),
                rules_version: 1,
                model_version: 1,
                mandate_version: 1,
            },
            limits: trading_types::rules::LimitRules {
                symbol: "BTCUSDC".into(),
                version: 1,
                units: Units {
                    price_decimals: 1,
                    quantity_decimals: 3,
                    tick: 5,
                    lot: 1,
                },
                min_price: 5,
                max_price: 0,
                min_quantity: 1,
                max_quantity: 100000,
                min_notional_product_atoms: 0,
            },
            market_limits: None,
            multiplier_numerator: 1,
            multiplier_denominator: 1,
            money_decimals: 4,
            capabilities: Capabilities {
                post_only: true,
                cancel: true,
                amend_loses_priority: true,
                reduce_only_limit: true,
                reduce_only_market: false,
            },
            initial_margin_numerator: 1,
            initial_margin_denominator: 10,
            maintenance: vec![mm_core::risk::Bracket {
                floor: 0,
                cap: i128::MAX,
                rate_numerator: 1,
                rate_denominator: 100,
                cumulative: 0,
            }],
            exit_reserve_numerator: 1,
            exit_reserve_denominator: 100,
            fee_schedule: None,
            price_band: None,
        },
    }
}

fn config(b: &Binding) -> Config {
    Config {
        contract: b.contract.clone(),
        mandate: RiskMandate {
            capital_product_atoms: 10000000,
            protected_product_atoms: 0,
            maximum_loss_product_atoms: 100000,
            max_absolute_quantity_atoms: 100000,
            experiment_loss_product_atoms: 0,
            provenance: "synthetic".into(),
        },
        initial_cash: 10000000,
        maximum_orders: 100,
        maximum_book_levels: 100,
        maximum_frame_facts: 100,
        maximum_sources: 10,
        maximum_commands: 100,
        requests: ManagedRequests::new(
            1,
            BTreeMap::from([(
                "account".into(),
                Limit {
                    window_ms: 60000,
                    capacity: 100,
                },
            )]),
            ["place", "cancel", "amend", "reduce"]
                .into_iter()
                .map(|s| (s.into(), BTreeMap::from([("account".into(), 1)])))
                .collect(),
            100,
            100,
        )
        .unwrap(),
        safety_policy: SafetyPolicy {
            provenance: "synthetic".into(),
            health_ttl_ms: 1000,
            countdown_ms: 10000,
            delivery_budget_ms: 100,
            renewal_interval_ms: None,
        },
        fee_gate: Default::default(),
        price_band_gate: Default::default(),
        experiment: None,
    }
}

fn policy() -> Policy {
    Policy {
        inception_ms: T0,
        retained_since_ms: T0,
        maximum_pages: 10,
        refresh_ms: 1000,
        health_ttl_ms: 60_000,
        maximum_cycle_ms: 60_000,
        light: None,
    }
}

#[derive(Debug, Clone)]
struct Logged {
    path: String,
    parameters: BTreeMap<String, String>,
}

/// Synthetic Binance venue. Income rows carry their own `time`; the server
/// filters by the requested inclusive [startTime, endTime] like the venue.
struct Venue0 {
    now_ns: u64,
    wallet_atoms: i128,
    income: Vec<Value>,
    log: Vec<Logged>,
    /// MAX_NUM_ORDERS `limit` listed in exchangeInfo, if any.
    max_num_orders: Option<u64>,
    /// Deliver an ACCOUNT_CONFIG_UPDATE (as the session would record it)
    /// while the account is read, after the modes were proven.
    config_update_during_account_read: bool,
    /// allOrders, userTrades and openOrders rows; the position-risk row
    /// (`positionAmt`, `entryPrice`) when not flat.
    orders: Vec<Value>,
    trades: Vec<Value>,
    open_orders: Vec<Value>,
    position: Option<(&'static str, &'static str)>,
    /// The USDC wallet as the venue writes it (8 decimals), if not
    /// `wallet_atoms` at the money unit.
    wallet_text: Option<&'static str>,
    /// The private stream sends a heartbeat once the account reads are
    /// done (set by the mark query, which follows them), as a live
    /// connection does within a ping interval. Off: a stream silent since
    /// before the REST snapshot.
    heartbeat_after_reads: bool,
    reads_done: bool,
}

fn ok(body: Value) -> Response {
    Response {
        continuation_token: None,
        complete: true,
        status: 200,
        body: serde_json::to_vec(&body).unwrap(),
        retry_after_seconds: None,
        counters: Default::default(),
    }
}

fn money(atoms: i128) -> String {
    format!("{}.{:04}", atoms / 10000, atoms % 10000)
}

impl Io for Venue0 {
    fn query(
        &mut self,
        engine: &mut Engine,
        binding: &Binding,
        query: Query,
        _client_id: Option<&str>,
    ) -> Result<Response> {
        self.log.push(Logged {
            path: format!("{query:?}"),
            parameters: BTreeMap::new(),
        });
        Ok(ok(match query {
            Query::Instruments => {
                let mut info = json!({"symbols": [{
                "symbol": "BTCUSDC", "contractType": "PERPETUAL", "status": "TRADING",
                "baseAsset": "BTC", "quoteAsset": "USDC", "marginAsset": "USDC",
                "underlyingType": "COIN", "timeInForce": ["GTC", "IOC", "FOK", "GTX"],
                "orderTypes": ["LIMIT", "MARKET"],
                "filters": [
                    {"filterType": "PRICE_FILTER", "tickSize": "0.5", "minPrice": "0.5", "maxPrice": "0"},
                    {"filterType": "LOT_SIZE", "stepSize": "0.001", "minQty": "0.001", "maxQty": "100"},
                    {"filterType": "MIN_NOTIONAL", "notional": "0"}
                ]
                }]});
                if let Some(limit) = self.max_num_orders {
                    info["symbols"][0]["filters"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!({"filterType": "MAX_NUM_ORDERS", "limit": limit}));
                }
                info
            }
            // Shapes of Account-Config and Symbol-Config (fields this test
            // needs). Account-Information-V3 is the documented example
            // (fixtures/binance) for an idle account; its USDC wallet is the
            // cash the ledger is compared with.
            Query::AccountConfig => json!({
                "feeTier": 0, "canTrade": true, "canDeposit": true, "canWithdraw": true,
                "dualSidePosition": false, "updateTime": 0, "multiAssetsMargin": false,
                "tradeGroupId": -1
            }),
            Query::SymbolConfig => json!([{
                "symbol": "BTCUSDC", "marginType": "ISOLATED", "isAutoAddMargin": false,
                "leverage": 10, "maxNotionalValue": "1000000"
            }]),
            Query::Account => {
                if std::mem::take(&mut self.config_update_during_account_read) {
                    let sequence = engine
                        .state()
                        .source_sequences
                        .get(session::ACCOUNT_CONFIG_SOURCE)
                        .map_or(1, |s| s.0 + 1);
                    engine
                        .apply(Event::EvidenceFrame(Box::new(Frame {
                            run_id: binding.deployment.clone(),
                            identity: binding.contract.identity.clone(),
                            source: session::ACCOUNT_CONFIG_SOURCE.into(),
                            sequence,
                            receive_ns: self.now_ns,
                            wall_time_ns: self.now_ns,
                            exchange_time_ns: None,
                            evidence_hash: "c".repeat(64),
                            facts: vec![],
                            delivered: None,
                            continuous: None,
                        })))
                        .unwrap();
                    engine
                        .apply(Event::Trip {
                            reason: session::ACCOUNT_MODE_HALT.into(),
                        })
                        .unwrap();
                }
                let mut v: Value = serde_json::from_str(include_str!(
                    "fixtures/binance/account_v3_single_asset.json"
                ))
                .unwrap();
                let usdc = &mut v["assets"][1];
                assert_eq!(usdc["asset"], "USDC");
                for field in ["walletBalance", "marginBalance", "availableBalance"] {
                    usdc[field] = json!(
                        self.wallet_text
                            .map_or_else(|| money(self.wallet_atoms), str::to_owned)
                    );
                }
                v["positions"] = json!([]);
                v
            }
            // Flat and without open orders, the documented v3 answer has no
            // row for the symbol: "only symbol that has position or open
            // orders will be returned" (and `positions` of the account alike).
            Query::Positions => match self.position {
                None => json!([]),
                Some((amount, entry)) => {
                    let mut v: Value = serde_json::from_str(include_str!(
                        "fixtures/binance/positionRisk_v3_one_way.json"
                    ))
                    .unwrap();
                    let row = &mut v[0];
                    row["symbol"] = json!("BTCUSDC");
                    row["marginAsset"] = json!("USDC");
                    row["positionAmt"] = json!(amount);
                    row["entryPrice"] = json!(entry);
                    v
                }
            },
            Query::OpenOrders => Value::Array(self.open_orders.clone()),
            Query::Mark => {
                self.reads_done = true;
                json!({"symbol": "BTCUSDC", "markPrice": "100.0"})
            }
            _ => return Err("unexpected synthetic query".into()),
        }))
    }
    fn page(
        &mut self,
        _engine: &mut Engine,
        _binding: &Binding,
        pager: &mut Pager,
    ) -> Result<Vec<Value>> {
        let wire = pager.request()?;
        self.log.push(Logged {
            path: wire.path.clone(),
            parameters: wire.parameters.clone(),
        });
        let start: u64 = wire.parameters["startTime"].parse().unwrap();
        let end: u64 = wire.parameters["endTime"].parse().unwrap();
        let rows = match wire.path.as_str() {
            "/fapi/v1/income" => &self.income,
            "/fapi/v1/allOrders" => &self.orders,
            "/fapi/v1/userTrades" => &self.trades,
            _ => &vec![],
        };
        let rows: Vec<Value> = rows
            .iter()
            .filter(|r| (start..=end).contains(&r["time"].as_u64().unwrap()))
            .cloned()
            .collect();
        pager.accept(&ok(Value::Array(rows)))
    }
    fn now_ns(&mut self) -> Result<u64> {
        self.now_ns += 1;
        Ok(self.now_ns)
    }
}

fn venue() -> Venue0 {
    Venue0 {
        now_ns: 1_000_000_000,
        wallet_atoms: 10000000,
        income: vec![],
        log: vec![],
        max_num_orders: None,
        config_update_during_account_read: false,
        orders: vec![],
        trades: vec![],
        open_orders: vec![],
        position: None,
        wallet_text: None,
        heartbeat_after_reads: true,
        reads_done: false,
    }
}

fn setup(dir: &TempDir) -> (Engine, Session) {
    let b = binding();
    let mut engine = Engine::create(&dir.path().join("core.wal"), config(&b), 1 << 22).unwrap();
    b.bind_engine(&mut engine).unwrap();
    let session = Session::new(b, &engine, Default::default()).unwrap();
    (engine, session)
}

/// One complete recovery cycle at wall-clock `end_ms`; returns the requests it made.
fn round(
    engine: &mut Engine,
    session: &mut Session,
    io: &mut Venue0,
    end_ms: u64,
) -> Result<Vec<Logged>> {
    io.now_ns += 1_000_000_000;
    session.transport(engine, true, io.now_ns)?;
    session.transport(engine, false, io.now_ns)?;
    io.log.clear();
    let mut recovery = Recovery::new(binding(), policy(), io.now_ns, end_ms)?;
    for _ in 0..10_000 {
        match recovery.step(engine, session, io, None)? {
            Progress::Pending => {
                if std::mem::take(&mut io.reads_done) && io.heartbeat_after_reads {
                    session.transport(engine, true, io.now_ns)?;
                }
            }
            Progress::Recovered => return Ok(std::mem::take(&mut io.log)),
            Progress::AccountChanged => return Err("synthetic account changed".into()),
        }
    }
    Err("recovery did not finish".into())
}

fn history(log: &[Logged]) -> Vec<&Logged> {
    log.iter()
        .filter(|l| l.path.starts_with("/fapi/"))
        .collect()
}

fn span(l: &Logged) -> (u64, u64) {
    (
        l.parameters["startTime"].parse().unwrap(),
        l.parameters["endTime"].parse::<u64>().unwrap() + 1,
    )
}

#[test]
fn request_count_does_not_grow_with_runtime() {
    let dir = TempDir::new().unwrap();
    let (mut engine, mut session) = setup(&dir);
    let mut io = venue();
    let mut counts = vec![];
    // Every six hours for thirty days: crosses the seven-day Binance range.
    let mut end = T0 + HOUR;
    while end <= T0 + 30 * DAY {
        let log = round(&mut engine, &mut session, &mut io, end)
            .unwrap_or_else(|e| panic!("recovery at day {} failed: {e}", (end - T0) / DAY));
        for h in history(&log) {
            let (since, before) = span(h);
            assert_eq!(before, end);
            assert!(
                end - since <= 6 * HOUR + 10 * 60_000,
                "window {since}..{before}"
            );
        }
        counts.push(log.len());
        end += 6 * HOUR;
    }
    assert!(counts.len() > 100);
    assert!(counts.iter().all(|c| *c == counts[0]), "{counts:?}");
}

#[test]
fn long_interval_is_sharded_into_seven_day_requests() {
    let dir = TempDir::new().unwrap();
    let (mut engine, mut session) = setup(&dir);
    let mut io = venue();
    let end = T0 + 20 * DAY + 5;
    let log = round(&mut engine, &mut session, &mut io, end).unwrap();
    for path in [
        "/fapi/v1/allOrders",
        "/fapi/v1/userTrades",
        "/fapi/v1/income",
    ] {
        let spans: Vec<_> = history(&log)
            .into_iter()
            .filter(|l| l.path == path)
            .map(span)
            .collect();
        assert_eq!(spans.len(), 3, "{path}: {spans:?}");
        assert_eq!(spans[0].0, T0);
        assert_eq!(spans.last().unwrap().1, end);
        for w in spans.windows(2) {
            assert_eq!(w[0].1, w[1].0, "{path}: gap or overlap between shards");
        }
        assert!(spans.iter().all(|(a, b)| b - a <= SEVEN_DAYS && b > a));
    }
}

#[test]
fn duplicate_and_unordered_history_is_applied_once() {
    let dir = TempDir::new().unwrap();
    let (mut engine, mut session) = setup(&dir);
    let mut io = venue();
    let row = |id: u64, t: u64, amount: &str| {
        json!({"symbol": "BTCUSDC", "incomeType": "FUNDING_FEE", "income": amount,
               "asset": "USDC", "info": "", "time": t, "tranId": id, "tradeId": ""})
    };
    // Unordered, with an exact duplicate inside the same page.
    io.income = vec![
        row(2, T0 + 50 * 60_000, "-0.2500"),
        row(1, T0 + 10 * 60_000, "1.0000"),
        row(2, T0 + 50 * 60_000, "-0.2500"),
    ];
    io.wallet_atoms = 10000000 + 10000 - 2500;
    let end = T0 + HOUR;
    round(&mut engine, &mut session, &mut io, end).unwrap();
    assert_eq!(engine.state().ledger.cash_product_atoms, 10000000 + 7500);
    // The next round re-reads the overlap: row 3 lands inside it, before the
    // previous boundary (late visibility); rows 1-2 must not double count.
    io.income.push(row(3, end - 60_000, "0.5000"));
    io.income.push(row(2, T0 + 50 * 60_000, "-0.2500"));
    io.wallet_atoms += 5000;
    round(&mut engine, &mut session, &mut io, end + HOUR).unwrap();
    assert_eq!(engine.state().ledger.cash_product_atoms, 10000000 + 12500);
}

#[test]
fn watermark_survives_restart() {
    let dir = TempDir::new().unwrap();
    let wal = dir.path().join("core.wal");
    let mut io = venue();
    let first_end = T0 + 10 * DAY;
    {
        let (mut engine, mut session) = setup(&dir);
        round(&mut engine, &mut session, &mut io, T0 + 5 * DAY).unwrap();
        round(&mut engine, &mut session, &mut io, first_end).unwrap();
    }
    let mut engine = Engine::resume(&wal, 1 << 22).unwrap();
    let mut session = Session::new(binding(), &engine, Default::default()).unwrap();
    let end = first_end + HOUR;
    let log = round(&mut engine, &mut session, &mut io, end).unwrap();
    let spans: Vec<_> = history(&log).into_iter().map(span).collect();
    assert_eq!(spans.len(), 3, "{spans:?}");
    for (since, before) in spans {
        assert_eq!(before, end);
        assert!(
            since < first_end && since > first_end - HOUR,
            "since {since}"
        );
    }
}

#[test]
fn retention_gap_is_reported_not_retried() {
    let dir = TempDir::new().unwrap();
    let (mut engine, mut session) = setup(&dir);
    let mut io = venue();
    round(&mut engine, &mut session, &mut io, T0 + HOUR).unwrap();
    // Binance keeps trades/income three months and orders 90 days.
    let err =
        round(&mut engine, &mut session, &mut io, T0 + 120 * DAY).expect_err("gap must not pass");
    assert!(err.contains("retention gap"), "{err}");
    assert!(
        history(&io.log).is_empty(),
        "no history request after the gap is known"
    );
}

/// Recovery refuses a configured `maximum_orders` (100) above the venue's
/// MAX_NUM_ORDERS: the kernel would allow more open orders than the venue.
#[test]
fn recovery_refuses_more_orders_than_max_num_orders_allows() {
    let dir = TempDir::new().unwrap();
    let (mut engine, mut session) = setup(&dir);
    let mut io = venue();
    io.max_num_orders = Some(99);
    let refused = round(&mut engine, &mut session, &mut io, T0 + HOUR).unwrap_err();
    assert!(refused.contains("MAX_NUM_ORDERS"), "{refused}");
    io.max_num_orders = Some(100);
    round(&mut engine, &mut session, &mut io, T0 + HOUR).unwrap();
}

#[test]
fn a_config_update_after_the_mode_proof_blocks_the_commit() {
    let dir = TempDir::new().unwrap();
    let (mut engine, mut session) = setup(&dir);
    let mut io = venue();
    io.config_update_during_account_read = true;
    let error = round(&mut engine, &mut session, &mut io, T0 + HOUR).unwrap_err();
    assert_eq!(error, "synthetic account changed");
    assert!(engine.state().halted.contains(session::ACCOUNT_MODE_HALT));
    // The next cycle reads the modes after the update and may clear it.
    round(&mut engine, &mut session, &mut io, T0 + 2 * HOUR).unwrap();
    assert!(!engine.state().halted.contains(session::ACCOUNT_MODE_HALT));
}

/// The documented All-Orders row as an order of `client` on our symbol in
/// one-way mode: a market sell of 0.001 at `status`, inside the first hour.
fn external_order(client: &str, status: &str, executed: &str) -> Value {
    let mut v: Value =
        serde_json::from_str(include_str!("fixtures/binance/allOrders.json")).unwrap();
    let o = &mut v[0];
    o["clientOrderId"] = json!(client);
    o["symbol"] = json!("BTCUSDC");
    o["pair"] = json!("BTCUSDC");
    o["positionSide"] = json!("BOTH");
    o["side"] = json!("SELL");
    o["type"] = json!("MARKET");
    o["origType"] = json!("MARKET");
    o["origQty"] = json!("0.001");
    o["executedQty"] = json!(executed);
    o["status"] = json!(status);
    o["time"] = json!(T0 + 60_000);
    o["updateTime"] = json!(T0 + 60_000);
    v[0].take()
}

/// The documented Account-Trade-List row as the execution of that order.
fn external_trade() -> Value {
    let mut v: Value =
        serde_json::from_str(include_str!("fixtures/binance/userTrades.json")).unwrap();
    let r = &mut v[0];
    r["orderId"] = json!(1917641);
    r["symbol"] = json!("BTCUSDC");
    r["pair"] = json!("BTCUSDC");
    r["positionSide"] = json!("BOTH");
    r["marginAsset"] = json!("USDC");
    r["commissionAsset"] = json!("USDC");
    r["commission"] = json!("0.0001");
    r["price"] = json!("100.0");
    r["qty"] = json!("0.001");
    r["time"] = json!(T0 + 60_000);
    v[0].take()
}

#[test]
fn venue_closeouts_and_manual_fills_leave_the_account_unreconciled_not_invalid() {
    // Client ids documented for liquidation ("autoclose-XXX"), ADL
    // ("adl_autoclose") and delivery/delisting settlement
    // ("settlement_autoclose-"), and the example's own "abc" (a manual order).
    for client in [
        "autoclose-1917641",
        "adl_autoclose",
        "settlement_autoclose-1917641",
        "abc",
    ] {
        let dir = TempDir::new().unwrap();
        let (mut engine, mut session) = setup(&dir);
        let mut io = venue();
        io.orders = vec![external_order(client, "FILLED", "0.001")];
        io.trades = vec![external_trade()];
        io.position = Some(("-0.001", "100.0"));
        let error = round(&mut engine, &mut session, &mut io, T0 + HOUR).unwrap_err();
        assert_eq!(error, "synthetic account changed", "{client}");
        let state = engine.state();
        assert!(
            state.halted.contains("account_refresh_required"),
            "{client}"
        );
        assert_eq!(state.ledger.position, 0, "{client}: not booked");
        let issues = &state.recovery.as_ref().unwrap().issues;
        assert!(
            issues.contains(&"position_difference".to_string()),
            "{issues:?}"
        );
    }
}

#[test]
fn a_cancelled_manual_order_without_fills_does_not_block_recovery() {
    let dir = TempDir::new().unwrap();
    let (mut engine, mut session) = setup(&dir);
    let mut io = venue();
    io.orders = vec![external_order("abc", "CANCELED", "0")];
    round(&mut engine, &mut session, &mut io, T0 + HOUR).unwrap();
    let state = engine.state();
    assert!(!state.halted.contains("account_refresh_required"));
    assert!(state.recovery.as_ref().unwrap().issues.is_empty());
}

#[test]
fn an_open_order_this_system_did_not_place_keeps_the_account_unreconciled() {
    let dir = TempDir::new().unwrap();
    let (mut engine, mut session) = setup(&dir);
    let mut io = venue();
    io.open_orders = vec![external_order("abc", "NEW", "0")];
    let error = round(&mut engine, &mut session, &mut io, T0 + HOUR).unwrap_err();
    assert_eq!(error, "synthetic account changed");
    assert!(engine.state().halted.contains("account_refresh_required"));
}

#[test]
fn a_first_api_rebate_finer_than_the_money_unit_is_booked_and_reconciles() {
    let dir = TempDir::new().unwrap();
    let (mut engine, mut session) = setup(&dir);
    let mut io = venue();
    // The documented income row shape, as a USDC API rebate of 0.01234567
    // (no symbol) and a USDT transfer, which moves another wallet.
    let mut rows: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/binance/income.json")).unwrap();
    rows[0]["time"] = json!(T0 + 60_000);
    let mut rebate = rows[0].clone();
    rebate["incomeType"] = json!("API_REBATE");
    rebate["info"] = json!("API_REBATE");
    rebate["income"] = json!("0.01234567");
    rebate["asset"] = json!("USDC");
    rebate["tranId"] = json!(1);
    io.income = vec![rows[0].clone(), rebate];
    // The venue's USDC wallet, to its own 8 decimals.
    io.wallet_text = Some("1000.01234567");
    round(&mut engine, &mut session, &mut io, T0 + HOUR).unwrap();
    let ledger = &engine.state().ledger;
    assert_eq!(ledger.cash_product_atoms, 10000000 + 123);
    assert_eq!(ledger.fee_residual(), -4_567 * 10i128.pow(10));
    assert!(engine.state().recovery.as_ref().unwrap().issues.is_empty());
}

/// Audit 2026-11-11 (P4): the overlap watermark was read from the state it
/// was checked against, so "the private stream covers the REST snapshot"
/// always held. It is now the private transport cursor when the account
/// reads ended, plus one: a stream silent since before the snapshot does
/// not commit; one frame after it does. Synthetic venue, not a live one.
#[test]
fn a_private_stream_silent_since_the_snapshot_does_not_cover_it() {
    let dir = TempDir::new().unwrap();
    let (mut engine, mut session) = setup(&dir);
    let mut io = venue();
    io.heartbeat_after_reads = false;
    let error = round(&mut engine, &mut session, &mut io, T0 + HOUR).unwrap_err();
    assert_eq!(error, "recovery did not finish");
    assert!(
        engine.state().recovery.is_none(),
        "no reconciliation committed"
    );
    let dir = TempDir::new().unwrap();
    let (mut engine, mut session) = setup(&dir);
    let mut io = venue();
    round(&mut engine, &mut session, &mut io, T0 + HOUR).unwrap();
    assert!(engine.state().recovery.as_ref().unwrap().issues.is_empty());
}

/// The overlap requirement itself: every private cursor where it was before
/// the reads, the transport one frame past where it was after them.
#[test]
fn the_overlap_requires_one_private_frame_after_the_reads() {
    let before = BTreeMap::from([
        ("private/transport".to_string(), 4),
        ("private/fills".to_string(), 2),
    ]);
    let w = exchange_connectors::auto_recovery::overlap_watermarks(&before, 6).unwrap();
    assert_eq!(w["private/transport"], 7);
    assert_eq!(w["private/fills"], 2);
}

/// `policy()` with light refreshes between full cycles.
fn light_policy() -> Policy {
    Policy {
        light: Some(exchange_connectors::auto_recovery::LightPolicy {
            full_refresh_ms: 61_000,
            full_spacing_ms: 61_000,
            full_valid_ms: 121_000,
            commission_refresh_ms: 61_000,
        }),
        ..policy()
    }
}

/// One light refresh, a second after the last full cycle; returns its
/// outcome and the requests it made.
fn refresh(
    engine: &mut Engine,
    session: &mut Session,
    io: &mut Venue0,
) -> Result<(RefreshProgress, Vec<Logged>)> {
    io.now_ns += 1_000_000_000;
    session.transport(engine, true, io.now_ns)?;
    session.transport(engine, false, io.now_ns)?;
    io.log.clear();
    let mut refresh = Refresh::new(&binding(), light_policy(), io.now_ns)?;
    for _ in 0..10_000 {
        match refresh.step(engine, session, io, None)? {
            RefreshProgress::Pending => {
                if std::mem::take(&mut io.reads_done) && io.heartbeat_after_reads {
                    session.transport(engine, true, io.now_ns)?;
                }
            }
            done => return Ok((done, std::mem::take(&mut io.log))),
        }
    }
    Err("light refresh did not finish".into())
}

/// Review 7 (C1): a light refresh reads only the current state (account,
/// positions, open orders, mark) and, when it agrees with the kernel after
/// a clean full cycle, commits nothing but the renewal. Synthetic venue.
#[test]
fn a_light_refresh_reads_only_the_current_state() {
    let dir = TempDir::new().unwrap();
    let (mut engine, mut session) = setup(&dir);
    let mut io = venue();
    round(&mut engine, &mut session, &mut io, T0 + HOUR).unwrap();
    let report = engine.state().recovery.clone().unwrap();
    let (progress, log) = refresh(&mut engine, &mut session, &mut io).unwrap();
    assert_eq!(progress, RefreshProgress::Renewed);
    let paths: Vec<_> = log.iter().map(|l| l.path.as_str()).collect();
    assert_eq!(paths, ["Account", "Positions", "OpenOrders", "Mark"]);
    // No reconciliation or watermark is written by it.
    let after = engine.state().recovery.clone().unwrap();
    assert_eq!(after.snapshot_hash, report.snapshot_hash);
    assert!(
        engine.state().halted.is_empty(),
        "{:?}",
        engine.state().halted
    );
}

/// Review 7 (C1): a light refresh that finds the venue's account different
/// from the kernel's latches `account_refresh_required` (no new risk) and
/// escalates; the next light refresh then refuses before any read, so only
/// a full reconciliation can clear it. Synthetic venue.
#[test]
fn a_light_refresh_that_finds_a_difference_latches_and_escalates() {
    for (name, change) in [
        ("equivalent_cash_difference", 0),
        ("position_difference", 1),
        ("missing_known_order", 2),
    ] {
        let dir = TempDir::new().unwrap();
        let (mut engine, mut session) = setup(&dir);
        let mut io = venue();
        round(&mut engine, &mut session, &mut io, T0 + HOUR).unwrap();
        match change {
            // Cash moved at the venue without a private event.
            0 => io.wallet_atoms += 1,
            1 => io.position = Some(("0.001", "100.0")),
            // An open order the kernel does not know is live elsewhere: a
            // venue order of ours the kernel believes live is missing.
            _ => {
                let mut state = engine.state().clone();
                let mut order = mm_core::orders::Order::new(1, 1000).unwrap();
                order.pending = mm_core::orders::Pending::None;
                state.orders.insert(
                    7,
                    mm_core::engine::ManagedOrder {
                        order,
                        generation: 1,
                        price: 1000,
                        reduce_only: false,
                    },
                );
                drop(engine);
                engine = Engine::from_state(&dir.path().join("c2.wal"), state, 1 << 22).unwrap();
                binding().bind_engine(&mut engine).unwrap();
            }
        }
        let (progress, _) = refresh(&mut engine, &mut session, &mut io).unwrap();
        let RefreshProgress::Escalate(reason) = progress else {
            panic!("{name}: {progress:?}");
        };
        assert!(reason.contains(name), "{name}: {reason}");
        assert!(
            engine.state().halted.contains("account_refresh_required"),
            "{name}"
        );
        assert!(engine.state().health.is_none());
        let (progress, log) = refresh(&mut engine, &mut session, &mut io).unwrap();
        assert!(
            matches!(&progress, RefreshProgress::Escalate(r) if r.contains("account_refresh_required")),
            "{progress:?}"
        );
        assert!(log.is_empty(), "refused before any read: {log:?}");
    }
}

/// Review 7 (C1): a private stream gap never renews by a light refresh.
/// Every gap (loss, sequence gap, unanchored delta, missing snapshot) and
/// an account event latch a halt that only a full reconciliation clears;
/// while one is latched a light refresh refuses before any read. An
/// account event during the reads escalates too. Synthetic venue.
#[test]
fn a_private_stream_gap_is_never_renewed_by_a_light_refresh() {
    for halt in [
        "private_connection_lost",
        "private_stream_gap",
        "private_sequence_unanchored",
        "private_snapshot_missing",
        "private_evidence_invalid",
        "account_refresh_required",
    ] {
        let dir = TempDir::new().unwrap();
        let (mut engine, mut session) = setup(&dir);
        let mut io = venue();
        round(&mut engine, &mut session, &mut io, T0 + HOUR).unwrap();
        engine
            .apply(Event::Trip {
                reason: halt.into(),
            })
            .unwrap();
        let (progress, log) = refresh(&mut engine, &mut session, &mut io).unwrap();
        assert!(
            matches!(&progress, RefreshProgress::Escalate(r) if r.contains(halt)),
            "{halt}: {progress:?}"
        );
        assert!(log.is_empty(), "{halt}: {log:?}");
        assert!(engine.state().health.is_none());
    }
    // An ACCOUNT_CONFIG_UPDATE arriving while the account is read.
    let dir = TempDir::new().unwrap();
    let (mut engine, mut session) = setup(&dir);
    let mut io = venue();
    round(&mut engine, &mut session, &mut io, T0 + HOUR).unwrap();
    io.config_update_during_account_read = true;
    let (progress, _) = refresh(&mut engine, &mut session, &mut io).unwrap();
    assert!(
        matches!(&progress, RefreshProgress::Escalate(r) if r.contains(session::ACCOUNT_MODE_HALT)),
        "{progress:?}"
    );
    // A stream silent since before the reads does not cover them: no
    // renewal (the cycle runs out of its bound instead).
    let dir = TempDir::new().unwrap();
    let (mut engine, mut session) = setup(&dir);
    let mut io = venue();
    round(&mut engine, &mut session, &mut io, T0 + HOUR).unwrap();
    io.heartbeat_after_reads = false;
    assert_eq!(
        refresh(&mut engine, &mut session, &mut io).unwrap_err(),
        "light refresh did not finish"
    );
}
