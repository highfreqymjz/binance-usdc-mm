//! Complete request goldens: for every account action on both venues, the
//! HTTP method, path, the full parameter set (nothing more, nothing less),
//! each value's format and the exact encoded query string, checked against
//! the official parameter tables named on each case (read 2026-11-12;
//! Binance pages under https://developers.binance.com/docs/derivatives/usds-margined-futures/,
//! some read through the legacy-docs/ mirror of the same path).
//!
//! Value formats in the tables: Binance prices and quantities are decimals
//! ("number (float)"), booleans the strings `true`/`false` ("enum (string)"),
//! timestamps integer milliseconds; Kraken sizes and prices are `number`,
//! `reduceOnly` a boolean, history times integer milliseconds, the deadman
//! timeout whole seconds. Our decimals carry the contract's fixed scale
//! (price 1 dp, quantity 3 dp in this binding).
//!
//! Offline only: these are our reading of the documentation, not live
//! traffic. Not verified against the real venue.
use super::*;
use crate::{
    execution::{Binding, WireRequest, prepare},
    history::{Kind as History, Pager},
    service::deadman_request,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use hmac::{Hmac, Mac};
use mm_core::{
    contracts::{Capabilities, Contract},
    engine::{CommandStatus, Config, Intent, ManagedOrder, State},
    joint::{
        control::{Action, Command},
        identity::Identity,
        market::OrderKey,
    },
};
use sha2::{Digest, Sha256, Sha512};

/// A fixed timestamp for goldens (general-info's example value).
pub(super) const T: u64 = 1_591_702_613_943;
pub(super) const SINCE: u64 = 1_591_700_000_000;
pub(super) const BEFORE: u64 = SINCE + 3_600_000;
pub(super) const DEADMAN_MS: u64 = 10_000;

pub(super) struct Case {
    pub name: &'static str,
    pub wire: WireRequest,
    /// Expected method, path and parameters.
    pub method: &'static str,
    pub path: &'static str,
    pub parameters: BTreeMap<String, String>,
    /// Expected encoded query before authentication: for Binance without
    /// `timestamp`/`recvWindow`/`signature`, for Kraken exactly as sent.
    pub encoded: String,
    pub private: bool,
}

pub(super) fn binding(venue: Venue) -> Binding {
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
            market_limits: Some(trading_types::rules::LimitRules {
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
            }),
            multiplier_numerator: 1,
            multiplier_denominator: 1,
            money_decimals: 4,
            capabilities: Capabilities {
                post_only: true,
                cancel: true,
                amend_loses_priority: true,
                reduce_only_limit: true,
                reduce_only_market: true,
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
            ["place", "cancel", "amend", "reduce"]
                .into_iter()
                .map(|s| (s.into(), BTreeMap::from([("account".into(), 1)])))
                .collect(),
            100,
            100,
        )
        .unwrap(),
        safety_policy: mm_core::safety::Policy {
            renewal_interval_ms: None,
            provenance: "synthetic".into(),
            health_ttl_ms: 1000,
            countdown_ms: DEADMAN_MS,
            delivery_budget_ms: 100,
        },
        fee_gate: Default::default(),
        price_band_gate: Default::default(),
        experiment: None,
    }
}

/// The wire request `prepare` builds for `action`, held as durable command 77
/// with a resting buy order 42 for amends.
fn prepared(b: &Binding, action: Action) -> WireRequest {
    let mut state = State::new(config(b)).unwrap();
    let command = Command {
        id: 77,
        after_ack: vec![],
        action,
    };
    state.commands.insert(
        77,
        Intent {
            command: command.clone(),
            status: CommandStatus::Prepared,
            created_ns: 0,
            expires_ns: 10000000000,
            rule_version: 1,
            account_version: 1,
            resolved_evidence: None,
            receipt: None,
            request_serial: None,
            previous_price: None,
        },
    );
    state.orders.insert(
        42,
        ManagedOrder {
            order: mm_core::orders::Order::new(1, 1000).unwrap(),
            generation: 0,
            price: 1000,
            reduce_only: false,
        },
    );
    prepare(b, &state, &command).unwrap()
}

fn key(id: u64) -> OrderKey {
    OrderKey { id, generation: 0 }
}
fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}
fn history(b: &Binding, kind: History) -> WireRequest {
    Pager::new(b.clone(), kind, SINCE, BEFORE, 1)
        .unwrap()
        .request()
        .unwrap()
}

/// A client that is never asked to send: only `signed_parts` is used.
pub(super) fn offline_client(venue: Venue) -> Client {
    Client::with_transport(
        venue,
        Environment::Demo,
        super::Transport::injected(
            ureq::Agent::new_with_defaults(),
            Arc::new(crate::network::Egress::new()),
        ),
        Duration::from_secs(1),
        1,
    )
    .unwrap()
}

/// Fresh random fake credentials (never read from the environment). The
/// Kraken secret is base64, as its signing requires.
pub(super) fn random_credentials(venue: Venue) -> (Credentials, Vec<u8>) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seed = format!(
        "{:?}{}{}",
        std::time::SystemTime::now(),
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    );
    let a = Sha512::digest(seed.as_bytes());
    let key: String = a[..16].iter().map(|b| format!("{b:02x}")).collect();
    let raw = a[16..].to_vec();
    let secret = match venue {
        Venue::Binance => raw.iter().map(|b| format!("{b:02x}")).collect::<String>(),
        Venue::Kraken => STANDARD.encode(&raw),
    }
    .into_bytes();
    (
        Credentials::new(format!("fake{key}"), secret.clone()).unwrap(),
        secret,
    )
}

/// Binance: lower-case hex HMAC-SHA256 of the exact string (general-info).
pub(super) fn binance_hmac(secret: &[u8], payload: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).unwrap();
    mac.update(payload.as_bytes());
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
/// Kraken: the futures-rest guide's five steps, independent of `auth.rs`.
pub(super) fn kraken_authent(secret_b64: &[u8], post_data: &str, path: &str) -> String {
    let digest = Sha256::digest(format!("{post_data}{path}").as_bytes());
    let mut mac = Hmac::<Sha512>::new_from_slice(&STANDARD.decode(secret_b64).unwrap()).unwrap();
    mac.update(&digest);
    STANDARD.encode(mac.finalize().into_bytes())
}

pub(super) fn cases(venue: Venue) -> Vec<Case> {
    let b = binding(venue);
    let id = |n: u64| b.client_id(n).unwrap();
    let (id1, id42, id77) = (id(1), id(42), id(77));
    let client = offline_client(venue);
    let query = |q: Query, client_id: Option<&str>| {
        client
            .query_wire(q, &b.contract.identity.instrument, client_id)
            .unwrap()
    };
    let post = Action::Post {
        key: key(1),
        side: 1,
        price: 200,
        lots: 125,
    };
    let cancel = Action::Cancel { key: key(42) };
    let amend = Action::Amend {
        key: key(42),
        new_generation: 1,
        price: 201,
        total_lots: 500,
    };
    let reduce_ioc = Action::Reduce {
        side: -1,
        lots: 2,
        limit: Some(190),
    };
    let reduce_market = Action::Reduce {
        side: -1,
        lots: 2,
        limit: None,
    };
    let (since, last) = (SINCE.to_string(), (BEFORE - 1).to_string());
    let before = BEFORE.to_string();
    let case = |name, wire: WireRequest, private, method, path, p: &[(&str, &str)]| {
        let parameters = params(p);
        Case {
            name,
            encoded: crate::auth::form(&parameters),
            wire,
            method,
            path,
            parameters,
            private,
        }
    };
    match venue {
        Venue::Binance => vec![
            // New Order (TRADE): trade/rest-api (POST /fapi/v1/order).
            // LIMIT needs timeInForce, quantity, price; GTX = post only;
            // newClientOrderId matches ^[\.A-Z\:/a-z0-9_-]{1,36}$ (34 chars).
            case(
                "post",
                prepared(&b, post),
                true,
                "POST",
                "/fapi/v1/order",
                &[
                    ("newClientOrderId", &id1),
                    ("price", "100.0"),
                    ("quantity", "0.125"),
                    ("side", "BUY"),
                    ("symbol", "BTCUSDC"),
                    ("timeInForce", "GTX"),
                    ("type", "LIMIT"),
                ],
            ),
            // Cancel Order (TRADE): trade/rest-api/Cancel-Order. symbol is
            // mandatory; "Either orderId or origClientOrderId must be sent".
            case(
                "cancel",
                prepared(&b, cancel),
                true,
                "DELETE",
                "/fapi/v1/order",
                &[("origClientOrderId", &id42), ("symbol", "BTCUSDC")],
            ),
            // Modify Order (TRADE): trade/rest-api/Modify-Order. symbol,
            // side, quantity, price mandatory ("Both quantity and price must
            // be sent"); one of orderId / origClientOrderId.
            case(
                "amend",
                prepared(&b, amend),
                true,
                "PUT",
                "/fapi/v1/order",
                &[
                    ("origClientOrderId", &id42),
                    ("price", "100.5"),
                    ("quantity", "0.500"),
                    ("side", "BUY"),
                    ("symbol", "BTCUSDC"),
                ],
            ),
            // New Order, LIMIT IOC with reduceOnly "true" (one-way mode:
            // reduceOnly "Cannot be sent in Hedge Mode").
            case(
                "reduce_limit_ioc",
                prepared(&b, reduce_ioc),
                true,
                "POST",
                "/fapi/v1/order",
                &[
                    ("newClientOrderId", &id77),
                    ("price", "95.0"),
                    ("quantity", "0.002"),
                    ("reduceOnly", "true"),
                    ("side", "SELL"),
                    ("symbol", "BTCUSDC"),
                    ("timeInForce", "IOC"),
                    ("type", "LIMIT"),
                ],
            ),
            // New Order, MARKET: quantity only, no price or timeInForce.
            case(
                "reduce_market",
                prepared(&b, reduce_market),
                true,
                "POST",
                "/fapi/v1/order",
                &[
                    ("newClientOrderId", &id77),
                    ("quantity", "0.002"),
                    ("reduceOnly", "true"),
                    ("side", "SELL"),
                    ("symbol", "BTCUSDC"),
                    ("type", "MARKET"),
                ],
            ),
            // Auto-Cancel All Open Orders: trade/rest-api/Auto-Cancel-All-
            // Open-Orders. symbol, countdownTime (ms, "1000 for 1 second").
            case(
                "deadman",
                deadman_request(&b, DEADMAN_MS).unwrap(),
                true,
                "POST",
                "/fapi/v1/countdownCancelAll",
                &[("countdownTime", "10000"), ("symbol", "BTCUSDC")],
            ),
            // Query Order (USER_DATA): trade/rest-api/Query-Order.
            case(
                "query_order",
                query(Query::Order, Some(&id42)).0,
                true,
                "GET",
                "/fapi/v1/order",
                &[("origClientOrderId", &id42), ("symbol", "BTCUSDC")],
            ),
            // Current All Open Orders: trade/rest-api/Current-All-Open-Orders
            // (symbol optional; weight 1 with it, 40 without).
            case(
                "open_orders",
                query(Query::OpenOrders, None).0,
                true,
                "GET",
                "/fapi/v1/openOrders",
                &[("symbol", "BTCUSDC")],
            ),
            // Account Trade List: trade/rest-api/Account-Trade-List (limit
            // default 500, max 1000).
            case(
                "fills",
                query(Query::Fills, None).0,
                true,
                "GET",
                "/fapi/v1/userTrades",
                &[("limit", "1000"), ("symbol", "BTCUSDC")],
            ),
            // Same page: startTime/endTime at most 7 days apart; fromId
            // "cannot be sent with startTime or endTime".
            case(
                "fill_history",
                history(&b, History::Fills),
                true,
                "GET",
                "/fapi/v1/userTrades",
                &[
                    ("endTime", &last),
                    ("limit", "1000"),
                    ("startTime", &since),
                    ("symbol", "BTCUSDC"),
                ],
            ),
            // All Orders: trade/rest-api/All-Orders (limit max 1000, period
            // under 7 days).
            case(
                "order_history",
                history(&b, History::Orders),
                true,
                "GET",
                "/fapi/v1/allOrders",
                &[
                    ("endTime", &last),
                    ("limit", "1000"),
                    ("startTime", &since),
                    ("symbol", "BTCUSDC"),
                ],
            ),
            // Get Income History: account/rest-api/Get-Income-History
            // (startTime/endTime inclusive, limit max 1000, no page).
            case(
                "cash_history",
                history(&b, History::Cash),
                true,
                "GET",
                "/fapi/v1/income",
                &[("endTime", &last), ("limit", "1000"), ("startTime", &since)],
            ),
            // Position Information V3: trade/rest-api/Position-Information-V3.
            case(
                "positions",
                query(Query::Positions, None).0,
                true,
                "GET",
                "/fapi/v3/positionRisk",
                &[("symbol", "BTCUSDC")],
            ),
            // Account Information V3: account/rest-api/Account-Information-V3
            // (recvWindow, timestamp only).
            case(
                "account",
                query(Query::Account, None).0,
                true,
                "GET",
                "/fapi/v3/account",
                &[],
            ),
        ],
        Venue::Kraken => vec![
            // Send order: https://docs.kraken.com/api/docs/futures-api/trading/send-order
            // (orderType post; symbol, side buy|sell, size number,
            // limitPrice number, cliOrdId max 100).
            case(
                "post",
                prepared(&b, post),
                true,
                "POST",
                "/derivatives/api/v3/sendorder",
                &[
                    ("cliOrdId", &id1),
                    ("limitPrice", "100.0"),
                    ("orderType", "post"),
                    ("side", "buy"),
                    ("size", "0.125"),
                    ("symbol", "PF_XBTUSD"),
                ],
            ),
            // Cancel order: https://docs.kraken.com/api/docs/futures-api/trading/cancel-order (order_id or cliOrdId).
            case(
                "cancel",
                prepared(&b, cancel),
                true,
                "POST",
                "/derivatives/api/v3/cancelorder",
                &[("cliOrdId", &id42)],
            ),
            // Edit order: https://docs.kraken.com/api/docs/futures-api/trading/edit-order-spring (qtyMode ABSOLUTE: "the
            // total order size, including past fills, is set to size";
            // default RELATIVE).
            case(
                "amend",
                prepared(&b, amend),
                true,
                "POST",
                "/derivatives/api/v3/editorder",
                &[
                    ("cliOrdId", &id42),
                    ("limitPrice", "100.5"),
                    ("qtyMode", "ABSOLUTE"),
                    ("size", "0.500"),
                ],
            ),
            // Send order, orderType ioc, reduceOnly boolean.
            case(
                "reduce_limit_ioc",
                prepared(&b, reduce_ioc),
                true,
                "POST",
                "/derivatives/api/v3/sendorder",
                &[
                    ("cliOrdId", &id77),
                    ("limitPrice", "95.0"),
                    ("orderType", "ioc"),
                    ("reduceOnly", "true"),
                    ("side", "sell"),
                    ("size", "0.002"),
                    ("symbol", "PF_XBTUSD"),
                ],
            ),
            // Send order, orderType mkt: no limitPrice.
            case(
                "reduce_market",
                prepared(&b, reduce_market),
                true,
                "POST",
                "/derivatives/api/v3/sendorder",
                &[
                    ("cliOrdId", &id77),
                    ("orderType", "mkt"),
                    ("reduceOnly", "true"),
                    ("side", "sell"),
                    ("size", "0.002"),
                    ("symbol", "PF_XBTUSD"),
                ],
            ),
            // Dead man's switch: https://docs.kraken.com/api-reference/order-management/dead-mans-switch
            // (timeout, uint32, "specified in seconds").
            case(
                "deadman",
                deadman_request(&b, DEADMAN_MS).unwrap(),
                true,
                "POST",
                "/derivatives/api/v3/cancelallordersafter",
                &[("timeout", "10")],
            ),
            // Get specific orders' status: https://docs.kraken.com/api/docs/futures-api/trading/get-order-status
            // (cliOrdIds: array of string in query; one element).
            case(
                "query_order",
                query(Query::Order, Some(&id42)).0,
                true,
                "POST",
                "/derivatives/api/v3/orders/status",
                &[("cliOrdIds", &id42)],
            ),
            // Get open orders: https://docs.kraken.com/api/docs/futures-api/trading/get-open-orders (no parameters).
            case(
                "open_orders",
                query(Query::OpenOrders, None).0,
                true,
                "GET",
                "/derivatives/api/v3/openorders",
                &[],
            ),
            // Get your fills: https://docs.kraken.com/api/docs/futures-api/trading/get-fills (lastFillTime optional).
            case(
                "fills",
                query(Query::Fills, None).0,
                true,
                "GET",
                "/derivatives/api/v3/fills",
                &[],
            ),
            // Get execution events: https://docs.kraken.com/api-reference/account-history/get-execution-events
            // (since/before ms, sort asc|desc, count max 1000, tradeable).
            case(
                "fill_history",
                history(&b, History::Fills),
                true,
                "GET",
                "/api/history/v3/executions",
                &[
                    ("before", &before),
                    ("count", "1000"),
                    ("since", &since),
                    ("sort", "asc"),
                    ("tradeable", "PF_XBTUSD"),
                ],
            ),
            // Get order events: https://docs.kraken.com/api-reference/account-history/get-order-events
            case(
                "order_history",
                history(&b, History::Orders),
                true,
                "GET",
                "/api/history/v3/orders",
                &[
                    ("before", &before),
                    ("count", "1000"),
                    ("since", &since),
                    ("sort", "asc"),
                    ("tradeable", "PF_XBTUSD"),
                ],
            ),
            // Get account log: https://docs.kraken.com/api-reference/account-history/get-account-log
            case(
                "cash_history",
                history(&b, History::Cash),
                true,
                "GET",
                "/api/history/v3/account-log",
                &[
                    ("before", &before),
                    ("count", "1000"),
                    ("since", &since),
                    ("sort", "asc"),
                ],
            ),
            // Get open positions: https://docs.kraken.com/api/docs/futures-api/trading/get-open-positions
            case(
                "positions",
                query(Query::Positions, None).0,
                true,
                "GET",
                "/derivatives/api/v3/openpositions",
                &[],
            ),
            // Get wallets: https://docs.kraken.com/api-reference/account-information/get-wallets
            case(
                "account",
                query(Query::Account, None).0,
                true,
                "GET",
                "/derivatives/api/v3/accounts",
                &[],
            ),
        ],
    }
}

/// The Binance string actually sent: `encoded` plus `recvWindow` and
/// `timestamp` in key order, then `&signature=`.
pub(super) fn binance_payload(case: &Case, timestamp: u64) -> String {
    let mut p = case.parameters.clone();
    p.insert("timestamp".into(), timestamp.to_string());
    p.insert("recvWindow".into(), BINANCE_RECV_WINDOW_MS.to_string());
    crate::auth::form(&p)
}

#[test]
fn every_action_sends_exactly_the_documented_request() {
    for venue in [Venue::Binance, Venue::Kraken] {
        let client = offline_client(venue);
        let all = cases(venue);
        assert_eq!(all.len(), 14, "{venue:?}");
        for case in all {
            let what = format!("{venue:?} {}", case.name);
            assert_eq!(case.wire.method, case.method, "{what}");
            assert_eq!(case.wire.path, case.path, "{what}");
            assert_eq!(case.wire.parameters, case.parameters, "{what}");
            let (credentials, secret) = random_credentials(venue);
            let (sent, headers) = client
                .signed_parts(
                    &case.wire.path,
                    &case.wire.parameters,
                    case.private.then_some(&credentials),
                    T,
                )
                .unwrap();
            match venue {
                Venue::Binance => {
                    let payload = binance_payload(&case, T);
                    assert!(payload.contains("recvWindow=5000"), "{what}");
                    assert!(payload.contains(&format!("timestamp={T}")), "{what}");
                    assert_eq!(
                        sent,
                        format!("{payload}&signature={}", binance_hmac(&secret, &payload)),
                        "{what}"
                    );
                    assert_eq!(
                        headers,
                        vec![("X-MBX-APIKEY", credentials.key.clone())],
                        "{what}"
                    );
                }
                Venue::Kraken => {
                    assert_eq!(sent, case.encoded, "{what}");
                    let path = case.path.strip_prefix("/derivatives").unwrap_or(case.path);
                    assert_eq!(
                        headers,
                        vec![
                            ("APIKey", credentials.key.clone()),
                            ("Authent", kraken_authent(&secret, &sent, path)),
                        ],
                        "{what}"
                    );
                }
            }
        }
    }
}

/// Spot checks of the literal strings, so a change in the shared encoder
/// cannot move both sides of the comparison above at once.
#[test]
fn encoded_strings_are_literal() {
    let b = binding(Venue::Binance);
    let binance = cases(Venue::Binance);
    assert_eq!(
        binance_payload(&binance[0], T),
        format!(
            "newClientOrderId={}&price=100.0&quantity=0.125&recvWindow=5000&side=BUY\
             &symbol=BTCUSDC&timeInForce=GTX&timestamp=1591702613943&type=LIMIT",
            b.client_id(1).unwrap()
        )
    );
    assert_eq!(
        binance_payload(&binance[13], T),
        "recvWindow=5000&timestamp=1591702613943"
    );
    let k = binding(Venue::Kraken);
    let kraken = cases(Venue::Kraken);
    assert_eq!(
        kraken[3].encoded,
        format!(
            "cliOrdId={}&limitPrice=95.0&orderType=ioc&reduceOnly=true&side=sell\
             &size=0.002&symbol=PF_XBTUSD",
            k.client_id(77).unwrap()
        )
    );
    assert_eq!(kraken[5].encoded, "timeout=10");
    assert_eq!(kraken[7].encoded, "");
}
