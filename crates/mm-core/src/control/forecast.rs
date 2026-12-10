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
use super::inventory::{SolverWork, reserve_solver_items};
use super::kernel::generator::{EventLaw, JointMark, JointRows, ModelState, RowStatus};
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
/// fills of each forecast order, the own lots it fills on each side (0 bid,
/// 1 ask, any generation), whether it ends the step.
fn apply(from: &ModelState, changes: &[Change], condition: usize, phase: Option<[u8; 2]>, orders: &[(usize, OrderKey)])
    -> Result<(ModelState, [u64; 2], [u64; 2], bool)>
{
    let mut next = from.core;
    let mut filled = [0u64; 2];
    let mut sides = [0u64; 2];
    let mut ends = false;
    for &change in changes {
        match change {
            Change::EconomicBbo(bbo) => {
                next.economic_bbo_atoms = bbo;
                ends = true;
            }
            Change::OfficialMark { exact_atoms } => next.official_mark_exact_atoms = Some(exact_atoms),
            change => {
                if let Some(fill) = next.apply_change([0; 2], change)? {
                    let side = sides.get_mut(fill.side).ok_or("fill side out of range")?;
                    *side = side.checked_add(fill.lots).ok_or("forecast fill overflow")?;
                    if let Some(position) = orders.iter().position(|&(side, key)| fill.side == side && fill.key == key) {
                        filled[position] = filled[position].checked_add(fill.lots).ok_or("forecast fill overflow")?;
                    }
                }
            }
        }
    }
    next.market = condition;
    Ok((ModelState::normalized(next, phase.unwrap_or(from.phase), None), filled, sides, ends))
}

/// The private fill-price tilt of one event's joint mark law (final
/// design §3: the private residual updates the same joint mark law by a
/// support-preserving exponential tilt, never a separate return term),
/// conditional on the own fill: marks are grouped by their own fill
/// (f_b, f_a) and, inside each group G,
/// p_θ(m) = p(m)·exp(θ_b S_b(m) + θ_a S_a(m)) · P(G) / Σ_{m′∈G} p(m′)exp(θ·S(m′)),
/// S from `fill_price_statistic`. The event's rate and the mass of every
/// fill group are kept: the law of the own fill (service, queue removal)
/// and the marks without an own fill do not move; only the price response
/// given a fill does (the conditional X response of §6.3, separate from
/// the service calibration). A mark of zero mass stays at zero and no mark
/// is added. θ, 1/(lot·tick), comes from the window-level fit of matured
/// private labels against their frozen exposure response; with θ = 0 the
/// law is unchanged.
pub(crate) fn tilt_fill_marks(state: &ModelState, marks: &mut [JointMark], theta: [f64; 2], tick_atoms: i64) -> Result<()> {
    if theta.iter().any(|value| !value.is_finite()) {
        return Err("invalid fill price tilt".into());
    }
    if theta == [0.0; 2] || marks.is_empty() {
        return Ok(());
    }
    // Per mark: its fill group and exponent θ·S.
    let mut tilted: Vec<([u64; 2], f64)> = Vec::new();
    tilted.try_reserve_exact(marks.len()).map_err(|_| "solver resource exhausted: tilt exponents")?;
    for mark in marks.iter() {
        let (next, _, sides, _) = apply(state, &mark.changes, state.core.market, None, &[])?;
        let exponent = if mark.probability > 0.0 && sides != [0; 2] {
            let jump = mid_ticks(&next.core, tick_atoms)? - mid_ticks(&state.core, tick_atoms)?;
            let exponent = theta[0] * sides[0] as f64 * jump + theta[1] * sides[1] as f64 * jump;
            if !exponent.is_finite() {
                return Err("fill price tilt exponent is not finite".into());
            }
            exponent
        } else {
            0.0
        };
        tilted.push((sides, exponent));
    }
    let mut groups: BTreeMap<[u64; 2], (f64, f64)> = BTreeMap::new();
    for (mark, &(group, exponent)) in marks.iter().zip(&tilted) {
        if mark.probability > 0.0 && group != [0; 2] {
            let entry = groups.entry(group).or_insert((0.0, f64::NEG_INFINITY));
            entry.0 += mark.probability;
            entry.1 = entry.1.max(exponent);
        }
    }
    let mut weights: BTreeMap<[u64; 2], f64> = BTreeMap::new();
    for (mark, &(group, exponent)) in marks.iter().zip(&tilted) {
        if let Some(&(_, largest)) = groups.get(&group).filter(|_| mark.probability > 0.0) {
            *weights.entry(group).or_insert(0.0) += mark.probability * (exponent - largest).exp();
        }
    }
    for (mark, &(group, exponent)) in marks.iter_mut().zip(&tilted) {
        if let (Some(&(mass, largest)), Some(&weight)) = (groups.get(&group), weights.get(&group))
            && mark.probability > 0.0
        {
            if !(weight.is_finite() && weight > 0.0) {
                return Err("fill price tilt group has no mass".into());
            }
            mark.probability *= (exponent - largest).exp() * mass / weight;
        }
    }
    Ok(())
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
    let intern = |node: Node, nodes: &mut Vec<Node>, index: &mut BTreeMap<Node, usize>, work: &mut dyn SolverWork| -> Result<usize> {
        if let Some(&row) = index.get(&node) {
            return Ok(row);
        }
        work.charge(1)?;
        let count = nodes.len().checked_add(1).ok_or("forecast node count overflow")?;
        reserve_solver_items::<(Node, usize)>(work, count.checked_mul(4).ok_or("forecast index size overflow")?)?;
        nodes.try_reserve(1).map_err(|_| "solver resource exhausted: forecast nodes")?;
        let row = nodes.len();
        nodes.push(node);
        index.insert(node, row);
        Ok(row)
    };
    let mut start = Vec::with_capacity(staged.len());
    for &(state, mass) in staged {
        start.push((intern(Node::Step(state), &mut nodes, &mut index, work)?, mass));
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
        reserve_solver_items::<f64>(work, nodes.len().checked_mul(rewards_per_row).ok_or("forecast reward size overflow")?)?;
        let mut reward = vec![0.0; rewards_per_row];
        for event in &events {
            for mark in &event.marks {
                let rate = event.rate * mark.probability;
                if rate <= 0.0 {
                    continue;
                }
                let (next, filled, _, ends) = apply(&state, &mark.changes, mark.condition, mark.phase, orders)?;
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
                let column = intern(target, &mut nodes, &mut index, work)?;
                if column != row {
                    if !out.contains_key(&column) {
                        reserve_solver_items::<(usize, f64)>(work, out.len().checked_add(1).and_then(|size| size.checked_mul(4)).ok_or("forecast sparse size overflow")?)?;
                    }
                    *out.entry(column).or_insert(0.0) += rate;
                }
            }
        }
        edges.push(out);
        rewards.push(reward);
        row += 1;
    }
    let total: f64 = start.iter().map(|(_, mass)| mass).sum();
    if !(total.is_finite() && total > 0.0) {
        return Err("invalid fill forecast starting mass".into());
    }
    let entries = edges.iter().try_fold(0usize, |total, out| total.checked_add(out.len()))
        .ok_or("fill forecast sparse size overflow")?;
    reserve_solver_items::<(usize, f64)>(work, entries)?;
    let mut rows = JointRows {
        row_start: Vec::with_capacity(nodes.len() + 1),
        column: Vec::with_capacity(entries),
        rate: Vec::with_capacity(entries),
        diagonal: Vec::with_capacity(nodes.len()),
        reward: vec![Interval::point(0.0); nodes.len()],
        components: vec![ValueVector::zero(); nodes.len()],
        price_increment: None, stopped: Vec::new(),
        status: vec![RowStatus::Built; nodes.len()],
    };
    rows.row_start.push(0);
    for out in edges {
        let mut departure = 0.0;
        for (column, rate) in out {
            rows.column.push(column);
            rows.rate.push(rate);
            departure += rate;
        }
        rows.row_start.push(rows.column.len());
        rows.diagonal.push(-departure);
    }
    rows.validate()?;
    let terminal = vec![0.0; rows.len()];
    let columns = super::value::evaluate_moments(&super::value::Segment {
        rows: &rows, terminal: &terminal, terminal_span_error: 0.0, terminal_available: None,
        nodes: &[seconds], budget,
    }, &rewards, work)?;
    let mut moments = Vec::with_capacity(rewards_per_row);
    for values in columns {
        let node = values.nodes.first().ok_or("fill forecast has no value node")?;
        if !node.span_error.is_finite() || node.span_error > budget {
            return Err("Unknown: the fill forecast did not meet its numerical resolution".into());
        }
        moments.push(start.iter().map(|&(row, mass)| mass / total * node.values[row]).sum::<f64>());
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
    use crate::control::kernel::generator::tests::base;
    use crate::control::kernel::joint_fill::Order;

    const KEY: OrderKey = OrderKey { id: 1, generation: 1 };

    fn mark(probability: f64, changes: Vec<Change>) -> JointMark {
        JointMark { probability, changes, condition: 0, phase: None, observed: true }
    }

    fn start() -> ModelState {
        let mut state = base();
        state.core.orders[0] = Some(Order { key: KEY, price_ticks: 100, ahead: 0, remaining: 2 });
        state
    }

    /// The tilt moves the price response given the own fill only: the
    /// event's mass, the mass of each fill group (here P(fill) = 0.5) and
    /// the fill-free marks are kept, a mark of zero mass stays zero, θ = 0
    /// changes nothing, and θ < 0 moves the fill group's mass to the fill
    /// whose mid falls.
    #[test]
    fn the_tilt_moves_the_response_given_the_fill_only() {
        let state = start();
        let serve = Change::Serve { side: 0, price_ticks: 100, lots: 1 };
        let law = || vec![
            mark(0.3, vec![serve, Change::EconomicBbo(Some([99, 100]))]),
            mark(0.2, vec![serve, Change::EconomicBbo(Some([100, 102]))]),
            mark(0.0, vec![serve, Change::EconomicBbo(Some([101, 102]))]),
            mark(0.5, vec![Change::EconomicBbo(Some([101, 102]))]),
        ];
        let mut unchanged = law();
        tilt_fill_marks(&state, &mut unchanged, [0.0; 2], 1).unwrap();
        assert_eq!(unchanged.iter().map(|m| m.probability).collect::<Vec<_>>(), vec![0.3, 0.2, 0.0, 0.5]);
        let mut tilted = law();
        tilt_fill_marks(&state, &mut tilted, [-0.5, 3.0], 1).unwrap();
        let p: Vec<f64> = tilted.iter().map(|m| m.probability).collect();
        // The fill group keeps 0.5; the fill-free mark keeps 0.5.
        assert!((p[0] + p[1] - 0.5).abs() < 1e-15 && p[3] == 0.5 && p[2] == 0.0, "{p:?}");
        // S_b = −1 for the first mark, +0.5 for the second: weights e^{0.5}, e^{−0.25}.
        let expected = 0.5 * 0.3 * 0.5f64.exp() / (0.3 * 0.5f64.exp() + 0.2 * (-0.25f64).exp());
        assert!((p[0] - expected).abs() < 1e-15, "{p:?}");
    }
}
