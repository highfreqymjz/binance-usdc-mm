//! Kraken private feeds driven with the official documentation examples
//! (`archive/kraken/protocol/private`, see archive/kraken/SOURCES.txt) through the real
//! `Session`. Documentation examples, not live or demo frames: these tests
//! show how the code treats the documented shapes, and are not evidence that
//! the live feed has them (not verified against a live or demo account).

use exchange_connectors::{
    Environment, Venue, execution::Binding, reconcile::Coverage, session::Session,
};
use mm_core::{
    contracts::{Capabilities, Contract},
    engine::{Config, Engine},
    joint::identity::Identity,
    request_budget::{Limit, ManagedRequests},
    risk::RiskMandate,
    safety::Policy,
};
use std::collections::BTreeMap;
use tempfile::TempDir;
use trading_types::Units;

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/../../archive/kraken/protocol/private/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

/// Units of `archive/kraken/examples/kraken-service.json` (PF_XBTUSD), on `instrument`.
fn binding(instrument: &str) -> Binding {
    Binding {
        venue: Venue::Kraken,
        environment: Environment::Demo,
        deployment: "synthetic-test-only".into(),
        contract: Contract {
            identity: Identity {
                venue: "kraken".into(),
                account: "synthetic".into(),
                instrument: instrument.into(),
                settlement_currency: "USD".into(),
                rules_version: 1,
                model_version: 1,
                mandate_version: 1,
            },
            limits: trading_types::rules::LimitRules {
                symbol: instrument.into(),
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
        maximum_sources: 20,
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
        safety_policy: Policy {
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

fn setup(instrument: &str) -> (TempDir, Engine, Session) {
    let binding = binding(instrument);
    let config = config(&binding);
    let dir = TempDir::new().unwrap();
    let engine = Engine::create(&dir.path().join("core.wal"), config, 1 << 20).unwrap();
    let session = Session::new(binding, &engine, Default::default()).unwrap();
    (dir, engine, session)
}

fn halted(engine: &Engine, reason: &str) -> bool {
    engine.state().halted.contains(reason)
}

/// The first frame of each of the four subscribed feeds, as documented:
/// `fills_snapshot`, `open_orders_snapshot`, `balances_snapshot`, and
/// `open_positions` (whose snapshot has no `_snapshot` suffix). Once all four
/// have arrived the private stream is ready.
///
/// Bound to PF_XRPUSD, an instrument with no fill and no order in the
/// examples, so only the readiness rule is exercised here. Before the fix
/// this failed with `private_ready()` false after all four frames: the
/// session recorded a snapshot only for feeds ending in `_snapshot`.
#[test]
fn the_four_documented_first_frames_make_the_private_stream_ready() {
    let (_dir, mut engine, mut session) = setup("PF_XRPUSD");
    let frames = [
        "fills_snapshot.json",
        "open_orders_snapshot.json",
        "open_positions.json",
        "balances_snapshot.json",
    ];
    for (i, name) in frames.iter().enumerate() {
        assert!(!session.private_ready(), "ready before {name}");
        session
            .private(&mut engine, &fixture(name), 10 + i as u64)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
    }
    assert!(session.private_ready());
    assert!(!halted(&engine, "private_evidence_invalid"));
}

/// Readiness needs every feed: three of the four are not enough, whatever
/// order they come in.
#[test]
fn readiness_waits_for_every_feed() {
    let all = [
        "fills_snapshot.json",
        "open_orders_snapshot.json",
        "open_positions.json",
        "balances_snapshot.json",
    ];
    for missing in all {
        let (_dir, mut engine, mut session) = setup("PF_XRPUSD");
        for name in all.iter().filter(|n| **n != missing) {
            session.private(&mut engine, &fixture(name), 10).unwrap();
        }
        assert!(!session.private_ready(), "ready without {missing}");
    }
}

/// Deltas do not stand in for a snapshot: the documented balances, open
/// orders and fills deltas never make the stream ready on their own.
#[test]
fn deltas_are_not_snapshots() {
    let (_dir, mut engine, mut session) = setup("PF_XRPUSD");
    for name in [
        "open_orders_new.json",
        "open_orders_cancelled.json",
        "balances_holding_wallet_delta.json",
        "balances_multi_collateral_delta.json",
        "balances_single_collateral_delta.json",
    ] {
        session
            .private(&mut engine, &fixture(name), 10)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
    }
    assert!(!session.private_ready());
}

/// A feed name the documentation does not have is refused, including the
/// `open_positions_snapshot` the code once accepted.
#[test]
fn an_undocumented_feed_name_is_refused() {
    let (_dir, mut engine, mut session) = setup("PF_XRPUSD");
    let mut frame: serde_json::Value =
        serde_json::from_slice(&fixture("open_positions.json")).unwrap();
    frame["feed"] = "open_positions_snapshot".into();
    let raw = serde_json::to_vec(&frame).unwrap();
    assert!(session.private(&mut engine, &raw, 10).is_err());
    assert!(halted(&engine, "private_evidence_invalid"));
}

/// Coverage that matches the fresh engine (flat, initial cash), so a
/// reconciliation that reports no issue clears the clearable halts.
fn clean_coverage(engine: &Engine, watermarks: BTreeMap<String, u64>) -> Coverage {
    Coverage {
        started_ns: engine.state().clock_ns,
        completed_ns: engine.state().clock_ns + 1,
        private_watermarks: watermarks,
        fills_complete: true,
        cash_complete: true,
        orders_complete: true,
        equivalent_cash: engine.state().ledger.cash_product_atoms,
        equivalent_cash_tolerance: 0,
        position: engine.state().ledger.position,
        evidence_hashes: vec![
            "0000000000000000000000000000000000000000000000000000000000000000".into(),
        ],
    }
}

/// The documented fills snapshot re-wrapped as a `fills` delta carrying its
/// own elements with the given `seq` values. The page documents one example
/// ("Snapshot & Delta" share the element schema); no delta example exists,
/// so the delta is derived here, not pinned as a fixture.
fn fills_delta(seqs: &[u64]) -> Vec<u8> {
    let snapshot: serde_json::Value =
        serde_json::from_slice(&fixture("fills_snapshot.json")).unwrap();
    let element = snapshot["fills"][0].clone();
    let fills: Vec<serde_json::Value> = seqs
        .iter()
        .map(|s| {
            let mut e = element.clone();
            e["seq"] = (*s).into();
            e
        })
        .collect();
    serde_json::to_vec(&serde_json::json!({"feed": "fills", "fills": fills})).unwrap()
}

fn empty_fills_snapshot() -> Vec<u8> {
    let mut snapshot: serde_json::Value =
        serde_json::from_slice(&fixture("fills_snapshot.json")).unwrap();
    snapshot["fills"] = serde_json::json!([]);
    serde_json::to_vec(&snapshot).unwrap()
}

/// A new account's fills snapshot is empty; it still anchors the sequence,
/// so the account's first fill does not latch `private_sequence_unanchored`.
/// Before the fix the first delta tripped it.
#[test]
fn an_empty_fills_snapshot_anchors_the_sequence() {
    let (_dir, mut engine, mut session) = setup("PF_XRPUSD");
    session
        .private(&mut engine, &empty_fills_snapshot(), 10)
        .unwrap();
    session
        .private(&mut engine, &fills_delta(&[1]), 11)
        .unwrap();
    assert!(!halted(&engine, "private_sequence_unanchored"));
    assert!(!halted(&engine, "private_evidence_invalid"));
}

/// `seq` is documented only as "The subscription message sequence number";
/// the documented snapshot has 36 then 39. A later delta is accepted as long
/// as its `seq` is above every one seen (a jump is not a gap); before the fix
/// 39 then 42 tripped `private_stream_gap`.
#[test]
fn fills_seq_must_increase_but_need_not_be_consecutive() {
    let (_dir, mut engine, mut session) = setup("PF_XRPUSD");
    session
        .private(&mut engine, &fixture("fills_snapshot.json"), 10)
        .unwrap();
    session
        .private(&mut engine, &fills_delta(&[42]), 11)
        .unwrap();
    session
        .private(&mut engine, &fills_delta(&[43, 50]), 12)
        .unwrap();
    assert!(!halted(&engine, "private_stream_gap"));
    // Not above the last one seen: the stream is not in the documented order.
    assert!(
        session
            .private(&mut engine, &fills_delta(&[50]), 13)
            .is_err()
    );
    assert!(halted(&engine, "private_stream_gap"));
}

/// What the increasing-only `seq` rule cannot see, and what catches it. A
/// delta lost between 42 and 50 leaves no trace on the stream: the jump adds
/// no halt. The backstop is reconciliation, which compares the venue's
/// position (read over REST) with the ledger and does not depend on `seq`:
/// a fill the stream lost shows as `position_difference`, which latches
/// `reconciliation_required` and clears nothing. (A position change is also
/// pushed on `open_positions`, which latches `account_refresh_required`.)
/// Review follow-up; derived frames, not pinned. Not verified against a live
/// or demo account.
#[test]
fn a_lost_fills_delta_passes_the_seq_check_and_is_caught_by_reconciliation() {
    let (_dir, mut engine, mut session) = setup("PF_XRPUSD");
    session
        .private(&mut engine, &fixture("fills_snapshot.json"), 10)
        .unwrap();
    session
        .private(&mut engine, &fills_delta(&[42]), 11)
        .unwrap();
    let before = engine.state().halted.clone();
    // 43..=49 never arrive.
    session
        .private(&mut engine, &fills_delta(&[50]), 12)
        .unwrap();
    assert_eq!(engine.state().halted, before, "the jump itself is silent");
    let watermarks = BTreeMap::from([(
        "private/fills".to_string(),
        engine.state().source_sequences["private/fills"].0,
    )]);
    // The venue's position includes the lost fill; the ledger does not.
    let mut coverage = clean_coverage(&engine, watermarks);
    coverage.position = engine.state().ledger.position + 1;
    let report = session.recover(&mut engine, coverage, &[]).unwrap();
    assert!(
        report.issues.contains(&"position_difference".to_string()),
        "{:?}",
        report.issues
    );
    assert!(halted(&engine, "reconciliation_required"));
    for reason in &before {
        assert!(
            halted(&engine, reason),
            "{reason} cleared by a failed reconciliation"
        );
    }
}

/// A delta before any snapshot still latches `private_sequence_unanchored`,
/// and one complete reconciliation clears it (before the fix it was not in
/// the set a reconciliation clears, so it needed a manual clear).
#[test]
fn a_complete_reconciliation_clears_an_unanchored_sequence() {
    let (_dir, mut engine, mut session) = setup("PF_XRPUSD");
    assert!(
        session
            .private(&mut engine, &fills_delta(&[7]), 10)
            .is_err()
    );
    assert!(halted(&engine, "private_sequence_unanchored"));
    // The snapshot then arrives; the latch stays until reconciled.
    session
        .private(&mut engine, &fixture("fills_snapshot.json"), 11)
        .unwrap();
    assert!(halted(&engine, "private_sequence_unanchored"));
    let watermarks = BTreeMap::from([(
        "private/fills".to_string(),
        engine.state().source_sequences["private/fills"].0,
    )]);
    let coverage = clean_coverage(&engine, watermarks);
    let report = session.recover(&mut engine, coverage, &[]).unwrap();
    assert!(report.issues.is_empty(), "{:?}", report.issues);
    assert!(!halted(&engine, "private_sequence_unanchored"));
    assert!(!halted(&engine, "private_evidence_invalid"));
}

/// The documented fills snapshot with its PF_XBTUSD fill's `fee_currency`
/// set to the contract's settlement currency (the example says BTC, which a
/// USD contract does not book as a fee: that stays unknown). Derived here,
/// not pinned.
fn usd_fee_snapshot() -> Vec<u8> {
    let mut snapshot: serde_json::Value =
        serde_json::from_slice(&fixture("fills_snapshot.json")).unwrap();
    snapshot["fills"][0]["fee_currency"] = "USD".into();
    serde_json::to_vec(&snapshot).unwrap()
}

/// The documented fee `-0.00009142857` has more decimals than the contract's
/// 4 money decimals. It is booked rounded to the nearest atom (`-1`, a
/// rebate: the example pairs the negative fee with a `maker` fill and the
/// positive one with a `taker` fill), and the exact rounding difference is
/// kept (`fee_residual`, in 1e-18 units), so the reported value is not lost.
/// Before the fix decoding failed with "precision loss".
#[test]
fn a_fee_finer_than_money_units_is_rounded_and_its_residual_kept() {
    let b = binding("PF_XBTUSD");
    let evidence = exchange_connectors::private::decode(&b, &usd_fee_snapshot())
        .unwrap_or_else(|e| panic!("{e}"));
    let fill = &evidence.fills[0];
    assert_eq!(fill.fee, Some(-1));
    assert_eq!(fill.fee_residual, 8_571_430_000_000);
    // As documented (fee_currency BTC on a USD contract): the fee is unknown,
    // never zero.
    let evidence =
        exchange_connectors::private::decode(&b, &fixture("fills_snapshot.json")).unwrap();
    assert_eq!(evidence.fills[0].fee, None);
    assert_eq!(evidence.fills[0].fee_residual, 0);
}

/// The documented fills snapshot has a PF_XBTUSD fill without `cli_ord_id`
/// ("returned only if the order has a client order id"): a manual order's
/// fill, not this system's. It is not an evidence error, but the position is
/// no longer confirmed: the session latches `account_refresh_required`, which
/// only a complete reconciliation (account position and cash agreeing with
/// the ledger) clears. Before the fix the frame failed ("external fill
/// without managed client id") and latched `private_evidence_invalid` on
/// every private connection.
#[test]
fn a_fill_of_an_order_not_placed_by_this_system_requires_reconciliation() {
    let (_dir, mut engine, mut session) = setup("PF_XBTUSD");
    session
        .private(&mut engine, &fixture("fills_snapshot.json"), 10)
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(!halted(&engine, "private_evidence_invalid"));
    assert!(halted(&engine, "account_refresh_required"));
    // Nothing was booked for it.
    assert_eq!(engine.state().ledger.position, 0);
    let watermarks = BTreeMap::from([(
        "private/fills".to_string(),
        engine.state().source_sequences["private/fills"].0,
    )]);
    let coverage = clean_coverage(&engine, watermarks.clone());
    let report = session.recover(&mut engine, coverage, &[]).unwrap();
    assert!(report.issues.is_empty(), "{:?}", report.issues);
    assert!(!halted(&engine, "account_refresh_required"));
    // If the account shows the foreign fill's position, it does not clear.
    assert!(
        session
            .private(&mut engine, &fixture("fills_snapshot.json"), 20)
            .is_ok()
    );
    let mut coverage = clean_coverage(&engine, watermarks);
    coverage.position = 5000;
    let report = session.recover(&mut engine, coverage, &[]).unwrap();
    assert!(report.issues.contains(&"position_difference".to_string()));
    assert!(halted(&engine, "account_refresh_required"));
}

/// The four documented first frames on PF_XBTUSD, where the fills snapshot
/// holds that external fill: the stream is ready, and reconciliation is due.
#[test]
fn the_documented_frames_on_the_bound_instrument_are_ready_but_unreconciled() {
    let (_dir, mut engine, mut session) = setup("PF_XBTUSD");
    for name in [
        "fills_snapshot.json",
        "open_orders_snapshot.json",
        "open_positions.json",
        "balances_snapshot.json",
    ] {
        session
            .private(&mut engine, &fixture(name), 10)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
    }
    assert!(session.private_ready());
    assert!(!halted(&engine, "private_evidence_invalid"));
    assert!(halted(&engine, "account_refresh_required"));
}

/// The same documented fill with `cli_ord_id` set: another deployment's id
/// is external like a manual order's; an id in this deployment's namespace
/// for an order the kernel does not know stays an evidence error, since it
/// may be this system's own order (derived frames, not pinned).
#[test]
fn only_a_provably_foreign_client_id_is_external() {
    let with_client = |id: String| {
        let mut snapshot: serde_json::Value =
            serde_json::from_slice(&fixture("fills_snapshot.json")).unwrap();
        snapshot["fills"][0]["cli_ord_id"] = id.into();
        serde_json::to_vec(&snapshot).unwrap()
    };
    let mut other = binding("PF_XBTUSD");
    other.deployment = "another-deployment".into();
    let (_dir, mut engine, mut session) = setup("PF_XBTUSD");
    session
        .private(&mut engine, &with_client(other.client_id(1).unwrap()), 10)
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(!halted(&engine, "private_evidence_invalid"));
    assert!(halted(&engine, "account_refresh_required"));

    let (_dir, mut engine, mut session) = setup("PF_XBTUSD");
    let own = session.binding.client_id(1).unwrap();
    assert!(session.private(&mut engine, &with_client(own), 10).is_err());
    assert!(halted(&engine, "private_evidence_invalid"));
}

fn rest_fixture(name: &str) -> serde_json::Value {
    serde_json::from_slice(
        &std::fs::read(format!(
            "{}/../../archive/kraken/protocol/rest/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap(),
    )
    .unwrap()
}

/// The documented first open position (short 10000 at the average entry
/// price 9392.749993345933, "The average price at which the position was
/// entered into") alone in the positions list, on PF_XBTUSD instead of the
/// documented inverse PI_XBTUSD (which the linear-only binding refuses), and
/// the documented flex account with only its USD collateral (the account
/// adapter refuses other collateral for a USD contract). Derived from the
/// pinned examples here; amounts unchanged.
fn documented_position_account() -> (Vec<u8>, Vec<u8>) {
    let mut positions = rest_fixture("openpositions.json");
    let mut row = positions["openPositions"][0].clone();
    assert_eq!(row["symbol"], "PI_XBTUSD");
    row["symbol"] = "PF_XBTUSD".into();
    positions["openPositions"] = serde_json::json!([row]);
    let mut account = rest_fixture("accounts.json");
    let flex = &mut account["accounts"]["flex"]["currencies"];
    let usd = flex["USD"].clone();
    *flex = serde_json::json!({ "USD": usd });
    (
        serde_json::to_vec(&account).unwrap(),
        serde_json::to_vec(&positions).unwrap(),
    )
}

/// An average entry price is not on the tick grid and need not fit the
/// money unit: the entry notional 10000 * 9392.749993345933 =
/// 93927499.93345933 USD is 939274999334.5933 atoms at 4 decimals. It is
/// rounded to the nearest atom and the observation states a bound on its
/// distance from the exact value: 1 atom for that rounding, 1 atom of
/// margin, plus 2^-40 of the notional for the venue's average being a binary
/// double (`account::decode`). Before the fix decode failed with "account
/// entry notional needs finer money units" whenever a position was held.
#[test]
fn an_average_entry_price_off_the_money_grid_decodes_with_a_stated_bound() {
    let b = binding("PF_XBTUSD");
    let (account, positions) = documented_position_account();
    let o = exchange_connectors::account::decode(&b, &account, &positions)
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(o.position, -10_000_000);
    // balanceValue 34995.52 is exact at 4 decimals.
    assert_eq!(o.wallet, 349_955_200);
    // Short: the economic cash holds the sale proceeds.
    assert_eq!(o.equivalent_cash, 349_955_200 + 939_274_999_335);
    assert_eq!(o.equivalent_cash_tolerance, 2);
}

/// A wallet amount finer than the money unit is rounded to the nearest atom
/// for the wallet (one more atom of tolerance) and down for equity and free
/// margin, so the resources the risk checks see are never overstated.
#[test]
fn wallet_amounts_finer_than_the_money_unit_are_bounded_not_refused() {
    let b = binding("PF_XBTUSD");
    let (account, positions) = documented_position_account();
    let mut account: serde_json::Value = serde_json::from_slice(&account).unwrap();
    // The documented XBT collateral value, as a value with 12 decimals.
    account["accounts"]["flex"]["balanceValue"] =
        rest_fixture("accounts.json")["accounts"]["flex"]["currencies"]["XBT"]["value"].clone();
    account["accounts"]["flex"]["marginEquity"] =
        account["accounts"]["flex"]["balanceValue"].clone();
    account["accounts"]["flex"]["availableMargin"] =
        account["accounts"]["flex"]["balanceValue"].clone();
    let account = serde_json::to_vec(&account).unwrap();
    let o = exchange_connectors::account::decode(&b, &account, &positions)
        .unwrap_or_else(|e| panic!("{e}"));
    // 4998.721054420551
    assert_eq!(o.wallet, 49_987_211);
    assert_eq!(o.equity, 49_987_210);
    assert_eq!(o.free_margin, 49_987_210);
    assert_eq!(o.equivalent_cash_tolerance, 3);
}

/// `POST /orders/status` takes `cliOrdIds` as a query parameter of type
/// "array of string", without `style`/`explode`, so OpenAPI 3.1's defaults
/// for a query parameter apply (`style: form`, `explode: true`: one
/// `cliOrdIds=<id>` pair per element). For the single id this system asks
/// about, the non-exploded form style gives the same pair; only a JSON
/// array text, which is no OpenAPI style, differs. Before the fix the value
/// was the JSON text `["mm…"]`. How the live venue parses it is not verified.
#[test]
fn the_order_status_query_sends_the_client_id_as_a_form_array_element() {
    let client = exchange_connectors::rest::Client::new(
        Venue::Kraken,
        Environment::Demo,
        std::time::Duration::from_secs(1),
        4096,
    )
    .unwrap();
    let b = binding("PF_XBTUSD");
    let id = b.client_id(7).unwrap();
    let (wire, private) = client
        .query_wire(
            exchange_connectors::rest::Query::Order,
            "PF_XBTUSD",
            Some(&id),
        )
        .unwrap();
    assert!(private);
    assert_eq!(wire.method, "POST");
    assert_eq!(wire.path, "/derivatives/api/v3/orders/status");
    assert_eq!(wire.parameters.len(), 1);
    assert_eq!(wire.parameters["cliOrdIds"], id);
}

/// One `orders/status` row in the documented schema (`OrderStatusDetailsJson`
/// with a `CachedOrderJson`). The page has no response example, so these
/// rows are built from the schema, not pinned as a fixture.
fn status_row(
    status: &str,
    quantity: serde_json::Value,
    filled: serde_json::Value,
) -> serde_json::Value {
    let b = binding("PF_XBTUSD");
    serde_json::json!({
        "order": {
            "type": "ORDER",
            "orderId": "2ce038ae-c144-4de7-a0f1-82f7f4fca864",
            "cliOrdId": b.client_id(7).unwrap(),
            "symbol": "PF_XBTUSD",
            "side": "buy",
            "quantity": quantity,
            "filled": filled,
            "limitPrice": 10640.0,
            "reduceOnly": false,
            "timestamp": "2026-11-11T00:00:00.000Z",
            "lastUpdateTimestamp": "2026-11-11T00:00:00.000Z",
            "algoId": null,
            "priceTriggerOptions": null,
            "triggerTime": null
        },
        "status": status,
        "updateReason": null,
        "error": null
    })
}

fn statuses(rows: Vec<serde_json::Value>) -> Vec<exchange_connectors::private::Order> {
    let body = serde_json::json!({
        "result": "success",
        "orders": rows,
        "serverTime": "2026-11-11T00:00:00.000Z"
    });
    exchange_connectors::reconcile::order_status(
        &binding("PF_XBTUSD"),
        &serde_json::to_vec(&body).unwrap(),
    )
    .unwrap_or_else(|e| panic!("{e}"))
}

/// The documented status values: ENTERED_BOOK is open; FULLY_EXECUTED,
/// CANCELLED and REJECTED are final. TRIGGER_PLACED and
/// TRIGGER_ACTIVATION_FAILURE concern trigger orders, which this system
/// never places, and any other text (including PARTIALLY_FILLED, CANCELED
/// and FILLED, which the documentation does not have) is unknown: the row is
/// no evidence and an UNKNOWN command stays unknown. Before the fix
/// PARTIALLY_FILLED, CANCELED and FILLED were read as evidence and REJECTED
/// was ignored.
#[test]
fn only_documented_order_statuses_are_evidence() {
    let q = || serde_json::json!(0.5);
    let f = || serde_json::json!(0.0);
    let one = |status: &str| statuses(vec![status_row(status, q(), f())]);
    assert!(!one("ENTERED_BOOK")[0].terminal);
    for status in ["FULLY_EXECUTED", "CANCELLED", "REJECTED"] {
        let orders = one(status);
        assert_eq!(orders.len(), 1, "{status}");
        assert!(orders[0].terminal, "{status}");
    }
    for status in [
        "TRIGGER_PLACED",
        "TRIGGER_ACTIVATION_FAILURE",
        "PARTIALLY_FILLED",
        "CANCELED",
        "FILLED",
        "SOMETHING_NEW",
    ] {
        assert!(one(status).is_empty(), "{status}");
    }
}

/// `quantity` and `filled` are documented as `number | null`. A row without
/// them proves nothing about the order and is left out; the other rows of
/// the same response still count. Before the fix one such row failed the
/// whole query.
#[test]
fn a_status_row_without_quantities_is_no_evidence_but_does_not_fail_the_query() {
    let mut second = status_row(
        "ENTERED_BOOK",
        serde_json::json!(0.5),
        serde_json::json!(0.0),
    );
    second["order"]["orderId"] = "b1aa44b2-4f2a-4031-999c-ae1175c91580".into();
    second["order"]["cliOrdId"] = binding("PF_XBTUSD").client_id(8).unwrap().into();
    let orders = statuses(vec![
        status_row("REJECTED", serde_json::Value::Null, serde_json::Value::Null),
        status_row("CANCELLED", serde_json::json!(0.5), serde_json::Value::Null),
        second,
    ]);
    assert_eq!(orders.len(), 1);
    assert_eq!(
        orders[0].client_id,
        Some(binding("PF_XBTUSD").client_id(8).unwrap())
    );
}

/// Audit 2026-11-11 (P3): the documented removal message ("Example:
/// Cancelled Order", an order id and a `reason`, no order) was skipped, so a
/// venue-side cancel (`dead_man_switch`, `liquidation`, ...) left no trace
/// and did not even prompt a reconciliation. It is now a removal fact that
/// latches an account refresh, so recovery reads the order's final record.
/// Documentation example, not a live frame.
#[test]
fn the_documented_removal_message_is_a_fact_and_latches_an_account_refresh() {
    let binding = {
        let (_dir, _engine, session) = setup("PF_XRPUSD");
        session.binding.clone()
    };
    let evidence =
        exchange_connectors::private::decode(&binding, &fixture("open_orders_cancelled.json"))
            .unwrap();
    assert_eq!(
        evidence.removed,
        vec![exchange_connectors::private::Removal {
            exchange_order_id: "660c6b23-8007-48c1-a7c9-4893f4572e8c".into(),
            reason: Some("cancelled_by_user".into()),
        }]
    );
    let (_dir, mut engine, mut session) = setup("PF_XRPUSD");
    assert!(!halted(&engine, "account_refresh_required"));
    session
        .private(&mut engine, &fixture("open_orders_cancelled.json"), 10)
        .unwrap();
    assert!(halted(&engine, "account_refresh_required"));
    assert!(!halted(&engine, "private_evidence_invalid"));
}
