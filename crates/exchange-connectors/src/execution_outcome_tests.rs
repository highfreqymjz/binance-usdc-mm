//! Order-write responses through the production `AsyncDispatch::poll` path.
//! The worker result is injected; no socket, account or credential is used.
//! Bodies follow the official examples with our instrument, client id, price
//! and quantity substituted:
//! <https://docs.kraken.com/api-reference/order-management/send-order>,
//! <https://docs.kraken.com/api-reference/order-management/cancel-order>,
//! <https://developers.binance.com/docs/derivatives/usds-margined-futures/trade/rest-api/New-Order>,
//! <https://developers.binance.com/docs/derivatives/usds-margined-futures/error-code>.
use super::*;
use crate::Environment;
use mm_core::{
    contracts::{Capabilities, Contract},
    engine::{AccountHealth, CommandStatus, Config, Intent, ManagedOrder},
    joint::{identity::Identity, market::OrderKey},
    orders::{Order, Pending},
    request_budget::CounterSnapshot,
};
use serde_json::{Value, json};
use std::sync::{Arc, atomic::AtomicBool};

pub(crate) const POST: u64 = 7;
const TIME: TimeRange = TimeRange {
    lower_ms: 1,
    upper_ms: 2,
};

pub(crate) fn binding(venue: Venue) -> Binding {
    let symbol = if venue == Venue::Kraken {
        "PF_XBTUSD"
    } else {
        "BTCUSDC"
    };
    Binding {
        venue,
        environment: Environment::Demo,
        deployment: "offline-test-only".into(),
        contract: Contract {
            identity: Identity {
                venue: venue.name().into(),
                account: "synthetic".into(),
                instrument: symbol.into(),
                settlement_currency: if venue == Venue::Kraken {
                    "USD"
                } else {
                    "USDC"
                }
                .into(),
                rules_version: 1,
                model_version: 1,
                mandate_version: 1,
            },
            limits: trading_types::rules::LimitRules {
                symbol: symbol.into(),
                version: 1,
                units: trading_types::Units {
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
        mandate: mm_core::risk::RiskMandate {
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
        requests: mm_core::request_budget::ManagedRequests::new(
            1,
            BTreeMap::from([(
                "account".into(),
                mm_core::request_budget::Limit {
                    window_ms: 60000,
                    capacity: 100,
                },
            )]),
            ["place", "cancel", "amend", "reduce", "deadman", "query"]
                .into_iter()
                .map(|s| (s.into(), BTreeMap::from([("account".into(), 1)])))
                .collect(),
            100,
            100,
        )
        .unwrap(),
        safety_policy: mm_core::safety::Policy {
            provenance: "synthetic".into(),
            health_ttl_ms: 1000,
            countdown_ms: 10000,
            delivery_budget_ms: 100,
            renewal_interval_ms: None,
        },
        // The contract has no fee schedule and the posts below are placed in
        // the state directly; the fee gate (also checked at the send) has
        // its own tests in mm-core `safe_exit`.
        fee_gate: mm_core::engine::FeeGate {
            enabled: false,
            ..Default::default()
        },
        price_band_gate: Default::default(),
        experiment: None,
    }
}

/// A reconciled, healthy, armed core, built with real events.
fn reconciled(b: &Binding, dir: &std::path::Path) -> State {
    reconciled_engine(b, dir).state().clone()
}
fn reconciled_engine(b: &Binding, dir: &std::path::Path) -> Engine {
    reconciled_engine_with(b, dir, config(b))
}
fn reconciled_engine_with(b: &Binding, dir: &std::path::Path, config: Config) -> Engine {
    let mut engine = Engine::create(&dir.join("base.wal"), config, 1 << 20).unwrap();
    engine
        .apply(Event::BookSnapshot(mm_core::facts::Snapshot {
            epoch: 1,
            sequence: 1,
            receive_ns: 0,
            bids: vec![mm_core::facts::Level {
                price: 495,
                quantity: 1,
            }],
            asks: vec![mm_core::facts::Level {
                price: 505,
                quantity: 1,
            }],
            coverage: mm_core::facts::Coverage {
                bid_floor: 495,
                ask_ceiling: 505,
            },
        }))
        .unwrap();
    engine
        .apply(Event::EvidenceFrame(Box::new(mm_core::input::Frame {
            run_id: "test".into(),
            identity: b.contract.identity.clone(),
            source: "private/test".into(),
            sequence: 1,
            receive_ns: 0,
            wall_time_ns: 0,
            exchange_time_ns: None,
            evidence_hash: "e".repeat(64),
            facts: vec![],
            delivered: None,
            continuous: None,
        })))
        .unwrap();
    engine
        .apply(Event::Reconciliation(Box::new(
            mm_core::recovery::Snapshot {
                identity: b.contract.identity.clone(),
                started_ns: 0,
                completed_ns: 0,
                private_watermarks: BTreeMap::from([("private/test".into(), 1)]),
                complete_orders: true,
                complete_fills: true,
                complete_cash: true,
                position: 0,
                equivalent_cash: engine.state().ledger.cash_product_atoms,
                equivalent_cash_tolerance: 0,
                money_decimals: b.contract.money_decimals,
                orders: vec![],
                evidence_hash: "f".repeat(64),
            },
        )))
        .unwrap();
    engine
        .apply(Event::RequestCounters {
            time: TIME,
            counters: vec![CounterSnapshot {
                dimension: "account".into(),
                window_start_ms: 0,
                used: 0,
            }],
        })
        .unwrap();
    engine
        .apply(Event::Health(AccountHealth {
            observed_ns: 0,
            valid_until_ns: 1_000_000_000,
            mark_price: 500,
            equity: 10_000_000,
            free_margin: 10_000_000,
            position_equity: None,
            reconciled_position: 0,
            facts_version: 1,
            public_valid_until_ns: 1_000_000_000,
            private_valid_until_ns: 1_000_000_000,
            strategy_valid_until_ns: 1_000_000_000,
            transport_valid_until_ns: 1_000_000_000,
            book_epoch: 1,
            book_sequence: 1,
        }))
        .unwrap();
    engine.apply(Event::DeadmanRequested { now_ns: 0 }).unwrap();
    engine
        .apply(Event::DeadmanConfirmed {
            now_ns: 0,
            generation: 1,
            countdown_ms: 10000,
        })
        .unwrap();
    assert!(engine.state().halted.is_empty());
    engine
}
fn intent(action: Action) -> Intent {
    Intent {
        command: Command {
            id: POST,
            after_ack: vec![],
            action,
        },
        status: CommandStatus::Prepared,
        created_ns: 0,
        expires_ns: 1_000_000_000,
        rule_version: 1,
        account_version: 1,
        resolved_evidence: None,
        receipt: None,
        request_serial: None,
        previous_price: None,
    }
}
/// The synthetic model cannot emit a post, so the prepared order is placed in
/// the state directly; the send attempt itself is the real `Attempt` event.
pub(crate) fn attempted(
    venue: Venue,
    shape: impl FnOnce(&mut State),
) -> (tempfile::TempDir, Engine, Binding) {
    let b = binding(venue);
    let dir = tempfile::tempdir().unwrap();
    let mut state = reconciled(&b, dir.path());
    shape(&mut state);
    let mut engine = Engine::from_state(&dir.path().join("wal"), state, 1 << 20).unwrap();
    engine.take_command(POST, 1, TIME).unwrap();
    assert_eq!(status(&engine), CommandStatus::Attempted);
    (dir, engine, b)
}
/// `attempted`, with the engine bound to the adapter first (as a session
/// does), so the attempted state can then be driven through a `Session`.
pub(crate) fn attempted_bound(
    venue: Venue,
    shape: impl FnOnce(&mut State),
) -> (tempfile::TempDir, Engine, Binding) {
    let b = binding(venue);
    let dir = tempfile::tempdir().unwrap();
    let mut state = reconciled(&b, dir.path());
    shape(&mut state);
    let mut engine = Engine::from_state(&dir.path().join("wal"), state, 1 << 20).unwrap();
    b.bind_engine(&mut engine).unwrap();
    engine.take_command(POST, 1, TIME).unwrap();
    assert_eq!(status(&engine), CommandStatus::Attempted);
    (dir, engine, b)
}
pub(crate) fn post(state: &mut State) {
    state.orders.insert(
        POST,
        ManagedOrder {
            order: Order::new(1, 1).unwrap(),
            generation: 1,
            price: 495,
            reduce_only: false,
        },
    );
    state.commands.insert(
        POST,
        intent(Action::Post {
            key: OrderKey {
                id: POST,
                generation: 1,
            },
            side: 1,
            price: 99,
            lots: 1,
        }),
    );
}
/// A confirmed resting buy with a prepared cancel.
fn cancel(state: &mut State) {
    let mut order = Order::new(1, 1).unwrap();
    order.pending = Pending::Cancel;
    state.orders.insert(
        1,
        ManagedOrder {
            order,
            generation: 1,
            price: 495,
            reduce_only: false,
        },
    );
    state.commands.insert(
        POST,
        intent(Action::Cancel {
            key: OrderKey {
                id: 1,
                generation: 1,
            },
        }),
    );
}
/// A confirmed resting buy at 495 with a prepared amend to 500.
fn amend(state: &mut State) {
    let mut order = Order::new(1, 1).unwrap();
    order.pending = Pending::Amend { new_total: 1 };
    state.orders.insert(
        1,
        ManagedOrder {
            order,
            generation: 1,
            // Prepare reserves the higher of the old and new price.
            price: 500,
            reduce_only: false,
        },
    );
    let mut intent = intent(Action::Amend {
        key: OrderKey {
            id: 1,
            generation: 1,
        },
        new_generation: 2,
        price: 100,
        total_lots: 1,
    });
    intent.previous_price = Some(495);
    state.commands.insert(POST, intent);
}
/// A long position of one lot with a prepared reduce-only IOC sell.
fn reduce(state: &mut State) {
    state.ledger.position = 1;
    state.health.as_mut().unwrap().reconciled_position = 1;
    state.orders.insert(
        POST,
        ManagedOrder {
            order: Order::new(-1, 1).unwrap(),
            generation: 1,
            price: 495,
            reduce_only: true,
        },
    );
    state.commands.insert(
        POST,
        intent(Action::Reduce {
            side: -1,
            lots: 1,
            limit: Some(99),
        }),
    );
}
fn http(status: u16, body: Value) -> Result<Response> {
    Ok(Response {
        continuation_token: None,
        complete: true,
        status,
        body: serde_json::to_vec(&body).unwrap(),
        retry_after_seconds: None,
        counters: Default::default(),
    })
}
pub(crate) fn poll(
    engine: &mut Engine,
    b: &Binding,
    result: Result<Response>,
    started: bool,
) -> handoff::Outcome {
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    sender.send(result).unwrap();
    let mut task = AsyncDispatch {
        id: POST,
        binding: b.clone(),
        upper_server_ms: TIME.upper_ms,
        maximum_response_bytes: 1 << 16,
        permit: Arc::new(AtomicBool::new(false)),
        receiver,
        started: Arc::new(AtomicBool::new(started)),
        finished: false,
        timeout_ns: 1_000_000_000,
    };
    task.poll(engine).unwrap().unwrap()
}
pub(crate) fn status(engine: &Engine) -> CommandStatus {
    engine.state().commands[&POST].status
}
pub(crate) fn needs_recovery(engine: &Engine) -> bool {
    engine.state().halted.contains("reconciliation_required")
        || matches!(
            engine.next_work(engine.state().clock_ns, 100),
            Ok(mm_core::engine::Work::Reconcile)
        )
}
fn kraken_order(b: &Binding, side: &str, reduce_only: bool) -> Value {
    json!({"orderId":"179f9af8-e45e-469d-b3e9-2fd4675cb7d0","cliOrdId":b.client_id(POST).unwrap(),
        "type":"post","symbol":"PF_XBTUSD","side":side,"quantity":0.001,"filled":0,"limitPrice":49.5,
        "reduceOnly":reduce_only,"timestamp":"2019-09-05T16:33:50.734Z",
        "lastUpdateTimestamp":"2019-09-05T16:33:50.734Z"})
}
fn kraken_send(state: &str, event: Value) -> Value {
    json!({"result":"success","sendStatus":{"order_id":"179f9af8-e45e-469d-b3e9-2fd4675cb7d0",
        "status":state,"receivedTime":"2019-09-05T16:33:50.734Z","orderEvents":[event]},
        "serverTime":"2019-09-05T16:33:50.734Z"})
}
fn binance_order(b: &Binding, id: u64, state: &str, side: &str) -> Value {
    json!({"clientOrderId":b.client_id(id).unwrap(),"cumQty":"0","cumQuote":"0","executedQty":"0",
        "orderId":22542179,"avgPrice":"0.00000","origQty":"0.001","price":"49.5","reduceOnly":false,
        "side":side,"positionSide":"BOTH","status":state,"stopPrice":"0","closePosition":false,
        "symbol":"BTCUSDC","timeInForce":"GTX","type":"LIMIT","origType":"LIMIT","updateTime":1566818724722u64})
}

#[test]
fn kraken_placed_response_confirms_the_post_without_recovery() {
    let (_dir, mut engine, b) = attempted(Venue::Kraken, post);
    let body = kraken_send(
        "placed",
        json!({"type":"PLACE","order":kraken_order(&b, "buy", false),"reducedQuantity":null}),
    );
    let outcome = poll(&mut engine, &b, http(200, body), true);
    assert_eq!(outcome.uncertainty, None);
    assert_eq!(status(&engine), CommandStatus::Confirmed);
    let order = &engine.state().orders[&POST].order;
    assert_eq!(
        (order.pending, order.terminal, order.remaining_bound()),
        (Pending::None, false, 1)
    );
    assert!(!needs_recovery(&engine));
}

#[test]
fn kraken_post_would_execute_releases_the_reservation_in_the_same_step() {
    let (_dir, mut engine, b) = attempted(Venue::Kraken, post);
    let body = kraken_send(
        "postWouldExecute",
        json!({"type":"REJECT","uid":"179f9af8-e45e-469d-b3e9-2fd4675cb7d0",
            "reason":"POST_WOULD_EXECUTE","order":kraken_order(&b, "buy", false)}),
    );
    let outcome = poll(&mut engine, &b, http(200, body), true);
    assert_eq!(outcome.uncertainty, None);
    assert_eq!(status(&engine), CommandStatus::Rejected);
    let order = &engine.state().orders[&POST].order;
    assert_eq!(
        (order.pending, order.terminal, order.remaining_bound()),
        (Pending::None, true, 0)
    );
    assert!(!needs_recovery(&engine));
}

#[test]
fn binance_new_order_response_confirms_and_gtx_reject_releases() {
    let (_dir, mut engine, b) = attempted(Venue::Binance, post);
    let outcome = poll(
        &mut engine,
        &b,
        http(200, binance_order(&b, POST, "NEW", "BUY")),
        true,
    );
    assert_eq!(outcome.uncertainty, None);
    assert_eq!(status(&engine), CommandStatus::Confirmed);
    assert!(!needs_recovery(&engine));

    let (_dir, mut engine, b) = attempted(Venue::Binance, post);
    let body = json!({"code":-5022,"msg":"Due to the order could not be executed as maker, the Post Only order will be rejected."});
    let outcome = poll(&mut engine, &b, http(400, body), true);
    assert_eq!(outcome.uncertainty, None);
    assert_eq!(status(&engine), CommandStatus::Rejected);
    assert_eq!(engine.state().orders[&POST].order.remaining_bound(), 0);
    assert!(!needs_recovery(&engine));
}

/// general-info: every response carries X-MBX-USED-WEIGHT-*, order responses
/// X-MBX-ORDER-COUNT-*. A counter named like a budget dimension raises it;
/// -1015 TOO_MANY_ORDERS refuses the order and blocks every further send.
#[test]
fn binance_usage_counters_and_order_rate_limit_reach_the_request_budget() {
    let dimension = "x-mbx-order-count-10s";
    let (_dir, mut engine, b) = attempted(Venue::Binance, |state| {
        post(state);
        state.requests.budget.limits.insert(
            dimension.into(),
            mm_core::request_budget::Limit {
                window_ms: 10_000,
                capacity: 300,
            },
        );
    });
    let mut response = http(200, binance_order(&b, POST, "NEW", "BUY")).unwrap();
    response.counters = BTreeMap::from([
        (dimension.to_owned(), 3),
        ("x-mbx-used-weight-1m".to_owned(), 9),
    ]);
    poll(&mut engine, &b, Ok(response), true);
    assert_eq!(status(&engine), CommandStatus::Confirmed);
    let budget = &engine.state().requests.budget;
    assert_eq!(budget.usage[dimension][&0].observed, 3);
    assert!(!budget.usage.contains_key("x-mbx-used-weight-1m"));
    assert_eq!(budget.blocked_until_ms, 0);

    let (_dir, mut engine, b) = attempted(Venue::Binance, post);
    let body = json!({"code":-1015,"msg":"Too many new orders; current limit is 300 orders per 10 SECOND."});
    poll(&mut engine, &b, http(400, body), true);
    assert_eq!(status(&engine), CommandStatus::Rejected);
    // No Retry-After: the longest budget window (1 minute) plus the margin.
    assert_eq!(
        engine.state().requests.budget.blocked_until_ms,
        TIME.upper_ms + 65_000
    );
}

/// general-info: "IP bans are tracked and scale in duration for repeat
/// offenders, from 2 minutes to 3 days." A 429 without Retry-After cools
/// down for the longest budget window plus a margin, doubling while the
/// throttles repeat; a 418 without it for the longest documented ban. Both
/// are bounded, kept in the core WAL across a restart, and the startup
/// refuses every request until they end.
#[test]
fn rate_limits_without_retry_after_cool_down_for_a_bounded_persisted_time() {
    let ban = mm_core::request_budget::DOCUMENTED_MAXIMUM_BAN_MS;
    for (status, until) in [(429, TIME.upper_ms + 65_000), (418, TIME.upper_ms + ban)] {
        let body = json!({"code":-1003,"msg":"Too many requests"});
        // On the order path.
        let (_dir, mut engine, b) = attempted(Venue::Binance, post);
        poll(&mut engine, &b, http(status, body.clone()), true);
        let budget = &engine.state().requests.budget;
        assert_eq!(budget.blocked_until_ms, until, "{status}");
        assert_eq!(budget.throttle_streak, 1);
        // Through the core WAL and a restart.
        let dir = tempfile::tempdir().unwrap();
        let wal = dir.path().join("core.wal");
        let mut engine = Engine::create(&wal, config(&b), 1 << 20).unwrap();
        record_usage(&mut engine, &http(status, body).unwrap(), TIME).unwrap();
        engine.commit_pending().unwrap();
        drop(engine);
        let resumed = Engine::resume(&wal, 1 << 20).unwrap();
        let budget = &resumed.state().requests.budget;
        assert_eq!(budget.blocked_until_ms, until, "{status} after restart");
        assert_eq!(budget.throttle_streak, 1);
        assert!(crate::driver::refuse_while_cooling_down(until, until, 0).is_err());
        crate::driver::refuse_while_cooling_down(until, until + 1, 0).unwrap();
    }
}

/// A Retry-After is honoured as given, never shortened.
#[test]
fn a_retry_after_is_never_shortened() {
    let (_dir, mut engine, b) = attempted(Venue::Binance, post);
    let mut response = http(429, json!({"code":-1003,"msg":"Too many requests"})).unwrap();
    response.retry_after_seconds = Some(7);
    poll(&mut engine, &b, Ok(response), true);
    assert_eq!(
        engine.state().requests.budget.blocked_until_ms,
        TIME.upper_ms + 7_000
    );
}

/// Repeated throttles double the cooldown; the first success once it has
/// ended starts the next one from the first step again. A success seen
/// before the end does not.
#[test]
fn the_first_success_after_a_cooldown_resets_the_doubling() {
    let (_dir, mut engine, b) = attempted(Venue::Kraken, post);
    let limited = || http(200, json!({"result":"error","error":"apiLimitExceeded"})).unwrap();
    poll(&mut engine, &b, Ok(limited()), true);
    let first = engine.state().requests.budget.blocked_until_ms;
    assert_eq!(first, TIME.upper_ms + 65_000);
    let at = |ms| TimeRange {
        lower_ms: ms,
        upper_ms: ms,
    };
    record_usage(&mut engine, &limited(), at(first)).unwrap();
    let second = engine.state().requests.budget.blocked_until_ms;
    assert_eq!(second, first + 130_000);
    assert_eq!(engine.state().requests.budget.throttle_streak, 2);
    let ok = http(200, json!({"result":"success"})).unwrap();
    record_usage(&mut engine, &ok, at(second - 1)).unwrap();
    assert_eq!(engine.state().requests.budget.throttle_streak, 2);
    record_usage(&mut engine, &ok, at(second)).unwrap();
    assert_eq!(engine.state().requests.budget.throttle_streak, 0);
    record_usage(&mut engine, &limited(), at(second)).unwrap();
    assert_eq!(
        engine.state().requests.budget.blocked_until_ms,
        second + 65_000
    );
}

#[test]
fn unproven_results_stay_unknown_and_keep_the_reservation() {
    let b = binding(Venue::Kraken);
    let foreign = {
        let mut order = kraken_order(&b, "buy", false);
        order["cliOrdId"] = json!("someone-else");
        kraken_send(
            "placed",
            json!({"type":"PLACE","order":order,"reducedQuantity":null}),
        )
    };
    let cases: Vec<(&str, Result<Response>)> = vec![
        ("timeout", Err("timed out".into())),
        (
            "http 500",
            http(500, json!({"result":"error","error":"Server Error"})),
        ),
        (
            "unlisted status",
            http(200, kraken_send("tooManyOrders", json!({"type":"REJECT"}))),
        ),
        (
            "duplicate client id",
            http(
                200,
                kraken_send("clientOrderIdAlreadyExist", json!({"type":"REJECT"})),
            ),
        ),
        (
            "authentication",
            http(200, json!({"result":"error","error":"authenticationError"})),
        ),
        (
            "not JSON",
            Ok(Response {
                continuation_token: None,
                complete: true,
                status: 200,
                body: b"<html>".to_vec(),
                retry_after_seconds: None,
                counters: Default::default(),
            }),
        ),
        (
            "truncated",
            Ok(Response {
                continuation_token: None,
                complete: false,
                status: 200,
                body: vec![],
                retry_after_seconds: None,
                counters: Default::default(),
            }),
        ),
        ("acceptance of another order", http(200, foreign)),
    ];
    for (name, result) in cases {
        let (_dir, mut engine, b) = attempted(Venue::Kraken, post);
        let outcome = poll(&mut engine, &b, result, true);
        assert!(outcome.uncertainty.is_some(), "{name}");
        assert_eq!(status(&engine), CommandStatus::Unknown, "{name}");
        let order = &engine.state().orders[&POST].order;
        assert_eq!(
            (order.pending, order.remaining_bound()),
            (Pending::UnknownPlace, 1),
            "{name}"
        );
        assert!(needs_recovery(&engine), "{name}");
    }
}

#[test]
fn write_that_never_reached_the_socket_is_released() {
    let (_dir, mut engine, b) = attempted(Venue::Kraken, post);
    let outcome = poll(
        &mut engine,
        &b,
        Err("asynchronous write permit revoked before send".into()),
        false,
    );
    assert!(!outcome.sent);
    assert_eq!(outcome.uncertainty, None);
    assert_eq!(status(&engine), CommandStatus::Rejected);
    assert_eq!(engine.state().orders[&POST].order.remaining_bound(), 0);
    assert!(!needs_recovery(&engine));
}

#[test]
fn cancel_confirms_only_on_a_cancelled_order_and_never_infers_absence() {
    let (_dir, mut engine, b) = attempted(Venue::Kraken, cancel);
    let mut order = kraken_order(&b, "buy", false);
    order["cliOrdId"] = json!(b.client_id(1).unwrap());
    let body = json!({"result":"success","cancelStatus":{"status":"cancelled",
        "order_id":"179f9af8-e45e-469d-b3e9-2fd4675cb7d0","receivedTime":"2020-07-22T13:26:20.806Z",
        "orderEvents":[{"type":"CANCEL","uid":"179f9af8-e45e-469d-b3e9-2fd4675cb7d0","order":order}]},
        "serverTime":"2020-07-22T13:26:20.806Z"});
    let outcome = poll(&mut engine, &b, http(200, body), true);
    assert_eq!(outcome.uncertainty, None);
    assert_eq!(status(&engine), CommandStatus::Confirmed);
    assert!(engine.state().orders[&1].order.terminal);

    for (venue, code, body) in [
        (
            Venue::Kraken,
            200,
            json!({"result":"success","cancelStatus":{"status":"notFound",
            "receivedTime":"2020-07-22T13:26:20.806Z"},"serverTime":"2020-07-22T13:26:20.806Z"}),
        ),
        (
            Venue::Kraken,
            200,
            json!({"result":"success","cancelStatus":{"status":"filled",
            "receivedTime":"2020-07-22T13:26:20.806Z"},"serverTime":"2020-07-22T13:26:20.806Z"}),
        ),
        (
            Venue::Binance,
            400,
            json!({"code":-2011,"msg":"Unknown order sent."}),
        ),
        (
            Venue::Binance,
            400,
            json!({"code":-2013,"msg":"Order does not exist."}),
        ),
    ] {
        let (_dir, mut engine, b) = attempted(venue, cancel);
        let outcome = poll(&mut engine, &b, http(code, body), true);
        assert!(outcome.uncertainty.is_some());
        assert_eq!(status(&engine), CommandStatus::Unknown);
        let order = &engine.state().orders[&1].order;
        assert_eq!(
            (order.pending, order.terminal, order.remaining_bound()),
            (Pending::UnknownCancel, false, 1)
        );
        assert!(needs_recovery(&engine));
    }
}

#[test]
fn reduce_refusal_releases_but_acknowledgement_waits_for_executions() {
    let (_dir, mut engine, b) = attempted(Venue::Kraken, reduce);
    let body = kraken_send(
        "iocWouldNotExecute",
        json!({"type":"REJECT","uid":"179f9af8-e45e-469d-b3e9-2fd4675cb7d0",
            "reason":"IOC_WOULD_NOT_EXECUTE","order":kraken_order(&b, "sell", true)}),
    );
    let outcome = poll(&mut engine, &b, http(200, body), true);
    assert_eq!(outcome.uncertainty, None);
    assert_eq!(status(&engine), CommandStatus::Rejected);
    assert!(engine.state().orders[&POST].order.terminal);
    assert!(!needs_recovery(&engine));

    let (_dir, mut engine, b) = attempted(Venue::Binance, reduce);
    let outcome = poll(
        &mut engine,
        &b,
        http(200, binance_order(&b, POST, "NEW", "SELL")),
        true,
    );
    assert!(outcome.uncertainty.is_some());
    assert_eq!(status(&engine), CommandStatus::Unknown);
    assert!(needs_recovery(&engine));
}

#[test]
fn amend_outcomes_follow_the_documented_edit_status() {
    let edit_order = |b: &Binding, price: f64| {
        let mut o = kraken_order(b, "buy", false);
        o["cliOrdId"] = json!(b.client_id(1).unwrap());
        o["limitPrice"] = json!(price);
        o
    };
    let edit = |state: &str, events: Value| {
        json!({"result":"success","editStatus":{"status":state,"orderId":"179f9af8-e45e-469d-b3e9-2fd4675cb7d0",
            "receivedTime":"2019-09-05T16:33:50.734Z","orderEvents":events},
            "serverTime":"2019-09-05T16:33:50.734Z"})
    };

    // Accepted: the new price and generation are booked, no recovery.
    let (_dir, mut engine, b) = attempted(Venue::Kraken, amend);
    let body = edit(
        "edited",
        json!([{"type":"EDIT","old":edit_order(&b, 49.5),"new":edit_order(&b, 50.0),"reducedQuantity":null}]),
    );
    let outcome = poll(&mut engine, &b, http(200, body), true);
    assert_eq!(outcome.uncertainty, None);
    assert_eq!(status(&engine), CommandStatus::Confirmed);
    let managed = &engine.state().orders[&1];
    assert_eq!(
        (managed.generation, managed.price, managed.order.pending),
        (2, 500, Pending::None)
    );
    assert!(!needs_recovery(&engine));

    // Refused edit: the order stays live at its old price.
    for (venue, code, body) in [
        (Venue::Kraken, 200, edit("editAlreadyHeld", json!([]))),
        (
            Venue::Binance,
            400,
            json!({"code":-4014,"msg":"Price not increased by tick size."}),
        ),
    ] {
        let (_dir, mut engine, b) = attempted(venue, amend);
        let outcome = poll(&mut engine, &b, http(code, body), true);
        assert_eq!(outcome.uncertainty, None, "{venue:?}");
        assert_eq!(status(&engine), CommandStatus::Rejected, "{venue:?}");
        let managed = &engine.state().orders[&1];
        assert_eq!(
            (
                managed.generation,
                managed.price,
                managed.order.pending,
                managed.order.remaining_bound()
            ),
            (1, 495, Pending::None, 1),
            "{venue:?}"
        );
        assert!(!needs_recovery(&engine), "{venue:?}");
    }

    // Documented to cancel or shrink the order: never "unchanged".
    for (venue, code, body) in [
        (Venue::Kraken, 200, edit("postWouldExecute", json!([]))),
        (Venue::Kraken, 200, edit("iocWouldNotExecute", json!([]))),
        (Venue::Kraken, 200, edit("orderForEditNotFound", json!([]))),
        (
            Venue::Binance,
            400,
            json!({"code":-5022,"msg":"Due to the order could not be executed as maker, the Post Only order will be rejected."}),
        ),
    ] {
        let (_dir, mut engine, b) = attempted(venue, amend);
        let outcome = poll(&mut engine, &b, http(code, body), true);
        assert!(outcome.uncertainty.is_some(), "{venue:?}");
        assert_eq!(status(&engine), CommandStatus::Unknown, "{venue:?}");
        assert_eq!(
            engine.state().orders[&1].order.pending,
            Pending::UnknownAmend { new_total: 1 },
            "{venue:?}"
        );
        assert!(needs_recovery(&engine), "{venue:?}");
    }
}

/// The pre-send durability point. `Engine::take_command` (the `Attempt` the
/// order worker waits for) returns only after the attempt and every record
/// before it, group-committed observations included, are fsynced, and only
/// after the barrier that makes the raw evidence WAL durable has run.
#[test]
fn take_command_makes_every_deferred_record_durable_before_the_send() {
    use mm_core::journal::{GroupCommit, Journal};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let b = binding(Venue::Kraken);
    let dir = tempfile::tempdir().unwrap();
    let mut state = reconciled(&b, dir.path());
    post(&mut state);
    let path = dir.path().join("wal");
    let mut engine = Engine::from_state(&path, state, 1 << 20).unwrap();
    engine
        .set_group_commit(Some(GroupCommit {
            maximum_records: usize::MAX,
            maximum_bytes: usize::MAX,
            maximum_age: std::time::Duration::from_secs(3600),
        }))
        .unwrap();
    let barriers = Arc::new(AtomicUsize::new(0));
    let seen = barriers.clone();
    let watched = path.clone();
    engine.set_journal_barrier(Box::new(move || {
        // Runs before the core batch is written: nothing deferred yet on disk.
        assert_eq!(Journal::read(&watched, 1 << 20).unwrap().len(), 1);
        seen.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }));
    let feed = mm_core::health::FeedHealth {
        last_receive_ns: Some(0),
        valid_until_ns: Some(1_000_000_000),
        ..mm_core::health::FeedHealth::healthy()
    };
    let health = mm_core::health::SystemHealth {
        book: feed.clone(),
        trade: feed.clone(),
        reference: feed.clone(),
        private: feed.clone(),
        account: feed.clone(),
        model: feed,
    };
    for _ in 0..5 {
        let event = Event::HealthSystem {
            health: health.clone(),
            receive_ns: 0,
        };
        assert!(engine.deferrable(&event));
        engine.apply(event).unwrap();
    }
    assert_eq!(engine.pending_records(), 5);
    assert_eq!(Journal::read(&path, 1 << 20).unwrap().len(), 1);
    engine.take_command(POST, 1, TIME).unwrap();
    // Everything the send depends on is on disk before the worker can start.
    let rows = Journal::read(&path, 1 << 20).unwrap();
    assert_eq!(rows.len(), 7);
    assert!(rows[6].payload.get("Attempt").is_some());
    assert_eq!(barriers.load(Ordering::Relaxed), 1);
    assert_eq!(engine.pending_records(), 0);
}

/// Only observations no external effect can follow without a later durable
/// record are deferred; every send, halt and plan is durable at once.
#[test]
fn only_observation_records_are_deferred() {
    let (_dir, engine, b) = attempted(Venue::Kraken, post);
    let mut engine = engine;
    engine.set_group_commit(Some(Default::default())).unwrap();
    let public = mm_core::input::Frame {
        run_id: "test".into(),
        identity: b.contract.identity.clone(),
        source: "public_book".into(),
        sequence: 1,
        receive_ns: 0,
        wall_time_ns: 0,
        exchange_time_ns: None,
        evidence_hash: "e".repeat(64),
        facts: vec![],
        delivered: None,
        continuous: None,
    };
    let mut private = public.clone();
    private.source = "private/fills".into();
    assert!(engine.deferrable(&Event::EvidenceApplied {
        frame: Box::new(public.clone()),
        applied_ns: 0,
        public_transport: true,
    }));
    assert!(!engine.deferrable(&Event::EvidenceApplied {
        frame: Box::new(private),
        applied_ns: 0,
        public_transport: false,
    }));
    for durable in [
        Event::Attempt {
            command_id: POST,
            now_ns: 1,
            accounting_time: TIME,
        },
        Event::Trip { reason: "x".into() },
        Event::BookInvalid { reason: "x".into() },
        Event::Timeout { command_id: POST },
        Event::ModelUnavailable {
            reason: "x".into(),
            now_ns: 0,
        },
    ] {
        assert!(!engine.deferrable(&durable), "{durable:?}");
    }
    engine.set_group_commit(None).unwrap();
    assert!(!engine.deferrable(&Event::EvidenceApplied {
        frame: Box::new(public),
        applied_ns: 0,
        public_transport: true,
    }));
}

// Integration finding: Kraken `wouldNotReducePosition` was a plain refusal,
// released at once, and the safe exit planned the same reduce next round.
// The venue says its inventory is not ours: the position is unconfirmed and
// must be reconciled before another reduce.
#[test]
fn reduce_refused_as_not_reducing_unconfirms_the_position() {
    let (_dir, mut engine, b) = attempted(Venue::Kraken, reduce);
    engine
        .apply(mm_core::engine::Event::Trip {
            reason: "mark_loss_limit".into(),
        })
        .unwrap();
    let body = kraken_send(
        "wouldNotReducePosition",
        json!({"type":"REJECT","uid":"179f9af8-e45e-469d-b3e9-2fd4675cb7d0",
            "reason":"WOULD_NOT_REDUCE_POSITION","order":kraken_order(&b, "sell", true)}),
    );
    let outcome = poll(&mut engine, &b, http(200, body), true);
    assert_eq!(outcome.uncertainty, None);
    assert_eq!(status(&engine), CommandStatus::Rejected);
    assert_eq!(engine.state().reduce_refusals, 1);
    assert!(!engine.state().position_confirmed);
    assert!(needs_recovery(&engine));

    // Binance: -2022 ReduceOnly rejected says the same.
    let (_dir, mut engine, b) = attempted(Venue::Binance, reduce);
    let outcome = poll(
        &mut engine,
        &b,
        http(
            400,
            json!({"code":-2022,"msg":"ReduceOnly Order is rejected."}),
        ),
        true,
    );
    assert_eq!(outcome.uncertainty, None);
    assert_eq!(status(&engine), CommandStatus::Rejected);
    assert_eq!(engine.state().reduce_refusals, 1);

    // An IOC that found nothing at the touch is not about the position.
    let (_dir, mut engine, b) = attempted(Venue::Kraken, reduce);
    let body = kraken_send(
        "iocWouldNotExecute",
        json!({"type":"REJECT","uid":"179f9af8-e45e-469d-b3e9-2fd4675cb7d0",
            "reason":"IOC_WOULD_NOT_EXECUTE","order":kraken_order(&b, "sell", true)}),
    );
    poll(&mut engine, &b, http(200, body), true);
    assert_eq!(engine.state().reduce_refusals, 0);
}

/// What the fatal-stop exit (`daemon::exit_work_pending`) waits for, on
/// real kernel state: a halted core with a resting order has an emergency
/// cancel to plan and then to send; once its `Attempt` is durable nothing
/// more is pending, and the deadman covers the rest.
#[test]
fn a_fatal_stop_waits_for_the_emergency_cancel_to_be_attempted() {
    let b = binding(Venue::Kraken);
    let dir = tempfile::tempdir().unwrap();
    let mut state = reconciled(&b, dir.path());
    let mut order = Order::new(1, 1).unwrap();
    order.pending = Pending::None;
    state.orders.insert(
        1,
        ManagedOrder {
            order,
            generation: 1,
            price: 495,
            reduce_only: false,
        },
    );
    let path = dir.path().join("wal");
    let mut engine = Engine::from_state(&path, state, 1 << 20).unwrap();
    // Not halted: a resting quote is the model's to manage.
    assert!(!crate::daemon::exit_work_pending(engine.state(), 1).unwrap());
    engine
        .apply(Event::Trip {
            reason: crate::daemon::PUBLIC_OVERLOAD_HALT.into(),
        })
        .unwrap();
    assert!(crate::daemon::exit_work_pending(engine.state(), 1).unwrap());
    let (exit, plan) = engine.state().exit_plan(1, 100).unwrap().unwrap();
    assert!(matches!(
        plan.commands[..],
        [Command {
            id: 100,
            action: Action::Cancel { .. },
            ..
        }]
    ));
    engine
        .apply(Event::SafeExit {
            exit,
            plan,
            now_ns: 1,
            expires_ns: 1_000_000,
        })
        .unwrap();
    assert!(crate::daemon::exit_work_pending(engine.state(), 1).unwrap());
    engine.take_command(100, 1, TIME).unwrap();
    let rows = mm_core::journal::Journal::read(&path, 1 << 20).unwrap();
    assert!(rows.last().unwrap().payload.get("Attempt").is_some());
    assert!(!crate::daemon::exit_work_pending(engine.state(), 1).unwrap());
}

/// The driver keeps running after a deadman renewal that completed in this
/// poll unconfirmed (recorded unknown); any other failure stays fatal.
#[test]
fn only_an_unconfirmed_renewal_completed_now_counts_as_lost() {
    use mm_core::service::{Attempt, Kind};
    let dir = tempfile::tempdir().unwrap();
    for venue in [Venue::Binance, Venue::Kraken] {
        let b = binding(venue);
        let path = dir.path().join(venue.name());
        std::fs::create_dir(&path).unwrap();
        let mut engine = reconciled_engine(&b, &path);
        let attempt = |id, kind, now_ns| {
            Event::ServiceAttempt(Attempt {
                id,
                kind,
                request_hash: "a".repeat(64),
                now_ns,
                accounting_time: TIME,
            })
        };
        engine.apply(attempt(1, Kind::Deadman, 1_000_000)).unwrap();
        // In flight: not completed, so not lost.
        assert!(!crate::driver::renewal_lost(&engine, None, None));
        engine
            .apply(Event::ServiceResult {
                id: 1,
                evidence_hash: None,
            })
            .unwrap();
        assert!(crate::driver::renewal_lost(&engine, None, Some(1)));
        // Completed in an earlier poll: a failure now is something else.
        assert!(!crate::driver::renewal_lost(&engine, Some(1), Some(1)));
        // A read recorded unknown is not a renewal.
        engine.apply(attempt(2, Kind::Query, 1_000_000)).unwrap();
        engine
            .apply(Event::ServiceResult {
                id: 2,
                evidence_hash: None,
            })
            .unwrap();
        assert!(!crate::driver::renewal_lost(&engine, Some(1), Some(2)));
        // A confirmed renewal is not lost.
        // Past the first attempt's delivery budget.
        engine
            .apply(attempt(3, Kind::Deadman, 200_000_000))
            .unwrap();
        engine
            .apply(Event::ServiceRenewed {
                id: 3,
                now_ns: 200_000_000,
                countdown_ms: 10_000,
                evidence_hash: "b".repeat(64),
            })
            .unwrap();
        assert!(!crate::driver::renewal_lost(&engine, Some(2), Some(3)));
    }
}

/// A prepared post is due no later than the earliest of its intent's expiry
/// and every account health deadline; a write admitted now must complete
/// (admission plus request timeout) strictly before it. One that cannot is
/// deferred by the driver (nothing admitted or sent), not a fatal stop;
/// any other refusal stays an error.
#[test]
fn a_quote_write_that_cannot_finish_before_its_health_deadline_is_deferred() {
    let dir = tempfile::tempdir().unwrap();
    let b = binding(Venue::Binance);
    let mut state = reconciled(&b, dir.path());
    post(&mut state);
    state.commands.get_mut(&POST).unwrap().expires_ns = 2_000_000_000;
    let health = state.health.as_mut().unwrap();
    health.private_valid_until_ns = 900_000_000;
    let deadline = crate::execution::write_deadline(&state, POST).unwrap();
    assert_eq!(deadline, 900_000_000);
    assert!(crate::execution::write_fits(
        deadline,
        0,
        400_000_000,
        400_000_000
    ));
    assert!(!crate::execution::write_fits(
        deadline,
        100_000_000,
        400_000_000,
        400_000_000
    ));
    assert!(!crate::execution::write_fits(
        deadline,
        0,
        500_000_000,
        400_000_000
    ));
    // A cancel rests on its intent alone.
    state.commands.get_mut(&POST).unwrap().command.action = Action::Cancel {
        key: OrderKey {
            id: POST,
            generation: 1,
        },
    };
    assert_eq!(
        crate::execution::write_deadline(&state, POST).unwrap(),
        2_000_000_000
    );
    assert!(
        crate::driver::defer_uncovered_write(crate::execution::WRITE_NOT_COVERED.into()).is_ok()
    );
    assert_eq!(
        crate::driver::defer_uncovered_write("transport environment mismatch".into()),
        Err("transport environment mismatch".to_string())
    );
}

/// An admitted post not yet at its socket is checked against the latest
/// committed state (`AsyncDispatch::recheck`, run by
/// `Driver::revalidate_pending` after each committed ingress batch): a new
/// book delta that leaves its price post-only and its facts usable keeps it;
/// one that makes it cross the book, or a halt, revokes it. A frame by
/// itself is never a reason.
#[test]
fn an_unsent_post_is_rechecked_on_the_latest_book_not_revoked_by_a_frame() {
    let (_dir, mut engine, b) = attempted(Venue::Binance, post);
    let (_sender, receiver) = std::sync::mpsc::sync_channel(1);
    let task = AsyncDispatch {
        id: POST,
        binding: b.clone(),
        upper_server_ms: TIME.upper_ms,
        maximum_response_bytes: 1 << 16,
        permit: Arc::new(AtomicBool::new(true)),
        receiver,
        started: Arc::new(AtomicBool::new(false)),
        finished: false,
        timeout_ns: 1_000,
    };
    assert!(task.unsent());
    task.recheck(engine.state(), 2).unwrap();
    let level = |price, quantity| mm_core::facts::Level { price, quantity };
    // A deeper bid: the touch is unchanged and the bid still rests.
    engine
        .apply(Event::BookDelta(mm_core::facts::Delta {
            epoch: 1,
            parent_sequence: 1,
            sequence: 2,
            receive_ns: 2,
            bids: vec![level(490, 1)],
            asks: vec![],
        }))
        .unwrap();
    task.recheck(engine.state(), 3).unwrap();
    engine
        .apply(Event::Trip {
            reason: "test_halt".into(),
        })
        .unwrap();
    assert!(task.recheck(engine.state(), 6).is_err());
    task.cancel_unsent();
    assert!(!task.unsent());
    // The book now offers at the bid's price (the state as the canonical
    // book would leave it): a post-only write would cross.
    let (_dir, engine, _) = attempted(Venue::Binance, |state| {
        post(state);
        state.book.bids.remove(&495);
        state.book.bids.insert(490, 1);
        state.book.asks.insert(495, 1);
    });
    let crossed = engine
        .state()
        .attempt_still_admissible(POST, 2)
        .unwrap_err();
    assert!(crossed.contains("cross"), "{crossed}");
}

/// Recovery-query bookkeeping (attempt, raw response, result, observed
/// usage, exclusive windows) waits in the group commit instead of being
/// fsynced per read; a send that may depend on it (an order write's
/// `Attempt`, here) is durable only after all of it is on disk before it.
/// A deadman attempt and a throttle stay durable at once.
#[test]
fn query_records_wait_for_one_commit_that_precedes_every_dependent_write() {
    use mm_core::journal::{GroupCommit, Journal};
    let b = binding(Venue::Binance);
    let dir = tempfile::tempdir().unwrap();
    let mut state = reconciled(&b, dir.path());
    post(&mut state);
    let path = dir.path().join("wal");
    let mut engine = Engine::from_state(&path, state, 1 << 20).unwrap();
    engine
        .set_group_commit(Some(GroupCommit {
            maximum_records: usize::MAX,
            maximum_bytes: usize::MAX,
            maximum_age: std::time::Duration::from_secs(3600),
        }))
        .unwrap();
    let on_disk = || Journal::read(&path, 1 << 20).unwrap().len();
    let base = on_disk();
    let attempt = |id, kind| {
        Event::ServiceAttempt(mm_core::service::Attempt {
            id,
            kind,
            request_hash: "a".repeat(64),
            now_ns: 1,
            accounting_time: TIME,
        })
    };
    for id in [1, 2] {
        let event = attempt(id, mm_core::service::Kind::Query);
        assert!(engine.deferrable(&event));
        engine.apply(event).unwrap();
        let response = Event::ServiceResponse {
            id,
            raw: "{}".into(),
        };
        assert!(engine.deferrable(&response));
        engine.apply(response).unwrap();
        let result = Event::ServiceResult {
            id,
            evidence_hash: Some("b".repeat(64)),
        };
        assert!(engine.deferrable(&result));
        engine.apply(result).unwrap();
    }
    assert_eq!(engine.pending_records(), 6);
    assert_eq!(on_disk(), base, "query records were fsynced one by one");
    let deadman = attempt(3, mm_core::service::Kind::Deadman);
    assert!(!engine.deferrable(&deadman));
    assert!(!engine.deferrable(&Event::RequestThrottled {
        upper_server_ms: 2,
        retry_after_ms: Some(1000),
        ban: false,
    }));
    engine.take_command(POST, 2, TIME).unwrap();
    let rows = Journal::read(&path, 1 << 20).unwrap();
    assert_eq!(rows.len(), base + 7);
    assert!(rows.last().unwrap().payload.get("Attempt").is_some());
    let deferred: Vec<_> = rows[base..base + 6]
        .iter()
        .map(|r| {
            r.payload
                .as_object()
                .unwrap()
                .keys()
                .next()
                .unwrap()
                .clone()
        })
        .collect();
    assert_eq!(
        deferred,
        [
            "ServiceAttempt",
            "ServiceResponse",
            "ServiceResult",
            "ServiceAttempt",
            "ServiceResponse",
            "ServiceResult"
        ]
    );
    assert_eq!(engine.pending_records(), 0);
}

/// A stop that begins while the kernel holds a prepared, never attempted
/// quote (the race behind `halt_driver_failure` and an unclean stop in
/// `e2e_binance_resting_bid_is_cancelled_unverified_live`): the
/// emergency-only driver holds it instead of failing, the kernel never
/// submits it and withdraws it unsent at once, so the stop can settle flat.
/// Under another halt it is held and released at its expiry; without a
/// halt the watchdog keeps refusing it.
#[test]
fn a_stop_withdraws_a_prepared_quote_unsent() {
    use mm_core::engine::Work;
    let prepared = || {
        let b = binding(Venue::Binance);
        let dir = tempfile::tempdir().unwrap();
        let mut state = reconciled(&b, dir.path());
        post(&mut state);
        let engine = Engine::from_state(&dir.path().join("wal"), state, 1 << 20).unwrap();
        assert_eq!(status(&engine), CommandStatus::Prepared);
        (dir, engine)
    };
    let unsent_and_released = |engine: &Engine| {
        let intent = &engine.state().commands[&POST];
        assert_eq!(intent.status, CommandStatus::Abandoned);
        assert!(intent.request_serial.is_none() && intent.receipt.is_none());
        assert!(engine.state().orders[&POST].order.terminal);
        assert!(crate::daemon::shutdown_is_flat(engine.state()));
        crate::driver::watchdog_may_hold(engine).unwrap();
    };

    // No halt: the kernel would submit it, the watchdog refuses.
    let (_dir, mut engine) = prepared();
    assert!(matches!(
        engine.next_work(1, POST + 1).unwrap(),
        Work::Submit { command_id: POST }
    ));
    let refused = crate::driver::watchdog_may_hold(&engine).unwrap_err();
    assert_eq!(refused, "watchdog cannot submit risk-increasing commands");
    assert!(
        engine
            .apply(Event::WithdrawUnsent {
                command_id: POST,
                now_ns: 1,
            })
            .is_err()
    );

    // The stop: withdrawn at once, never submitted.
    engine
        .apply(Event::Trip {
            reason: mm_core::engine::SHUTDOWN_HALT.into(),
        })
        .unwrap();
    crate::driver::watchdog_may_hold(&engine).unwrap();
    assert!(matches!(
        engine.next_work(2, POST + 1).unwrap(),
        Work::Withdraw { command_id: POST }
    ));
    engine
        .apply(Event::WithdrawUnsent {
            command_id: POST,
            now_ns: 2,
        })
        .unwrap();
    assert_eq!(
        engine.state().commands[&POST].resolved_evidence.as_deref(),
        Some("withdrawn unsent: stop requested")
    );
    unsent_and_released(&engine);

    // Another halt: held, never submitted, released unsent at its expiry.
    let (_dir, mut engine) = prepared();
    engine
        .apply(Event::Trip {
            reason: "test_halt".into(),
        })
        .unwrap();
    crate::driver::watchdog_may_hold(&engine).unwrap();
    let expires = engine.state().commands[&POST].expires_ns;
    for now in [2, expires / 2, expires - 1] {
        let work = engine.next_work(now, POST + 1).unwrap();
        assert!(
            !matches!(work, Work::Submit { .. } | Work::Withdraw { .. }),
            "{work:?}"
        );
    }
    assert!(matches!(
        engine.next_work(expires, POST + 1).unwrap(),
        Work::ExpireUnsent { .. }
    ));
    engine
        .apply(Event::ExpireUnsent { now_ns: expires })
        .unwrap();
    unsent_and_released(&engine);
}

/// The restricted experiment's rule (`mm_core::experiment`) on a reconciled
/// flat account with bid 495 and ask 505 (ticks of 5): one post-only order
/// per side at the touch; nothing more while they are unresolved; a plan
/// that differs from the kernel's derivation is refused; a release install
/// is refused; the rate window and the session end stop new decisions, and
/// the session end exits by the kernel's own `session_expired` plan.
#[test]
fn the_experiment_rule_posts_at_the_touch_and_stops_at_its_limits() {
    use mm_core::engine::Work;
    let b = binding(Venue::Binance);
    let experiment = mm_core::experiment::Experiment {
        order_lots: 2,
        maximum_position_lots: 2,
        close_timeout_ms: 300,
        maximum_session_ms: 500,
        maximum_commands_per_minute: 3,
        intent_ttl_ms: 100,
    };
    let make = || {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config(&b);
        config.experiment = Some(experiment.clone());
        let engine = reconciled_engine_with(&b, dir.path(), config);
        (dir, engine)
    };
    let (_dir, mut engine) = make();
    let plan = engine.state().experiment_plan(1).unwrap().unwrap();
    let posts: Vec<_> = plan
        .commands
        .iter()
        .map(|c| match &c.action {
            Action::Post {
                side, price, lots, ..
            } => (*side, *price, *lots),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(posts, vec![(1, 99, 2), (-1, 101, 2)]);
    assert!(matches!(
        engine.next_work(1, 1).unwrap(),
        Work::DecideExperiment { .. }
    ));
    // Not the kernel's plan: refused, nothing prepared.
    let mut forged = plan.clone();
    if let Action::Post { price, .. } = &mut forged.commands[0].action {
        *price = 98;
    }
    assert!(
        engine
            .apply(Event::ExperimentDecision {
                plan: forged,
                now_ns: 1,
            })
            .is_err()
    );
    assert!(engine.state().commands.is_empty());
    engine
        .apply(Event::ExperimentDecision {
            plan: plan.clone(),
            now_ns: 1,
        })
        .unwrap();
    assert_eq!(engine.state().commands.len(), 2);
    assert_eq!(engine.state().experiment.started_ns, Some(1));
    // Prepared commands: no new decision; the kernel submits them.
    assert!(engine.state().experiment_plan(2).unwrap().is_none());
    assert!(matches!(
        engine.next_work(2, 3).unwrap(),
        Work::Submit { .. }
    ));
    // Unsent, they lapse; the rate window (3 a minute) then holds back the
    // next plan of two posts (4 in the window).
    engine
        .apply(Event::ExpireUnsent {
            now_ns: 200_000_000,
        })
        .unwrap();
    assert!(
        engine
            .state()
            .experiment_plan(200_000_002)
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        engine.next_work(200_000_002, 3).unwrap(),
        Work::WaitUntil { .. }
    ));
    // The session ends 500 ms after the first decision: no new risk, and
    // a flat, settled account finishes its session.
    assert!(
        engine
            .state()
            .experiment_plan(501_000_000)
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        engine.next_work(501_000_000, 3).unwrap(),
        Work::FinishSession | Work::Emergency { .. }
    ));

    // A release install is refused by an experiment kernel.
    let (_dir, mut engine) = make();
    let refused = engine
        .apply(Event::InstallRelease {
            artifact_sha256: "0".repeat(64),
            risk_resources: vec![],
        })
        .unwrap_err();
    assert!(refused.contains("experiment"), "{refused}");
}
