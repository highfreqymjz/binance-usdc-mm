//! The terminal and calendar pieces of the one value release (final design
//! §5.2; #407 A2, #410 A5): the authorized disposal after T and its value
//! G_X at T, the switch at T, and Regular Funding calendar jumps. All of
//! them use the same rows (`generator::build_rows`), projection and value
//! propagation (`value::evaluate`, `value::calendar_jump`) as the ordinary
//! segment: there is no second solver.
//!
//! Disposal (§5.2). At T ordinary new Post/Amend operation stops: every
//! held intent is abandoned and the authorized disposal policy reacts on
//! the observed state: it cancels each working order and, once no order
//! works or is in flight on either side, reduces the position by Core's
//! own rule (`terminal::disposal_action`: a reduce-only IOC at the
//! opposite touch, a reduce-only market order, or nothing where Core
//! refuses) (`DisposalPolicy`). In-flight and late
//! commands and their executions keep their real lifecycle; nothing is
//! cleared without its event.
//!
//! Settled states (flat, no order, no command) have zero remaining value:
//! wealth already booked is not charged again. Protection keeps its own
//! authority past T_g, so an unsettled state continues the same disposal
//! until settled: on the disposal subgraph with settled boundary 0,
//!
//!   −L_C G = b_C,
//!
//! solved by the uniformized Neumann series G = Σ_n P^n b/Λ (P = I + L/Λ
//! restricted to the unsettled states, sub-stochastic). Transience is
//! proved, not assumed: with s_n = P^n 1 the survival of the uniformized
//! chain, once ρ = max s_N < 1, ‖P^j‖∞ ≤ ρ^⌊j/N⌋ and Σ_j ‖P^j‖∞ ≤ N/(1−ρ),
//! so the tail after K terms is at most ‖P^K b/Λ‖∞ N/(1−ρ) and the reward
//! enclosure and rounding are carried by the same factor. A state whose row
//! is missing, or that reaches one, has no value. A calendar change after
//! T_g that the solve does not model (`after_cutoff`) is bounded by the
//! probability the disposal is still unsettled at that time, from the same
//! survival sequence, times its largest jump value.
//!
//! The span error of G is twice its sup error; `value::evaluate` carries it
//! back from T_g to T and, after the switch, through the ordinary segment.

use super::interval::Interval;
use super::inventory::{SolverWork, reserve_solver_items};
use super::kernel::generator::{
    ClassKey, JointRows, ModelState, Observable, Projection, ReactivePolicy, Representatives, RowStatus,
};
use super::kernel::joint_fill::{Change, CommandKind, PendingCommand, RequestedOrder};
use super::reward::{OperatingConstraints, REQUESTS, ValueVector};
use super::value::{CalendarJump, poisson_pmf};
use crate::Result;
use crate::joint::control::OrderKey;

const EPS: f64 = f64::EPSILON;

fn gamma(terms: usize) -> f64 {
    let n = terms as f64 * EPS;
    n / (1.0 - n)
}

/// Model command identities of the disposal's commands. They live only in
/// model states (never sent: the Trader's real commands carry Core
/// identities), are fixed so equal observations give equal states, and lie
/// above every Core identity.
pub(crate) const DISPOSAL_CANCEL_IDS: [u64; 2] = [u64::MAX - 1, u64::MAX - 2];
pub(crate) const DISPOSAL_REDUCE_ID: u64 = u64::MAX - 3;

/// The authorized disposal policy of §5.2 on the observed state: the
/// action Core itself takes there.
///
/// - No ordinary intent survives T: every waiting intent is abandoned.
/// - Each order the Trader sees working, with no command in flight on it,
///   is cancelled.
/// - Once no order is seen and no command is in flight on either side, the
///   position is reduced by Core's one rule (`terminal::disposal_action`,
///   the same `reduce_for_available` Core sends from): a reduce-only IOC
///   limit at the opposite touch of the observed BBO (`TouchLimit`), a
///   reduce-only market order (`Market`, price 0), or nothing where Core
///   refuses (`Refused`) or is flat (`Settled`).
///
/// Core reduces again only after the previous reduction's execution is
/// settled (`State::exit_reduce`: no Reduce in flight, no unsettled
/// terminal report). The policy waits while a command is in flight on
/// either side; that the reduction stays in flight until its fill reports
/// are booked is the kernel's transition of the reduction (see the PR:
/// required A1 change), not a reaction here.
pub(crate) struct DisposalPolicy<'a> {
    pub contract: &'a crate::contracts::Contract,
}

impl DisposalPolicy<'_> {
    /// The same-side quantities that can still execute, in lots, as the
    /// Trader knows them (the Core ledger's): (side, lots) with +1 buys,
    /// −1 sells. A shown order counts its remainder; an order under a Cancel
    /// in flight its known remainder (`Observable::own_remaining`: what the
    /// Trader last saw less the fills reported since); a Post in flight its
    /// requested lots; an Amend in flight the larger of the old order's
    /// known remainder and the replacement's lots (Core's obligation of a
    /// reachable old and new generation). None when a remainder is not
    /// known (the policy then sizes no reduction).
    fn obligations(observed: &Observable) -> Option<Vec<(i64, i64)>> {
        let mut obligations = Vec::new();
        for side in 0..2 {
            let sign = if side == 0 { 1 } else { -1 };
            let lots = match (observed.in_flight[side], observed.orders[side]) {
                (Some(command), _) => match command.kind {
                    CommandKind::Cancel => observed.own_remaining[side]?,
                    CommandKind::Amend { .. } => observed.own_remaining[side]?
                        .max(command.replacement.map_or(0, |order| order.lots)),
                    _ => command.replacement.map_or(0, |order| order.lots),
                },
                (None, Some(order)) => order.remaining,
                (None, None) => continue,
            };
            obligations.push((sign, i64::try_from(lots).ok()?));
        }
        Some(obligations)
    }
}

impl ReactivePolicy for DisposalPolicy<'_> {
    fn wealth_is_final(&self, state: &super::kernel::joint_fill::State) -> bool {
        super::terminal::wealth_is_final(state)
    }

    fn continuation_state(&self, state: ModelState) -> ModelState {
        super::terminal::disposal_continuation(state)
    }

    fn react(&self, observed: &Observable) -> Result<Vec<Change>> {
        let mut changes = Vec::new();
        // No ordinary intent survives T.
        for side in 0..2 {
            if let Some(waiting) = observed.waiting[side] {
                changes.push(Change::Abandon { side, command: waiting.command.id });
            }
        }
        for side in 0..2 {
            if observed.in_flight[side].is_some() {
                continue;
            }
            if let Some(order) = observed.orders[side] {
                changes.push(Change::Send {
                    side,
                    command: PendingCommand {
                        id: DISPOSAL_CANCEL_IDS[side], kind: CommandKind::Cancel, key: order.key, replacement: None,
                    },
                });
            }
        }
        // The reduction, in Core's order (`protective_exit_plan`): a round
        // that cancels sends no reduction (`cancelling_own_orders_first`);
        // the next one, with the cancels in flight, sends it, one at a
        // time, sized by Core's own rule (`engine::disposal_available`: the
        // position less every same-side quantity that can still execute;
        // an opposite-side obligation refuses until its receipt) and priced
        // by `terminal::disposal_action`.
        let cancelling = changes.iter().any(|change| matches!(change, Change::Send { command, .. } if command.kind == CommandKind::Cancel));
        if !cancelling && !observed.reducing && let Some(obligations) = Self::obligations(observed) {
            if let Ok(available) = crate::engine::disposal_available(observed.inventory, obligations) {
                let reduce = |side: usize, price_ticks: i64, lots: u64| Change::Send {
                    side,
                    command: PendingCommand {
                        id: DISPOSAL_REDUCE_ID,
                        kind: CommandKind::Reduce,
                        key: OrderKey { id: DISPOSAL_REDUCE_ID, generation: 0 },
                        replacement: Some(RequestedOrder { price_ticks, lots }),
                    },
                };
                let signed = observed.inventory.signum() * available;
                match super::terminal::disposal_action(self.contract, signed, observed.economic_bbo_atoms)? {
                    super::terminal::DisposalAction::TouchLimit { side, lots, price_ticks } => {
                        changes.push(reduce(side, price_ticks, lots));
                    }
                    super::terminal::DisposalAction::Market { side, lots } => changes.push(reduce(side, 0, lots)),
                    super::terminal::DisposalAction::Refused(_) | super::terminal::DisposalAction::Settled => {}
                }
            }
        }
        Ok(changes)
    }
}

/// The venue's legal sizes of a reference command at a model state
/// (§6.1 legal domain): at least the venue's least order at the price
/// (tick, lot, minimum quantity and notional, `Contract::minimum_post_lots`)
/// and at most its largest order (`LimitRules::max_quantity`), in lots.
/// An Amend's total includes what the order already filled, which a model
/// state does not carry: the same least size is required of the
/// replacement's remainder, a restriction of the legal domain, never an
/// illegal size. The mandate's Post capacity and the inventory room are
/// the domain's own bounds (`reference::Domain::maximum_inventory_lots`).
pub(crate) struct VenueSizes<'a> {
    pub contract: &'a crate::contracts::Contract,
    pub tick_atoms: i64,
}

impl super::reference::SizeRule for VenueSizes<'_> {
    fn sizes(&self, _side: usize, price_ticks: i64, _amend: bool) -> Result<(u64, u64)> {
        let price_atoms = price_ticks.checked_mul(self.tick_atoms).ok_or("reference command price overflow")?;
        let least = u64::try_from(self.contract.minimum_post_lots(price_atoms)?)
            .map_err(|_| "negative venue minimum lots")?.max(1);
        let lot = self.contract.units().lot;
        let most = u64::try_from(self.contract.limits.max_quantity / lot).map_err(|_| "negative venue maximum lots")?;
        Ok((least, most))
    }
}

/// A class whose remaining value is zero: flat, no order, no command.
pub(crate) fn settled(class: &ClassKey) -> bool {
    class.inventory == 0 && class.duties.iter().all(|duty| {
        !duty.working && duty.in_flight.is_none() && duty.effect_known.is_none() && duty.waiting.is_none()
            && !duty.unreported
    })
}

/// The switch at T: every ordinary row's integration points take the
/// disposal reaction (its requests scored once, here), and land on the
/// disposal leaf that holds them. `add_points` first registers the switched
/// points as the disposal rows' exposure; `successors` reads their leaves
/// once the disposal rows are built.
pub(crate) struct Switch {
    /// Per ordinary row: (disposal state, share ω_z/W).
    points: Vec<Vec<(ModelState, f64)>>,
    /// Per ordinary row: the scored reward of the reaction's requests.
    pub reward: Vec<Interval>,
}

impl Switch {
    pub(crate) fn new(
        ordinary: &Representatives, policy: &dyn ReactivePolicy, constraints: &OperatingConstraints,
        funding_cursor: usize, work: &mut dyn SolverWork,
    ) -> Result<Self> {
        let mut points = Vec::with_capacity(ordinary.leaves.len());
        let mut reward = Vec::with_capacity(ordinary.leaves.len());
        for leaf in &ordinary.leaves {
            let mut leaf_points = leaf.points();
            // At T only paths that have crossed every ordinary Funding
            // boundary can enter the disposal strip.
            leaf_points.retain(|(state, _)| state.wealth.is_none() || state.funding_cursor == funding_cursor);
            let total: f64 = leaf_points.iter().map(|(_, weight)| weight).sum();
            work.charge(leaf_points.len().max(1))?;
            reserve_solver_items::<(ModelState, f64)>(work, leaf_points.len())?;
            let mut switched = Vec::with_capacity(leaf_points.len());
            let mut scored = Interval::point(0.0);
            if total > 0.0 && total.is_finite() {
                for (state, weight) in leaf_points {
                    let share = weight / total;
                    let mut next = state;
                    let mut requests = 0u32;
                    for change in policy.react(&Observable::of(&state))? {
                        if matches!(change, Change::Send { .. }) {
                            requests += 1;
                        }
                        next.core.apply_change([0; 2], change)?;
                    }
                    let next = next.without_transient();
                    let mut value = ValueVector::zero();
                    value.resources[REQUESTS] = Interval::point(f64::from(requests));
                    if state.wealth.is_none() {
                        scored = scored.add(constraints.score(&value)?.scale(share)?)?;
                    }
                    switched.push((policy.continuation_state(next), share));
                }
            }
            points.push(switched);
            reward.push(scored);
        }
        Ok(Self { points, reward })
    }

    /// Register the switched points as conditional exposure of the
    /// disposal rows (weights ω_z/W of their ordinary row; any positive
    /// common scale gives the same rows).
    pub(crate) fn add_points(&self, disposal: &mut Representatives, tick_atoms: i64) -> Result<()> {
        for points in &self.points {
            for &(state, share) in points {
                if share > 0.0 {
                    disposal.add_exposure(state, share, tick_atoms)?;
                }
            }
        }
        Ok(())
    }

    /// Per ordinary row: its normalized successor law over disposal rows.
    /// A row with no exposure has none (it is unavailable at the jump).
    pub(crate) fn successors(&self, disposal: &Representatives, tick_atoms: i64) -> Result<Vec<Vec<(usize, f64)>>> {
        self.points.iter().map(|points| {
            let mut law: std::collections::BTreeMap<usize, f64> = std::collections::BTreeMap::new();
            for (state, share) in points {
                match disposal.project(state, tick_atoms)? {
                    Projection::Leaf(leaf) => *law.entry(leaf).or_insert(0.0) += share,
                    Projection::NewClass => return Err("switched point has no disposal row".into()),
                }
            }
            let total: f64 = law.values().sum();
            Ok(law.into_iter().map(|(leaf, mass)| (leaf, mass / total)).collect())
        }).collect()
    }

    pub(crate) fn jump<'a>(&'a self, successors: &'a [Vec<(usize, f64)>]) -> CalendarJump<'a> {
        CalendarJump { reward: &self.reward, successors }
    }
}

/// A calendar change after T_g the disposal solve does not model: the
/// seconds from T_g to it and the largest absolute value it can add to an
/// unsettled state (e.g. the Regular Funding cash of the largest position
/// at the largest rate).
#[derive(Clone, Copy, Debug)]
pub(crate) struct AfterCutoff {
    pub seconds: f64,
    pub largest_value: f64,
}

/// G of the continued disposal: absolute values (settled rows 0), their
/// availability, and the span bound on their error.
#[derive(Clone, Debug)]
pub(crate) struct SettlementValue {
    pub values: Vec<f64>,
    pub available: Vec<bool>,
    pub span_error: f64,
    /// N and ρ of the transience proof.
    pub block: usize,
    pub contraction: f64,
}

/// Solve −L_C G = b_C on the disposal rows with settled rows as the zero
/// boundary (module doc). `settled_rows[i]` marks the boundary rows.
pub(crate) fn settle_until_flat(
    rows: &JointRows, settled_rows: &[bool], budget: f64, after_cutoff: Option<AfterCutoff>,
    work: &mut dyn SolverWork,
) -> Result<SettlementValue> {
    let n = rows.len();
    if settled_rows.len() != n || !(budget.is_finite() && budget > 0.0) {
        return Err("disposal settlement shape".into());
    }
    rows.validate()?;
    // Availability: a built row whose successors all have values.
    let mut available: Vec<bool> = (0..n).map(|i| {
        settled_rows[i] || (rows.status[i] == RowStatus::Built
            && rows.reward[i].lower.is_finite() && rows.reward[i].upper.is_finite())
    }).collect();
    loop {
        let mut changed = false;
        for i in 0..n {
            if available[i] && !settled_rows[i]
                && rows.column[rows.row_start[i]..rows.row_start[i + 1]].iter().any(|&j| !available[j])
            {
                available[i] = false;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    // A row that cannot reach a settled row never settles: it, and every
    // row that can reach it, has no value (the transience proof below
    // then holds on what remains).
    let mut reaches = settled_rows.to_vec();
    loop {
        let mut changed = false;
        for i in 0..n {
            if !reaches[i] && available[i]
                && rows.column[rows.row_start[i]..rows.row_start[i + 1]].iter().any(|&j| reaches[j])
            {
                reaches[i] = true;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    for i in 0..n {
        available[i] &= reaches[i];
    }
    loop {
        let mut changed = false;
        for i in 0..n {
            if available[i] && !settled_rows[i]
                && rows.column[rows.row_start[i]..rows.row_start[i + 1]].iter().any(|&j| !available[j])
            {
                available[i] = false;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    let transient: Vec<usize> = (0..n).filter(|&i| available[i] && !settled_rows[i]).collect();
    let mut values = vec![f64::NAN; n];
    for i in 0..n {
        if settled_rows[i] {
            values[i] = 0.0;
        }
    }
    if transient.is_empty() {
        return Ok(SettlementValue { values, available, span_error: 0.0, block: 0, contraction: 0.0 });
    }
    let departure = transient.iter().map(|&i| -rows.diagonal[i]).fold(0.0_f64, f64::max);
    if !(departure > 0.0 && departure.is_finite()) {
        // An unsettled state with no event never settles.
        return Err("Unknown: an unsettled disposal state has no event toward settlement".into());
    }
    let lambda = departure;
    reserve_solver_items::<f64>(work, 6 * n)?;
    // P x on the unsettled rows; settled successors contribute 0.
    let apply = |x: &[f64], out: &mut [f64], round_up: bool| -> f64 {
        let mut largest_error = 0.0_f64;
        for &i in &transient {
            let (start, end) = (rows.row_start[i], rows.row_start[i + 1]);
            let stay = 1.0 + rows.diagonal[i] / lambda;
            let mut sum = stay * x[i];
            let mut magnitude = (stay * x[i]).abs();
            for k in start..end {
                let j = rows.column[k];
                if !settled_rows[j] {
                    let term = rows.rate[k] / lambda * x[j];
                    sum += term;
                    magnitude += term.abs();
                }
            }
            let error = gamma(2 * (end - start) + 4) * magnitude;
            out[i] = if round_up { sum + error } else { sum };
            largest_error = largest_error.max(error);
        }
        largest_error
    };
    let sup = |x: &[f64]| transient.iter().map(|&i| x[i].abs()).fold(0.0_f64, f64::max);
    // Transience: survival s_n = P^n 1 (rounded upward) until max s_N < 1.
    let mut survival = vec![0.0; n];
    for &i in &transient {
        survival[i] = 1.0;
    }
    let mut scratch = vec![0.0; n];
    let mut survival_max = vec![1.0_f64];
    let (block, contraction) = loop {
        work.charge(rows.column.len() + n)?;
        apply(&survival, &mut scratch, true);
        std::mem::swap(&mut survival, &mut scratch);
        let largest = sup(&survival).min(1.0);
        survival_max.push(largest);
        if largest < 1.0 - 1e-12 {
            break (survival_max.len() - 1, largest);
        }
    };
    let factor = block as f64 / (1.0 - contraction);
    // Neumann series of b/Λ with the reward midpoints.
    let mut term = vec![0.0; n];
    let mut reward_half = 0.0_f64;
    for &i in &transient {
        term[i] = rows.reward[i].midpoint() / lambda;
        reward_half = reward_half.max(rows.reward[i].width() / 2.0 / lambda);
    }
    let mut total = vec![0.0; n];
    let mut rounding = 0.0_f64;
    let tail = loop {
        for &i in &transient {
            total[i] += term[i];
            rounding += gamma(1) * total[i].abs();
        }
        // The budget bounds the truncation and rounding; the reward
        // enclosure is the model's own and is carried in the error.
        let tail = sup(&term) * factor;
        if 2.0 * (tail + rounding * factor) <= budget {
            break tail;
        }
        if 2.0 * rounding * factor > budget {
            return Err(format!(
                "Unknown: the disposal rounding ({:.3e}) exceeds the numerical budget",
                2.0 * rounding * factor
            ));
        }
        work.charge(rows.column.len() + n)?;
        let error = apply(&term, &mut scratch, false);
        rounding += error;
        std::mem::swap(&mut term, &mut scratch);
    };
    for &i in &transient {
        values[i] = total[i];
    }
    let mut sup_error = tail + (reward_half + rounding) * factor;
    if let Some(after) = after_cutoff {
        if !(after.seconds.is_finite() && after.seconds >= 0.0 && after.largest_value.is_finite()) {
            return Err("invalid calendar change after the disposal cutoff".into());
        }
        // P(unsettled at Δ) ≤ Σ_n Pois(ΛΔ; n) ‖P^n‖∞.
        let mean = lambda * after.seconds;
        let norm = |n: usize| -> f64 {
            if n < survival_max.len() {
                survival_max[n]
            } else {
                contraction.powi(i32::try_from(n / block).unwrap_or(i32::MAX))
            }
        };
        let mut probability = 0.0;
        let mut mass = 0.0;
        let mut k = 0u64;
        loop {
            let (pmf, pmf_error) = poisson_pmf(k, mean);
            probability += (pmf + pmf_error) * norm(k as usize);
            mass += pmf - pmf_error;
            k += 1;
            work.charge(1)?;
            // Remaining Poisson mass, beyond its mean, at most 1 − mass and
            // weighted by a non-increasing norm.
            if k as f64 > mean && (1.0 - mass).max(0.0) * norm(k as usize) <= 1e-3 * budget / after.largest_value.abs().max(1e-300) {
                probability += (1.0 - mass).max(0.0) * norm(k as usize);
                break;
            }
        }
        sup_error += probability.min(1.0) * after.largest_value.abs();
    }
    Ok(SettlementValue {
        values, available, span_error: 2.0 * sup_error * (1.0 + 4.0 * EPS), block, contraction,
    })
}

/// A Regular Funding settlement as a calendar jump of one segment: each
/// row's scored cash −u·q·M·f averaged over its integration points; the
/// state is unchanged (each row succeeds to itself). A model state's Mark
/// may be the forward law's half-atom ceiling of the true one
/// (`mark_risk::quantized_basis`): the cash encloses M over the half atom
/// below it, the reward enclosure carrying that error. `rows_points` are the
/// rows' integration points; a row without a Mark for an exposed point is
/// unavailable (an infinite reward).
pub(crate) fn funding_cash(
    state: &ModelState, contract: &crate::contracts::Contract, rate: Interval,
) -> Result<Interval> {
    if state.core.inventory == 0 || (rate.lower == 0.0 && rate.upper == 0.0) {
        return Ok(Interval::point(0.0));
    }
    let mark = state.core.official_mark_exact_atoms.ok_or("Unknown: Funding needs an Official Mark")?;
    let atoms = state.core.inventory.checked_mul(contract.units().lot).ok_or("Funding position overflow")?;
    let half_atom = 10_i128.pow(u32::from(crate::facts::MARK_EXACT_SCALE)) / 2;
    let below = mark.checked_sub(half_atom).filter(|below| *below > 0).ok_or("Funding Mark below one half atom")?;
    let money = |value| super::reward::AccountingMark::from_exact_atoms(value)?.funding_cash(contract, atoms, rate);
    Ok(money(mark)?.hull(money(below)?))
}

pub(crate) fn funded_calendar_successor(
    state: ModelState, ordinal: usize, cash: Interval,
) -> Result<ModelState> {
    if state.wealth.is_none() || state.funding_cursor != ordinal {
        return Err("Unknown: wealth state is outside this Funding boundary".into());
    }
    let mut successor = state;
    successor.advance_wealth(cash)?;
    successor.funding_cursor = ordinal.checked_add(1).ok_or("Funding cursor overflow")?;
    Ok(successor)
}

pub(crate) fn funding_jump(
    rows_points: &[Vec<(ModelState, f64)>], contract: &crate::contracts::Contract, rate: Interval,
    ordinal: usize, constraints: &OperatingConstraints,
) -> Result<(Vec<Interval>, Vec<Vec<(usize, f64)>>)> {
    let exact: std::collections::BTreeMap<_, _> = rows_points.iter().enumerate()
        .filter_map(|(row, points)| match points.as_slice() {
            [(state, _)] if state.wealth.is_some() => Some((state.canonical(), row)),
            _ => None,
        }).collect();
    let mut rewards = Vec::with_capacity(rows_points.len());
    let mut successors = Vec::with_capacity(rows_points.len());
    for (row, points) in rows_points.iter().enumerate() {
        let total: f64 = points.iter().map(|(_, weight)| weight).sum();
        let mut scored = Interval::point(0.0);
        let mut targets = Vec::with_capacity(points.len());
        if total > 0.0 && total.is_finite() {
            for &(state, weight) in points {
                let cash = match funding_cash(&state, contract, rate) {
                    Ok(cash) => cash,
                    Err(reason) if reason.starts_with("Unknown") => break,
                    Err(reason) => return Err(reason),
                };
                let target = if state.wealth.is_some() {
                    let successor = match funded_calendar_successor(state, ordinal, cash) {
                        Ok(successor) => successor,
                        Err(reason) if reason.starts_with("Unknown") => break,
                        Err(reason) => return Err(reason),
                    };
                    let Some(&target) = exact.get(&successor.canonical()) else { break };
                    target
                } else {
                    row
                };
                let share = weight / total;
                let value = if let Some(wealth) = state.wealth {
                    super::reward::log_wealth_transition(wealth.interval(), cash)?.1
                } else {
                    let mut value = ValueVector::zero();
                    value.profit = cash;
                    constraints.score(&value)?
                };
                scored = scored.add(value.scale(share)?)?;
                targets.push((target, share));
            }
        }
        if targets.is_empty() || targets.len() != points.len() {
            targets.clear();
            scored = Interval { lower: f64::NEG_INFINITY, upper: f64::INFINITY };
        }
        rewards.push(scored);
        successors.push(targets);
    }
    Ok((rewards, successors))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(entries: &[&[(usize, f64)]], reward: &[f64], status: Vec<RowStatus>) -> JointRows {
        let mut rows = JointRows {
            row_start: vec![0], column: Vec::new(), rate: Vec::new(), diagonal: Vec::new(),
            reward: Vec::new(), components: Vec::new(), price_increment: None, stopped: Vec::new(), status,
            tilt_response: None,
        };
        for (row, &value) in entries.iter().zip(reward) {
            let mut departure = 0.0;
            for &(column, rate) in *row {
                rows.column.push(column);
                rows.rate.push(rate);
                departure += rate;
            }
            rows.row_start.push(rows.column.len());
            rows.diagonal.push(-departure);
            rows.reward.push(Interval::point(value));
            rows.components.push(ValueVector::zero());
        }
        rows
    }

    /// Row 0 settled; row 1 settles at rate 2 paying −3/s; row 2 moves to
    /// row 1 at rate 0.5 paying −1/s and returns to itself through row 3
    /// (rate 1 each way, −2/s in row 3): G₁ = −3/2, and with
    /// 1.5 G₂ = −1 + 0.5 G₁ + G₃ and G₃ = −2 + G₂, so G₂ = −6 + G₁ = −7.5.
    /// A missing row 4 and row 5 reaching it have no value.
    #[test]
    fn settlement_value_solves_the_absorbing_equation_with_a_proved_tail() {
        let built = || RowStatus::Built;
        let rows = rows(
            &[&[(1, 1.0)], &[(0, 2.0)], &[(1, 0.5), (3, 1.0)], &[(2, 1.0)], &[], &[(0, 1.0), (4, 1.0)]],
            &[0.0, -3.0, -1.0, -2.0, 0.0, -1.0],
            vec![built(), built(), built(), built(), RowStatus::Missing("Unknown: test".into()), built()],
        );
        let settled = [true, false, false, false, false, false];
        let value = settle_until_flat(&rows, &settled, 1e-9, None, &mut usize::MAX.clone()).unwrap();
        let g1 = -1.5;
        // 1.5 G₂ = −1 + 0.5 G₁ + G₃, G₃ = −2 + G₂  ⇒  0.5 G₂ = −3 + 0.5 G₁.
        let g2 = 2.0 * (-3.0 + 0.5 * g1);
        let g3 = -2.0 + g2;
        assert_eq!(value.available, vec![true, true, true, true, false, false]);
        for (row, exact) in [(0, 0.0), (1, g1), (2, g2), (3, g3)] {
            assert!((value.values[row] - exact).abs() <= value.span_error, "{row}: {} {exact}", value.values[row]);
        }
        assert!(value.span_error <= 1e-9 && value.contraction < 1.0);
        // An unsettled closed class never settles: no value, not a number;
        // a row that can fall into it has none either.
        let trapped = super::tests::rows(
            &[&[], &[(2, 1.0)], &[(1, 1.0)], &[(0, 1.0), (1, 1.0)], &[(0, 1.0)]],
            &[0.0, -1.0, -1.0, -1.0, -1.0], vec![built(); 5],
        );
        let value = settle_until_flat(&trapped, &[true, false, false, false, false], 1e-6, None, &mut crate::control::inventory::WorkUnits::new(10_000)).unwrap();
        assert_eq!(value.available, vec![true, false, false, false, true]);
        assert!((value.values[4] + 1.0).abs() <= value.span_error);
    }

    /// A late calendar change adds at most P(unsettled at Δ) × its value:
    /// for one row settling at rate 2, P = e^{−2Δ}.
    #[test]
    fn calendar_change_after_the_cutoff_is_bounded_by_the_unsettled_mass() {
        let rows = rows(&[&[], &[(0, 2.0)]], &[0.0, -3.0], vec![RowStatus::Built, RowStatus::Built]);
        let base = settle_until_flat(&rows, &[true, false], 1e-9, None, &mut usize::MAX.clone()).unwrap();
        let late = settle_until_flat(&rows, &[true, false], 1e-6,
            Some(AfterCutoff { seconds: 3.0, largest_value: 10.0 }), &mut usize::MAX.clone()).unwrap();
        let added = late.span_error / 2.0 - base.span_error / 2.0;
        assert!(added >= 10.0 * (-6.0f64).exp() * 0.999, "{added}");
        assert!(late.span_error <= 2.0 * (1e-6 + 10.0 * (-6.0f64).exp()) * 1.01 + base.span_error, "{}", late.span_error);
    }

    /// The disposal cancels each seen order first, then reduces exactly as
    /// Core's one rule (`terminal::disposal_action`) does at the observed
    /// state: the side, size and limit it gives, price 0 for a market
    /// order, nothing where Core refuses or is flat.
    #[test]
    fn disposal_policy_cancels_then_reduces_by_cores_rule() {
        use crate::control::kernel::joint_fill::Order;
        use crate::control::terminal::{DisposalAction, disposal_action};
        let contract = crate::control::kernel::joint_fill::tests::test_contract();
        let policy = DisposalPolicy { contract: &contract };
        let order = Order { key: OrderKey { id: 4, generation: 2 }, price_ticks: 100, ahead: 0, remaining: 1 };
        let observed = |inventory, orders| Observable {
            condition: 0, inventory, economic_bbo_atoms: Some([100, 101]), touch_lots: [None; 2], own_level: [None; 2], official_mark_exact_atoms: None,
            orders, in_flight: [None; 2], waiting: [None; 2], ahead_bound: [None; 2], reducing: false, own_remaining: [None; 2],
        };
        let changes = policy.react(&observed(2, [Some(order), None])).unwrap();
        assert!(matches!(changes.as_slice(), [Change::Send { side: 0, command }]
            if command.kind == CommandKind::Cancel && command.key == order.key));
        for inventory in [-3, 2, 0] {
            let changes = policy.react(&observed(inventory, [None, None])).unwrap();
            match disposal_action(&contract, inventory, Some([100, 101])).unwrap() {
                DisposalAction::TouchLimit { side, lots, price_ticks } => assert!(matches!(changes.as_slice(),
                    [Change::Send { side: s, command }] if *s == side && command.kind == CommandKind::Reduce
                        && command.replacement == Some(RequestedOrder { price_ticks, lots }))),
                DisposalAction::Market { side, lots } => assert!(matches!(changes.as_slice(),
                    [Change::Send { side: s, command }] if *s == side && command.kind == CommandKind::Reduce
                        && command.replacement == Some(RequestedOrder { price_ticks: 0, lots }))),
                DisposalAction::Refused(_) | DisposalAction::Settled => assert!(changes.is_empty()),
            }
        }
    }

    /// Core's order and quantity on a long of 5 with both sides quoted
    /// (`protective_exit_plan` / `exit_reduce`): the round that cancels
    /// sends no reduction; with the ask's Cancel in flight (2 lots known
    /// left) and the bid's already answered, the reduction is |5| − 2 = 3,
    /// the quantity `engine::disposal_available` gives Core; while the
    /// bid's Cancel is still in flight (an obligation on the side the
    /// reduction trades into) none is sent.
    #[test]
    fn disposal_reduces_as_core_after_its_cancels() {
        use crate::control::kernel::joint_fill::Order;
        use crate::control::terminal::{DisposalAction, disposal_action};
        let contract = crate::control::kernel::joint_fill::tests::test_contract();
        let policy = DisposalPolicy { contract: &contract };
        let bid = Order { key: OrderKey { id: 1, generation: 1 }, price_ticks: 100, ahead: 0, remaining: 1 };
        let ask = Order { key: OrderKey { id: 2, generation: 1 }, price_ticks: 101, ahead: 0, remaining: 2 };
        let cancel = |order: Order| PendingCommand { id: 7 + order.key.id, kind: CommandKind::Cancel, key: order.key, replacement: None };
        let observed = |orders: [Option<Order>; 2], in_flight: [Option<PendingCommand>; 2], own_remaining| Observable {
            condition: 0, inventory: 5, economic_bbo_atoms: Some([100, 101]), touch_lots: [None; 2], own_level: [None; 2],
            official_mark_exact_atoms: None, orders, in_flight, waiting: [None; 2], ahead_bound: [None; 2],
            reducing: false, own_remaining,
        };
        // Both orders shown: cancels only.
        let changes = policy.react(&observed([Some(bid), Some(ask)], [None; 2], [Some(1), Some(2)])).unwrap();
        assert!(changes.iter().all(|change| matches!(change, Change::Send { command, .. } if command.kind == CommandKind::Cancel)));
        assert_eq!(changes.len(), 2);
        // Both cancels in flight: the bid's is an obligation on the side the
        // reduction buys back into, so none.
        let both = policy.react(&observed([None; 2], [Some(cancel(bid)), Some(cancel(ask))], [Some(1), Some(2)])).unwrap();
        assert!(both.is_empty(), "{both:?}");
        // The bid's answered: |5| − 2 left on the ask = 3, as Core.
        let changes = policy.react(&observed([None; 2], [None, Some(cancel(ask))], [None, Some(2)])).unwrap();
        let core = crate::engine::disposal_available(5, [(-1, 2)]).unwrap();
        assert_eq!(core, 3);
        match disposal_action(&contract, core, Some([100, 101])).unwrap() {
            DisposalAction::TouchLimit { side, lots, price_ticks } => assert!(matches!(changes.as_slice(),
                [Change::Send { side: s, command }] if *s == side && command.kind == CommandKind::Reduce
                    && command.replacement == Some(RequestedOrder { price_ticks, lots }))),
            DisposalAction::Market { side, lots } => assert!(matches!(changes.as_slice(),
                [Change::Send { side: s, command }] if *s == side && command.kind == CommandKind::Reduce
                    && command.replacement == Some(RequestedOrder { price_ticks: 0, lots }))),
            DisposalAction::Refused(_) | DisposalAction::Settled => assert!(changes.is_empty()),
        }
    }
}
