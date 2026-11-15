//! Safe-exit channel regressions driven through the production engine path:
//! every order below is created by the QVI controller decision, admitted with
//! `take_command`, and resolved by receipt/fill events.
use mm_core::{
    engine::{AccountHealth, CommandStatus, Config, Engine, Event},
    joint::{
        control::{Action, Command, Plan},
        controller::fingerprint,
        market::OrderKey,
    },
    request_budget::{CounterSnapshot, TimeRange},
};
use std::collections::BTreeMap;

const MS: u64 = 1_000_000;
const TIME: TimeRange = TimeRange {
    lower_ms: 0,
    upper_ms: 0,
};

fn config(limit: bool, market: bool) -> Config {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
    let mut config: Config = serde_json::from_value(fixture["core"].clone()).unwrap();
    let caps = &mut config.contract.capabilities;
    caps.post_only = true;
    caps.cancel = true;
    caps.reduce_only_limit = limit;
    caps.reduce_only_market = market;
    if market {
        config.contract.market_limits = Some(config.contract.limits.clone());
    }
    config.contract.fee_schedule = Some(fees(0));
    // Test-only: an explicit neutral (zero displacement) cell for the
    // fixture's join bid; the adverse selection tests below replace it.
    config.fee_gate.adverse_selection = Some(adverse_selection(0));
    config
}

/// Admission table for a join bid on the fixture's balanced touch
/// (495 x 1 / 505 x 1: 2 ticks, or 1 tick once narrowed), displaced by
/// `lower_millibp`.
fn adverse_selection(lower_millibp: i64) -> mm_core::joint::adverse_selection::GateTable {
    use mm_core::joint::adverse_selection::{GateBins, GateCell, GateTable};
    GateTable {
        estimate_sha256: fingerprint(&"test-only adverse selection table").unwrap(),
        bins: GateBins {
            imbalance_permille: vec![-200, 200],
            spread_cap: 4,
        },
        cells: [1, 2]
            .map(|spread_ticks| GateCell {
                side: 1,
                level_ticks: 0,
                spread_ticks,
                imbalance_bin: 1,
                lower_millibp,
            })
            .to_vec(),
    }
}

/// Maker fee in 1/1000 bp for the fixture's account and product.
fn fees(maker_fee_millibp: i64) -> mm_core::contracts::FeeSchedule {
    serde_json::from_value(serde_json::json!({
        "venue": "binance", "instrument": "BTCUSDC", "account": "synthetic",
        "source": "synthetic-only", "version": 1, "effective_ms": 1, "expires_ms": null,
        "maker_fee_millibp": maker_fee_millibp, "taker_fee_millibp": 5000,
        "fee_currency": "USDC", "eligible": true, "rounding_scale": 8
    }))
    .unwrap()
}

fn health(engine: &Engine, now: u64) -> AccountHealth {
    let until = now + 900 * MS;
    AccountHealth {
        observed_ns: now,
        valid_until_ns: until,
        mark_price: 500,
        equity: 10_000_000,
        free_margin: 10_000_000,
        position_equity: None,
        reconciled_position: engine.state().ledger.position,
        facts_version: engine.state().sequence + 1,
        public_valid_until_ns: until,
        private_valid_until_ns: until,
        strategy_valid_until_ns: until,
        transport_valid_until_ns: until,
        book_epoch: engine.state().book.epoch,
        book_sequence: engine.state().book.sequence,
    }
}

fn snapshot(engine: &Engine, now: u64, orders: Vec<mm_core::recovery::OrderFact>) -> Event {
    Event::Reconciliation(Box::new(mm_core::recovery::Snapshot {
        identity: engine.state().config.contract.identity.clone(),
        started_ns: now,
        completed_ns: now,
        private_watermarks: BTreeMap::from([("private/test".into(), 1)]),
        complete_orders: true,
        complete_fills: true,
        complete_cash: true,
        position: engine.state().ledger.position,
        equivalent_cash: engine.state().ledger.cash_product_atoms,
        equivalent_cash_tolerance: 0,
        money_decimals: engine.state().config.contract.money_decimals,
        orders,
        evidence_hash: "f".repeat(64),
    }))
}

struct Fixture {
    engine: Engine,
    directory: std::path::PathBuf,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

#[test]
fn startup_requires_cancel_and_one_reduce_form() {
    assert!(config(false, false).contract.validate_safe_exit().is_err());
    assert!(config(true, false).contract.validate_safe_exit().is_ok());
    assert!(config(false, true).contract.validate_safe_exit().is_ok());
    let mut market_without_rules = config(false, true);
    market_without_rules.contract.market_limits = None;
    assert!(market_without_rules.contract.validate_safe_exit().is_err());
}

// A rejected upsizing amend leaves the old total; if executions already
// reached it the order is closed rather than left live with nothing left.
#[test]
fn rejected_amend_closes_an_order_filled_to_its_old_total() {
    let mut order = mm_core::orders::Order::new(1, 2).unwrap();
    order.reconcile(2, 0, false).unwrap();
    order
        .begin(mm_core::orders::Pending::Amend { new_total: 3 })
        .unwrap();
    order.fill(1, 2).unwrap();
    order.close_if_filled();
    assert!(!order.terminal);
    order.reject_command().unwrap();
    assert!(order.terminal);
    assert_eq!(order.remaining_bound(), 0);
}

fn quoting_config() -> Config {
    config(false, true)
}

// ---- Deadman renewal interval -------------------------------------------------
// The venue cancels every order once its countdown, restarted by each
// renewal it receives, runs out. Example policy: countdown 10 s, delivery
// budget 100 ms, so renewals are due (10000 − 100) / 3 = 3300 ms after the
// latest attempt, confirmed or lost. Driven on an injected clock.

const COUNTDOWN_MS: u64 = 10_000;
const STEP_MS: u64 = 100;

/// Reconciled, healthy engine without a model or a deadman renewal.
fn unrenewed(name: &str) -> Fixture {
    let directory = std::env::temp_dir().join(format!(
        "safe-exit-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&directory).unwrap();
    let mut config = quoting_config();
    config.contract.price_band = None;
    let mut engine = Engine::create(&directory.join("state.wal"), config, RECORD).unwrap();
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
            identity: engine.state().config.contract.identity.clone(),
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
        .apply(Event::RequestCounters {
            time: TIME,
            counters: vec![CounterSnapshot {
                dimension: "account".into(),
                window_start_ms: 0,
                used: 0,
            }],
        })
        .unwrap();
    engine.apply(snapshot(&engine, 0, vec![])).unwrap();
    Fixture { engine, directory }
}

/// The venue's side: its countdown ends `COUNTDOWN_MS` after the latest
/// renewal it received (taken as received when requested, the earliest).
#[derive(Default)]
struct Venue {
    expires_ms: Option<u64>,
    cancelled_at_ms: Option<u64>,
    attempts: Vec<u64>,
    /// Times at which a prepared quote could not have been sent.
    unarmed_ms: Vec<u64>,
}

/// Runs the scheduler every `STEP_MS` over [from_ms, until_ms): account
/// health refreshed, a due renewal requested and, unless its attempt
/// number (1-based) is in `lost`, confirmed at once.
fn drive(f: &mut Fixture, venue: &mut Venue, from_ms: u64, until_ms: u64, lost: &[usize]) {
    for t in (from_ms..until_ms).step_by(STEP_MS as usize) {
        let now = t * MS;
        if venue.cancelled_at_ms.is_none() && venue.expires_ms.is_some_and(|e| t >= e) {
            venue.cancelled_at_ms = Some(t);
        }
        f.engine
            .apply(Event::Health(health(&f.engine, now)))
            .unwrap();
        let work = f.engine.next_work(now, 1).unwrap();
        if matches!(work, mm_core::engine::Work::RenewDeadman) {
            venue.attempts.push(t);
            f.engine
                .apply(Event::DeadmanRequested { now_ns: now })
                .unwrap();
            if !lost.contains(&venue.attempts.len()) {
                let generation = f.engine.state().safety.renewal_generation;
                f.engine
                    .apply(Event::DeadmanConfirmed {
                        now_ns: now,
                        generation,
                        countdown_ms: COUNTDOWN_MS,
                    })
                    .unwrap();
                venue.expires_ms = Some(t + COUNTDOWN_MS);
            }
        } else {
            assert!(
                matches!(work, mm_core::engine::Work::WaitUntil { .. }),
                "{work:?}"
            );
        }
        if !f.engine.state().safety.armed() {
            venue.unarmed_ms.push(t);
        }
    }
}

#[test]
fn renewals_are_due_one_interval_after_the_latest_attempt() {
    let mut f = unrenewed("dm-normal");
    let policy = &f.engine.state().safety.policy;
    // The example spells out the default.
    assert_eq!(
        policy.renewal_interval_ms,
        Some(policy.default_interval_ms())
    );
    assert_eq!(policy.renewal_interval_ms(), 3_300);
    let mut venue = Venue::default();
    drive(&mut f, &mut venue, 0, 30_000, &[]);
    assert_eq!(venue.cancelled_at_ms, None);
    let expected: Vec<u64> = (0..30_000).step_by(3_300).collect();
    assert_eq!(venue.attempts, expected);
    // Armed from the first confirmation on.
    assert!(venue.unarmed_ms.is_empty(), "{:?}", venue.unarmed_ms);
}

#[test]
fn one_or_two_lost_renewals_do_not_let_the_countdown_run_out() {
    for lost in [&[2][..], &[2, 3], &[5, 6], &[2, 4, 6, 8]] {
        let mut f = unrenewed("dm-lost");
        let mut venue = Venue::default();
        drive(&mut f, &mut venue, 0, 40_000, lost);
        assert_eq!(venue.cancelled_at_ms, None, "lost {lost:?}");
        assert!(
            venue.unarmed_ms.is_empty(),
            "lost {lost:?}: {:?}",
            venue.unarmed_ms
        );
        // A lost attempt is retried on the interval, not hammered.
        assert!(
            venue.attempts.windows(2).all(|w| w[1] - w[0] == 3_300),
            "{:?}",
            venue.attempts
        );
    }
}

// Three lost in a row: the third retry would be sent at 13200, after the
// countdown of the renewal at 0 ran out at 10000. From 9900 (one delivery
// budget before its end) nothing that adds risk may be sent, exactly as
// when a confirmed countdown simply runs out unrenewed; the next confirmed
// renewal arms again.
#[test]
fn three_lost_renewals_expire_like_an_unrenewed_countdown() {
    let mut f = unrenewed("dm-three");
    let mut venue = Venue::default();
    drive(&mut f, &mut venue, 0, 20_000, &[2, 3, 4]);
    assert_eq!(
        venue.attempts,
        [0, 3_300, 6_600, 9_900, 13_200, 16_500, 19_800]
    );
    assert_eq!(venue.cancelled_at_ms, Some(10_000));
    let unarmed: Vec<u64> = (9_900..13_200).step_by(STEP_MS as usize).collect();
    assert_eq!(venue.unarmed_ms, unarmed);

    // The same countdown left unrenewed after 0.
    let mut reference = unrenewed("dm-unrenewed");
    reference
        .engine
        .apply(Event::Health(health(&reference.engine, 0)))
        .unwrap();
    reference
        .engine
        .apply(Event::DeadmanRequested { now_ns: 0 })
        .unwrap();
    reference
        .engine
        .apply(Event::DeadmanConfirmed {
            now_ns: 0,
            generation: 1,
            countdown_ms: COUNTDOWN_MS,
        })
        .unwrap();
    for t in [9_899, 9_900, 10_000, 13_199] {
        let mut a = f.engine.state().safety.clone();
        let mut b = reference.engine.state().safety.clone();
        a.clock_ms = t;
        b.clock_ms = t;
        // `f` was renewed again at 13200; its armed window as of before then.
        a.confirmed = Some(mm_core::safety::Renewal {
            generation: 1,
            requested_at_ms: 0,
            confirmed_at_ms: Some(0),
        });
        assert_eq!(a.armed(), b.armed(), "t={t}");
        assert_eq!(a.armed(), t < 9_900, "t={t}");
    }
}

// While an attempt is in flight (inside its delivery budget) no other is
// requested; once past it, the attempt is lost and the next is due one
// interval after it.
#[test]
fn a_renewal_in_flight_is_not_repeated() {
    let mut f = unrenewed("dm-flight");
    f.engine.apply(Event::Health(health(&f.engine, 0))).unwrap();
    f.engine
        .apply(Event::DeadmanRequested { now_ns: 0 })
        .unwrap();
    let mut safety = f.engine.state().safety.clone();
    assert!(safety.renewal_in_flight() && !safety.renewal_due());
    assert!(matches!(
        f.engine.next_work(50 * MS, 1).unwrap(),
        mm_core::engine::Work::WaitUntil { at_ns } if at_ns == 100 * MS
    ));
    f.engine
        .apply(Event::Health(health(&f.engine, 50 * MS)))
        .unwrap();
    assert!(
        f.engine
            .apply(Event::DeadmanRequested { now_ns: 50 * MS })
            .unwrap_err()
            .contains("in flight")
    );
    // A late ACK is refused: the attempt is lost.
    assert!(
        f.engine
            .apply(Event::DeadmanConfirmed {
                now_ns: 100 * MS,
                generation: 1,
                countdown_ms: COUNTDOWN_MS,
            })
            .is_err()
    );
    safety.clock_ms = 100;
    assert!(!safety.renewal_in_flight() && !safety.renewal_due());
    assert_eq!(safety.renewal_due_at_ms(), 3_300);
    f.engine
        .apply(Event::Health(health(&f.engine, 3_300 * MS)))
        .unwrap();
    assert!(matches!(
        f.engine.next_work(3_300 * MS, 1).unwrap(),
        mm_core::engine::Work::RenewDeadman
    ));
}

#[test]
fn the_renewal_interval_must_survive_two_lost_renewals() {
    let policy = |interval: Option<u64>| mm_core::safety::Policy {
        provenance: "synthetic".into(),
        health_ttl_ms: 1_000,
        countdown_ms: COUNTDOWN_MS,
        delivery_budget_ms: 100,
        renewal_interval_ms: interval,
    };
    // 3 × 3300 + 100 = 10000: the third retry is confirmed by the end.
    policy(Some(3_300)).validate().unwrap();
    assert!(policy(Some(3_301)).validate().is_err());
    assert!(policy(Some(0)).validate().is_err());
    policy(None).validate().unwrap();
    assert_eq!(policy(None).renewal_interval_ms(), 3_300);
    // A long configured countdown still reserves the same delivery budget.
    let mut long_countdown = policy(None);
    long_countdown.countdown_ms = 60_000;
    long_countdown.delivery_budget_ms = 1_000;
    assert_eq!(long_countdown.renewal_interval_ms(), 19_666);
    long_countdown.validate().unwrap();
}

// ---- Venue price band (Binance PERCENT_PRICE) ---------------------------------
// The controller's bid is at 495 atoms (tick 99 of 5 atoms). With a band, a
// post or amend is admitted and sent only inside mark × [down, up], narrowed
// by the margin, against a mark at most `maximum_mark_age_ms` old.

fn banded(up: i64, margin_bp: u32) -> Config {
    let mut config = quoting_config();
    config.contract.price_band = Some(mm_core::PriceBand {
        multiplier_up: up,
        multiplier_down: 8_500,
        multiplier_decimals: 4,
    });
    config.price_band_gate.safety_margin_bp = margin_bp;
    config
}

// An invalid band or gate is refused when the kernel is created.
#[test]
fn an_invalid_price_band_or_gate_is_refused() {
    let dir = std::env::temp_dir().join(format!("band-invalid-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let mut config = banded(9_999, 0);
    assert!(Engine::create(&dir.join("a.wal"), config.clone(), RECORD).is_err());
    config = banded(11_500, 10_000);
    assert!(Engine::create(&dir.join("b.wal"), config.clone(), RECORD).is_err());
    config = banded(11_500, 10);
    config.price_band_gate.maximum_mark_age_ms = 0;
    assert!(Engine::create(&dir.join("c.wal"), config, RECORD).is_err());
    std::fs::remove_dir_all(&dir).unwrap();
}

// ---- Kernel checkpoints ------------------------------------------------------
// The script below covers a model release, a decided and filled post, a trip,
// reconciliations, refused reduces with backoff and request accounting, so
// the checkpointed state carries orders, commands, ledger, posterior and
// request readiness.

const RECORD: usize = 1_000_000;

// ---- State structure version -----------------------------------------------

/// The pinned checkpoint of the state structure this source was written for.
const STATE_FIXTURE_VERSION: u32 = 12;
const STATE_FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/state-v12.ckpt");
/// The checkpoint pinned for version 11 (before the gated value was solved
/// with eroded admissions), kept to show it is refused as another
/// structure.
const STATE_FIXTURE_V11: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/state-v11.ckpt");
/// The checkpoint pinned for version 10 (before the continuous artifact
/// could carry the gated value), kept to show it is refused as another
/// structure.
const STATE_FIXTURE_V10: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/state-v10.ckpt");
/// The checkpoint pinned for version 9 (before the error budget carried
/// the online step term), kept to show it is refused as another structure.
const STATE_FIXTURE_V9: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/state-v9.ckpt");
/// The checkpoint pinned for version 7 (before the model error budget
/// carried a source for every term), kept to show it is refused as another
/// structure.
const STATE_FIXTURE_V7: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/state-v7.ckpt");
/// The checkpoint pinned for version 6 (before the ledger could carry a cash
/// event's rounding residual), kept to show it is refused as another
/// structure.
const STATE_FIXTURE_V6: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/state-v6.ckpt");
/// The checkpoint pinned for version 5 (before the deadman renewal
/// interval), kept to show it is refused as another structure.
const STATE_FIXTURE_V5: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/state-v5.ckpt");
/// The checkpoint pinned for version 4 (before a ledger trade could carry
/// its fee rounding residual), kept to show it is refused as another
/// structure.
const STATE_FIXTURE_V4: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/state-v4.ckpt");
/// The checkpoint pinned for version 3 (before the kernel configuration
/// carried the price band gate), kept to show it is refused as another
/// structure.
const STATE_FIXTURE_V3: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/state-v3.ckpt");
/// The checkpoint pinned for version 2 (before the request budget carried
/// its throttle policy and streak), kept to show it is refused as another
/// structure.
const STATE_FIXTURE_V2: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/state-v2.ckpt");
/// The checkpoint pinned for version 1, kept to show how an older one is refused.
const STATE_FIXTURE_V1: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/state-v1.ckpt");

/// A checkpoint of the exercised fixture (orders, commands, ledger,
/// posterior, request accounting) written by a binary of
/// `STATE_FIXTURE_VERSION`. It must decode as long as `STATE_VERSION` is
/// that version: a change to what `State` serializes makes the round-trip
/// check fail here, and then `STATE_VERSION` must be bumped (old checkpoints
/// are then refused as incompatible, with a clear error, instead of as
/// damaged) and a new fixture pinned.
#[test]
fn the_pinned_state_checkpoint_decodes_or_the_state_version_was_bumped() {
    let bytes = std::fs::read(STATE_FIXTURE).unwrap();
    match mm_core::checkpoint::decode_checked(&bytes) {
        Ok((header, _)) => {
            assert_eq!(header.state_version, STATE_FIXTURE_VERSION);
            assert_eq!(mm_core::engine::STATE_VERSION, STATE_FIXTURE_VERSION);
        }
        Err(mm_core::checkpoint::Refusal::Incompatible {
            found, expected, ..
        }) => {
            assert_eq!(found, STATE_FIXTURE_VERSION);
            assert!(expected > STATE_FIXTURE_VERSION);
        }
        Err(mm_core::checkpoint::Refusal::Invalid(reason)) => panic!(
            "State no longer reads its version {STATE_FIXTURE_VERSION} checkpoints ({reason}): \
             bump engine::STATE_VERSION and pin a new fixture"
        ),
    }
}

/// The checkpoint pinned for version 1 (before `qvi::Decision` carried
/// `advantage` and `epsilon_a`) is refused as of another structure, never
/// as damaged.
#[test]
fn a_version_1_checkpoint_is_refused_as_incompatible_not_as_damaged() {
    let bytes = std::fs::read(STATE_FIXTURE_V1).unwrap();
    match mm_core::checkpoint::decode_checked(&bytes) {
        Err(mm_core::checkpoint::Refusal::Incompatible {
            found, expected, ..
        }) => {
            assert_eq!(found, 1);
            assert_eq!(expected, mm_core::engine::STATE_VERSION);
        }
        Err(mm_core::checkpoint::Refusal::Invalid(reason)) => {
            panic!("a version 1 checkpoint was refused as damaged: {reason}")
        }
        Ok(_) => panic!("a version 1 checkpoint was read as the current version"),
    }
    // Version 1 left the field out, so binaries older than it read it.
    let length = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    let header: serde_json::Value = serde_json::from_slice(&bytes[12..12 + length]).unwrap();
    assert!(header.get("state_version").is_none(), "{header}");
}

/// The checkpoint pinned for version 2 is refused as of another structure,
/// never as damaged.
#[test]
fn a_version_2_checkpoint_is_refused_as_incompatible_not_as_damaged() {
    let bytes = std::fs::read(STATE_FIXTURE_V2).unwrap();
    match mm_core::checkpoint::decode_checked(&bytes) {
        Err(mm_core::checkpoint::Refusal::Incompatible {
            found, expected, ..
        }) => {
            assert_eq!(found, 2);
            assert_eq!(expected, mm_core::engine::STATE_VERSION);
        }
        Err(mm_core::checkpoint::Refusal::Invalid(reason)) => {
            panic!("a version 2 checkpoint was refused as damaged: {reason}")
        }
        Ok(_) => panic!("a version 2 checkpoint was read as the current version"),
    }
}

/// The checkpoints pinned for versions 3 to 7 are refused as of another
/// structure or semantics, never as damaged.
#[test]
fn a_version_3_to_7_checkpoint_is_refused_as_incompatible_not_as_damaged() {
    refused_as_incompatible(STATE_FIXTURE_V3, 3);
    refused_as_incompatible(STATE_FIXTURE_V4, 4);
    refused_as_incompatible(STATE_FIXTURE_V5, 5);
    refused_as_incompatible(STATE_FIXTURE_V6, 6);
    refused_as_incompatible(STATE_FIXTURE_V7, 7);
    refused_as_incompatible(STATE_FIXTURE_V9, 9);
    refused_as_incompatible(STATE_FIXTURE_V10, 10);
    refused_as_incompatible(STATE_FIXTURE_V11, 11);
}
fn refused_as_incompatible(path: &str, version: u32) {
    let bytes = std::fs::read(path).unwrap();
    match mm_core::checkpoint::decode_checked(&bytes) {
        Err(mm_core::checkpoint::Refusal::Incompatible {
            found, expected, ..
        }) => {
            assert_eq!(found, version);
            assert_eq!(expected, mm_core::engine::STATE_VERSION);
        }
        Err(mm_core::checkpoint::Refusal::Invalid(reason)) => {
            panic!("a version {version} checkpoint was refused as damaged: {reason}")
        }
        Ok(_) => panic!("a version {version} checkpoint was read as the current version"),
    }
}

// ---- Clean shutdown -----------------------------------------------------------

// ---- Market frames and account health (FINAL_SYSTEM_DESIGN 15.6.1) ----------
// A public ticker, trade or mark is not account evidence: it leaves the
// account health in place (it expires on its own deadline). What depends on
// the mark (loss limit, margin, price band) is judged at the latest mark.

/// Flat, reconciled engine without a model or a deadman renewal (so one
/// is due at once), with a fresh account health at `now` valid for 900 ms.
fn flat_healthy(name: &str, now: u64) -> Fixture {
    let mut f = unrenewed(name);
    let h = health(&f.engine, now);
    f.engine.apply(Event::Health(h)).unwrap();
    f
}

/// A one-lot bid (command and order 2) at tick 99 (495, the touch).
fn bid_two() -> Plan {
    Plan {
        commands: vec![Command {
            id: 2,
            after_ack: vec![],
            action: Action::Post {
                key: OrderKey {
                    id: 2,
                    generation: 1,
                },
                side: 1,
                price: 99,
                lots: 1,
            },
        }],
    }
}

/// Whether the kernel admits the new bid at `now` (prepares it for sending).
fn admits_bid(engine: &Engine, now: u64) -> bool {
    engine
        .state()
        .preview_plan(&bid_two(), now, now + 500 * MS)
        .is_ok_and(|s| s.commands[&2].status == CommandStatus::Prepared)
}

fn market_frames(f: &mut Fixture, at: u64, mark: i64, trade_id: u64) {
    f.engine
        .apply(Event::Ticker(mm_core::facts::Ticker {
            bid: 495,
            bid_quantity: 1,
            ask: 505,
            ask_quantity: 1,
            receive_ns: at,
        }))
        .unwrap();
    f.engine
        .apply(Event::PublicTrade(mm_core::facts::PublicTrade {
            trade_id,
            side: 1,
            price: 500,
            quantity: 1,
            receive_ns: at + 1,
        }))
        .unwrap();
    f.engine
        .apply(Event::ReferencePrice(mm_core::facts::OfficialMark {
            price_atoms: 500,
            receive_ns: at + 2,
        }))
        .unwrap();
    f.engine
        .apply(Event::OfficialMark(mm_core::facts::OfficialMark {
            price_atoms: mark,
            receive_ns: at + 3,
        }))
        .unwrap();
}

/// (a) Ticker, trade, reference and an unchanged mark leave the account
/// health in place, and a due deadman renewal is scheduled (before this
/// fix every one of them cleared it, so the scheduler only offered
/// `RefreshHealth` and renewals starved under dense market data).
#[test]
fn market_frames_keep_account_health_and_a_due_renewal_is_scheduled() {
    let now = 10 * MS;
    let mut f = flat_healthy("market-keeps-health", now);
    for i in 0..20 {
        market_frames(&mut f, now + 10 * i * MS, 500, i + 1);
        let state = f.engine.state();
        assert!(
            state.health.is_some(),
            "frame {i} cleared the account health"
        );
        assert!(state.safety.health.is_some());
        assert!(state.halted.is_empty(), "{:?}", state.halted);
    }
    let at = f.engine.state().clock_ns;
    let work = f.engine.next_work(at, 3).unwrap();
    assert!(
        matches!(work, mm_core::engine::Work::RenewDeadman),
        "{work:?}"
    );
    assert!(admits_bid(&f.engine, at));
}

/// (c) The account health still expires on its own deadline, market frames
/// or not: then the scheduler asks for fresh health and new risk waits.
#[test]
fn account_health_expires_on_its_own_deadline_despite_market_frames() {
    let now = 10 * MS;
    let mut f = flat_healthy("health-expires", now);
    let until = f.engine.state().health.as_ref().unwrap().valid_until_ns;
    let ttl = f.engine.state().config.safety_policy.health_ttl_ms * MS;
    let mut at = now + MS;
    let mut id = 1;
    while at + 10 * MS < until {
        market_frames(&mut f, at, 500, id);
        at += 50 * MS;
        id += 1;
    }
    assert!(f.engine.state().health.is_some());
    assert!(admits_bid(&f.engine, until - MS));
    assert!(!matches!(
        f.engine.next_work(until - MS, 3).unwrap(),
        mm_core::engine::Work::RefreshHealth
    ));
    let work = f.engine.next_work(until, 3).unwrap();
    assert!(
        matches!(work, mm_core::engine::Work::RefreshHealth),
        "{work:?}"
    );
    assert!(!admits_bid(&f.engine, until));
    let account = mm_core::health::account(f.engine.state(), ttl, until).unwrap();
    assert_eq!(account.status, mm_core::health::FeedStatus::Stale);
}

// ---- Reconciliation of unsent and attempted placements ---------------------

// ---- WebSocket admission during a REST throttle or ban cooldown -----------
// Binance's limits and IP bans (HTTP 429/418) are on requests to the REST
// API (USDⓈ-M futures General Info, "LIMITS"): nothing there forbids frames
// on an already established WebSocket connection. A message on an open
// connection (a ping) is still charged to its own budget but not refused
// by the cooldown, so the cooldown does not end the public and private
// streams; a new connection waits for the cooldown to end.

fn ws_attempt(engine: &Engine, kind: mm_core::service::Kind, at_ms: u64) -> Event {
    Event::ServiceAttempt(mm_core::service::Attempt {
        id: engine.state().last_service_id + 1,
        kind,
        request_hash: "a".repeat(64),
        now_ns: engine.state().clock_ns,
        accounting_time: mm_core::request_budget::TimeRange {
            lower_ms: at_ms,
            upper_ms: at_ms,
        },
    })
}

#[test]
fn a_rest_cooldown_refuses_new_connections_but_not_messages_on_open_ones() {
    let mut f = unrenewed("ws-cooldown");
    let mut config = f.engine.state().config.clone();
    for kind in ["ws_connect", "ws_message", "public_read", "listen_key"] {
        config
            .requests
            .command_costs
            .insert(kind.into(), BTreeMap::from([("account".into(), 1)]));
    }
    let directory = f.directory.join("ws");
    std::fs::create_dir(&directory).unwrap();
    let mut engine = Engine::create(&directory.join("state.wal"), config, RECORD).unwrap();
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
    f.engine = engine;
    use mm_core::service::Kind;
    f.engine
        .apply(Event::RequestThrottled {
            upper_server_ms: 0,
            retry_after_ms: Some(10_000),
            ban: true,
        })
        .unwrap();
    assert_eq!(f.engine.state().requests.budget.blocked_until_ms, 10_000);
    // A ping on an open connection goes; a new connection and a REST read
    // do not.
    f.engine
        .apply(ws_attempt(&f.engine, Kind::WsMessage, 5_000))
        .unwrap();
    for kind in [
        Kind::WsConnect,
        Kind::Query,
        Kind::PublicRead,
        Kind::ListenKey,
    ] {
        assert_eq!(
            f.engine
                .apply(ws_attempt(&f.engine, kind, 5_000))
                .unwrap_err(),
            "venue throttle/ban cooldown active",
            "{kind:?}"
        );
    }
    // Once the cooldown has ended a connection may be opened again.
    f.engine
        .apply(ws_attempt(&f.engine, Kind::WsConnect, 10_000))
        .unwrap();
}
