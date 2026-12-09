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

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Node {
    Cemetery,
    Step(ModelState),
    After(ModelState, u64),
}

fn mid_ticks(state: &State, tick_atoms: i64) -> Result<f64> {
    let [bid, ask] = state.economic_bbo_atoms.ok_or("Unknown: a forecast state has no economic BBO")?;
    Ok((bid as f64 + ask as f64) / (2.0 * tick_atoms as f64))
}

/// One mark applied with the commitments held: the successor, the lots of
/// the order (side, key) it fills, whether it ends the step.
fn apply(from: &ModelState, changes: &[Change], condition: usize, phase: Option<[u8; 2]>, side: usize, key: OrderKey)
    -> Result<(ModelState, u64, bool)>
{
    let mut next = from.core;
    let mut filled = 0u64;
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
                    && fill.side == side && fill.key == key
                {
                    filled = filled.checked_add(fill.lots).ok_or("forecast fill overflow")?;
                }
            }
        }
    }
    next.market = condition;
    Ok((ModelState::normalized(next, phase.unwrap_or(from.phase), None), filled, ends))
}

/// The forecast of the order (side, key) from the staged law `staged`
/// over `seconds` to the endpoint, to the numerical span `budget`.
pub(crate) fn step_forecast(
    law: &dyn EventLaw, staged: &[(ModelState, f64)], side: usize, key: OrderKey, seconds: f64,
    tick_atoms: i64, budget: f64, work: &mut dyn SolverWork,
) -> Result<StepForecast> {
    if !(seconds.is_finite() && seconds >= 0.0) || staged.is_empty() || tick_atoms <= 0 {
        return Err("invalid fill forecast inputs".into());
    }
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
    // Per row: successors with rates, and the four reward rates.
    let mut edges: Vec<BTreeMap<usize, f64>> = vec![BTreeMap::new()];
    let mut rewards: Vec<[f64; 4]> = vec![[0.0; 4]];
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
        let mut reward = [0.0; 4];
        for event in &events {
            for mark in &event.marks {
                let rate = event.rate * mark.probability;
                if rate <= 0.0 {
                    continue;
                }
                let (next, filled, ends) = apply(&state, &mark.changes, mark.condition, mark.phase, side, key)?;
                let jump = mid_ticks(&next.core, tick_atoms)? - before_mid;
                let target = match after {
                    Some(f) => {
                        reward[3] += rate * f as f64 * jump;
                        Node::After(next, f)
                    }
                    None if ends => {
                        let f = filled as f64;
                        reward[0] += rate * f64::from(u8::from(filled > 0));
                        reward[1] += rate * f;
                        reward[2] += rate * f * f;
                        reward[3] += rate * f * jump;
                        if filled > 0 { Node::After(next, filled) } else { Node::Cemetery }
                    }
                    None if filled > 0 => {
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
    let mut moments = [0.0; 4];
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
        let total: f64 = start.iter().map(|(_, mass)| mass).sum();
        *moment = start.iter().map(|&(row, mass)| mass / total * node.values[row]).sum();
    }
    Ok(StepForecast { probability: moments[0], lots: moments[1], lots_squared: moments[2], lot_mark_ticks: moments[3] })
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
        let forecast = step_forecast(&Print { rate, unprinted_fill: false }, &[(state, 1.0)], 0, key, seconds, 1, 1e-12, &mut usize::MAX.clone()).unwrap();
        let p = 1.0 - (-rate * seconds).exp();
        for moment in [forecast.probability, forecast.lots, forecast.lots_squared] {
            assert!((moment - p).abs() < 1e-10, "{forecast:?} vs {p}");
        }
        assert!((forecast.lot_mark_ticks + 0.5 * p).abs() < 1e-10, "{forecast:?}");
        // Another order's fills are not this label's.
        let other = OrderKey { id: 8, generation: 1 };
        let none = step_forecast(&Print { rate, unprinted_fill: false }, &[(state, 1.0)], 0, other, seconds, 1, 1e-12, &mut usize::MAX.clone()).unwrap();
        assert!(none.probability.abs() < 1e-12 && none.lot_mark_ticks.abs() < 1e-12);
        // A fill without a print is outside the label's step: Unknown.
        let error = step_forecast(&Print { rate, unprinted_fill: true }, &[(state, 1.0)], 0, key, seconds, 1, 1e-12, &mut usize::MAX.clone()).unwrap_err();
        assert!(error.starts_with("Unknown"), "{error}");
    }
}
