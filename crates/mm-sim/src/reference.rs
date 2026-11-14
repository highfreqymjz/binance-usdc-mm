//! The reference solution (`oracle`) wired into a scenario.
//!
//! 1. Calibrate: run the fixed-spread maker on the scenario's own paths,
//!    on seeds no experiment path uses, and estimate the quoting model per
//!    review step from the true trace: the chance that a quote at the touch
//!    is filled within a step, the chance that the mid moves against a lone
//!    fill, the chance of a mid move without fills and its mean size, the
//!    half spread and the exit cost (half spread plus the taker fee, in
//!    ticks per lot).
//! 2. Solve the calibrated model by backward induction over the session's
//!    review steps.
//! 3. Run its optimal policy in the simulator as [`ReferenceMaker`]: at
//!    each review it reads only the review clock and its delivered position
//!    (a subset of what the baselines see) and quotes one lot at the
//!    delivered touch on the sides the policy chooses.
//! 4. Report, per baseline, the model regret `V*_0(0) - V^pi_0(0)` (zero
//!    or more), the model's value of that baseline next to its simulated
//!    mean (their difference is the model error), and, from the
//!    experiment, the simulated paired comparison with the reference
//!    policy on the same seeds.
//!
//! Implied drift: the model's mid moves after a lone fill against it, so
//! unequal fill chances imply a drift of `E[dmid] = move_ticks * adverse *
//! (p_buy - p_sell)` ticks per step. In a trending scenario the solved
//! policy then leans with the trend and earns from holding inventory, not
//! from quoting. Calibration tests `p_buy = p_sell` with the per-path
//! differences of the two fill rates (paths are independent, steps within
//! a path are not), two-sided at 5% (liberal on purpose: a flag only warns),
//! and flags the scenario when rejected. The experiment splits the
//! reference policy's P&L (`economics::DecomposedResult`) and bounds its
//! net after the mid drift calibrated on no-trade paths, alone and against
//! the fixed spread; the directional part alone is no trend measure, since
//! the adverse moves after fills land in it too.
//!
//! What this shows and does not: the calibrated model is a small Markov
//! approximation (fills independent of the queue state, one mid-move size,
//! no latency), so the model regret is a regret inside that approximation;
//! the model error says how far its values are from the simulated ones.
//! The simulated paired comparison is the evidence about the simulator. The
//! baselines map onto the model's actions as follows: fixed spread quotes
//! both sides within the inventory limit; inventory sensitive quotes the
//! side that would grow the position only when flat (otherwise that quote
//! is at least one tick behind the touch, which the model has no action
//! for, so it counts as not quoting).

use crate::{
    oracle::{Quote, QuotingModel, Solution},
    runner::{AccountSpec, run_path_traced, stream_seed},
    scenarios::{BASELINE_MAX_LOTS, Scenario},
    stats::{Summary, summarize, t_quantile},
    strategy::{Intent, Maker, Observed, Strategy, quote_side},
};
use mm_core::Result;
use serde::{Deserialize, Serialize};

/// What the calibration counted and the model it produced.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReferenceCalibration {
    pub paths: u64,
    /// Review steps with an own bid (ask) at the true touch when they began.
    pub bid_steps: u64,
    pub ask_steps: u64,
    /// Of those, steps in which that side was filled.
    pub bid_fills: u64,
    pub ask_fills: u64,
    /// Steps with a fill on one side only, and of those, steps whose mid
    /// moved against the fill.
    pub lone_fills: u64,
    pub adverse_moves: u64,
    /// Steps without own fills, and of those, steps whose mid moved.
    pub quiet_steps: u64,
    pub quiet_moves: u64,
    /// Money atoms per tick per lot.
    pub tick_value_atoms: i128,
    pub model: QuotingModel,
    pub implied_drift: ImpliedDrift,
}

/// Whether the calibrated fill chances are asymmetric (see the module
/// documentation).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImpliedDrift {
    /// Per path, ask fill rate minus bid fill rate (`p_buy - p_sell`), over
    /// the paths with steps at the touch on both sides.
    pub difference: Summary,
    /// mean / standard error; None without at least two such paths or with
    /// zero spread.
    pub t: Option<f64>,
    /// Two-sided 5% critical value `t_{0.975, n-1}`.
    pub critical: Option<f64>,
    /// |t| > critical, or no test possible: a test that cannot be done does
    /// not clear the scenario.
    pub asymmetric: bool,
    /// The model's drift over the session, `steps * move_ticks * adverse *
    /// (p_buy - p_sell)` ticks.
    pub model_drift_ticks: f64,
}

/// The per-path test of `p_buy = p_sell`; `rates` holds (bid fill rate,
/// ask fill rate) of each path with steps on both sides.
pub fn implied_drift(rates: &[(f64, f64)], model: &QuotingModel) -> Result<ImpliedDrift> {
    let model_drift_ticks =
        model.steps as f64 * model.move_ticks * model.adverse * (model.p_buy - model.p_sell);
    let d: Vec<f64> = rates.iter().map(|(bid, ask)| ask - bid).collect();
    let difference = if d.is_empty() {
        summarize(&[0.0])?
    } else {
        summarize(&d)?
    };
    let (t, critical) = match difference.standard_error {
        Some(se) if se > 0.0 => (
            Some(difference.mean / se),
            Some(t_quantile(0.975, (difference.n - 1) as f64)?),
        ),
        _ => (None, None),
    };
    let asymmetric = match (t, critical) {
        (Some(t), Some(c)) => t.abs() > c,
        _ => true,
    };
    Ok(ImpliedDrift {
        difference,
        t,
        critical,
        asymmetric,
        model_drift_ticks,
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BaselineRegret {
    pub strategy: String,
    /// V^pi_0(0) in money atoms, less the operating cost.
    pub model_value_atoms: f64,
    /// V*_0(0) - V^pi_0(0) in money atoms, zero or more.
    pub model_regret_atoms: f64,
    pub simulated_mean_atoms: f64,
    /// model_value_atoms - simulated_mean_atoms.
    pub model_error_atoms: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReferenceReport {
    pub calibration: ReferenceCalibration,
    /// V*_0(0) in money atoms, less the operating cost.
    pub optimal_value_atoms: f64,
    pub baselines: Vec<BaselineRegret>,
}

fn ratio(hits: u64, of: u64) -> Result<f64> {
    if of == 0 {
        return Err("reference calibration saw no step of a kind it needs".into());
    }
    Ok(hits as f64 / of as f64)
}

/// Calibrate and solve the reference model of `scenario` on `paths`
/// fixed-spread paths with seeds derived from (seed, scenario, path,
/// "reference ...").
pub fn calibrate(
    scenario: &Scenario,
    account: &AccountSpec,
    seed: u64,
    paths: u64,
) -> Result<(ReferenceCalibration, Solution)> {
    if paths == 0 {
        return Err("reference calibration needs paths".into());
    }
    let spec = &scenario.path;
    let mut c = ReferenceCalibration {
        paths,
        bid_steps: 0,
        ask_steps: 0,
        bid_fills: 0,
        ask_fills: 0,
        lone_fills: 0,
        adverse_moves: 0,
        quiet_steps: 0,
        quiet_moves: 0,
        tick_value_atoms: account.contract.notional(1, 1)?,
        model: QuotingModel {
            steps: 0,
            max_inventory: 0,
            half_spread: 0.0,
            exit_half_spread: 0.0,
            maker_fee: 0.0,
            taker_fee: 0.0,
            p_sell: 0.0,
            p_buy: 0.0,
            adverse: 0.0,
            volatility: 0.0,
            move_ticks: 0.0,
        },
        implied_drift: ImpliedDrift {
            difference: summarize(&[0.0])?,
            t: None,
            critical: None,
            asymmetric: true,
            model_drift_ticks: 0.0,
        },
    };
    let (mut spread_sum, mut move_sum, mut moves) = (0.0, 0.0, 0u64);
    let mut rates = Vec::new();
    for p in 0..paths {
        let (outcome, trace) = run_path_traced(
            spec,
            account,
            &mut Maker::fixed_spread(1, BASELINE_MAX_LOTS),
            stream_seed(seed, &scenario.id, p, "reference market"),
            stream_seed(seed, &scenario.id, p, "reference network"),
        )?;
        spread_sum += outcome.market.mean_spread;
        let side = |at: fn(&crate::runner::StepRecord) -> bool,
                    filled: fn(&crate::runner::StepRecord) -> bool| {
            let steps = trace.iter().filter(|s| at(s)).count();
            let fills = trace.iter().filter(|s| at(s) && filled(s)).count();
            (steps > 0).then(|| fills as f64 / steps as f64)
        };
        if let (Some(bid), Some(ask)) = (
            side(|s| s.bid_at_touch, |s| s.bought > 0),
            side(|s| s.ask_at_touch, |s| s.sold > 0),
        ) {
            rates.push((bid, ask));
        }
        for s in &trace {
            let dm = s.next_mid_twice - s.mid_twice;
            if dm != 0 {
                moves += 1;
                move_sum += dm.abs() as f64 / 2.0;
            }
            if s.bid_at_touch {
                c.bid_steps += 1;
                c.bid_fills += u64::from(s.bought > 0);
            }
            if s.ask_at_touch {
                c.ask_steps += 1;
                c.ask_fills += u64::from(s.sold > 0);
            }
            match (s.bought > 0, s.sold > 0) {
                (true, false) => {
                    c.lone_fills += 1;
                    c.adverse_moves += u64::from(dm < 0);
                }
                (false, true) => {
                    c.lone_fills += 1;
                    c.adverse_moves += u64::from(dm > 0);
                }
                (false, false) => {
                    c.quiet_steps += 1;
                    c.quiet_moves += u64::from(dm != 0);
                }
                (true, true) => {}
            }
        }
    }
    let tick = c.tick_value_atoms as f64;
    let reference_lot = account.contract.notional(spec.venue.reference, 1)? as f64;
    let per_lot_ticks = |millibp: i64| reference_lot * millibp as f64 / 1e7 / tick;
    let half_spread = spread_sum / paths as f64 / 2.0;
    c.model = QuotingModel {
        steps: spec.duration_ns.div_ceil(spec.review_interval_ns) as usize,
        max_inventory: BASELINE_MAX_LOTS,
        half_spread,
        exit_half_spread: half_spread,
        maker_fee: per_lot_ticks(account.fees.maker_millibp),
        taker_fee: per_lot_ticks(account.fees.taker_millibp),
        p_sell: ratio(c.bid_fills, c.bid_steps)?,
        p_buy: ratio(c.ask_fills, c.ask_steps)?,
        adverse: ratio(c.adverse_moves, c.lone_fills)?,
        volatility: ratio(c.quiet_moves, c.quiet_steps)?,
        move_ticks: if moves == 0 {
            1.0
        } else {
            move_sum / moves as f64
        },
    };
    c.implied_drift = implied_drift(&rates, &c.model)?;
    let solution = c.model.solve()?;
    Ok((c, solution))
}

/// The baselines' decision rules as policies of the model (see the module
/// documentation for the mapping); None for a strategy without one.
pub fn model_policy(strategy: &str, q_max: i64) -> Option<Box<dyn Fn(usize, i64) -> Quote>> {
    match strategy {
        "no trade" => Some(Box::new(|_, _| Quote {
            bid: false,
            ask: false,
        })),
        "fixed spread" => Some(Box::new(move |_, q| Quote {
            bid: q < q_max,
            ask: q > -q_max,
        })),
        "inventory sensitive" => Some(Box::new(move |_, q| Quote {
            bid: q < q_max && q <= 0,
            ask: q > -q_max && q >= 0,
        })),
        _ => None,
    }
}

/// Model values and regrets of the baselines next to their simulated
/// means (`simulated`: strategy name and mean net, money atoms).
pub fn report(
    calibration: &ReferenceCalibration,
    solution: &Solution,
    account: &AccountSpec,
    duration_ns: u64,
    simulated: &[(String, f64)],
) -> Result<ReferenceReport> {
    let tick = calibration.tick_value_atoms as f64;
    let cost = account.operating_cost(duration_ns)? as f64;
    let model = &calibration.model;
    let mut baselines = Vec::new();
    for (name, mean) in simulated {
        let Some(policy) = model_policy(name, model.max_inventory) else {
            continue;
        };
        let value = model.evaluate(policy.as_ref())?[0][model.max_inventory as usize];
        let model_value_atoms = value * tick - cost;
        baselines.push(BaselineRegret {
            strategy: name.clone(),
            model_value_atoms,
            model_regret_atoms: solution.policy_regret(policy.as_ref())? * tick,
            simulated_mean_atoms: *mean,
            model_error_atoms: model_value_atoms - mean,
        });
    }
    Ok(ReferenceReport {
        calibration: calibration.clone(),
        optimal_value_atoms: solution.value(0, 0) * tick - cost,
        baselines,
    })
}

/// The reference model's optimal policy as a simulated strategy. It reads
/// the review clock and its delivered position only.
#[derive(Debug, Clone)]
pub struct ReferenceMaker {
    solution: Solution,
    session_start_ns: u64,
    review_interval_ns: u64,
}

impl ReferenceMaker {
    pub fn new(solution: Solution, session_start_ns: u64, review_interval_ns: u64) -> Self {
        Self {
            solution,
            session_start_ns,
            review_interval_ns,
        }
    }

    /// The policy's action at review time `now_ns` with position `q`.
    pub fn action(&self, now_ns: u64, q: i64) -> Quote {
        let m = &self.solution.model;
        let step =
            (now_ns.saturating_sub(self.session_start_ns) / self.review_interval_ns) as usize;
        let q = q.clamp(-m.max_inventory, m.max_inventory);
        self.solution.action(step.min(m.steps - 1), q)
    }
}

impl Strategy for ReferenceMaker {
    fn name(&self) -> &'static str {
        "reference"
    }
    fn review(&mut self, o: &Observed) -> mm_core::Result<Vec<Intent>> {
        let a = self.action(o.now.0, o.position);
        let touch = o.book.as_ref().and_then(|b| b.touch());
        let q_max = self.solution.model.max_inventory;
        let mut out = Vec::new();
        for (side, on, price) in [
            (crate::book::Side::Bid, a.bid, touch.map(|t| t.0)),
            (crate::book::Side::Ask, a.ask, touch.map(|t| t.1)),
        ] {
            let desired = if on { price } else { None };
            quote_side(o, side, desired, 1, q_max, &mut out);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        accounting::{ContractSpec, FeeRates},
        scenarios::matrix,
    };

    fn model() -> QuotingModel {
        QuotingModel {
            steps: 600,
            max_inventory: 5,
            half_spread: 0.5,
            exit_half_spread: 0.5,
            maker_fee: 0.0,
            taker_fee: 40.0,
            p_sell: 0.05,
            p_buy: 0.09,
            adverse: 0.5,
            volatility: 0.1,
            move_ticks: 0.8,
        }
    }

    /// The test of `p_buy = p_sell` is a t test on the per-path rate
    /// differences, two-sided at 5%; when it cannot be done the scenario is
    /// not cleared. The model drift is steps x move x adverse x (p_buy -
    /// p_sell).
    #[test]
    fn implied_drift_is_a_per_path_test_of_equal_fill_chances() {
        let m = model();
        // Differences 0.04, 0.06, 0.02, 0.04: mean 0.04, sd 0.01633, t 4.90
        // against t_{0.975, 3} = 3.182.
        let skewed = [(0.05, 0.09), (0.04, 0.10), (0.06, 0.08), (0.05, 0.09)];
        let d = implied_drift(&skewed, &m).unwrap();
        assert!((d.difference.mean - 0.04).abs() < 1e-12);
        assert!((d.t.unwrap() - 0.04 / (0.0004f64 * 2.0 / 3.0 / 4.0).sqrt()).abs() < 1e-9);
        assert!((d.critical.unwrap() - 3.182).abs() < 1e-3);
        assert!(d.asymmetric);
        assert!((d.model_drift_ticks - 600.0 * 0.8 * 0.5 * 0.04).abs() < 1e-9);
        let even = [(0.05, 0.06), (0.06, 0.05), (0.05, 0.05), (0.07, 0.06)];
        assert!(!implied_drift(&even, &m).unwrap().asymmetric);
        assert!(implied_drift(&[], &m).unwrap().asymmetric);
        assert!(implied_drift(&[(0.05, 0.09)], &m).unwrap().asymmetric);
    }

    /// The calibration flags the trending scenarios (rally, decline,
    /// adversarial trend) and not the normal one.
    #[test]
    fn trending_scenarios_are_flagged() {
        let account = AccountSpec {
            contract: ContractSpec::usdc_linear(),
            fees: FeeRates::binance_usdc_perpetual(4_000),
            start_cash_atoms: 0,
            operating_cost_atoms_per_second: 0,
        };
        for s in matrix(30) {
            let expected = match s.id.as_str() {
                "rally" | "decline" | "adversarial_trend" => true,
                "normal" => false,
                _ => continue,
            };
            let (c, _) = calibrate(&s, &account, 42, 10).unwrap();
            let d = &c.implied_drift;
            assert_eq!(d.asymmetric, expected, "{}: {d:?}", s.id);
            if expected {
                assert!(d.model_drift_ticks.abs() > 1.0, "{}: {d:?}", s.id);
            }
        }
    }
}
