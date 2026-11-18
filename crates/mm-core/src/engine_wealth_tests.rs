//! Review P10 (wealth): the risk mandate is measured on trading results,
//! the fee gate on the leg a quote adds, and kernel time in integer
//! nanoseconds.
use super::*;

fn state() -> State {
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/binance-core-config.json"
    ))
    .unwrap();
    State::new(serde_json::from_value(fixture["core"].clone()).unwrap()).unwrap()
}
fn cash(state: &mut State, id: &str, delta: i128, capital: bool) {
    state
        .apply_inner(&Event::Cash {
            id: id.into(),
            delta,
            residual: 0,
            capital,
        })
        .unwrap();
}
fn mark(state: &mut State, ns: u64) {
    state
        .apply_inner(&Event::OfficialMark(crate::facts::OfficialMark {
            price_atoms: 1_000_000,
            receive_ns: ns,
        }))
        .unwrap();
}

#[test]
fn unrepresentable_risk_latches_without_discarding_real_cash() {
    let mut s = state();
    s.ledger.position = i64::MIN;
    s.official_mark = Some(crate::facts::OfficialMark {
        price_atoms: 1_000_000,
        receive_ns: 0,
    });
    let before = s.ledger.cash_product_atoms;
    cash(&mut s, "fixed-risk-overflow-fact", 7, false);
    assert_eq!(s.ledger.cash_product_atoms, before + 7);
    assert!(s.halted.contains(RISK_NUMERIC_HALT));
}

#[test]
fn exposure_overflow_is_explicit_and_does_not_erase_prior_consumption() {
    let mut s = state();
    s.ledger.position = 1;
    s.exposure_atom_ns = u128::MAX;
    s.apply_inner(&Event::ReferencePrice(crate::facts::OfficialMark {
        price_atoms: 1_000_000,
        receive_ns: 1,
    }))
    .unwrap();
    assert_eq!(s.exposure_atom_ns, u128::MAX);
    assert!(s.halted.contains(RISK_NUMERIC_HALT));
}

/// A withdrawal is no trading loss: 25 USDC out of a 1000 USDC session
/// whose loss limit is 10 USDC does not stop it.
#[test]
fn a_withdrawal_does_not_trip_the_loss_limit() {
    let mut s = state();
    assert_eq!(s.config.mandate.maximum_loss_product_atoms, 100_000);
    cash(&mut s, "binance:income:TRANSFER:1", -250_000, true);
    mark(&mut s, 1);
    assert!(!s.halted.contains("mark_loss_limit"), "{:?}", s.halted);
}

/// A deposit does not widen the loss limit: 9 USDC lost, 30 USDC paid
/// in, 2 USDC more lost is 11 USDC of trading loss, over the 10 USDC limit.
#[test]
fn a_deposit_does_not_widen_the_loss_limit() {
    let mut s = state();
    cash(&mut s, "binance:income:FUNDING_FEE:1", -90_000, false);
    mark(&mut s, 1);
    assert!(!s.halted.contains("mark_loss_limit"));
    cash(&mut s, "binance:income:TRANSFER:2", 300_000, true);
    cash(&mut s, "binance:income:FUNDING_FEE:3", -20_000, false);
    mark(&mut s, 2);
    assert!(s.halted.contains("mark_loss_limit"), "{:?}", s.halted);
    assert_eq!(s.ledger.capital_flow(), 300_000);
    assert_eq!(
        s.ledger.trading_wealth(1_000_000, 4).unwrap(),
        10_000_000 - 110_000
    );
}

/// A rebate stays trading income, and an id booked once as capital
/// cannot be booked again as income.
#[test]
fn rebates_count_and_the_class_of_a_cash_event_is_fixed() {
    let mut s = state();
    cash(&mut s, "binance:income:COMMISSION_REBATE:1", 5, false);
    assert_eq!(
        s.ledger.trading_wealth(1_000_000, 4).unwrap(),
        10_000_000 + 5
    );
    cash(&mut s, "binance:income:TRANSFER:1", 7, true);
    assert!(
        s.ledger
            .cash_flow("binance:income:TRANSFER:1".into(), 7, 0, false)
            .is_err()
    );
    // A capital event's residual is left out exactly: 0.00001 in at 4
    // decimals is 0 atoms plus a residual of 10^13.
    s.ledger
        .cash_flow("binance:income:TRANSFER:2".into(), 0, 10i128.pow(13), true)
        .unwrap();
    assert_eq!(
        s.ledger.trading_wealth(1_000_000, 4).unwrap(),
        10_000_000 + 5
    );
}

const HOUR_NS: u64 = 3_600_000_000_000;
const DAY_NS: u64 = 24 * HOUR_NS;

/// Pseudo-random clocks in `[low, low + span)`, deterministic.
fn clocks(low: u64, span: u64, count: usize) -> Vec<u64> {
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    (0..count)
        .map(|_| {
            x = x
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            low + (x >> 11) % span
        })
        .collect()
}

/// The release coordinate is translated once, before any float conversion.
#[test]
fn epoch_time_projection_keeps_distinct_nanoseconds() {
    use crate::joint::belief_qvi::{MAX_MODEL_OFFSET_NS, model_time};
    let origin = 1_800_000_000_000_000_000;
    for offset in [0, 1, 100, 129, 1000, MAX_MODEL_OFFSET_NS - 1] {
        let t = model_time(origin, origin + offset).unwrap();
        let next = model_time(origin, origin + offset + 1).unwrap();
        assert!(next > t);
    }
    assert!(model_time(origin, origin - 1).is_err());
    assert!(model_time(origin, origin + MAX_MODEL_OFFSET_NS + 1).is_err());
}

fn delivered(ns: u64) -> crate::joint::control::Delivered {
    crate::joint::control::Delivered {
        received_ns: ns,
        time: ns as f64 / 1e9,
        bids: Default::default(),
        asks: Default::default(),
        reference: 1.0,
        inventory: 0,
        cash: 0.0,
        remaining: Default::default(),
        acknowledged: Default::default(),
        cumulative_fills: Default::default(),
        order_generations: Default::default(),
        terminal_orders: Default::default(),
        market_source_time: 0.0,
    }
}

/// A frame received after more than three hours (and after 200 days, where
/// two nanoseconds can share one f64 second) carries its delivered
/// observation at its own receive time.
#[test]
fn a_frame_after_three_hours_matches_its_delivery_clock() {
    let s = state();
    for low in [3 * HOUR_NS, 200 * DAY_NS] {
        for ns in clocks(low, 30 * DAY_NS, 20_000) {
            let frame = crate::input::Frame {
                epoch: 1,
                run_id: "run".into(),
                identity: s.config.contract.identity.clone(),
                source: "public_book".into(),
                sequence: 1,
                receive_ns: ns,
                wall_time_ns: ns,
                exchange_time_ns: None,
                evidence_hash: "a".repeat(64),
                facts: vec![],
                delivered: Some(delivered(ns)),
                continuous: None,
            };
            frame.validate(8).unwrap_or_else(|e| panic!("{ns}: {e}"));
        }
    }
}

/// The example BTCUSDC book at 100000.0 / 100000.5 (tick 0.5), maker
/// `maker` and taker 4 bp, the default 0.1 bp margin, inventory `position`.
fn gated(maker: i64, position: i64) -> State {
    let mut s = state();
    let fees = s.config.contract.fee_schedule.as_mut().unwrap();
    fees.maker_fee_millibp = maker;
    fees.taker_fee_millibp = 4_000;
    s.book.bids = [(1_000_000i64, 10i64)].into_iter().collect();
    s.book.asks = [(1_000_005i64, 10i64)].into_iter().collect();
    s.ledger.position = position;
    s
}
fn post(side: i8, price: i64, lots: i64) -> Action {
    Action::Post {
        key: crate::joint::market::OrderKey {
            id: 1,
            generation: 1,
        },
        side,
        price,
        lots,
    }
}

/// Review P10 (fee gate): a passive sell at the ask that reduces a long
/// pays one maker fee, not a round trip, and beats exiting at the bid
/// (half spread plus taker fee). Maker 0 (Binance USDC), a 2 bp maker
/// a signed maker fee and a rebate all admit it; the same sell opening a short does
/// not pass the round-trip gate, nor one larger than the long.
#[test]
fn a_passive_reduce_pays_its_own_leg_not_a_round_trip() {
    for maker in [0, 2_000, -500] {
        let mut s = gated(maker, 2);
        s.config.fee_gate.adverse_selection = Some(crate::joint::adverse_selection::GateTable {
            estimate_sha256: "a".repeat(64),
            bins: crate::joint::adverse_selection::GateBins {
                imbalance_permille: vec![],
                spread_cap: 10,
            },
            cells: [-1, 1]
                .into_iter()
                .flat_map(|side| {
                    (1..=10).map(
                        move |spread_ticks| crate::joint::adverse_selection::GateCell {
                            side,
                            level_ticks: 0,
                            spread_ticks,
                            imbalance_bin: 0,
                            lower_millibp: 0,
                        },
                    )
                })
                .collect(),
        });
        s.fee_gate(&post(-1, 200_001, 2))
            .unwrap_or_else(|e| panic!("maker {maker}: {e}"));
        // Bigger than the inventory: may open a short, round-trip gate,
        // which a one-tick spread fails unless a rebate beats the margin.
        assert_eq!(
            s.fee_gate(&post(-1, 200_001, 3)).is_ok(),
            maker + 100 < 0,
            "{maker}"
        );
        // Through the bid: not passive.
        assert!(s.fee_gate(&post(-1, 200_000, 1)).is_err(), "{maker}");
    }
    let flat = gated(0, 0);
    assert!(flat.fee_gate(&post(-1, 200_001, 1)).is_err());
    // A buy adds to the long: the round-trip gate as before.
    assert!(gated(0, 2).fee_gate(&post(1, 200_000, 1)).is_err());
}

fn health(equity: i128, position_equity: Option<i128>) -> AccountHealth {
    AccountHealth {
        observed_ns: 1,
        valid_until_ns: 2,
        mark_price: 1_000_000,
        equity,
        free_margin: equity,
        position_equity,
        reconciled_position: 0,
        facts_version: 1,
        public_valid_until_ns: 2,
        private_valid_until_ns: 2,
        strategy_valid_until_ns: 2,
        transport_valid_until_ns: 2,
        book_epoch: 1,
        book_sequence: 1,
    }
}

/// Review P10 (isolated margin): Binance liquidates an isolated position
/// on its own isolated wallet plus unrealized PnL, not on the account's
/// margin balance. A 1 BTC long at 100000.0 (example contract: 10% initial,
/// 1% maintenance, 1% exit reserve) in a much larger account is unsound
/// once its own equity is below maintenance plus the exit reserve, and
/// sound at the initial margin it opened with.
#[test]
fn an_isolated_position_is_judged_on_its_own_equity() {
    let s = state();
    let notional = s.config.contract.notional(1_000_000, 1_000).unwrap();
    let maintenance_and_exit = s.config.contract.maintenance_and_exit(notional).unwrap();
    let initial_and_exit = s.config.contract.required_margin(notional).unwrap();
    assert!(maintenance_and_exit < initial_and_exit);
    // The account's margin balance is large; the isolated position's own
    // equity is just below maintenance and exit: not sound.
    let account = 100 * initial_and_exit;
    let h = health(account, Some(maintenance_and_exit - 1));
    assert_eq!(
        s.position_margin(&h, notional).unwrap(),
        (maintenance_and_exit - 1, maintenance_and_exit)
    );
    // At the initial margin it is sound, though below initial + exit.
    let h = health(account, Some(initial_and_exit - notional / 100));
    let (own, needed) = s.position_margin(&h, notional).unwrap();
    assert!(own >= needed);
    // Cross margin (no position equity): the account equity, as before.
    let h = health(account, None);
    assert_eq!(
        s.position_margin(&h, notional).unwrap(),
        (account, initial_and_exit)
    );
}

/// Integrating P7's retained health must revalue the isolated position,
/// rather than substituting the much larger account equity from P10.
#[test]
fn a_new_mark_revalues_the_isolated_position_before_the_safety_check() {
    let mut s = state();
    s.ledger.position = 1_000;
    let h = health(1_000_000_000, Some(2_000_000));
    s.health = Some(h.clone());
    s.official_mark = Some(crate::facts::OfficialMark {
        price_atoms: 999_900,
        receive_ns: 2,
    });
    let updated = s.marked(&h).unwrap();
    assert_eq!(updated.position_equity, Some(1_900_000));
    assert_eq!(updated.equity, 999_900_000);
    let safety = s.safety_health(&h).unwrap();
    assert_eq!(safety.isolated_equity, 1_900_000);
    let notional = s.config.contract.notional(999_900, 1_000).unwrap();
    assert_eq!(
        safety.maintenance_and_exit,
        s.config.contract.maintenance_and_exit(notional).unwrap()
    );
    // A favourable move cannot manufacture collateral before the next
    // account reconciliation confirms it.
    s.official_mark.as_mut().unwrap().price_atoms = 1_000_100;
    assert_eq!(s.marked(&h).unwrap().position_equity, Some(2_000_000));
}

fn deadman(
    countdown_ms: u64,
    delivery_budget_ms: u64,
    interval: Option<u64>,
) -> crate::safety::Policy {
    crate::safety::Policy {
        provenance: "test".into(),
        health_ttl_ms: 1_000,
        countdown_ms,
        delivery_budget_ms,
        renewal_interval_ms: interval,
    }
}
/// When the last renewal that can still save the countdown is confirmed:
/// a lost renewal holds the next one back for a whole delivery budget, so
/// attempts follow each other by max(interval, budget).
fn last_confirmed_ms(p: &crate::safety::Policy) -> u64 {
    let interval = p.renewal_interval_ms();
    interval
        + crate::safety::RENEWALS_MAY_BE_LOST * interval.max(p.delivery_budget_ms)
        + p.delivery_budget_ms
}

/// Review P10 (deadman): with a delivery budget longer than the renewal
/// interval, the check (L+1)*interval + budget <= countdown passed
/// although the third attempt could be confirmed only after the countdown
/// (1000/300: sent at 833, confirmed by 1133). The default interval and
/// the check now follow the schedule.
#[test]
fn renewals_survive_two_losses_when_the_budget_exceeds_the_interval() {
    for (countdown, budget) in [(1_000, 300), (5_000, 1_500), (10_000, 100), (10_000, 500)] {
        let p = deadman(countdown, budget, None);
        if p.validate().is_ok() {
            assert!(last_confirmed_ms(&p) <= countdown, "{countdown}/{budget}");
        }
        // Every explicit interval that validates survives two losses.
        for interval in 1..countdown {
            let p = deadman(countdown, budget, Some(interval));
            if p.validate().is_ok() {
                assert!(
                    last_confirmed_ms(&p) <= countdown,
                    "{countdown}/{budget}/{interval}"
                );
            }
        }
    }
    // 1000/300 still has a schedule that works: 100, then 400, 700, 1000.
    assert!(deadman(1_000, 300, None).validate().is_ok());
    assert_eq!(deadman(1_000, 300, None).renewal_interval_ms(), 100);
    // The repository's configurations keep their intervals.
    assert_eq!(deadman(10_000, 100, None).renewal_interval_ms(), 3_300);
}

// ---- Independent acceptance review of P10: supplementary tests ----

/// Deterministic generator for the review's randomized checks.
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 11
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    /// Uniform in `[-n, n]`.
    fn signed(&mut self, n: i64) -> i128 {
        i128::from(self.below(2 * n as u64 + 1) as i64 - n)
    }
}

/// Review P10 (wealth): whatever the order of fills, fees, funding,
/// rebates and transfers (each with a rounding residual), the trading
/// wealth of a ledger equals the marked wealth of a twin ledger that saw
/// the same history without the transfers, at every step and after a
/// serialization round trip. So the loss measured on it reflects trading
/// only.
#[test]
fn trading_wealth_equals_a_ledger_that_never_saw_the_transfers() {
    for seed in 0..200u64 {
        let mut rng = Lcg(seed.wrapping_mul(0x9E37_79B9).wrapping_add(1));
        let mut real = Ledger::new("BTCUSDC".into(), 10_000_000);
        let mut twin = real.clone();
        let mut transfers = 0;
        for step in 0..60u64 {
            let residual = rng.signed(400) * 10i128.pow(11);
            match rng.below(5) {
                0 | 1 => {
                    let trade = Trade {
                        symbol: "BTCUSDC".into(),
                        id: step,
                        side: if rng.below(2) == 0 { 1 } else { -1 },
                        quantity: 1 + rng.below(3) as i64,
                        price: 990_000 + rng.below(20_000) as i64,
                        fee: Some(rng.signed(50)),
                        fee_residual: residual,
                    };
                    real.trade(trade.clone()).unwrap();
                    twin.trade(trade).unwrap();
                }
                2 => {
                    // Funding or a rebate: a trading result.
                    let delta = rng.signed(2_000);
                    real.cash_flow(format!("income:{step}"), delta, residual, false)
                        .unwrap();
                    twin.cash_event(format!("income:{step}"), delta, residual)
                        .unwrap();
                }
                _ => {
                    // A transfer in or out: the twin never sees it.
                    let delta = rng.signed(5_000_000);
                    real.cash_flow(format!("transfer:{step}"), delta, residual, true)
                        .unwrap();
                    transfers += 1;
                }
            }
            let mark = 990_000 + rng.below(20_000) as i64;
            let expected = twin.risk_wealth(mark, 4).unwrap();
            assert_eq!(
                real.trading_wealth(mark, 4).unwrap(),
                expected,
                "seed {seed} step {step}"
            );
            assert_eq!(twin.trading_wealth(mark, 4).unwrap(), expected);
            let restored: Ledger =
                serde_json::from_str(&serde_json::to_string(&real).unwrap()).unwrap();
            assert_eq!(restored.trading_wealth(mark, 4).unwrap(), expected);
        }
        assert!(transfers > 0, "seed {seed} exercised no transfer");
    }
}

/// Account facts that admit new risk at clock 1: a large cross-margin
/// account around the ledger's position, or its isolated position equity.
/// The start-up halt of a new state (no reconciliation yet) is lifted so
/// that `check_risk` reaches its margin and loss arithmetic.
fn reconciled(s: &mut State, position_equity: Option<i128>) {
    // Fixed arithmetic fixture: supply the mandate required by current
    // admission, so the assertions reach the margin/loss check under test.
    // These local values never configure or authorize a trading account.
    s.config.mandate.expires_ns = Some(10);
    s.config.mandate.quote_sides = Some(crate::risk::QuoteSides {
        bid: true,
        ask: true,
    });
    s.config.mandate.max_gross_quantity_atoms = Some(s.config.mandate.max_absolute_quantity_atoms);
    s.config.mandate.max_holding_ns = Some(10);
    s.config.mandate.max_exposure_atom_ns = Some(1_000_000);
    s.config.mandate.exit_policy = Some("fixed-input-safety-check".into());
    s.funding_forecast = Some(crate::facts::FundingForecast {
        rate_atoms: 0,
        rate_scale: 8,
        next_funding_ms: 10,
        event_ms: 0,
        receive_ns: 0,
    });
    s.authority_sources.insert(
        "/fapi/v1/time".into(),
        crate::input::AuthorityObservation {
            endpoint: "/fapi/v1/time".into(),
            evidence_hash: "a".repeat(64),
            contract_sha256: crate::joint::controller::fingerprint(&s.config.contract).unwrap(),
            receive_ns: 0,
            wall_time_ns: Some(0),
            valid_until_ns: Some(10),
            clock_offset_ms: Some((0, 0)),
            accounting_time_policy: None,
            rate_limits: BTreeMap::new(),
        },
    );
    let mut h = health(1_000_000_000, position_equity);
    h.valid_until_ns = 10;
    h.reconciled_position = s.ledger.position;
    s.health = Some(h);
    assert!(
        s.halted.iter().all(|h| h == "reconciliation_required"),
        "{:?}",
        s.halted
    );
    s.halted.clear();
}

// Fixed clock arithmetic only: no remote response or account authorization is
// asserted by these values. The received /time proof predates application by
// half a second, and its upper server offset differs from its lower bound.
fn funding_clock_state() -> State {
    let mut s = state();
    reconciled(&mut s, None);
    s.config.mandate.expires_ns = Some(2_000_000_000);
    let proof = s.authority_sources.get_mut("/fapi/v1/time").unwrap();
    proof.receive_ns = 1_000_000_000;
    proof.wall_time_ns = Some(1_000_000_000_000);
    proof.valid_until_ns = Some(3_000_000_000);
    proof.clock_offset_ms = Some((-5, 7));
    s.funding_forecast.as_mut().unwrap().next_funding_ms = 1_001_010;
    let h = s.health.as_mut().unwrap();
    h.observed_ns = 1_500_000_000;
    h.valid_until_ns = 3_000_000_000;
    h.public_valid_until_ns = 3_000_000_000;
    h.private_valid_until_ns = 3_000_000_000;
    h.strategy_valid_until_ns = 3_000_000_000;
    h.transport_valid_until_ns = 3_000_000_000;
    s
}

#[test]
fn funding_admission_requires_complete_clock_authority_through_absolute_t() {
    let baseline = funding_clock_state();
    baseline.check_risk(1_500_000_000).unwrap();
    for invalid in 0..8 {
        let mut s = baseline.clone();
        match invalid {
            0 => {
                s.authority_sources.remove("/fapi/v1/time");
            }
            1 => {
                s.authority_sources
                    .get_mut("/fapi/v1/time")
                    .unwrap()
                    .valid_until_ns = None;
            }
            2 => {
                s.authority_sources
                    .get_mut("/fapi/v1/time")
                    .unwrap()
                    .valid_until_ns = Some(1_499_999_999);
            }
            3 => {
                s.authority_sources
                    .get_mut("/fapi/v1/time")
                    .unwrap()
                    .valid_until_ns = Some(1_999_999_999);
            }
            4 => {
                s.authority_sources
                    .get_mut("/fapi/v1/time")
                    .unwrap()
                    .receive_ns = 1_500_000_001;
            }
            5 => {
                s.authority_faults
                    .insert("/fapi/v1/time".into(), "clock proof revoked".into());
            }
            6 => {
                s.authority_sources
                    .get_mut("/fapi/v1/time")
                    .unwrap()
                    .wall_time_ns = None;
            }
            7 => {
                s.authority_sources
                    .get_mut("/fapi/v1/time")
                    .unwrap()
                    .clock_offset_ms = None;
            }
            _ => unreachable!(),
        }
        let reason = s.check_risk(1_500_000_000).unwrap_err();
        assert!(
            reason.contains("funding deadline lacks"),
            "case {invalid}: {reason}"
        );
    }
    let mut missing_schedule = baseline;
    missing_schedule.funding_forecast = None;
    assert!(
        missing_schedule
            .check_risk(1_500_000_000)
            .unwrap_err()
            .contains("funding schedule unknown")
    );
}

#[test]
fn funding_deadline_uses_received_anchor_and_upper_server_offset() {
    let mut s = funding_clock_state();
    s.check_risk(1_500_000_000).unwrap();
    // T maps to 1_001_009 ms including the two millisecond rounding bound.
    // Anchoring at application (1.5 s), or using the -5 ms lower offset,
    // would incorrectly admit a mandate crossing this settlement.
    for next_funding_ms in [1_000_750, 1_001_008] {
        s.funding_forecast.as_mut().unwrap().next_funding_ms = next_funding_ms;
        let reason = s.check_risk(1_500_000_000).unwrap_err();
        assert!(
            reason.contains("spans the next funding settlement"),
            "{reason}"
        );
    }
}

#[test]
fn funding_deadline_compares_nanoseconds_strictly_at_settlement() {
    for (terminal, admitted) in [
        (1_999_999_999, true),
        (2_000_000_000, false),
        (2_000_000_001, false),
    ] {
        let mut s = funding_clock_state();
        s.config.mandate.expires_ns = Some(terminal);
        s.funding_forecast.as_mut().unwrap().next_funding_ms = 1_001_009;
        let result = s.check_risk(1_500_000_000);
        if admitted {
            result.unwrap();
        } else {
            let reason = result.unwrap_err();
            assert!(
                reason.contains("spans the next funding settlement"),
                "T={terminal}: {reason}"
            );
        }
    }
}

/// Review P10 (wealth): the admission check (`check_risk`), not only the
/// mark latch, measures the mandate on trading wealth. A 25 USDC withdrawal
/// leaves new risk admissible; 11 USDC of trading loss around a 30 USDC
/// deposit does not (limit 10 USDC).
#[test]
fn admission_measures_the_loss_limit_on_trading_wealth() {
    let mut s = state();
    cash(&mut s, "binance:income:TRANSFER:1", -250_000, true);
    reconciled(&mut s, None);
    s.check_risk(1).unwrap();

    let mut s = state();
    cash(&mut s, "binance:income:FUNDING_FEE:1", -90_000, false);
    cash(&mut s, "binance:income:TRANSFER:2", 300_000, true);
    cash(&mut s, "binance:income:FUNDING_FEE:3", -20_000, false);
    reconciled(&mut s, None);
    let refused = s.check_risk(1).unwrap_err().to_string();
    assert!(
        refused.contains("wealth loss mandate exceeded"),
        "{refused}"
    );
}

/// Review P10 (isolated margin): admission refuses new risk while the open
/// isolated position's own equity is below maintenance plus the exit
/// reserve, however large the account equity, and admits it at that level.
#[test]
fn admission_judges_an_isolated_position_on_its_own_equity() {
    let mut s = state();
    s.ledger.position = 1_000;
    let notional = s.config.contract.notional(1_000_000, 1_000).unwrap();
    let needed = s.config.contract.maintenance_and_exit(notional).unwrap();
    assert!(needed > 0);
    reconciled(&mut s, Some(needed - 1));
    let refused = s.check_risk(1).unwrap_err().to_string();
    assert!(refused.contains("position equity below"), "{refused}");
    reconciled(&mut s, Some(needed));
    s.check_risk(1).unwrap();
    // The same account under cross margin is admitted on its equity.
    reconciled(&mut s, None);
    s.check_risk(1).unwrap();
}

fn resting(side: i64, quantity: i64, filled: i64) -> ManagedOrder {
    let mut order = Order::new(side, quantity).unwrap();
    order.filled = filled;
    order.pending = Pending::None;
    ManagedOrder {
        order,
        generation: 1,
        price: 1_000_005,
        reduce_only: false,
    }
}

/// Review P10 (fee gate): a quote counts as reducing only while it and
/// every other live order on its side together stay within the inventory.
/// Long 2 with a 1-lot sell already resting: one more lot at the ask is a
/// reduction; two more could open a short and face the round-trip gate
/// (maker 0, margin 0.1 bp, one-tick spread: refused).
#[test]
fn other_live_orders_on_the_side_count_against_the_inventory() {
    let mut s = gated(0, 2);
    s.orders.insert(9, resting(-1, 1, 0));
    s.fee_gate(&post(-1, 200_001, 1)).unwrap();
    assert!(s.fee_gate(&post(-1, 200_001, 2)).is_err());
    // A resting buy is on the other side and does not count.
    s.orders.insert(8, resting(1, 5, 0));
    s.fee_gate(&post(-1, 200_001, 1)).unwrap();
}

/// An amendment is judged on what it leaves open: a 3-lot sell with 2
/// lots filled, amended at 3 lots, has 1 lot left, a reduction of a 1-lot
/// long. Raised to 4 lots it could open a short: round-trip gate.
#[test]
fn an_amendment_reduces_by_its_unfilled_remainder() {
    let mut s = gated(0, 1);
    s.orders.insert(5, resting(-1, 3, 2));
    let amend = |total_lots| Action::Amend {
        key: crate::joint::market::OrderKey {
            id: 5,
            generation: 1,
        },
        new_generation: 2,
        price: 200_001,
        total_lots,
    };
    s.fee_gate(&amend(3)).unwrap();
    assert!(s.fee_gate(&amend(4)).is_err());
}

/// The reducing leg in exact arithmetic, independent of the kernel's
/// integers: passive, and worth more against the mid after its own maker
/// fee and margin than taking the touch (half spread plus taker fee).
fn reducing_leg_is_worth_it(side: i128, price: i128, bid: i128, ask: i128, s: &State) -> bool {
    let fees = s.config.contract.fee_schedule.as_ref().unwrap();
    let rate = 10_000_000i128;
    let fee = i128::from(fees.maker_fee_millibp + s.config.fee_gate.safety_margin_millibp);
    let taker = i128::from(fees.taker_fee_millibp);
    let passive = if side > 0 { price < ask } else { price > bid };
    let touch = if side > 0 { ask } else { bid };
    // All terms times 2 * rate: side*(mid - p) - fee*p > -(ask-bid)/2 - taker*touch.
    passive
        && side * (bid + ask - 2 * price) * rate - 2 * fee * price
            > -(ask - bid) * rate - 2 * taker * touch
}

/// Review P10 (fee gate): on both sides, at every price within 60 ticks of
/// a one-tick and a wide book, for maker fees of zero (Binance USDC),
/// positive and negative, the gate admits a reducing quote exactly when
/// the leg is worth more than exiting at the touch; and the same quote
/// with no inventory to reduce is never admitted more easily.
#[test]
fn the_reducing_gate_follows_its_inequality_for_zero_positive_and_negative_fees() {
    for maker in [0, 2_000, 5_000, -50, -500, -3_000] {
        for (bid, ask) in [(1_000_000i64, 1_000_005i64), (1_000_000, 1_000_100)] {
            for side in [1i8, -1] {
                let mut s = gated(maker, -3 * i64::from(side));
                s.book.bids = [(bid, 10i64)].into_iter().collect();
                s.book.asks = [(ask, 10i64)].into_iter().collect();
                let mut flat = s.clone();
                flat.ledger.position = 0;
                for ticks in (bid / 5 - 60)..=(ask / 5 + 60) {
                    let admitted = s.fee_gate(&post(side, ticks, 3)).is_ok();
                    assert_eq!(
                        admitted,
                        reducing_leg_is_worth_it(
                            i128::from(side),
                            i128::from(ticks) * 5,
                            i128::from(bid),
                            i128::from(ask),
                            &s
                        ),
                        "maker {maker} book {bid}/{ask} side {side} price {ticks}"
                    );
                    // Opening is never easier than reducing at a passive price.
                    let passive = if side > 0 {
                        ticks * 5 < ask
                    } else {
                        ticks * 5 > bid
                    };
                    if passive && flat.fee_gate(&post(side, ticks, 3)).is_ok() {
                        assert!(admitted, "maker {maker} side {side} price {ticks}");
                    }
                }
            }
        }
    }
}

/// The replay event path consumes the same persistent budget as live apply;
/// reaching the exact limit latches it and returning flat does not restore it.
#[test]
fn exposure_time_and_holding_clock_are_derived_during_event_application() {
    let mut s = state();
    s.config.mandate.max_exposure_atom_ns = Some(20);
    s.ledger.position = 2;
    mark(&mut s, 5);
    assert_eq!(s.position_since_ns, Some(5));
    assert_eq!(s.exposure_atom_ns, 10);
    let mut restored: State = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
    mark(&mut s, 10);
    mark(&mut restored, 10);
    assert_eq!(s.exposure_atom_ns, 20);
    assert_eq!(restored.exposure_atom_ns, 20);
    assert!(s.halted.contains(EXPOSURE_BUDGET_HALT));
    assert!(restored.halted.contains(EXPOSURE_BUDGET_HALT));
    s.ledger.position = 0;
    mark(&mut s, 15);
    assert_eq!(s.position_since_ns, None);
    assert_eq!(s.exposure_atom_ns, 20);
    assert!(s.halted.contains(EXPOSURE_BUDGET_HALT));
}
