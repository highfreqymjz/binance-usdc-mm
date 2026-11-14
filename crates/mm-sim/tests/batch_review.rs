//! Independent review of the batch that wired the reference solution, the
//! tail-cancellation law, the calibrated loss limits and the family-level
//! path count. Every expected number here was derived outside the crate
//! (by hand, or by a separate Python implementation written from the module
//! documentation), not read back from the code under test.

use mm_core::joint::numeric::Random;
use mm_sim::{
    SimTime,
    accounting::{ContractSpec, FeeRates},
    book::{Book, CancelLaw, Owner, Side},
    delivery::Message,
    oracle::{Quote, QuotingModel},
    reference::{ReferenceMaker, calibrate, report},
    runner::{AccountSpec, run_path, run_path_traced, stream_seed},
    scenarios::{BASELINE_MAX_LOTS, calibrate_loss_limit, matrix},
    stats::{Conclusion, lower_bound},
    strategy::{Intent, Maker, NoTrade, Observed, Strategy},
};

const NONE: Quote = Quote {
    bid: false,
    ask: false,
};
const BID: Quote = Quote {
    bid: true,
    ask: false,
};
const ASK: Quote = Quote {
    bid: false,
    ask: true,
};
const BOTH: Quote = Quote {
    bid: true,
    ask: true,
};

fn close(a: f64, b: f64) {
    assert!((a - b).abs() < 1e-9, "{a} vs {b}");
}

/// The reference solution with a mid step of more than one tick
/// (`move_ticks`, the parameter the calibrated model sets).
///
/// One step, `Q = 1`, half spread 0.5, exit 0.5 + 0.4, `s = 0.2`, `b = 0.3`,
/// adverse 0.5, quiet-move probability 0.1, 2 ticks per move. Flat and
/// quoting both sides:
/// `0.06 * 1 + 0.14 * [0.5 * (0.5 - 2 - 0.9) + 0.5 * (0.5 - 0.9)]`
/// `+ 0.24 * [0.5 * (-2.4) + 0.5 * (-0.4)] = -0.472`;
/// bid only `0.06 * (-0.4) + 0.07 * (-2.4) + 0.07 * (-0.4) = -0.22`;
/// ask only `0.06 * (-0.4) + 0.12 * (-2.4) + 0.12 * (-0.4) = -0.36`; so the
/// optimum does not quote and always quoting has regret 0.472.
/// Long one lot, quoting the ask:
/// `0.3 * 0.5 + 0.07 * (-2.9) + 0.07 * (-0.9) + 0.028 * 1.1`
/// `+ 0.028 * (-2.9) + 0.504 * (-0.9) = -0.62`.
///
/// The three-step values (`Q = 2`, maker rebate 0.1, 1.5 ticks per move)
/// are exact fractions from a separate Python implementation.
#[test]
fn reference_solution_with_a_move_size_matches_hand_computation() {
    let one = QuotingModel {
        steps: 1,
        max_inventory: 1,
        half_spread: 0.5,
        exit_half_spread: 0.5,
        maker_fee: 0.0,
        taker_fee: 0.4,
        p_sell: 0.2,
        p_buy: 0.3,
        adverse: 0.5,
        volatility: 0.1,
        move_ticks: 2.0,
    };
    let s = one.solve().unwrap();
    close(s.action_value(0, 0, BOTH).unwrap(), -0.472);
    close(s.action_value(0, 0, BID).unwrap(), -0.22);
    close(s.action_value(0, 0, ASK).unwrap(), -0.36);
    close(s.value(0, 0), 0.0);
    assert_eq!(s.action(0, 0), NONE);
    close(s.regret(0, 0, BOTH).unwrap(), 0.472);
    close(s.value(0, 1), -0.62);
    assert_eq!(s.action(0, 1), ASK);
    close(s.value(0, -1), -0.86);
    assert_eq!(s.action(0, -1), BID);
    let always = |_: usize, q: i64| Quote {
        bid: q < 1,
        ask: q > -1,
    };
    close(s.policy_regret(&always).unwrap(), 0.472);

    let three = QuotingModel {
        steps: 3,
        max_inventory: 2,
        half_spread: 0.5,
        exit_half_spread: 0.5,
        maker_fee: -0.1,
        taker_fee: 0.4,
        p_sell: 0.2,
        p_buy: 0.3,
        adverse: 0.25,
        volatility: 0.2,
        move_ticks: 1.5,
    };
    let s = three.solve().unwrap();
    let expected: [[(f64, Quote); 5]; 3] = [
        [
            (-12_699.0 / 10_000.0, BID),
            (-969.0 / 2_500.0, BID),
            (453.0 / 20_000.0, BID),
            (-1_179.0 / 40_000.0, ASK),
            (-11_223.0 / 20_000.0, ASK),
        ],
        [
            (-579.0 / 400.0, BID),
            (-261.0 / 500.0, BID),
            (0.0, NONE),
            (-897.0 / 4_000.0, ASK),
            (-753.0 / 800.0, ASK),
        ],
        [
            (-651.0 / 400.0, BID),
            (-69.0 / 100.0, BID),
            (0.0, NONE),
            (-201.0 / 400.0, ASK),
            (-273.0 / 200.0, ASK),
        ],
    ];
    for (t, row) in expected.iter().enumerate() {
        for (i, (v, a)) in row.iter().enumerate() {
            let q = i as i64 - 2;
            close(s.value(t, q), *v);
            assert_eq!(s.action(t, q), *a, "t {t} q {q}");
        }
    }
    let always = |_: usize, q: i64| Quote {
        bid: q < 2,
        ask: q > -2,
    };
    let v = three.evaluate(&always).unwrap();
    for (i, x) in [-1.361466, -0.7895052, -0.2582442, -0.2633712, -0.644004]
        .iter()
        .enumerate()
    {
        close(v[0][i], *x);
    }
    close(s.policy_regret(&always).unwrap(), 0.02265 + 0.2582442);
}

/// The simulated reference strategy plays the solved policy and nothing
/// else: the step comes from the review clock, the inventory from the
/// delivered position (clamped to the model's range), and it posts one lot
/// at the delivered touch on exactly the sides the policy quotes.
#[test]
fn the_reference_strategy_plays_the_solved_policy() {
    let model = QuotingModel {
        steps: 50,
        max_inventory: 4,
        half_spread: 0.5,
        exit_half_spread: 0.5,
        maker_fee: 0.0,
        taker_fee: 0.4,
        p_sell: 0.2,
        p_buy: 0.2,
        adverse: 0.0,
        volatility: 0.1,
        move_ticks: 1.0,
    };
    let solution = model.solve().unwrap();
    // The policy depends on both the clock and the inventory.
    assert_eq!(solution.action(0, 0), BOTH);
    assert_eq!(solution.action(49, 2), ASK);
    assert_eq!(solution.action(49, -2), BID);
    assert_ne!(solution.action(0, 2), solution.action(49, 2));
    let (start, interval) = (5_000_000_000u64, 100_000_000u64);
    let mut maker = ReferenceMaker::new(solution.clone(), start, interval);
    for t in 0..50usize {
        for q in -4..=4i64 {
            let now = start + t as u64 * interval;
            assert_eq!(maker.action(now, q), solution.action(t, q), "t {t} q {q}");
            // Anywhere inside the step.
            assert_eq!(maker.action(now + interval - 1, q), solution.action(t, q));
        }
    }
    // Outside the grid and outside the inventory range: nearest state.
    assert_eq!(maker.action(start - 1, 0), solution.action(0, 0));
    assert_eq!(
        maker.action(start + 80 * interval, 2),
        solution.action(49, 2)
    );
    assert_eq!(
        maker.action(start + 49 * interval, 9),
        solution.action(49, 4)
    );
    assert_eq!(
        maker.action(start + 49 * interval, -9),
        solution.action(49, -4)
    );

    let mut o = Observed::default();
    o.apply(&Message::Book {
        venue_time: SimTime(start),
        bids: vec![(99, 5)],
        asks: vec![(101, 5)],
    })
    .unwrap();
    o.now = SimTime(start + 49 * interval);
    o.position = 2;
    assert_eq!(
        maker.review(&o).unwrap(),
        vec![Intent::Post {
            side: Side::Ask,
            price: 101,
            lots: 1
        }]
    );
    o.position = -2;
    assert_eq!(
        maker.review(&o).unwrap(),
        vec![Intent::Post {
            side: Side::Bid,
            price: 99,
            lots: 1
        }]
    );
    o.now = SimTime(start);
    o.position = 0;
    assert_eq!(
        maker.review(&o).unwrap(),
        vec![
            Intent::Post {
                side: Side::Bid,
                price: 99,
                lots: 1
            },
            Intent::Post {
                side: Side::Ask,
                price: 101,
                lots: 1
            }
        ]
    );
}

/// Cancellation from the back of the queue, on random levels: `k` lots
/// leave, own orders keep their quantity and order, and the quantity ahead
/// of each own order becomes `own ahead + min(external ahead, E - k)` with
/// `E` the level's external lots: nothing in front of an own order leaves
/// while an external lot is still behind it. The uniform law removes the
/// same number of lots and never moves an own order backwards.
#[test]
fn tail_cancellation_takes_the_back_of_the_queue_exactly() {
    let mut rng = Random::new(77);
    for trial in 0..400u64 {
        let mut book = Book::new();
        let n = 2 + (rng.uniform() * 7.0) as u64;
        let mut own = Vec::new();
        let mut external = 0i64;
        for i in 0..n {
            let q = 1 + (rng.uniform() * 5.0) as i64;
            let owner = if rng.uniform() < 0.4 {
                Owner::Own
            } else {
                Owner::External
            };
            let id = if owner == Owner::Own {
                1 + i
            } else {
                (1 << 50) + i
            };
            book.submit_limit(id, owner, Side::Bid, 100, q, true, SimTime(i))
                .unwrap();
            if owner == Owner::Own {
                own.push((id, q));
            } else {
                external += q;
            }
        }
        if external == 0 {
            continue;
        }
        let k = 1 + ((rng.uniform() * external as f64) as i64).min(external - 1);
        // (own ahead, external ahead) of each own order before the removal.
        let before: Vec<(i64, i64)> = own
            .iter()
            .map(|(id, _)| {
                let (mut o, mut e) = (0, 0);
                for r in book.queue(Side::Bid, 100) {
                    if r.id == *id {
                        break;
                    }
                    if r.owner == Owner::Own {
                        o += r.remaining;
                    } else {
                        e += r.remaining;
                    }
                }
                (o, e)
            })
            .collect();
        let mut uniform = book.clone();
        let mut r2 = Random::new(trial);
        let mut r3 = Random::new(trial);
        book.remove_external_with(Side::Bid, 100, k, CancelLaw::Tail, &mut r2)
            .unwrap();
        uniform
            .remove_external_with(Side::Bid, 100, k, CancelLaw::Uniform, &mut r3)
            .unwrap();
        // Both laws consume the generator's stream identically.
        assert_eq!(r2.uniform(), r3.uniform());
        for b in [&book, &uniform] {
            b.check().unwrap();
            assert_eq!(b.external_depth(Side::Bid, 100), external - k);
            let ids: Vec<u64> = b
                .queue(Side::Bid, 100)
                .iter()
                .filter(|o| o.owner == Owner::Own)
                .map(|o| o.id)
                .collect();
            assert_eq!(ids, own.iter().map(|o| o.0).collect::<Vec<_>>());
        }
        for ((id, q), (own_ahead, ext_ahead)) in own.iter().zip(&before) {
            assert_eq!(book.order(*id).unwrap().remaining, *q);
            assert_eq!(
                book.queue_ahead(*id).unwrap(),
                own_ahead + (*ext_ahead).min(external - k),
                "trial {trial}"
            );
            let u = uniform.queue_ahead(*id).unwrap();
            assert!(u <= own_ahead + ext_ahead && u >= own_ahead + (ext_ahead - k).max(0));
            // The tail law is the slowest queue advance of all laws.
            assert!(book.queue_ahead(*id).unwrap() >= u);
        }
    }
}

/// The calibrated loss limit, recomputed from its definition with plain
/// integers: 1 tick x 1 lot = 10 atoms; the excursion is the 38th smallest
/// of 40 no-trade paths' largest |mid - start mid| (the smallest order
/// statistic with at least 95% of the sample at or below it), in whole
/// ticks rounded up; the exit is half the mean spread rounded up; the
/// taker fee is on 5 lots at the start price moved by the excursion,
/// rounded up; the operating cost is rate x session seconds.
#[test]
fn loss_limit_equals_an_independent_recomputation() {
    let account = AccountSpec {
        contract: ContractSpec::usdc_linear(),
        fees: FeeRates::binance_usdc_perpetual(3_700),
        start_cash_atoms: 0,
        operating_cost_atoms_per_second: 7,
    };
    for id in ["normal", "adversarial_trend"] {
        let s = matrix(12).into_iter().find(|s| s.id == id).unwrap();
        let c = calibrate_loss_limit(&s, &account, 5).unwrap().unwrap();
        let mut excursions = Vec::new();
        let mut spread = 0.0;
        for p in 0..40u64 {
            let o = run_path(
                &s.path,
                &account,
                &mut NoTrade,
                stream_seed(5, id, p, "loss-limit market"),
                stream_seed(5, id, p, "loss-limit network"),
            )
            .unwrap();
            // No experiment path shares these seeds.
            assert_ne!(o.market_seed, stream_seed(5, id, p, "market"));
            excursions.push(o.market.max_abs_excursion_twice);
            spread += o.market.mean_spread;
        }
        excursions.sort_unstable();
        let at_or_below = |x: i64| excursions.iter().filter(|e| **e <= x).count();
        let q = *excursions
            .iter()
            .find(|e| at_or_below(**e) * 100 >= 95 * 40)
            .unwrap();
        assert_eq!(q, excursions[37]);
        let ticks = (q + 1) / 2;
        let exit = (spread / 40.0 / 2.0).ceil() as i128;
        let ticks = i128::from(ticks);
        let notional = (100_000 + ticks) * 5 * 10;
        let fee = (notional * 3_700 + 9_999_999) / 10_000_000;
        let cost = 7 * 12;
        assert_eq!(i128::from(c.excursion_ticks), ticks, "{id}");
        assert_eq!(i128::from(c.exit_ticks), exit, "{id}");
        assert_eq!(c.taker_fee_atoms, fee, "{id}");
        assert_eq!(c.operating_cost_atoms, cost, "{id}");
        assert_eq!(c.limit_atoms, 5 * (ticks + exit) * 10 + fee + cost, "{id}");
        assert!(ticks > 0, "{id}: the limit must price a real move");
    }
}

/// Hall's skewness-corrected bound on eight numbers, computed in Python
/// from the formula: mean 0.34375, sd 1.8270658562, skewness -1.5633923732,
/// t(0.95, 7) = 1.894578605, `u = 3/g ((1 + g (t/sqrt(n) - g/(6n)))^(1/3) - 1)`,
/// lower = mean - sd u = -4.7793594672.
#[test]
fn skewness_corrected_bound_matches_an_independent_computation() {
    let x = [1.0, 1.0, 1.0, 1.0, -4.0, 0.5, 0.25, 2.0];
    let Conclusion::Bound {
        lower,
        skewness,
        quantile,
        reject_nonpositive,
        ..
    } = lower_bound(&x, 0.05).unwrap()
    else {
        panic!("no bound")
    };
    assert!((quantile - 1.894_578_605).abs() < 1e-6, "{quantile}");
    assert!((skewness + 1.563_392_373_2).abs() < 1e-9, "{skewness}");
    assert!((lower + 4.779_359_467_2).abs() < 1e-6, "{lower}");
    assert!(!reject_nonpositive);
    // The plain t bound is mean - t sd / sqrt(n) = -0.8801: the correction
    // lowers the bound for left-skewed data.
    assert!(lower < -0.8801);
}

/// Value at (step 0, flat) of a quoting policy in the model, by a
/// backward induction written from the model's description (`policy`
/// None: the maximum over the legal quotes). Sell and buy arrivals are
/// independent; a lone arrival moves the mid against the side it filled
/// with probability `adverse`; with no arrival the mid moves either way
/// with probability `volatility / 2` each.
fn model_value(m: &QuotingModel, policy: Option<&dyn Fn(i64) -> (bool, bool)>) -> f64 {
    let cap = m.max_inventory;
    let at = |q: i64| (q + cap) as usize;
    let mut next: Vec<f64> = (-cap..=cap)
        .map(|q| -(q.abs() as f64) * (m.exit_half_spread + m.taker_fee))
        .collect();
    for _ in 0..m.steps {
        let mut now = vec![0.0; next.len()];
        for q in -cap..=cap {
            let quotes: Vec<(bool, bool)> = match policy {
                Some(p) => vec![p(q)],
                None => vec![(false, false), (true, false), (false, true), (true, true)],
            };
            let mut best = f64::NEG_INFINITY;
            for (bid, ask) in quotes {
                if (bid && q >= cap) || (ask && q <= -cap) {
                    continue;
                }
                let mut v = 0.0;
                for sell in [false, true] {
                    for buy in [false, true] {
                        let p = (if sell { m.p_sell } else { 1.0 - m.p_sell })
                            * (if buy { m.p_buy } else { 1.0 - m.p_buy });
                        let moves: Vec<(f64, f64)> = match (sell, buy) {
                            (true, true) => vec![(1.0, 0.0)],
                            (true, false) => vec![(m.adverse, -1.0), (1.0 - m.adverse, 0.0)],
                            (false, true) => vec![(m.adverse, 1.0), (1.0 - m.adverse, 0.0)],
                            (false, false) => vec![
                                (m.volatility / 2.0, 1.0),
                                (m.volatility / 2.0, -1.0),
                                (1.0 - m.volatility, 0.0),
                            ],
                        };
                        let bought = i64::from(bid && sell);
                        let sold = i64::from(ask && buy);
                        let q2 = q + bought - sold;
                        for (pm, d) in moves {
                            v += p
                                * pm
                                * ((bought + sold) as f64 * (m.half_spread - m.maker_fee)
                                    + q2 as f64 * d * m.move_ticks
                                    + next[at(q2)]);
                        }
                    }
                }
                best = best.max(v);
            }
            now[at(q)] = best;
        }
        next = now;
    }
    next[at(0)]
}

/// The reference model of a scenario, recounted from the traces of the
/// same calibration paths (fixed-spread maker; seeds "reference market" /
/// "reference network", which no experiment path uses), and its report
/// recomputed with the separate backward induction above:
/// - fill chance per side = steps with a fill on that side / steps that
///   began with an own quote at the true touch on that side;
/// - adverse = lone-fill steps whose mid moved against the fill / lone-fill
///   steps; quiet move = no-fill steps whose mid moved / no-fill steps;
/// - ticks per move = mean |mid change| over the steps with a change;
/// - half spread = half the mean spread; the taker fee of one lot at the
///   start price is 4 bp x 1 USDC = 400 atoms = 40 ticks of 10 atoms;
/// - a baseline's model value is `10 V^pi_0(0) - cost` atoms, its regret
///   `10 (V*_0(0) - V^pi_0(0)) >= 0`, its model error value - simulated.
#[test]
fn reference_calibration_and_report_equal_an_independent_recomputation() {
    let account = AccountSpec {
        contract: ContractSpec::usdc_linear(),
        fees: FeeRates::binance_usdc_perpetual(4_000),
        start_cash_atoms: 0,
        operating_cost_atoms_per_second: 3,
    };
    let s = matrix(20).into_iter().find(|s| s.id == "normal").unwrap();
    let paths = 5u64;
    let (c, solution) = calibrate(&s, &account, 11, paths).unwrap();
    let mut n = [0u64; 8];
    let (mut spread, mut move_sum, mut moves) = (0.0, 0.0, 0u64);
    for p in 0..paths {
        let (o, trace) = run_path_traced(
            &s.path,
            &account,
            &mut Maker::fixed_spread(1, BASELINE_MAX_LOTS),
            stream_seed(11, "normal", p, "reference market"),
            stream_seed(11, "normal", p, "reference network"),
        )
        .unwrap();
        assert_ne!(o.market_seed, stream_seed(11, "normal", p, "market"));
        // One record per review of the 20 s session, chained by the mid.
        assert_eq!(trace.len(), 200);
        assert_eq!(o.reviews, 200);
        assert!(
            trace
                .windows(2)
                .all(|w| w[0].next_mid_twice == w[1].mid_twice)
        );
        assert_eq!(trace[199].next_mid_twice, o.market.end_mid_twice);
        // The trace holds every session fill and the true position.
        let lots: i64 = trace.iter().map(|t| t.bought + t.sold).sum();
        assert_eq!(lots, o.filled_lots);
        let mut position = 0;
        for t in &trace {
            assert_eq!(t.position, position);
            position += t.bought - t.sold;
        }
        assert_eq!(position, o.end_position);
        spread += o.market.mean_spread;
        for t in &trace {
            let d = t.next_mid_twice - t.mid_twice;
            if d != 0 {
                moves += 1;
                move_sum += d.abs() as f64 / 2.0;
            }
            n[0] += u64::from(t.bid_at_touch);
            n[1] += u64::from(t.bid_at_touch && t.bought > 0);
            n[2] += u64::from(t.ask_at_touch);
            n[3] += u64::from(t.ask_at_touch && t.sold > 0);
            let lone_buy = t.bought > 0 && t.sold == 0;
            let lone_sell = t.sold > 0 && t.bought == 0;
            n[4] += u64::from(lone_buy || lone_sell);
            n[5] += u64::from((lone_buy && d < 0) || (lone_sell && d > 0));
            let quiet = t.bought == 0 && t.sold == 0;
            n[6] += u64::from(quiet);
            n[7] += u64::from(quiet && d != 0);
        }
    }
    assert!(n[1] > 0 && n[3] > 0 && n[5] > 0 && n[7] > 0, "{n:?}");
    let m = &c.model;
    let ratio = |a: u64, b: u64| a as f64 / b as f64;
    close(m.p_sell, ratio(n[1], n[0]));
    close(m.p_buy, ratio(n[3], n[2]));
    close(m.adverse, ratio(n[5], n[4]));
    close(m.volatility, ratio(n[7], n[6]));
    close(m.move_ticks, move_sum / moves as f64);
    close(m.half_spread, spread / paths as f64 / 2.0);
    close(m.exit_half_spread, m.half_spread);
    close(m.maker_fee, 0.0);
    close(m.taker_fee, 40.0);
    assert_eq!((m.steps, m.max_inventory), (200, 5));
    assert_eq!(c.tick_value_atoms, 10);

    let cap = m.max_inventory;
    let fixed = move |q: i64| (q < cap, q > -cap);
    let inventory = move |q: i64| (q < cap && q <= 0, q > -cap && q >= 0);
    let none = |_: i64| (false, false);
    let optimum = model_value(m, None);
    let simulated = [
        ("no trade".to_string(), -60.0),
        ("fixed spread".to_string(), 123.0),
        ("inventory sensitive".to_string(), -45.0),
    ];
    let rep = report(&c, &solution, &account, s.path.duration_ns, &simulated).unwrap();
    let cost = 3.0 * 20.0;
    let near = |a: f64, b: f64| assert!((a - b).abs() < 1e-6 * (1.0 + b.abs()), "{a} vs {b}");
    near(rep.optimal_value_atoms, 10.0 * optimum - cost);
    assert_eq!(rep.baselines.len(), 3);
    let values = [
        model_value(m, Some(&none)),
        model_value(m, Some(&fixed)),
        model_value(m, Some(&inventory)),
    ];
    close(values[0], 0.0);
    for ((b, v), (name, sim)) in rep.baselines.iter().zip(values).zip(&simulated) {
        assert_eq!(&b.strategy, name);
        assert!(optimum >= v - 1e-9, "{name}: {optimum} < {v}");
        near(b.model_value_atoms, 10.0 * v - cost);
        near(b.model_regret_atoms, 10.0 * (optimum - v));
        near(b.model_error_atoms, 10.0 * v - cost - sim);
    }
    // The three rules are different policies of the model: not all of
    // them can be optimal, so some regret is strictly positive.
    assert!(
        rep.baselines.iter().any(|b| b.model_regret_atoms > 1e-3),
        "{:?}",
        rep.baselines
    );
}
