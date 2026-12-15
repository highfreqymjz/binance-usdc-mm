//! The frozen fill forecast of one decision's orders (final design §5.4,
//! §6.3): the T/C quantities on the counting extension of the same joint
//! generator the value uses (`kernel::moments`), computed on demand for the
//! private calibration's labels. There is no second state graph.
//!
//! The label a decision opens measures, for each working order (side,
//! generation): the lots F it fills until the first public print or touch
//! shift (the count freezes there), and F·(X_end − X_cut), the reference
//! (mid, ticks) change from the cut to the frozen label endpoint
//! (`Decision::review_ns`) carried by those lots. The forecast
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
    CountTarget, Counting, ModelState, Observable, ReactivePolicy, Representatives, RowEconomics, StopRule,
    build_rows,
};
use super::kernel::joint_fill::Change;
use super::kernel::moments::{TraceRequest, count_functionals, count_functionals_with_response};
use super::kernel::generator::JointMark;
use crate::Result;
use crate::joint::control::OrderKey;


use super::select::FillForecastMoments;

/// The forecasts of the orders of one step (at most one per side), and
/// for two orders P(F_b > 0, F_a > 0) and E[F_b F_a] in the same step.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct JointStepForecast {
    pub orders: Vec<FillForecastMoments>,
    pub joint: Option<(f64, f64)>,
    /// A response was asked for and could not be formed (its budget, its
    /// resources, or its resolution): why. The moments stand without it.
    pub response_refusal: Option<ForecastRefusal>,
}

/// The decision's commitments held: no reaction. The label measures the
/// potential service of the decision's own exposure with its commitments
/// kept (final design §6.3): an own cancel or amend before the endpoint is
/// a competing event that censors the label (the Learner scores it at
/// the identified effect bounds), never an actual zero, so the forecast it is
/// paired with is the law under the held commitments.
pub(crate) struct Held;

impl ReactivePolicy for Held {
    fn react(&self, _: &Observable) -> Result<Vec<Change>> {
        Ok(Vec::new())
    }
}

/// Use the same statistic for the finite tilt and its derivative. Take
/// the price difference in atoms before conversion to avoid cancellation.
fn fill_statistic(state: &ModelState, mark: &JointMark, tick_atoms: i64,
    shift: Option<super::kernel::joint_fill::PriceShift>) -> Result<[f64; 2]> {
    if mark.driver == 0 || mark.probability == 0. { return Ok([0.;2]); }
    let (next, sides) = fill_effect(state, &mark.changes, shift)?;
    if sides == [0;2] { return Ok([0.;2]); }
    if tick_atoms <= 0 { return Err("invalid forecast tick".into()); }
    let mid = |s: &ModelState| s.core.economic_bbo_atoms
        .map(|[b,a]| i128::from(b) + i128::from(a))
        .ok_or("Unknown: a forecast state has no economic BBO");
    let jump = (mid(&next)? - mid(state)?) as f64 / (2. * tick_atoms as f64);
    Ok(sides.map(|n| n as f64 * jump))
}

/// Apply the mark at the state's prices and count own fills by side.
fn fill_effect(from: &ModelState, changes: &[Change], shift: Option<super::kernel::joint_fill::PriceShift>)
    -> Result<(ModelState, [u64; 2])>
{
    let mut next = from.core;
    let mut sides = [0u64; 2];
    for &change in changes {
        match shift.map_or(Ok(change), |back| back.change(change))? {
            Change::EconomicBbo(bbo) => next.economic_bbo_atoms = bbo,
            Change::OfficialMark { exact_atoms } => {
                next.official_mark_exact_atoms = Some(exact_atoms);
                next.rounded_mark = true;
            }
            change => {
                if let Some(fill) = next.apply_change([0; 2], change)? {
                    let side = sides.get_mut(fill.side).ok_or("fill side out of range")?;
                    *side = side.checked_add(fill.lots).ok_or("forecast fill overflow")?;
                }
            }
        }
    }
    next.market = from.core.market;
    Ok((ModelState::normalized(next, from.phase), sides))
}

/// Normalize only conditional execution given an identified external
/// driver. Include zero fills in the denominator. Compound packets with
/// no identifiable external parent keep the public law and zero slope.
fn conditional_tilt(group: &mut [JointMark], logits: &mut [f64]) -> Result<()> {
    if group.len() != logits.len() { return Err("conditional tilt shape mismatch".into()); }
    if logits.windows(2).all(|w| w[0] == w[1]) { return Ok(()); }
    let offset = group.iter().zip(logits.iter()).filter(|(m,_)| m.probability > 0.)
        .map(|(_,x)| *x).fold(f64::NEG_INFINITY,f64::max);
    let mut mass = 0.;
    let mut maximum = f64::NEG_INFINITY;
    for (mark, score) in group.iter().zip(logits.iter_mut()) {
        if mark.probability > 0. {
            mass += mark.probability;
            *score = (*score - offset) + mark.probability.ln();
            maximum = maximum.max(*score);
        }
    }
    if mass == 0. { return Ok(()); }
    let mut norm = 0.;
    for (mark,score) in group.iter().zip(logits.iter_mut()) {
        if mark.probability > 0. {
            *score = (*score-maximum).exp();
            norm += *score;
        }
    }
    if !(norm.is_finite() && norm > 0.) { return Err("Unknown: conditional service normalization".into()); }
    for (mark,score) in group.iter_mut().zip(logits.iter()) {
        if mark.probability == 0. { continue; }
        let p = mass * (*score / norm);
        if !(p.is_finite() && p > 0.) { return Err("Unknown: conditional service support lost".into()); }
        mark.probability = p;
    }
    Ok(())
}

pub(crate) fn tilt_fill_marks(state: &ModelState, marks: &mut [JointMark], theta: [f64; 2], tick_atoms: i64, work: &mut dyn SolverWork) -> Result<()> {
    if theta.iter().any(|value| !value.is_finite()) {
        return Err("invalid fill price tilt".into());
    }
    if theta == [0.0; 2] || marks.is_empty() {
        return Ok(());
    }
    work.charge(marks.len())?;
    let mut tilted = Vec::new();
    let mut previous = 0;
    for group in marks.chunk_by_mut(|l,r| l.driver == r.driver) {
        let driver = group[0].driver;
        if driver < previous { return Err("unordered execution drivers".into()); }
        previous = driver;
        if driver == 0 || group.len() == 1 { continue; }
        tilted.clear();
        super::inventory::grow_buffer(work, &mut tilted, group.len(), "tilt exponents")?;
        for mark in group.iter() {
            let [bid,ask] = fill_statistic(state, mark, tick_atoms, None)?;
            let exponent = theta[0].mul_add(bid, theta[1] * ask);
            if !exponent.is_finite() { return Err("nonfinite execution tilt".into()); }
            tilted.push(exponent);
        }
        conditional_tilt(group, &mut tilted)?;
    }
    Ok(())
}

/// Buffers of `tilt_slopes`, admitted once per row build for the most
/// marks an event of the row carries (`TiltScratch::admit`).
#[derive(Default)]
pub(crate) struct TiltScratch {
    /// ∂p_θ(m)/∂θ_s per mark, per side.
    pub slopes: Vec<[f64; 2]>,
}

impl TiltScratch {
    pub(crate) fn heap_bytes(&self) -> u64 {
        use super::inventory::vec_heap;
        vec_heap(&self.slopes)
    }

    /// Room for `marks` marks, admitted by the solver memory budget.
    pub(crate) fn admit(&mut self, marks: usize, work: &mut dyn SolverWork) -> Result<()> {
        use super::inventory::grow_buffer;
        grow_buffer(work, &mut self.slopes, marks, "tilt slope allocation")
    }
}

/// Derivative of the same driver-conditional softmax used for pricing.
pub(crate) fn tilt_slopes(state: &ModelState, marks: &[JointMark], tick_atoms: i64, shift: Option<super::kernel::joint_fill::PriceShift>, scratch: &mut TiltScratch) -> Result<()> {
    if scratch.slopes.capacity() < marks.len() {
        return Err("tilt slopes were not admitted for this event".into());
    }
    let slopes = &mut scratch.slopes;
    slopes.clear();
    for group in marks.chunk_by(|a,b| a.driver == b.driver) {
        if group[0].driver == 0 || group.len() == 1 {
            slopes.resize(slopes.len()+group.len(), [0.;2]);
            continue;
        }
        for mark in group { slopes.push(fill_statistic(state, mark, tick_atoms, shift)?); }
    }
    conditional_slopes(marks, slopes)
}

fn conditional_slopes(marks: &[JointMark], slopes: &mut [[f64;2]]) -> Result<()> {
    let mut start = 0;
    for group in marks.chunk_by(|a,b| a.driver == b.driver) {
        let values = &mut slopes[start..start+group.len()];
        start += group.len();
        let mass: f64 = group.iter().map(|m| m.probability).sum();
        if group[0].driver == 0 || group.len() == 1 || mass == 0. {
            values.fill([0.;2]);
            continue;
        }
        // Center on an observed statistic first. A constant statistic has
        // exactly zero derivative even for subnormal driver probabilities.
        let origin = values[0];
        let mut mean = [0.;2];
        for (mark,v) in group.iter().zip(values.iter()) {
            let share = mark.probability / mass;
            for k in 0..2 { mean[k] += share * (v[k] - origin[k]); }
        }
        for (mark,v) in group.iter().zip(values) {
            for k in 0..2 {
                v[k] = mark.probability * ((v[k] - origin[k]) - mean[k]);
                if !v[k].is_finite() { return Err("nonfinite conditional response".into()); }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod conditional_tests {
    use super::*;
    #[test]
    fn driver_mass_and_slope() {
        let base = [(0,0.1),(1,0.2),(1,0.3),(4,0.4)].map(|(driver,probability)|
            JointMark {cash_exit: false, swept: [false; 2], driver, demand_delta: [0; 2], probability, changes: vec![], condition:0, phase:None, observed:true});
        let eval = |x:f64| {
            let mut m = base.clone();
            conditional_tilt(&mut m[1..3],&mut [0.,x]).unwrap();
            m
        };
        let marks = eval(0.7);
        assert!((marks[1].probability+marks[2].probability-0.5).abs()<1e-15);
        assert_eq!(marks[0].probability,0.1);
        assert_eq!(marks[3].probability,0.4);
        let mut slopes = [[0.;2],[0.;2],[1.,0.],[1.,0.]];
        conditional_slopes(&marks,&mut slopes).unwrap();
        let (a,b)=(eval(0.700001),eval(0.699999));
        for i in 0..4 {
            assert!((slopes[i][0]-(a[i].probability-b[i].probability)/2e-6).abs()<1e-9);
        }
        assert!(conditional_tilt(&mut base.clone()[1..3],&mut [0.,-1000.]).is_err());
    }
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

/// The queue states the counted orders can pass through from the staged
/// states: the largest over them of Π (ahead + 1)(remaining + 1) over the
/// counted orders (lots ahead and lots remaining each range over 0..=their
/// start). A lower bound on the canonical states the forecast's rows span,
/// known before the solve: the size its outcomes are binned by.
pub(crate) fn queue_states(staged: &[super::pipeline::Branch], orders: &[(usize, OrderKey, u64)]) -> u64 {
    staged.iter().map(|branch| {
        orders.iter().fold(1u128, |product, &(side, ..)| {
            let factor = branch.state.core.orders.get(side).copied().flatten()
                .map_or(1, |order| (u128::from(order.ahead) + 1) * (u128::from(order.remaining) + 1));
            product.saturating_mul(factor)
        })
    }).max().map_or(0, |states| u64::try_from(states).unwrap_or(u64::MAX))
}

/// The forecast of the working orders `orders` (side, generation, lots;
/// one or two, distinct sides) from the staged law `staged` over `seconds`
/// to the label endpoint, on rows of `law` built with `economics` and the
/// counting extension, every column solved to the arithmetic's own level
/// (no fixed target: the error reached is reported with the forecast,
/// and only refused resources leave it Unknown). With `response`, also the slope of each E[F·ΔX] in the law's
/// fill price tilt at its θ⁰ (rows with `Counting::with_tilt_response`,
/// `moments::signed_chain`), and θ⁰ itself. Unknown with its cause
/// (`ForecastRefusal`) when it cannot be formed.
#[allow(clippy::too_many_arguments)]
pub(crate) fn fill_forecast(
    law: &super::kernel::market_events::ProductionLaw<'_>, staged: impl ExactSizeIterator<Item = (ModelState, f64)> + Clone, orders: &[(usize, OrderKey, u64)], seconds: f64,
    economics: &RowEconomics<'_>, response: bool, work: &mut dyn SolverWork,
) -> std::result::Result<JointStepForecast, ForecastFailure> {
    let refused = work.refusals();
    let solved = super::inventory::with_workspace(work, |forecast: &JointStepForecast| {
        use super::inventory::vec_heap;
        forecast.orders.iter().fold(vec_heap(&forecast.orders), |bytes, order| {
            bytes.saturating_add(order.trace.as_ref().map_or(0, |trace| vec_heap(&trace.levels)))
        })
    }, |work| {
        solve(law, staged, orders, seconds, economics, response, work)
    });
    solved.map_err(|message| {
        let refusal = refusal_since(work, refused);
        // The forecast is Unknown with its cause: the refusal is dealt with
        // here, the caller's next solve is classified on its own.
        work.recovered();
        ForecastFailure { refusal, message }
    })
}

/// The cause of a failure since `refused`: the budget's refusal, else the
/// law.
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
    law: &super::kernel::market_events::ProductionLaw<'_>, staged: impl ExactSizeIterator<Item = (ModelState, f64)> + Clone, orders: &[(usize, OrderKey, u64)], seconds: f64,
    economics: &RowEconomics<'_>, response: bool, work: &mut dyn SolverWork,
) -> Result<JointStepForecast> {
    if !(seconds.is_finite() && seconds > 0.0) || staged.len() == 0 || orders.is_empty() || orders.len() > 2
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
    // sides. Every canonical state reached is its own row (the canonical
    // generator the release solves, its identity anchored on the counted
    // generations): the queue's progress towards a fill, the counts and the
    // stopping state are exact coordinates, never aggregated.
    // Each build owns its search frontier and its law caches. In
    // particular a failed tilt extension cannot donate states, partially
    // constructed rows or outstanding debits to the ordinary retry.
    type Graph = (Representatives, super::kernel::generator::JointRows, usize, f64);
    let build = |target, work: &mut dyn SolverWork| {
        super::inventory::with_workspace(work, |(states, rows, ..): &Graph| {
            states.heap_bytes().saturating_add(rows.heap_bytes())
        }, |work| {
            let resolutions = super::kernel::market_events::TradeResolutions::default();
            let boundaries = super::kernel::market_events::BoundaryMemo::default();
            let mut local = *law;
            local.resolutions = Some(&resolutions);
            local.boundaries = Some(&boundaries);
            local.predictions = None;
            let mut representatives = Representatives::priced(economics, Some(counting))?;
            for (state, mass) in staged.clone() {
                if !(mass.is_finite() && mass > 0.0) {
                    return Err("invalid fill forecast starting mass".into());
                }
                let counts = counting.targets.map(|target| target.map(|_| 0));
                let point = ModelState::normalized_counts(state.core, state.phase, counts);
                representatives.add_exposure(point, mass, work)?;
            }
            // Admission already sums equal points. Only this prefix precedes row expansion.
            let start_len = representatives.len();
            let start_total: f64 = representatives.nodes.iter().map(|node| node.exposure).sum();
            if !(start_total > 0.0 && start_total.is_finite()) {
                return Err("invalid fill forecast total mass".into());
            }
            let rows = build_rows(&mut representatives, &local, &Held, economics, Some(target), work)?;
            Ok((representatives, rows, start_len, start_total))
        })
    };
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
        match build(counting.with_tilt_response(), work) {
            Ok(built) => rows = Some(built),
            Err(_) if work.refused_since(refused) => response_refusal = Some(decline(work, refused)),
            // An error only the response meets: the rows without it.
            Err(error) if error.starts_with(super::kernel::generator::TILT_RESPONSE_ERROR) => {
                response_refusal = Some(ForecastRefusal::Law);
            }
            Err(error) => return Err(error),
        }
    }
    let (representatives, rows, start_len, start_total) = match rows {
        Some(graph) => graph,
        None => build(counting, work)?,
    };
    // Per order: 1{F > 0}, F, F²; for two orders 1{both}, F_b F_a.
    // The input check guarantees that the second order, if present,
    // is on the opposite side. Keep columns in caller order.
    let first = orders[0].0;
    let [(any, lots, squared), (other_any, other_lots, other_squared)] =
        [first, 1 - first].map(|side| (
            move |pair: [u64; 2]| f64::from(u8::from(pair[side] > 0)),
            move |pair: [u64; 2]| pair[side] as f64,
            move |pair: [u64; 2]| (pair[side] as f64) * (pair[side] as f64),
        ));
    let both = |pair: [u64; 2]| f64::from(u8::from(pair[0] > 0 && pair[1] > 0));
    let product = |pair: [u64; 2]| pair[0] as f64 * pair[1] as f64;
    let columns: [&dyn Fn([u64; 2]) -> f64; 8] = [
        &any, &lots, &squared, &other_any, &other_lots, &other_squared, &both, &product,
    ];
    let functionals = if orders.len() == 1 { &columns[..3] } else { &columns[..] };
    // The probability column of each order traced at the start
    // distribution: its value at any horizon up to the label endpoint
    // (`FillTrace`), the survival of a step an own command ends earlier.
    super::inventory::reserve_solver_items::<(usize, f64)>(work, start_len)?;
    let trace_start: Vec<_> = representatives.nodes[..start_len].iter().enumerate()
        .map(|(row, node)| (row, node.exposure / start_total)).collect();
    let trace = Some(TraceRequest { start: &trace_start, columns: &[0, 3][..orders.len()] });
    // (available, u, w, ∂w per side) of the counted functionals.
    let mut chain = None;
    if rows.tilt_response.is_some() {
        // The response solved to the same level as the companion itself.
        let refused = work.refusals();
        match count_functionals_with_response(&representatives, &rows, functionals, seconds,
            trace, work)
        {
            Ok(solved) => chain = Some(solved),
            Err(_) => response_refusal = Some(decline(work, refused)),
        }
    }
    let (available, value, companion, companion_response, error, traced) = match chain {
        Some(solved) => (solved.available, solved.value, solved.companion, Some(solved.companion_response), solved.errors[0], solved.trace),
        None => {
            let solved = count_functionals(&representatives, &rows, functionals, seconds, trace, work)?;
            (solved.available, solved.value, solved.companion, None, solved.value_error, solved.trace)
        }
    };
    if trace_start.iter().any(|&(row, _)| row >= available.len() || !available[row]) {
        return Err("Unknown: a fill forecast start state has no counted moment".into());
    }
    let read = |table: &[Vec<f64>], column: usize| trace_start.iter().map(|&(row, mass)| mass * table[column][row]).sum::<f64>();
    let applied_tilt = companion_response.is_some().then_some(law.fill_tilt);
    super::inventory::reserve_solver_items::<FillForecastMoments>(work, orders.len())?;
    let mut forecasts = Vec::with_capacity(orders.len());
    for k in 0..orders.len() {
        let trace = match &traced {
            Some(t) => super::select::FillTrace::compressed(t.rate, t.steps.get(k).ok_or("missing fill trace column")?, error, work)?,
            None => None,
        };
        forecasts.push(FillForecastMoments {
            applied_tilt,
            probability: read(&value, 3 * k),
            lots: read(&value, 3 * k + 1),
            lots_squared: read(&value, 3 * k + 2),
            lot_mark_ticks: read(&companion, 3 * k + 1),
            lot_mark_sensitivity: companion_response.as_ref().map(|by_side| [0, 1].map(|side| read(&by_side[side], 3 * k + 1))),
            error,
            trace,
        });
    }
    Ok(JointStepForecast {
        orders: forecasts,
        joint: (orders.len() == 2).then(|| (read(&value, 6), read(&value, 7))),
        response_refusal,
    })
}
