//! Independent review checks of the rewritten simulator, written against the
//! public API only. Expected numbers come from derivations and scripts that
//! do not share code with the crate (closed forms and a separate Python
//! implementation), not from the crate's own output.

use mm_core::joint::numeric::Random;
use mm_sim::{
    SimTime,
    accounting::{ContractSpec, FeeRates},
    book::{Book, Owner, Side, Submission},
    oracle::{Quote, QuotingModel},
    process::{
        MarketProcess,
        qr_hawkes::{QrHawkes, QrHawkesSpec},
    },
    runner::{AccountSpec, run_path},
    scenarios::{matrix, timing},
    strategy::{Intent, Maker, Observed, OrderState, OwnOrder, Strategy},
    venue::{Exogenous, Venue, VenueConfig},
};
use std::collections::BTreeMap;

fn venue() -> Venue {
    Venue::new(&VenueConfig {
        reference: 100_000,
        best_bid: 99_999,
        best_ask: 100_001,
        levels: 6,
        lots_per_level: 20,
        window: 12,
        cancel_law: mm_sim::book::CancelLaw::Uniform,
    })
    .unwrap()
}

/// Arrival rates against theory. With `informed_weight = 0` the market-order
/// baselines do not depend on the book, so the buy (and sell) market-order
/// counting process is a linear marked Hawkes process with stationary rate
///
///   lambda = (mu + a_ref * E[g_step] * lambda_ref) / (1 - a_self * E[g_size]),
///
/// where an event of mark q adds `beta * g(q)`, `g(q) = q / (q + 3)`, to the
/// kernel state (integrated contribution `a * g(q)`), `mu = 1.5`,
/// `lambda_ref = 0.4` (a plain Poisson stream: nothing excites it),
/// `a_self = 0.35`, `a_ref = 0.3`. Under the default mark laws
/// `E[g_size] = 0.481335` and `E[g_step] = 0.281657`, so
/// `lambda = 1.84454` per side per second (an independent Ogata simulation
/// in Python gave 1.853 and 0.4013). A sampler without excitation would give
/// 1.5; one that used the raw excitation 0.35 as branching ratio, 2.49.
#[test]
fn hawkes_arrival_rates_match_the_stationary_theory() {
    let spec = QrHawkesSpec {
        informed_weight: 0.0,
        ..QrHawkesSpec::default()
    };
    let seconds = 1_500u64;
    let (mut buys, mut sells, mut ups, mut downs, mut internal) = (0u64, 0u64, 0u64, 0u64, 0u64);
    for seed in [11u64, 12] {
        let mut g = QrHawkes::new(&spec, seed).unwrap();
        let mut v = venue();
        let end = SimTime(seconds * mm_sim::NANOS_PER_SECOND);
        while let Some(a) = g.step(&mut v, end).unwrap() {
            match a.event {
                Exogenous::Market {
                    side: Side::Bid, ..
                } => buys += 1,
                Exogenous::Market {
                    side: Side::Ask, ..
                } => sells += 1,
                Exogenous::Reference { delta } if delta > 0 => ups += 1,
                Exogenous::Reference { .. } => downs += 1,
                Exogenous::Internal => internal += 1,
                _ => {}
            }
        }
    }
    let t = 2.0 * seconds as f64;
    // Poisson: sd of the rate = sqrt(0.4 / 3000) = 0.0115.
    for n in [ups, downs] {
        let rate = n as f64 / t;
        assert!((rate - 0.4).abs() < 0.046, "reference rate {rate}");
    }
    // Hawkes: sd of the rate ~ sqrt(lambda / t) / (1 - 0.168) = 0.030.
    // Events cut to nothing by the keep-a-lot rule are still arrivals.
    assert!(internal < 30, "{internal} truncated events");
    for n in [buys, sells] {
        let lo = n as f64 / t;
        let hi = (n + internal) as f64 / t;
        assert!(
            hi > 1.84454 - 0.12 && lo < 1.84454 + 0.12,
            "market-order rate {lo}..{hi}, theory 1.84454"
        );
    }
}

/// Price-time priority and conservation of lots under random operations.
/// For every external market order, the lots an own resting order receives
/// are exactly `clamp(Q - better - ahead, 0, remaining)`: `better` is all
/// quantity at strictly better prices and `ahead` the quantity in front of
/// it at its level. Queue position never moves backwards, and every lot is
/// accounted for: resting = added - filled - cancelled - removed.
#[test]
fn queue_position_and_lots_are_conserved() {
    let mut rng = Random::new(2024);
    let mut pick = |n: i64| ((rng.uniform() * n as f64).floor() as i64).min(n - 1);
    let mut removal_rng = Random::new(5);
    for round in 0..40 {
        let mut b = Book::new();
        let mut next = 1u64;
        let mut resting = 0i64;
        for i in 0..4 {
            for (side, price) in [(Side::Bid, 99 - i), (Side::Ask, 101 + i)] {
                b.submit_limit(next, Owner::External, side, price, 8, true, SimTime(0))
                    .unwrap();
                next += 1;
                resting += 8;
            }
        }
        let mut own: Vec<u64> = Vec::new();
        let mut last_ahead: BTreeMap<u64, i64> = BTreeMap::new();
        for step in 0..400u64 {
            let t = SimTime(step + 1);
            let side = if pick(2) == 0 { Side::Bid } else { Side::Ask };
            let (bid, ask) = match b.touch() {
                Ok(x) => x,
                Err(_) => break,
            };
            match pick(6) {
                0 | 1 => {
                    // Passive add, external or own (post-only).
                    let price = match side {
                        Side::Bid => bid - pick(3),
                        Side::Ask => ask + pick(3),
                    };
                    let owner = if pick(3) == 0 {
                        Owner::Own
                    } else {
                        Owner::External
                    };
                    let q = 1 + pick(6);
                    let s = b
                        .submit_limit(next, owner, side, price, q, true, t)
                        .unwrap();
                    assert!(matches!(s, Submission::Accepted { rested, .. } if rested == q));
                    if owner == Owner::Own {
                        own.push(next);
                        // A new order joins the back: everything at its
                        // price is ahead of it.
                        assert_eq!(b.queue_ahead(next), Some(b.depth(side, price) - q));
                    }
                    next += 1;
                    resting += q;
                }
                2 | 3 => {
                    // External market order against `makers`.
                    let makers = side;
                    let total: i64 = b.levels(makers).iter().map(|l| l.1).sum();
                    let q = 1 + pick(total.max(2) - 1);
                    if q >= total {
                        continue;
                    }
                    let mut expected: BTreeMap<u64, i64> = BTreeMap::new();
                    for id in &own {
                        let Some(o) = b.order(*id) else { continue };
                        if o.side != makers {
                            continue;
                        }
                        let better: i64 = b
                            .levels(makers)
                            .iter()
                            .filter(|(p, _, _)| match makers {
                                Side::Bid => *p > o.price,
                                Side::Ask => *p < o.price,
                            })
                            .map(|l| l.1)
                            .sum();
                        let ahead = b.queue_ahead(*id).unwrap();
                        expected.insert(*id, (q - better - ahead).clamp(0, o.remaining));
                    }
                    let e = b.market(Owner::External, makers.opposite(), q, t).unwrap();
                    assert_eq!(e.unfilled, 0);
                    assert_eq!(e.fills.iter().map(|f| f.quantity).sum::<i64>(), q);
                    resting -= q;
                    let mut got: BTreeMap<u64, i64> = expected.keys().map(|k| (*k, 0)).collect();
                    let mut last_price = None;
                    for f in &e.fills {
                        // Best price first.
                        if let Some(p) = last_price {
                            match makers {
                                Side::Bid => assert!(f.price <= p),
                                Side::Ask => assert!(f.price >= p),
                            }
                        }
                        last_price = Some(f.price);
                        assert_eq!(f.maker_side, makers);
                        assert_eq!(f.aggressor_side(), makers.opposite());
                        if f.maker_owner == Owner::Own {
                            *got.get_mut(&f.maker_id).unwrap() += f.quantity;
                        }
                    }
                    assert_eq!(got, expected, "round {round} step {step}");
                }
                4 => {
                    // External removal at a random level of the side.
                    let levels = b.levels(side);
                    let (price, _, external) = levels[pick(levels.len() as i64) as usize];
                    let all: i64 = levels.iter().map(|l| l.2).sum();
                    if external == 0 || all - external < 1 {
                        continue;
                    }
                    let q = 1 + pick(external);
                    let own_before: Vec<(u64, i64)> = own
                        .iter()
                        .filter_map(|id| b.order(*id).map(|o| (*id, o.remaining)))
                        .collect();
                    b.remove_external(side, price, q, &mut removal_rng).unwrap();
                    resting -= q;
                    for (id, r) in own_before {
                        assert_eq!(b.order(id).unwrap().remaining, r);
                    }
                }
                _ => {
                    // Cancel a random own order (possibly already dead).
                    if own.is_empty() {
                        continue;
                    }
                    let id = own[pick(own.len() as i64) as usize];
                    let live = b.order(id).map(|o| o.remaining);
                    assert_eq!(b.cancel(id), live);
                    resting -= live.unwrap_or(0);
                    assert_eq!(b.cancel(id), None);
                }
            }
            b.check().unwrap();
            let total: i64 = [Side::Bid, Side::Ask]
                .iter()
                .flat_map(|s| b.levels(*s))
                .map(|l| l.1)
                .sum();
            assert_eq!(total, resting, "lots not conserved at step {step}");
            for id in &own {
                match b.queue_ahead(*id) {
                    Some(a) => {
                        if let Some(prev) = last_ahead.get(id) {
                            assert!(a <= *prev, "queue position moved backwards");
                        }
                        last_ahead.insert(*id, a);
                    }
                    None => {
                        last_ahead.remove(id);
                    }
                }
            }
        }
    }
}

/// A maker that stops quoting at `stop` and keeps the last delivered view.
struct Recorder {
    inner: Maker,
    stop: SimTime,
    orders: BTreeMap<u64, OwnOrder>,
    position: i64,
}

impl Strategy for Recorder {
    fn name(&self) -> &'static str {
        "recorder"
    }
    fn review(&mut self, o: &Observed) -> Vec<Intent> {
        self.orders = o.orders.clone();
        self.position = o.position;
        if o.now < self.stop {
            return self.inner.review(o);
        }
        o.orders
            .iter()
            .filter(|(_, x)| x.state == OrderState::Live)
            .map(|(id, _)| Intent::Cancel { client_id: *id })
            .collect()
    }
}

/// `amount * rate / 1e7` to the nearest atom, ties away from zero.
fn fee(amount: i128, rate: i128) -> i128 {
    let x = amount * rate;
    let (q, r) = (x / 10_000_000, x % 10_000_000);
    if r.abs() * 2 >= 10_000_000 {
        q + r.signum()
    } else {
        q
    }
}

/// The wealth of every path, recomputed from the strategy's own record of
/// its orders (prices and filled lots, delivered over the network) with
/// plain integer arithmetic: 1 tick x 1 lot = 1e-5 USDC = 10 atoms.
///
///   end_cash = start - sum(sign * price * lots * 10) - sum(maker fees)
///   net      = end_cash + exit_delay_cash + exit_proceeds - exit_fee
///              - start - operating cost
///
/// and the exit is at executable prices: a long is sold below the mid, a
/// short bought back above it, with a taker fee of at least rate x notional.
#[test]
fn path_wealth_equals_an_independent_recomputation() {
    let scenarios = matrix(25);
    let mut checked_fills = 0i64;
    let mut exits = 0;
    for (k, scenario) in scenarios.iter().enumerate() {
        // Maker rebate, maker fee and the zero maker fee of the target case.
        let maker_rate: i64 = [0, -500, 200][k % 3];
        let taker_rate: i64 = 4_000;
        let account = AccountSpec {
            contract: ContractSpec::usdc_linear(),
            fees: FeeRates {
                maker_millibp: maker_rate,
                taker_millibp: taker_rate,
            },
            start_cash_atoms: 5_000_000_000,
            operating_cost_atoms_per_second: 37,
        };
        let mut path = scenario.path.clone();
        path.funding.clear();
        // Stop early on even scenarios (flat or small exit), late on odd ones.
        let stop_before = if k % 2 == 0 { 6 } else { 1 };
        let end = path.session_end();
        for seed in 0..2u64 {
            let mut s = Recorder {
                inner: Maker::fixed_spread(1, 5),
                stop: SimTime(end.0 - stop_before * mm_sim::NANOS_PER_SECOND),
                orders: BTreeMap::new(),
                position: 0,
            };
            let o = run_path(&path, &account, &mut s, 1_000 + seed, 2_000 + seed).unwrap();
            let w = &o.wealth;
            assert_eq!(w.start, 5_000_000_000);
            assert_eq!(w.operating_cost, 37 * 25);
            assert_eq!(w.funding, 0);
            assert_eq!(
                w.net,
                w.end_cash + w.exit_delay_cash + w.exit_proceeds
                    - w.exit_taker_fee
                    - w.start
                    - w.operating_cost,
                "{}",
                scenario.id
            );
            // Fills while the exit request is in flight change the position
            // the close starts from; without them nothing changes.
            if o.exit_delay_fill_lots == 0 {
                assert_eq!(o.exit_position, o.end_position, "{}", scenario.id);
                assert_eq!(w.exit_delay_cash, 0, "{}", scenario.id);
            }
            if k % 2 == 0 {
                // Everything was delivered before the last review: rebuild
                // the account from the strategy's record alone.
                let (mut position, mut cash, mut fees, mut lots) = (0i64, 0i128, 0i128, 0i64);
                // Exact fee charges, in 1e-7 atoms: economic cash keeps the
                // cumulative residual and rounds down once (f24c8f8); the
                // booked fees are rounded per fill.
                let mut exact_fees = 0i128;
                for order in s.orders.values() {
                    assert_eq!(order.lots, 1);
                    let sign = i128::from(order.side.sign());
                    let notional = i128::from(order.price) * i128::from(order.filled) * 10;
                    position += i64::from(order.side.sign()) * order.filled;
                    cash -= sign * notional;
                    fees += fee(notional, i128::from(maker_rate));
                    exact_fees += notional * i128::from(maker_rate);
                    lots += order.filled;
                }
                assert_eq!(position, s.position);
                assert_eq!(o.end_position, position, "{}", scenario.id);
                assert_eq!(o.filled_lots, lots, "{}", scenario.id);
                assert_eq!(w.fees, fees, "{}", scenario.id);
                assert_eq!(
                    w.end_cash,
                    w.start + cash + (-exact_fees).div_euclid(10_000_000),
                    "{}",
                    scenario.id
                );
                checked_fills += lots;
            }
            let q = i128::from(o.exit_position);
            if q == 0 {
                assert_eq!((w.exit_proceeds, w.exit_taker_fee), (0, 0));
                continue;
            }
            exits += 1;
            // Sign and executable price: 2 * proceeds vs q * (bid + ask) * 10.
            // The exit may happen after the market moved for a few steps
            // (`exit_steps`), so allow one modelled window (12 ticks) there.
            let slack = if o.exit_steps == 0 { 0 } else { 12 };
            let at_mid_twice = q * i128::from(o.exit_mid_twice) * 10;
            assert!(
                2 * w.exit_proceeds < at_mid_twice + 2 * q.abs() * slack * 10,
                "{}: exit at or above the mid: {o:?}",
                scenario.id
            );
            assert_eq!(w.exit_proceeds.signum(), q.signum());
            // Not absurdly far from the mid either (within the window).
            assert!(
                2 * w.exit_proceeds > at_mid_twice - 2 * q.abs() * (30 + slack) * 10,
                "{}",
                scenario.id
            );
            let exact_fee_times_1e7 = w.exit_proceeds.abs() * i128::from(taker_rate);
            // The exit fee is the economic cash the closing fees take: the
            // exact fee E (1e-7 atoms) carried in the cumulative residual and
            // economic cash rounded down once, floor(C) - floor(C - E), which
            // lies strictly within one atom of E (f24c8f8).
            assert!(
                (w.exit_taker_fee * 10_000_000 - exact_fee_times_1e7).abs() < 10_000_000,
                "{}: exit fee {} for exact {exact_fee_times_1e7}e-7",
                scenario.id,
                w.exit_taker_fee
            );
        }
    }
    assert!(checked_fills > 50, "{checked_fills} lots checked");
    assert!(exits > 3, "{exits} exits checked");
}

/// The reference solution on examples small enough to do by hand.
///
/// One step, flat, quoting both sides (s = 0.2, b = 0.3, half spread 1,
/// maker fee 0.1, adverse 0.25, exit cost 0.25 + 0.15): the value is
/// `s b 2 (h - f) + [s (1 - b) + b (1 - s)] ((h - f) - adverse - exit)`
/// `= 0.06 * 1.8 + 0.38 * (0.9 - 0.25 - 0.4) = 0.203`.
///
/// Holding one lot and quoting only the ask:
/// `0.3 * 0.9 + 0.7 * (-0.4) + (-0.2 * 0.7 * 0.25) = -0.045`; the last term
/// is the adverse move after a lone sell while still long. Doing nothing is
/// `-0.4 - 0.035 + 0.06 = -0.375`: a lone buy now moves the mid up with the
/// lot still held.
///
/// The three-step values come from a separate Python implementation.
#[test]
fn reference_solution_matches_hand_computation() {
    let one = QuotingModel {
        steps: 1,
        max_inventory: 1,
        half_spread: 1.0,
        exit_half_spread: 0.25,
        maker_fee: 0.1,
        taker_fee: 0.15,
        p_sell: 0.2,
        p_buy: 0.3,
        adverse: 0.25,
        volatility: 0.1,
        move_ticks: 1.0,
    };
    let s = one.solve().unwrap();
    let both = Quote {
        bid: true,
        ask: true,
    };
    let ask_only = Quote {
        bid: false,
        ask: true,
    };
    let none = Quote {
        bid: false,
        ask: false,
    };
    assert!((s.value(0, 0) - 0.203).abs() < 1e-12);
    assert_eq!(s.action(0, 0), both);
    assert!((s.value(0, 1) + 0.045).abs() < 1e-12);
    assert_eq!(s.action(0, 1), ask_only);
    assert!((s.action_value(0, 1, none).unwrap() + 0.375).abs() < 1e-12);
    assert!((s.value(0, -1) + 0.2).abs() < 1e-12);
    // Terminal layer: every inventory pays the exit, not one state only.
    for q in -1..=1i64 {
        assert!((s.value(1, q) + 0.4 * q.abs() as f64).abs() < 1e-12);
    }

    let three = QuotingModel {
        steps: 3,
        max_inventory: 2,
        half_spread: 0.5,
        exit_half_spread: 0.5,
        maker_fee: 0.0,
        taker_fee: 0.4,
        p_sell: 0.2,
        p_buy: 0.3,
        adverse: 0.25,
        volatility: 0.1,
        move_ticks: 1.0,
    };
    let s = three.solve().unwrap();
    for (q, v) in [
        (-2, -1.2098),
        (-1, -0.3632),
        (0, 0.0159),
        (1, -0.05685),
        (2, -0.6249),
    ] {
        assert!(
            (s.value(0, q) - v).abs() < 1e-9,
            "V_0({q}) = {}",
            s.value(0, q)
        );
    }
    let bid_only = Quote {
        bid: true,
        ask: false,
    };
    assert_eq!(s.action(0, 0), bid_only);
    assert_eq!(s.action(0, 2), ask_only);
    assert_eq!(s.action(0, -2), bid_only);
}

/// The standard path timing really is what the scenarios run.
#[test]
fn scenario_timing_is_the_documented_grid() {
    let p = timing(
        mm_sim::runner::ProcessSpec::ModelConsistent(QrHawkesSpec::default()),
        7,
    );
    assert_eq!(p.warmup_ns, 5_000_000_000);
    assert_eq!(p.duration_ns, 7_000_000_000);
    assert_eq!(p.review_interval_ns, 100_000_000);
}
