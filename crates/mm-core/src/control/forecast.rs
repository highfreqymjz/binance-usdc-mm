//! The frozen fill forecast of one decision's orders (final design §5.4,
//! §6.3): the T/C quantities on the counting extension of the same joint
//! generator the value uses (`kernel::moments`), computed on demand for the
//! private calibration's labels. There is no second state graph.
//!
//! The label a decision opens measures, for each working order (side,
//! generation): the lots F it fills until the first public print or touch
//! shift (the count freezes there), and F·(X_end − X_cut), the reference
//! (mid, ticks) change from the cut to the frozen label endpoint
//! (`engine::State::label_endpoint_ns`) carried by those lots. The forecast
//! is the same functional of the joint law: rows built with the counting
//! extension `Counting` and `StopRule::FreezeCountAtFirstPrintOrShift` (the
//! count freezes at the first public event, the chain and X continue to the
//! endpoint), then `moments::count_functionals` for P(F > 0), F, F² and, as
//! their X companions, E[F·ΔX]. Two working orders are counted jointly
//! (`Counting::both`), so P(F_b > 0, F_a > 0) and E[F_b F_a] come from the
//! one joint count law (§5.4). The decision's commitments are held: the
//! label is the decision's own exposure (`Held`). Any Unknown event law on
//! a reached row makes the forecast Unknown.

use super::inventory::SolverWork;
use super::kernel::generator::{
    CountTarget, Counting, EventLaw, ModelState, Observable, ReactivePolicy, Representatives, RowEconomics, StopRule,
    build_rows,
};
use super::kernel::joint_fill::Change;
use super::kernel::moments::{TraceRequest, count_functionals, count_functionals_with_response};
use super::kernel::generator::JointMark;
use super::kernel::joint_fill::State;
use crate::Result;
use crate::joint::control::OrderKey;
use std::collections::BTreeMap;

/// The four moments of a frozen fill forecast.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StepForecast {
    pub probability: f64,
    pub lots: f64,
    pub lots_squared: f64,
    /// E[F·(X_end − X_cut)], lots × ticks.
    pub lot_mark_ticks: f64,
    /// ∂E[F·(X_end − X_cut)]/∂θ_s (own bids, own asks) at the law's θ⁰,
    /// lots² × ticks²: the window response the private price tilt is
    /// fitted against (a forecast asked for it).
    pub lot_mark_sensitivity: Option<[f64; 2]>,
    /// The solve's sup-norm error bound of the value columns (probability,
    /// lots, lots²) it reports, at most the budget asked for.
    pub error: f64,
    /// P(F > 0) at every horizon up to the solved one (`FillTrace`).
    pub trace: Option<super::select::FillTrace>,
}

/// The forecasts of the orders of one step (at most one per side), and
/// for two orders P(F_b > 0, F_a > 0) and E[F_b F_a] in the same step.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct JointStepForecast {
    pub orders: Vec<StepForecast>,
    pub joint: Option<(f64, f64)>,
    /// θ⁰, the fill price tilt the law's marks carry
    /// (`EventLaw::fill_tilt`), with the response.
    pub applied_tilt: Option<[f64; 2]>,
    /// A response was asked for and could not be formed (its budget, its
    /// resources, or its resolution): why. The moments stand without it.
    pub response_refusal: Option<ForecastRefusal>,
}

/// The decision's commitments held: no reaction. The label measures the
/// potential service of the decision's own exposure with its commitments
/// kept (final design §6.3): an own cancel or amend before the endpoint is
/// a competing event that censors the label (the Learner drops it as
/// `truncated_by_own_action`), never an actual zero, so the forecast it is
/// paired with is the law under the held commitments.
pub(crate) struct Held;

impl ReactivePolicy for Held {
    fn react(&self, _: &Observable) -> Result<Vec<Change>> {
        Ok(Vec::new())
    }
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

/// Buffers of `tilt_slopes`, admitted once per row build for the most
/// marks an event of the row carries (`TiltScratch::admit`).
#[derive(Default)]
pub(crate) struct TiltScratch {
    /// ∂p_θ(m)/∂θ_s per mark, per side.
    pub slopes: Vec<[f64; 2]>,
    statistics: Vec<([u64; 2], [f64; 2])>,
    /// (G, P(G), Σ_{m∈G} p_θ(m) S(m)) per own fill group.
    groups: Vec<([u64; 2], f64, [f64; 2])>,
}

impl TiltScratch {
    /// Room for `marks` marks, admitted by the solver memory budget.
    pub(crate) fn admit(&mut self, marks: usize, work: &mut dyn SolverWork) -> Result<()> {
        if self.slopes.capacity() >= marks {
            return Ok(());
        }
        super::inventory::reserve_solver_items::<([f64; 2], ([u64; 2], [f64; 2]), ([u64; 2], f64, [f64; 2]))>(work, marks)?;
        for reserved in [
            self.slopes.try_reserve_exact(marks),
            self.statistics.try_reserve_exact(marks),
            self.groups.try_reserve_exact(marks),
        ] {
            reserved.map_err(|_| super::inventory::allocation_refused(work, "solver resource exhausted: tilt slopes"))?;
        }
        Ok(())
    }
}

/// The slope of each mark's probability in the private fill price tilt at
/// the law's θ⁰, per side (`scratch.slopes[m][s]` = ∂p_θ(m)/∂θ_s): the
/// marks are the event's law as tilted (`tilt_fill_marks`), grouped by own
/// fill G = (f_b, f_a) with the statistic S_s(m) = f_s(m)·ΔM(m) in ticks;
/// within a group with an own fill, ∂p_θ(m)/∂θ_s = p_θ(m)·(S_s(m) −
/// E_{p_θ|G}[S_s]) (the group's mass is kept, so the slopes of a group sum
/// to zero); a mark with no own fill, or of zero mass, has none. θ⁰ itself
/// enters only through the tilted masses. The buffers are admitted by the
/// caller (`TiltScratch::admit`).
pub(crate) fn tilt_slopes(state: &ModelState, marks: &[JointMark], tick_atoms: i64, scratch: &mut TiltScratch) -> Result<()> {
    if scratch.slopes.capacity() < marks.len() {
        return Err("tilt slopes were not admitted for this event".into());
    }
    let TiltScratch { slopes, statistics, groups } = scratch;
    slopes.clear();
    statistics.clear();
    groups.clear();
    for mark in marks {
        let (next, _, sides, _) = apply(state, &mark.changes, state.core.market, None, &[])?;
        let statistic = if mark.probability > 0.0 && sides != [0; 2] {
            let jump = mid_ticks(&next.core, tick_atoms)? - mid_ticks(&state.core, tick_atoms)?;
            [sides[0] as f64 * jump, sides[1] as f64 * jump]
        } else {
            [0.0; 2]
        };
        if statistic.iter().any(|value| !value.is_finite()) {
            return Err("fill price tilt statistic is not finite".into());
        }
        statistics.push((sides, statistic));
    }
    // E_{p_θ|G}[S_s] per own fill group.
    for (mark, &(group, statistic)) in marks.iter().zip(statistics.iter()) {
        if mark.probability > 0.0 && group != [0; 2] {
            let position = match groups.iter().position(|(key, _, _)| *key == group) {
                Some(position) => position,
                None => {
                    groups.push((group, 0.0, [0.0; 2]));
                    groups.len() - 1
                }
            };
            let entry = &mut groups[position];
            entry.1 += mark.probability;
            for side in 0..2 {
                entry.2[side] += mark.probability * statistic[side];
            }
        }
    }
    for (mark, &(group, statistic)) in marks.iter().zip(statistics.iter()) {
        let slope = match groups.iter().find(|(key, _, _)| *key == group) {
            Some(&(_, mass, weighted)) if mark.probability > 0.0 && group != [0; 2] => {
                if !(mass.is_finite() && mass > 0.0) {
                    return Err("fill price tilt group has no mass".into());
                }
                [0, 1].map(|side| mark.probability * (statistic[side] - weighted[side] / mass))
            }
            _ => [0.0; 2],
        };
        slopes.push(slope);
    }
    Ok(())
}

/// Why a fill forecast is Unknown: the admitted solver work (or its
/// deadline) ran out, the solver memory admission (or the allocator) refused
/// a buffer — a refusal the budget gave during this solve
/// (`SolverWork::refusals`) — or the law
/// itself (an Unknown event law on a reached row, inputs outside its
/// domain).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub enum ForecastRefusal {
    Work,
    Memory,
    Law,
}

/// An Unknown fill forecast: its cause and the solver's message.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ForecastFailure {
    pub refusal: ForecastRefusal,
    pub message: String,
}

/// The exact leaves the counted orders' queue axes can take from the
/// staged states: the largest over them of Π (ahead + 1)(remaining + 1)
/// over the counted orders (each exact axis ranges over 0..=its start).
pub(crate) fn exact_leaves(staged: &[(ModelState, f64)], orders: &[(usize, OrderKey, u64)]) -> u64 {
    staged.iter().map(|(state, _)| {
        orders.iter().fold(1u128, |product, &(side, ..)| {
            let factor = state.core.orders.get(side).copied().flatten()
                .map_or(1, |order| (u128::from(order.ahead) + 1) * (u128::from(order.remaining) + 1));
            product.saturating_mul(factor)
        })
    }).max().map_or(0, |leaves| u64::try_from(leaves).unwrap_or(u64::MAX))
}

/// The forecast of the working orders `orders` (side, generation, lots;
/// one or two, distinct sides) from the staged law `staged` over `seconds`
/// to the label endpoint, on rows of `law` built with `economics` and the
/// counting extension; the value columns (probabilities, lots, lots²) to
/// `probability_budget`, their X companions to `price_budget` (each the
/// strictest of its columns, the caller's choice). With `response`, also
/// the slope of each E[F·ΔX] in the law's fill price tilt at its θ⁰ (rows
/// with `Counting::with_tilt_response`, `moments::signed_chain`), to
/// `price_budget` per unit θ, and θ⁰ itself. Unknown with its cause
/// (`ForecastRefusal`) when it cannot be formed.
#[allow(clippy::too_many_arguments)]
pub(crate) fn fill_forecast(
    law: &dyn EventLaw, staged: &[(ModelState, f64)], orders: &[(usize, OrderKey, u64)], seconds: f64,
    economics: &RowEconomics<'_>, probability_budget: f64, price_budget: f64, response: bool, work: &mut dyn SolverWork,
) -> std::result::Result<JointStepForecast, ForecastFailure> {
    let refused = work.refusals();
    let solved = solve(law, staged, orders, seconds, economics, probability_budget, price_budget, response, work);
    solved.map_err(|message| {
        let refusal = refusal_since(work, refused);
        // The forecast is Unknown with its cause: the refusal is dealt with
        // here, the caller's next solve is classified on its own.
        work.recovered();
        ForecastFailure { refusal, message }
    })
}

/// The cause of a failure since `refused`: the budget's refusal, else the
/// law or the numerical resolution.
fn refusal_since(work: &dyn SolverWork, refused: super::inventory::Refusals) -> ForecastRefusal {
    use super::inventory::ResourceRefusal;
    match work.refusals().since(refused) {
        Some(ResourceRefusal::Work) => ForecastRefusal::Work,
        Some(ResourceRefusal::Memory) => ForecastRefusal::Memory,
        None => ForecastRefusal::Law,
    }
}

#[allow(clippy::too_many_arguments)]
fn solve(
    law: &dyn EventLaw, staged: &[(ModelState, f64)], orders: &[(usize, OrderKey, u64)], seconds: f64,
    economics: &RowEconomics<'_>, probability_budget: f64, price_budget: f64, response: bool, work: &mut dyn SolverWork,
) -> Result<JointStepForecast> {
    if !(seconds.is_finite() && seconds > 0.0) || staged.is_empty() || orders.is_empty() || orders.len() > 2
        || (orders.len() == 2 && orders[0].0 == orders[1].0)
        || orders.iter().any(|&(side, _, lots)| side > 1 || lots == 0)
    {
        return Err("invalid fill forecast inputs".into());
    }
    let stop = StopRule::FreezeCountAtFirstPrintOrShift;
    let counting = match orders {
        [(side, key, lots)] => Counting::one(*side, *key, *lots, stop),
        [first, second] => {
            let (bid, ask) = if first.0 == 0 { (first, second) } else { (second, first) };
            Counting::both(
                CountTarget { generation: bid.1, cap: bid.2 },
                CountTarget { generation: ask.1, cap: ask.2 },
                stop,
            )
        }
        _ => return Err("invalid fill forecast inputs".into()),
    };
    // The staged states are the exposure points: counts zero on the counted
    // sides.
    // Leaves exact on the counted orders' queue coordinates (lots ahead,
    // lots remaining): a cancellation ahead moves the order to another
    // leaf instead of folding back into its own as a self-loop, so the
    // queue's progress towards a fill is kept; the other axes aggregate.
    let mut axes: Vec<usize> = orders.iter()
        .flat_map(|&(side, ..)| [super::kernel::generator::axis::AHEAD[side], super::kernel::generator::axis::REMAINING[side]])
        .collect();
    axes.sort_unstable();
    let mut representatives = Representatives::default().with_exact_axes(&axes)?;
    // Stay weights over the label's own horizon (§4.2), not the long run.
    representatives.horizon_seconds = Some(seconds);
    let mut start: BTreeMap<usize, f64> = BTreeMap::new();
    for &(state, mass) in staged {
        if !(mass.is_finite() && mass > 0.0) {
            return Err("invalid fill forecast starting mass".into());
        }
        let counts = counting.targets.map(|target| target.map(|_| 0));
        let point = ModelState::normalized_counts(state.core, state.phase, counts);
        let leaf = representatives.add_exposure(point, mass, economics.tick_atoms)?;
        *start.entry(leaf).or_insert(0.0) += mass;
    }
    // The response is an addition to the moments: when its rows, its chain
    // or its resolution cannot be had, the moments are formed without it
    // and the cause is kept (`response_refusal`). A refusal it met is dealt
    // with here, so the moments' own solve is classified on its own.
    let mut response_refusal = None;
    let decline = |work: &mut dyn SolverWork, refused: super::inventory::Refusals| {
        let refusal = refusal_since(work, refused);
        if refusal != ForecastRefusal::Law {
            work.recovered();
        }
        refusal
    };
    let mut rows = None;
    if response {
        let refused = work.refusals();
        match build_rows(&mut representatives, law, &Held, economics, Some(counting.with_tilt_response()), work) {
            Ok(built) => rows = Some(built),
            Err(_) if work.refused_since(refused) => response_refusal = Some(decline(work, refused)),
            // An error only the response meets: the rows without it.
            Err(error) if error.starts_with(super::kernel::generator::TILT_RESPONSE_ERROR) => {
                response_refusal = Some(ForecastRefusal::Law);
            }
            Err(error) => return Err(error),
        }
    }
    let rows = match rows {
        Some(rows) => rows,
        None => build_rows(&mut representatives, law, &Held, economics, Some(counting), work)?,
    };
    // Per order: 1{F > 0}, F, F²; for two orders 1{both}, F_b F_a.
    let side_functionals: Vec<(Box<dyn Fn([u64; 2]) -> f64>, Box<dyn Fn([u64; 2]) -> f64>, Box<dyn Fn([u64; 2]) -> f64>)> =
        orders.iter().map(|&(side, ..)| {
            (
                Box::new(move |pair: [u64; 2]| f64::from(u8::from(pair[side] > 0))) as Box<dyn Fn([u64; 2]) -> f64>,
                Box::new(move |pair: [u64; 2]| pair[side] as f64) as Box<dyn Fn([u64; 2]) -> f64>,
                Box::new(move |pair: [u64; 2]| (pair[side] as f64) * (pair[side] as f64)) as Box<dyn Fn([u64; 2]) -> f64>,
            )
        }).collect();
    let both = |pair: [u64; 2]| f64::from(u8::from(pair[0] > 0 && pair[1] > 0));
    let product = |pair: [u64; 2]| pair[0] as f64 * pair[1] as f64;
    let mut functionals: Vec<&dyn Fn([u64; 2]) -> f64> = Vec::new();
    for (any, lots, squared) in &side_functionals {
        functionals.extend([any.as_ref(), lots.as_ref(), squared.as_ref()]);
    }
    if orders.len() == 2 {
        functionals.push(&both);
        functionals.push(&product);
    }
    // The probability column of each order traced at the start
    // distribution: its value at any horizon up to the label endpoint
    // (`FillTrace`), the survival of a step an own command ends earlier.
    let start_total: f64 = start.values().sum();
    let trace_start: Vec<(usize, f64)> = start.iter().map(|(&row, &mass)| (row, mass / start_total)).collect();
    let trace_columns: Vec<usize> = (0..orders.len()).map(|k| 3 * k).collect();
    let trace = Some(TraceRequest { start: &trace_start, columns: &trace_columns });
    // (available, u, w, ∂w per side) of the counted functionals.
    let mut chain = None;
    if rows.tilt_response.is_some() {
        // A unit tilt step resolved as finely as the companion itself.
        let refused = work.refusals();
        match count_functionals_with_response(&representatives, &rows, &functionals, seconds,
            [probability_budget, price_budget, price_budget], trace, work)
        {
            Ok(solved) => chain = Some(solved),
            Err(_) => response_refusal = Some(decline(work, refused)),
        }
    }
    let (available, value, companion, companion_response, error, traced) = match chain {
        Some(solved) => (solved.available, solved.value, solved.companion, Some(solved.companion_response), solved.errors[0], solved.trace),
        None => {
            let solved = count_functionals(&representatives, &rows, &functionals, seconds, probability_budget, price_budget, trace, work)?;
            if solved.value_error > probability_budget || solved.companion_error > price_budget {
                return Err("Unknown: the fill forecast did not meet its numerical resolution".into());
            }
            (solved.available, solved.value, solved.companion, None, solved.value_error, solved.trace)
        }
    };
    let total: f64 = start.values().sum();
    if start.keys().any(|&row| row >= available.len() || !available[row]) {
        return Err("Unknown: a fill forecast start state has no counted moment".into());
    }
    let read = |table: &[Vec<f64>], column: usize| start.iter().map(|(&row, &mass)| mass / total * table[column][row]).sum::<f64>();
    Ok(JointStepForecast {
        orders: (0..orders.len()).map(|k| StepForecast {
            probability: read(&value, 3 * k),
            lots: read(&value, 3 * k + 1),
            lots_squared: read(&value, 3 * k + 2),
            lot_mark_ticks: read(&companion, 3 * k + 1),
            lot_mark_sensitivity: companion_response.as_ref().map(|by_side| [0, 1].map(|side| read(&by_side[side], 3 * k + 1))),
            error,
            trace: traced.as_ref().and_then(|traced| super::select::FillTrace::compressed(
                traced.rate, traced.steps.get(k)?, error,
            )),
        }).collect(),
        joint: (orders.len() == 2).then(|| (read(&value, 6), read(&value, 7))),
        applied_tilt: companion_response.is_some().then(|| law.fill_tilt().map_or([0.0; 2], |tilt| tilt.theta)),
        response_refusal,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::kernel::generator::PredictedEvent;
    use crate::control::kernel::generator::tests::{Law, base, constraints, economics, execution, mark};
    use crate::control::kernel::joint_fill::{Order, tests::test_contract};

    const BID: OrderKey = OrderKey { id: 1, generation: 1 };
    const ASK: OrderKey = OrderKey { id: 2, generation: 1 };

    /// Prints at rate λ per working order (an own fill of one lot that moves
    /// X by `jump`), touch shifts up one tick at rate μ.
    fn law(lambda: f64, mu: f64, jump: i64) -> Law {
        Law(Box::new(move |state: &ModelState| {
            let [bid, ask] = state.core.economic_bbo_atoms.ok_or("no BBO")?;
            let mut events = Vec::new();
            for (side, order) in state.core.orders.iter().enumerate() {
                if let Some(order) = order {
                    let mut changes = execution(side, order.price_ticks, 1).to_vec();
                    changes.push(Change::EconomicBbo(Some([bid + jump, ask + jump])));
                    events.push(PredictedEvent { omitted: 0.0, rate: lambda, marks: vec![mark(1.0, changes, true)] });
                }
            }
            events.push(PredictedEvent { omitted: 0.0, rate: mu, marks: vec![mark(1.0, vec![Change::EconomicBbo(Some([bid + 1, ask + 1]))], true)] });
            Ok(events)
        }))
    }

    /// One order: the count freezes at the first public event (its own
    /// print, or a shift that leaves it unfilled), and X keeps drifting to
    /// the endpoint. With c = λ + μ:
    /// P(F > 0) = E[F] = E[F²] = (λ/c)(1 − e^{−cs}),
    /// E[F·ΔX] = ∫₀ˢ λe^{−ct}(j + μ(s − t)) dt.
    #[test]
    fn the_count_freezes_and_x_runs_to_the_endpoint() {
        let (lambda, mu, jump, seconds) = (1.5, 0.7, -1, 0.9);
        let contract = test_contract();
        let economics = economics(&contract, &constraints());
        let mut start = base();
        start.core.orders[0] = Some(Order { key: BID, price_ticks: 100, ahead: 0, remaining: 1 });
        let forecast = fill_forecast(&law(lambda, mu, jump), &[(start, 1.0)], &[(0, BID, 1)], seconds,
            &economics, 1e-10, 1e-10, false, &mut usize::MAX.clone()).unwrap();
        let c = lambda + mu;
        let decay = (-c * seconds).exp();
        let p = lambda / c * (1.0 - decay);
        let drift = mu * lambda * (seconds * (1.0 - decay) / c - (1.0 - decay * (1.0 + c * seconds)) / (c * c));
        let order = forecast.orders[0].clone();
        for value in [order.probability, order.lots, order.lots_squared] {
            assert!((value - p).abs() < 1e-8, "{value} {p}");
        }
        assert!((order.lot_mark_ticks - (jump as f64 * p + drift)).abs() < 1e-8, "{} {}", order.lot_mark_ticks, jump as f64 * p + drift);
        assert!(forecast.joint.is_none());
    }

    /// Two orders are counted jointly on one chain: the first public print
    /// freezes both counts, so two distinct prints never both fill in the
    /// step (P(both) = E[F_b F_a] = 0), and each side fills with
    /// (λ/(2λ + μ))(1 − e^{−(2λ+μ)s}).
    #[test]
    fn two_orders_share_one_joint_count_law() {
        let (lambda, mu, seconds) = (1.0, 0.5, 1.2);
        let contract = test_contract();
        let economics = economics(&contract, &constraints());
        let mut start = base();
        start.core.orders[0] = Some(Order { key: BID, price_ticks: 100, ahead: 0, remaining: 1 });
        start.core.orders[1] = Some(Order { key: ASK, price_ticks: 101, ahead: 0, remaining: 1 });
        let forecast = fill_forecast(&law(lambda, mu, 0), &[(start, 1.0)], &[(1, ASK, 1), (0, BID, 1)], seconds,
            &economics, 1e-10, 1e-10, false, &mut usize::MAX.clone()).unwrap();
        let c = 2.0 * lambda + mu;
        let p = lambda / c * (1.0 - (-c * seconds).exp());
        for order in &forecast.orders {
            assert!((order.probability - p).abs() < 1e-8, "{} {p}", order.probability);
        }
        let (both, product) = forecast.joint.unwrap();
        assert!(both.abs() < 1e-9 && product.abs() < 1e-9, "{both} {product}");
    }

    /// The queue's progress is kept (review B2): two lots ahead, each
    /// cancelled at rate ν, prints of one lot at rate λ that serve the queue
    /// from the front (the first print freezes the count). The order fills
    /// only if both lots ahead leave by cancellation before any print:
    /// P(F > 0) = (ν/(ν + λ))², 1/4 at ν = λ (the horizon's remainder is
    /// below e^{−2·60}). On leaves aggregated over the queue the
    /// cancellation folds back into its own leaf and the forecast is 0.
    #[test]
    fn a_cancellation_ahead_moves_the_queue_towards_a_fill() {
        let (nu, lambda, seconds) = (1.0, 1.0, 60.0);
        let contract = test_contract();
        let economics = economics(&contract, &constraints());
        let mut start = base();
        start.core.orders[0] = Some(Order { key: BID, price_ticks: 100, ahead: 2, remaining: 1 });
        let law = Law(Box::new(move |state: &ModelState| {
            let Some(order) = state.core.orders[0] else { return Ok(Vec::new()) };
            let mut print = vec![Change::Serve { side: 0, price_ticks: 100, lots: 1 }];
            if order.ahead == 0 {
                print.push(Change::Report { side: 0 });
            }
            print.push(Change::EconomicBbo(Some([100, 101])));
            let mut events = vec![PredictedEvent { omitted: 0.0, rate: lambda, marks: vec![mark(1.0, print, true)] }];
            if order.ahead > 0 {
                events.push(PredictedEvent { omitted: 0.0, rate: nu, marks: vec![mark(1.0, vec![
                    Change::RemoveAhead { side: 0, price_ticks: 100, lots: 1 },
                ], true)] });
            }
            Ok(events)
        }));
        let forecast = fill_forecast(&law, &[(start, 1.0)], &[(0, BID, 1)], seconds,
            &economics, 1e-10, 1e-10, false, &mut usize::MAX.clone()).unwrap();
        let truth = (nu / (nu + lambda)).powi(2);
        assert!((forecast.orders[0].probability - truth).abs() < 1e-8, "{} {truth}", forecast.orders[0].probability);
    }
}

#[cfg(test)]
mod tilt_tests {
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
