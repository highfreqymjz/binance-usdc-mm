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
    /// ∂E[F·(M_end − M_cut)]/∂θ_s at the law's tilt, per side s (0 bid,
    /// 1 ask): the frozen window response the private price tilt is fitted
    /// against (`tilt_fill_marks`), lots² × ticks².
    pub lot_mark_sensitivity: [f64; 2],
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

/// The tilt statistic of one mark at `state` (final design §3 price, §6.3):
/// per side s (0 own bid, 1 own ask), S_s = f_s·ΔM, the own lots the mark
/// fills on that side times the reference (mid) change it makes, ticks.
/// Zero for a mark without an own fill; a fill needs the BBO on both ends.
pub(crate) fn fill_price_statistic(state: &ModelState, changes: &[Change], tick_atoms: i64) -> Result<[f64; 2]> {
    let (next, _, sides, _) = apply(state, changes, state.core.market, None, &[])?;
    if sides == [0; 2] {
        return Ok([0.0; 2]);
    }
    let jump = mid_ticks(&next.core, tick_atoms)? - mid_ticks(&state.core, tick_atoms)?;
    Ok(sides.map(|lots| lots as f64 * jump))
}

/// The private fill-price tilt of one event's joint mark law (final
/// design §3: the private residual updates the same joint mark law by a
/// support-preserving exponential tilt, never a separate return term):
/// p_θ(m) = p(m)·exp(θ_b S_b(m) + θ_a S_a(m)) / Z over the event's marks,
/// S from `fill_price_statistic`. The event's rate is kept: only the
/// conditional law of its mark moves, so the generator stays legal; a mark
/// of zero mass stays at zero and no mark is added. θ, 1/(lot·tick), comes
/// from the window-level fit of matured private labels against their
/// frozen exposure response (`StepForecast::lot_mark_sensitivity`). With
/// θ = 0, or no own fill in the event, the law is unchanged.
pub(crate) fn tilt_fill_marks(state: &ModelState, marks: &mut [JointMark], theta: [f64; 2], tick_atoms: i64) -> Result<()> {
    if theta.iter().any(|value| !value.is_finite()) {
        return Err("invalid fill price tilt".into());
    }
    if theta == [0.0; 2] || marks.is_empty() {
        return Ok(());
    }
    let mut exponents = Vec::new();
    exponents.try_reserve_exact(marks.len()).map_err(|_| "solver resource exhausted: tilt exponents")?;
    let mut largest = f64::NEG_INFINITY;
    for mark in marks.iter() {
        let exponent = if mark.probability > 0.0 {
            let statistic = fill_price_statistic(state, &mark.changes, tick_atoms)?;
            let exponent = theta[0] * statistic[0] + theta[1] * statistic[1];
            if !exponent.is_finite() {
                return Err("fill price tilt exponent is not finite".into());
            }
            largest = largest.max(exponent);
            exponent
        } else {
            0.0
        };
        exponents.push(exponent);
    }
    if !largest.is_finite() {
        return Ok(());
    }
    let mut total = 0.0;
    for (mark, exponent) in marks.iter_mut().zip(&exponents) {
        if mark.probability > 0.0 {
            mark.probability *= (exponent - largest).exp();
            total += mark.probability;
        }
    }
    if !(total.is_finite() && total > 0.0) {
        return Err("fill price tilt has no mass".into());
    }
    for mark in marks.iter_mut() {
        mark.probability /= total;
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
    // ∂(rate)/∂θ_s of each transition and ∂b/∂θ_s of each order's F·ΔM
    // reward, per side s: the tilt moves each event's mark law by
    // ∂p_m/∂θ_s = p_m (S_s(m) − Σ p S_s) and keeps the event's rate.
    let mut sensitivity_edges: Vec<[BTreeMap<usize, f64>; 2]> = vec![[BTreeMap::new(), BTreeMap::new()]];
    let mut sensitivity_rewards: Vec<[Vec<f64>; 2]> = vec![[vec![0.0; count], vec![0.0; count]]];
    let mut events = Vec::new();
    let mut applied = Vec::new();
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
        let mut sensitivity_out = [BTreeMap::new(), BTreeMap::new()];
        reserve_solver_items::<f64>(work, nodes.len().checked_mul(rewards_per_row + 2 * count).ok_or("forecast reward size overflow")?)?;
        let mut reward = vec![0.0; rewards_per_row];
        let mut sensitivity_reward = [vec![0.0; count], vec![0.0; count]];
        for event in &events {
            // Each mark's successor and tilt statistic, then the event's
            // mean statistic under its (tilted) mark law.
            applied.clear();
            reserve_solver_items::<(ModelState, [u64; 2], [f64; 2], bool, f64, f64)>(work, event.marks.len())?;
            applied.try_reserve(event.marks.len()).map_err(|_| "solver resource exhausted: forecast marks")?;
            let mut mean = [0.0; 2];
            let mut mass = 0.0;
            for mark in &event.marks {
                if event.rate * mark.probability <= 0.0 {
                    continue;
                }
                let (next, filled, sides, ends) = apply(&state, &mark.changes, mark.condition, mark.phase, orders)?;
                let jump = mid_ticks(&next.core, tick_atoms)? - before_mid;
                let statistic = sides.map(|lots| lots as f64 * jump);
                for side in 0..2 {
                    mean[side] += mark.probability * statistic[side];
                }
                mass += mark.probability;
                applied.push((next, filled, statistic, ends, mark.probability, jump));
            }
            if mass > 0.0 {
                mean = mean.map(|value| value / mass);
            }
            for &(next, filled, statistic, ends, probability, jump) in &applied {
                let rate = event.rate * probability;
                let d_rate = [0, 1].map(|side| rate * (statistic[side] - mean[side]));
                let target = match after {
                    Some(f) => {
                        for k in 0..count {
                            reward[4 * k + 3] += rate * f[k] as f64 * jump;
                            for side in 0..2 {
                                sensitivity_reward[side][k] += d_rate[side] * f[k] as f64 * jump;
                            }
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
                            for side in 0..2 {
                                sensitivity_reward[side][k] += d_rate[side] * f * jump;
                            }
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
                        reserve_solver_items::<(usize, f64)>(work, out.len().checked_add(1).and_then(|size| size.checked_mul(12)).ok_or("forecast sparse size overflow")?)?;
                    }
                    *out.entry(column).or_insert(0.0) += rate;
                    for side in 0..2 {
                        if d_rate[side] != 0.0 {
                            *sensitivity_out[side].entry(column).or_insert(0.0) += d_rate[side];
                        }
                    }
                }
            }
        }
        edges.push(out);
        rewards.push(reward);
        sensitivity_edges.push(sensitivity_out);
        sensitivity_rewards.push(sensitivity_reward);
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
    for out in &edges {
        let mut departure = 0.0;
        for (&column, &rate) in out {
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
    let starting: Vec<(usize, f64)> = start.iter().map(|&(row, mass)| (row, mass / total)).collect();
    let mut sensitivities = vec![[0.0; 2]; count];
    for side in 0..2 {
        let derivative = SignedRows::of(&rows, sensitivity_edges.iter().map(|edges| &edges[side]), work)?;
        for (k, sensitivity) in sensitivities.iter_mut().enumerate() {
            let reward: Vec<f64> = rewards.iter().map(|row| row[4 * k + 3]).collect();
            let d_reward: Vec<f64> = sensitivity_rewards.iter().map(|row| row[side][k]).collect();
            sensitivity[side] = window_sensitivity(&rows, &derivative, &reward, &d_reward, &starting, seconds, budget, work)?;
        }
    }
    Ok(JointStepForecast {
        orders: (0..count).map(|k| StepForecast {
            probability: moments[4 * k], lots: moments[4 * k + 1],
            lots_squared: moments[4 * k + 2], lot_mark_ticks: moments[4 * k + 3],
            lot_mark_sensitivity: sensitivities[k],
        }).collect(),
        joint: (count == 2).then(|| (moments[8], moments[9])),
    })
}

/// ∂L/∂θ of one side in CSR over the generator's rows: signed off-diagonal
/// entries and the diagonal −Σ_{j≠i} ∂rate_ij. Each event's ∂rates sum to
/// zero over its marks, so ∂L has zero row sums like L.
struct SignedRows {
    row_start: Vec<usize>,
    column: Vec<usize>,
    value: Vec<f64>,
    diagonal: Vec<f64>,
    /// max_i Σ_j |∂L_ij|, the ∞-norm.
    norm: f64,
    longest_row: usize,
}

impl SignedRows {
    fn of<'a>(rows: &JointRows, edges: impl Iterator<Item = &'a BTreeMap<usize, f64>>, work: &mut dyn SolverWork) -> Result<Self> {
        let mut signed = Self { row_start: vec![0], column: Vec::new(), value: Vec::new(), diagonal: Vec::new(), norm: 0.0, longest_row: 0 };
        for out in edges {
            reserve_solver_items::<(usize, f64)>(work, out.len())?;
            let mut diagonal = 0.0;
            let mut absolute = 0.0;
            for (&column, &value) in out {
                if !value.is_finite() || column >= rows.len() {
                    return Err("invalid fill forecast sensitivity entry".into());
                }
                signed.column.push(column);
                signed.value.push(value);
                diagonal -= value;
                absolute += value.abs();
            }
            signed.longest_row = signed.longest_row.max(out.len());
            signed.row_start.push(signed.column.len());
            signed.diagonal.push(diagonal);
            signed.norm = signed.norm.max(absolute + diagonal.abs());
        }
        if signed.diagonal.len() != rows.len() {
            return Err("fill forecast sensitivity does not share the generator rows".into());
        }
        Ok(signed)
    }
}

const EPS: f64 = f64::EPSILON / 2.0;

fn gamma(terms: usize) -> f64 {
    let k = terms as f64 * EPS;
    k / (1.0 - k)
}

/// μ·∂u(T)/∂θ for u′ = b + L u, u(0) = 0 (final design §5.4 signed block
/// system): with ∂L, ∂b the tilt's derivatives, the pair (u, w = ∂u)
/// solves the block system [u; w]′ = [b; ∂b] + [[L, 0], [∂L, L]] [u; w].
/// Uniformization with Λ ≥ max departure, P = I + L/Λ, Q = ∂L/Λ gives
/// [u; w](T) = Λ⁻¹ Σ_n Pr(N_{ΛT} > n) P_Gⁿ [b; ∂b], P_G = [[P, 0], [Q, P]],
/// computed as sparse vector products (no matrix powers): y_{n+1} = P y_n,
/// z_{n+1} = Q y_n + P z_n from (y_0, z_0) = (b, ∂b). The block is not a
/// generator, so the span bound of the value solver does not apply: with
/// ‖P‖∞ = 1, ‖Q‖∞ = q, ‖z_n‖∞ ≤ ‖∂b‖ + n q ‖b‖ and the tail from term m is
/// at most Λ⁻¹(‖∂b‖ M₁(m) + q ‖b‖ (M₂(m)/2 + m M₁(m))) with the Poisson
/// tail moments M₁, M₂ (`value::PoissonTails`); rounding is accumulated
/// per product. Unknown when the bound does not meet `budget`.
#[allow(clippy::too_many_arguments)]
fn window_sensitivity(
    rows: &JointRows, derivative: &SignedRows, reward: &[f64], d_reward: &[f64], start: &[(usize, f64)],
    seconds: f64, budget: f64, work: &mut dyn SolverWork,
) -> Result<f64> {
    let n = rows.len();
    if reward.len() != n || d_reward.len() != n || reward.iter().chain(d_reward).any(|value| !value.is_finite()) {
        return Err("invalid fill forecast sensitivity rewards".into());
    }
    let dot = |vector: &[f64]| start.iter().map(|&(row, mass)| mass * vector[row]).sum::<f64>();
    let departure = rows.diagonal.iter().map(|value| -value).fold(0.0_f64, f64::max);
    if departure == 0.0 {
        // No transition leaves any row: ∂L = 0 and w(T) = T ∂b.
        return Ok(seconds * dot(d_reward));
    }
    let lambda = departure;
    let sup = |vector: &[f64]| vector.iter().fold(0.0_f64, |largest, value| largest.max(value.abs()));
    let (reward_norm, d_reward_norm) = (sup(reward), sup(d_reward));
    let q = derivative.norm / lambda;
    let longest = rows.row_start.windows(2).map(|pair| pair[1] - pair[0]).max().unwrap_or(0)
        .max(derivative.longest_row);
    let step_gamma = gamma(2 * longest + 6);
    reserve_solver_items::<f64>(work, n.checked_mul(4).ok_or("sensitivity workspace overflow")?)?;
    let mut y = reward.to_vec();
    let mut z = d_reward.to_vec();
    let mut next_y = vec![0.0; n];
    let mut next_z = vec![0.0; n];
    let mut tails = super::value::PoissonTails::new(lambda * seconds)?;
    let mut sum = 0.0_f64;
    let mut rounding = 0.0_f64;
    // Bound on ‖z_n − exact‖∞ from the products so far (y_n stays within
    // ‖b‖ and its own rounding enters z through Q).
    let mut z_error = 0.0_f64;
    let mut y_error = 0.0_f64;
    let mut m: u64 = 0;
    loop {
        let tail = tails.advance()?;
        let mf = m as f64;
        let remaining = (d_reward_norm * tail.m1_upper()
            + q * reward_norm * (tail.m2_upper() / 2.0 + mf * tail.m1_upper())) / lambda;
        if !remaining.is_finite() {
            return Err("Unknown: the fill forecast sensitivity tail is not finite".into());
        }
        if remaining <= budget / 2.0 {
            let total = remaining + rounding + 4.0 * EPS * (mf + 1.0) * sum.abs();
            if total > budget {
                return Err("Unknown: the fill forecast sensitivity did not meet its numerical resolution".into());
            }
            return Ok(sum / lambda);
        }
        let weight = tail.survival;
        let term = dot(&z);
        sum += weight * term;
        rounding += ((tail.survival_error) * term.abs() + weight * z_error) / lambda;
        work.charge(rows.column.len().checked_add(derivative.column.len()).and_then(|size| size.checked_add(2 * n))
            .ok_or("sensitivity work overflow")?)?;
        let mut magnitude_z = 0.0_f64;
        let mut magnitude_y = 0.0_f64;
        for i in 0..n {
            // P y = y + L y / Λ.
            let mut ly = rows.diagonal[i] * y[i];
            let mut ly_abs = ly.abs();
            for entry in rows.row_start[i]..rows.row_start[i + 1] {
                let value = rows.rate[entry] * y[rows.column[entry]];
                ly += value;
                ly_abs += value.abs();
            }
            let mut lz = rows.diagonal[i] * z[i];
            let mut lz_abs = lz.abs();
            for entry in rows.row_start[i]..rows.row_start[i + 1] {
                let value = rows.rate[entry] * z[rows.column[entry]];
                lz += value;
                lz_abs += value.abs();
            }
            let mut qy = derivative.diagonal[i] * y[i];
            let mut qy_abs = qy.abs();
            for entry in derivative.row_start[i]..derivative.row_start[i + 1] {
                let value = derivative.value[entry] * y[derivative.column[entry]];
                qy += value;
                qy_abs += value.abs();
            }
            next_y[i] = y[i] + ly / lambda;
            next_z[i] = z[i] + lz / lambda + qy / lambda;
            magnitude_y = magnitude_y.max(y[i].abs() + ly_abs / lambda);
            magnitude_z = magnitude_z.max(z[i].abs() + (lz_abs + qy_abs) / lambda);
        }
        z_error += step_gamma * magnitude_z + q * y_error;
        y_error += step_gamma * magnitude_y;
        std::mem::swap(&mut y, &mut next_y);
        std::mem::swap(&mut z, &mut next_z);
        if !(z_error.is_finite() && y_error.is_finite()) {
            return Err("Unknown: the fill forecast sensitivity rounding is not finite".into());
        }
        m = m.checked_add(1).ok_or("sensitivity term count overflow")?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::kernel::generator::{PredictedEvent, tests::base};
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

    /// A print event against the own bid, with the tilt θ applied to its
    /// marks, and a touch shift, at every state relative to its BBO.
    struct Tilted(f64);

    impl EventLaw for Tilted {
        fn predict(&self, state: &ModelState, out: &mut Vec<PredictedEvent>, _: &mut dyn SolverWork) -> Result<()> {
            let [bid, ask] = state.core.economic_bbo_atoms.ok_or("no BBO")?;
            if let Some(order) = state.core.orders[0] {
                let serve = Change::Serve { side: 0, price_ticks: order.price_ticks, lots: 1 };
                let mut marks = vec![
                    // Filled and the mid falls (adverse), filled and it rises, no fill.
                    mark(0.3, vec![serve, Change::EconomicBbo(Some([bid - 1, ask - 1]))]),
                    mark(0.2, vec![serve, Change::EconomicBbo(Some([bid, ask + 1]))]),
                    mark(0.5, vec![Change::EconomicBbo(Some([bid + 1, ask + 1]))]),
                ];
                tilt_fill_marks(state, &mut marks, [self.0, 0.0], 1)?;
                out.push(PredictedEvent { rate: 2.0, marks });
            }
            out.push(PredictedEvent { rate: 1.0, marks: vec![
                mark(0.5, vec![Change::EconomicBbo(Some([bid - 1, ask - 1]))]),
                mark(0.5, vec![Change::EconomicBbo(Some([bid + 1, ask + 1]))]),
            ] });
            Ok(())
        }
    }

    fn forecast(theta: f64) -> StepForecast {
        let mut work = usize::MAX;
        step_forecast(&Tilted(theta), &[(start(), 1.0)], &[(0, KEY)], 0.7, 1, 1e-10, &mut work)
            .unwrap().orders[0]
    }

    /// The tilt reweights marks of the same event only: the mass stays one,
    /// a mark of zero mass stays zero, θ = 0 and fill-free events are
    /// unchanged, and θ < 0 moves mass to fills whose mid falls.
    #[test]
    fn the_tilt_keeps_the_support_and_the_event_mass() {
        let state = start();
        let serve = Change::Serve { side: 0, price_ticks: 100, lots: 1 };
        let law = || vec![
            mark(0.3, vec![serve, Change::EconomicBbo(Some([99, 100]))]),
            mark(0.0, vec![serve, Change::EconomicBbo(Some([100, 102]))]),
            mark(0.7, vec![Change::EconomicBbo(Some([101, 102]))]),
        ];
        let mut unchanged = law();
        tilt_fill_marks(&state, &mut unchanged, [0.0; 2], 1).unwrap();
        assert_eq!(unchanged.iter().map(|m| m.probability).collect::<Vec<_>>(), vec![0.3, 0.0, 0.7]);
        let mut tilted = law();
        tilt_fill_marks(&state, &mut tilted, [-0.5, 3.0], 1).unwrap();
        let total: f64 = tilted.iter().map(|m| m.probability).sum();
        assert!((total - 1.0).abs() < 1e-15);
        assert_eq!(tilted[1].probability, 0.0);
        // S_b = 1 lot × (−1 tick) for the first mark: weight e^{0.5}.
        let expected = 0.3 * 0.5f64.exp() / (0.3 * 0.5f64.exp() + 0.7);
        assert!((tilted[0].probability - expected).abs() < 1e-15, "{}", tilted[0].probability);
        // The ask θ moves nothing without an own ask fill.
        let mut shifts = vec![mark(0.4, vec![Change::EconomicBbo(Some([99, 100]))]), mark(0.6, vec![Change::EconomicBbo(Some([101, 102]))])];
        tilt_fill_marks(&state, &mut shifts, [-0.5, 3.0], 1).unwrap();
        assert_eq!(shifts.iter().map(|m| m.probability).collect::<Vec<_>>(), vec![0.4, 0.6]);
    }

    /// The window response ∂E[F·ΔM]/∂θ of the signed block system equals
    /// the central difference of the frozen forecast itself, over the
    /// whole window (the step and the drift after it), and tilting changes
    /// the forecast the labels are scored against.
    #[test]
    fn the_window_sensitivity_is_the_derivative_of_the_forecast() {
        let theta = 0.2;
        let at = forecast(theta);
        let step = 1e-5;
        let numeric = (forecast(theta + step).lot_mark_ticks - forecast(theta - step).lot_mark_ticks) / (2.0 * step);
        let analytic = at.lot_mark_sensitivity[0];
        assert!((analytic - numeric).abs() <= 1e-6 * (1.0 + numeric.abs()), "{analytic} {numeric}");
        assert!(analytic.abs() > 1e-3);
        // The ask θ: no own ask order, no response.
        assert_eq!(at.lot_mark_sensitivity[1], 0.0);
        assert!((forecast(0.0).lot_mark_ticks - at.lot_mark_ticks).abs() > 1e-4);
    }
}
