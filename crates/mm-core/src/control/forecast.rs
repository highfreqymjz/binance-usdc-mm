//! The frozen fill forecast of one decision's order (final design §12, the
//! T/C quantities of §6 computed on demand for the private calibration).
//!
//! The label a decision opens measures, for its order (side, generation):
//! the lots F it fills in its step — from the decision to the first public
//! print or touch shift, or the review endpoint — and F·(M_end − M_cut),
//! the reference (mid, ticks) change from the cut to the endpoint carried
//! by those lots. The forecast is the same functional of the joint law,
//! with the decision's commitments held (the label is the decision's own
//! exposure; no reaction is taken in it):
//!
//! * phase A (the step): every predicted event moves the joint state; an
//!   event whose mark changes the economic BBO (a print or a shift) ends
//!   the step, recording the order's fill f in that mark and the mid jump
//!   it makes;
//! * phase B(f) (after the step, f ≥ 1): the same joint chain continues
//!   to the endpoint and accrues f times the mid drift of each event.
//!
//! With V' = b + L V, V(0) = 0 over the augmented rows the four moments
//! are V at the endpoint for the rewards: P(F > 0), F, F², F·ΔM (jump at
//! the end of the step plus the phase-B drift). An absorbing zero row at
//! index 0 anchors the centered values, so they are absolute. Any Unknown
//! event law on a reached state makes the forecast Unknown.

use super::interval::Interval;
use super::inventory::SolverWork;
use super::kernel::generator::{EventLaw, JointRows, ModelState, RowStatus};
use super::kernel::joint_fill::{Change, State};
use super::reward::ValueVector;
use crate::Result;
use crate::joint::control::OrderKey;
use std::collections::BTreeMap;

/// The four moments of a frozen fill forecast.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct StepForecast {
    pub probability: f64,
    pub lots: f64,
    pub lots_squared: f64,
    /// E[F·(M_end − M_cut)], lots × ticks.
    pub lot_mark_ticks: f64,
}

/// The forecasts of the orders of one step (at most one per side), and
/// for two orders P(F_b > 0, F_a > 0) and E[F_b F_a] in the same step.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct JointStepForecast {
    pub orders: Vec<StepForecast>,
    pub joint: Option<(f64, f64)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Node {
    Cemetery,
    Step(ModelState),
    /// After the step, with each order's fill in it.
    After(ModelState, [u64; 2]),
}

fn mid_ticks(state: &State, tick_atoms: i64) -> Result<f64> {
    let [bid, ask] = state.economic_bbo_atoms.ok_or("Unknown: a forecast state has no economic BBO")?;
    Ok((bid as f64 + ask as f64) / (2.0 * tick_atoms as f64))
}

/// One mark applied with the commitments held: the successor, the lots it
/// fills of each forecast order, whether it ends the step.
fn apply(from: &ModelState, changes: &[Change], condition: usize, phase: Option<[u8; 2]>, orders: &[(usize, OrderKey)])
    -> Result<(ModelState, [u64; 2], bool)>
{
    let mut next = from.core;
    let mut filled = [0u64; 2];
    let mut ends = false;
    for &change in changes {
        match change {
            Change::EconomicBbo(bbo) => {
                next.economic_bbo_atoms = bbo;
                ends = true;
            }
            Change::OfficialMark { exact_atoms } => next.official_mark_exact_atoms = Some(exact_atoms),
            change => {
                if let Some(fill) = next.apply_change([0; 2], change)?
                    && let Some(position) = orders.iter().position(|&(side, key)| fill.side == side && fill.key == key)
                {
                    filled[position] = filled[position].checked_add(fill.lots).ok_or("forecast fill overflow")?;
                }
            }
        }
    }
    next.market = condition;
    Ok((ModelState::normalized(next, phase.unwrap_or(from.phase), None), filled, ends))
}

/// The forecast of the orders `orders` (side, key; one or two, distinct
/// sides) from the staged law `staged` over `seconds` to the endpoint, to
/// the numerical span `budget`.
pub(crate) fn step_forecast(
    law: &dyn EventLaw, staged: &[(ModelState, f64)], orders: &[(usize, OrderKey)], seconds: f64,
    tick_atoms: i64, budget: f64, work: &mut dyn SolverWork,
) -> Result<JointStepForecast> {
    if !(seconds.is_finite() && seconds >= 0.0) || staged.is_empty() || tick_atoms <= 0
        || orders.is_empty() || orders.len() > 2 || (orders.len() == 2 && orders[0].0 == orders[1].0)
    {
        return Err("invalid fill forecast inputs".into());
    }
    let count = orders.len();
    // Rewards: per order P, F, F², F·ΔM; then for two orders 1{both}, F_bF_a.
    let rewards_per_row = 4 * count + if count == 2 { 2 } else { 0 };
    let mut index: BTreeMap<Node, usize> = BTreeMap::new();
    let mut nodes = vec![Node::Cemetery];
    index.insert(Node::Cemetery, 0);
    let intern = |node: Node, nodes: &mut Vec<Node>, index: &mut BTreeMap<Node, usize>| -> usize {
        *index.entry(node).or_insert_with(|| { nodes.push(node); nodes.len() - 1 })
    };
    let mut start = Vec::with_capacity(staged.len());
    for &(state, mass) in staged {
        start.push((intern(Node::Step(state), &mut nodes, &mut index), mass));
    }
    let mut edges: Vec<BTreeMap<usize, f64>> = vec![BTreeMap::new()];
    let mut rewards: Vec<Vec<f64>> = vec![vec![0.0; rewards_per_row]];
    let mut events = Vec::new();
    let mut row = 1;
    while row < nodes.len() {
        work.charge(1)?;
        let (state, after) = match nodes[row] {
            Node::Step(state) => (state, None),
            Node::After(state, f) => (state, Some(f)),
            Node::Cemetery => unreachable!(),
        };
        let before_mid = mid_ticks(&state.core, tick_atoms)?;
        events.clear();
        law.predict(&state, &mut events, work)?;
        let mut out = BTreeMap::new();
        let mut reward = vec![0.0; rewards_per_row];
        for event in &events {
            for mark in &event.marks {
                let rate = event.rate * mark.probability;
                if rate <= 0.0 {
                    continue;
                }
                let (next, filled, ends) = apply(&state, &mark.changes, mark.condition, mark.phase, orders)?;
                let jump = mid_ticks(&next.core, tick_atoms)? - before_mid;
                let target = match after {
                    Some(f) => {
                        for k in 0..count {
                            reward[4 * k + 3] += rate * f[k] as f64 * jump;
                        }
                        Node::After(next, f)
                    }
                    None if ends => {
                        for k in 0..count {
                            let f = filled[k] as f64;
                            reward[4 * k] += rate * f64::from(u8::from(filled[k] > 0));
                            reward[4 * k + 1] += rate * f;
                            reward[4 * k + 2] += rate * f * f;
                            reward[4 * k + 3] += rate * f * jump;
                        }
                        if count == 2 {
                            reward[8] += rate * f64::from(u8::from(filled[0] > 0 && filled[1] > 0));
                            reward[9] += rate * filled[0] as f64 * filled[1] as f64;
                        }
                        if filled.iter().any(|&f| f > 0) { Node::After(next, filled) } else { Node::Cemetery }
                    }
                    None if filled.iter().any(|&f| f > 0) => {
                        return Err("Unknown: an own fill without a print in the forecast step".into());
                    }
                    None => Node::Step(next),
                };
                let column = intern(target, &mut nodes, &mut index);
                if column != row {
                    *out.entry(column).or_insert(0.0) += rate;
                }
            }
        }
        edges.push(out);
        rewards.push(reward);
        row += 1;
    }
    let total: f64 = start.iter().map(|(_, mass)| mass).sum();
    let mut moments = vec![0.0; rewards_per_row];
    for (reward_index, moment) in moments.iter_mut().enumerate() {
        let mut rows = JointRows {
            row_start: vec![0], column: Vec::new(), rate: Vec::new(), diagonal: Vec::new(),
            reward: Vec::new(), components: Vec::new(), tilt: None, status: Vec::new(),
        };
        for (out, reward) in edges.iter().zip(&rewards) {
            let mut departure = 0.0;
            for (&column, &rate) in out {
                rows.column.push(column);
                rows.rate.push(rate);
                departure += rate;
            }
            rows.row_start.push(rows.column.len());
            rows.diagonal.push(-departure);
            rows.reward.push(Interval::point(reward[reward_index]));
            rows.components.push(ValueVector::zero());
            rows.status.push(RowStatus::Built);
        }
        let terminal = vec![0.0; rows.len()];
        let values = super::value::evaluate(&super::value::Segment {
            rows: &rows, terminal: &terminal, terminal_span_error: 0.0, terminal_available: None,
            nodes: &[seconds], budget, laziness: 1.0,
        }, work)?;
        let node = values.nodes.first().ok_or("fill forecast has no value node")?;
        if values.available.iter().any(|available| !available) {
            return Err("Unknown: a fill forecast row has no value".into());
        }
        *moment = start.iter().map(|&(row, mass)| mass / total * node.values[row]).sum();
    }
    Ok(JointStepForecast {
        orders: (0..count).map(|k| StepForecast {
            probability: moments[4 * k], lots: moments[4 * k + 1],
            lots_squared: moments[4 * k + 2], lot_mark_ticks: moments[4 * k + 3],
        }).collect(),
        joint: (count == 2).then(|| (moments[8], moments[9])),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::kernel::generator::{JointMark, PredictedEvent};
    use crate::control::kernel::joint_fill::Order;

    /// At the touch [100, 101] a print arrives at rate λ, fills one lot of
    /// the resting bid (nothing ahead) and moves the bid down a tick;
    /// elsewhere nothing happens. Over s: P(F > 0) = E[F] = E[F²] =
    /// 1 − e^{−λs} and E[F·ΔM] = −½(1 − e^{−λs}).
    struct Print {
        rate: f64,
        unprinted_fill: bool,
    }

    impl EventLaw for Print {
        fn predict(&self, state: &ModelState, out: &mut Vec<PredictedEvent>, _: &mut dyn SolverWork) -> Result<()> {
            if state.core.economic_bbo_atoms != Some([100, 101]) {
                return Ok(());
            }
            let mut changes = vec![Change::Serve { side: 0, price_ticks: 100, lots: 1 }, Change::Report { side: 0 }];
            if !self.unprinted_fill {
                changes.push(Change::EconomicBbo(Some([99, 101])));
            }
            out.push(PredictedEvent {
                rate: self.rate,
                marks: vec![JointMark { probability: 1.0, changes, condition: 0, phase: None, observed: true }],
            });
            Ok(())
        }
    }

    #[test]
    fn a_print_fill_forecast_matches_the_closed_form() {
        let key = OrderKey { id: 7, generation: 1 };
        let mut state = crate::control::kernel::generator::tests_support::base();
        state.core.orders[0] = Some(Order { key, price_ticks: 100, ahead: 0, remaining: 2 });
        let (rate, seconds) = (2.0, 0.75);
        let forecast = step_forecast(&Print { rate, unprinted_fill: false }, &[(state, 1.0)], &[(0, key)], seconds, 1, 1e-12, &mut usize::MAX.clone()).unwrap().orders[0];
        let p = 1.0 - (-rate * seconds).exp();
        for moment in [forecast.probability, forecast.lots, forecast.lots_squared] {
            assert!((moment - p).abs() < 1e-10, "{forecast:?} vs {p}");
        }
        assert!((forecast.lot_mark_ticks + 0.5 * p).abs() < 1e-10, "{forecast:?}");
        // Another order's fills are not this label's.
        let other = OrderKey { id: 8, generation: 1 };
        let none = step_forecast(&Print { rate, unprinted_fill: false }, &[(state, 1.0)], &[(0, other)], seconds, 1, 1e-12, &mut usize::MAX.clone()).unwrap().orders[0];
        assert!(none.probability.abs() < 1e-12 && none.lot_mark_ticks.abs() < 1e-12);
        // A fill without a print is outside the label's step: Unknown.
        let error = step_forecast(&Print { rate, unprinted_fill: true }, &[(state, 1.0)], &[(0, key)], seconds, 1, 1e-12, &mut usize::MAX.clone()).unwrap_err();
        assert!(error.starts_with("Unknown"), "{error}");
    }

    /// Bid prints at λ_b fill the bid and move it down a tick; ask prints
    /// at λ_a fill the ask and move it up; the first print ends the step.
    /// P_b = λ_b/λ (1 − e^{−λs}), E[F_bΔM] = −½P_b, E[F_aΔM] = +½P_a, and
    /// both cannot fill in one step: P(both) = E[F_bF_a] = 0.
    struct TwoSided {
        bid: f64,
        ask: f64,
    }

    impl EventLaw for TwoSided {
        fn predict(&self, state: &ModelState, out: &mut Vec<PredictedEvent>, _: &mut dyn SolverWork) -> Result<()> {
            if state.core.economic_bbo_atoms != Some([100, 101]) {
                return Ok(());
            }
            for (side, rate, price_ticks, bbo) in [(0, self.bid, 100, [99, 101]), (1, self.ask, 101, [100, 102])] {
                out.push(PredictedEvent {
                    rate,
                    marks: vec![JointMark {
                        probability: 1.0,
                        changes: vec![Change::Serve { side, price_ticks, lots: 1 }, Change::Report { side }, Change::EconomicBbo(Some(bbo))],
                        condition: 0, phase: None, observed: true,
                    }],
                });
            }
            Ok(())
        }
    }

    #[test]
    fn a_two_sided_step_forecast_matches_the_closed_form() {
        let (bid_key, ask_key) = (OrderKey { id: 1, generation: 1 }, OrderKey { id: 2, generation: 1 });
        let mut state = crate::control::kernel::generator::tests_support::base();
        state.core.orders[0] = Some(Order { key: bid_key, price_ticks: 100, ahead: 0, remaining: 1 });
        state.core.orders[1] = Some(Order { key: ask_key, price_ticks: 101, ahead: 0, remaining: 1 });
        let (bid, ask, seconds) = (1.5, 0.5, 0.8);
        let forecast = step_forecast(&TwoSided { bid, ask }, &[(state, 1.0)], &[(0, bid_key), (1, ask_key)], seconds, 1, 1e-12, &mut usize::MAX.clone()).unwrap();
        let ended = 1.0 - (-(bid + ask) * seconds).exp();
        let (p_bid, p_ask) = (bid / (bid + ask) * ended, ask / (bid + ask) * ended);
        let [b, a] = [forecast.orders[0], forecast.orders[1]];
        for (moment, expected) in [(b.probability, p_bid), (b.lots, p_bid), (b.lot_mark_ticks, -0.5 * p_bid),
            (a.probability, p_ask), (a.lots_squared, p_ask), (a.lot_mark_ticks, 0.5 * p_ask)]
        {
            assert!((moment - expected).abs() < 1e-10, "{forecast:?}");
        }
        let (joint_probability, joint_lots) = forecast.joint.unwrap();
        assert!(joint_probability.abs() < 1e-12 && joint_lots.abs() < 1e-12);
    }
}
