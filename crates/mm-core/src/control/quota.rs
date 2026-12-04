//! Shared, outward-bounded request-quota continuation reads.
//!
//! The reference opportunity law defines a compound Poisson admission model.
//! Its unit-cost continuation is integrated at publication. Mixed-cost and
//! overlapping windows use a bound on lost opportunities.

use super::interval::Interval;
use super::inventory::{reserve_solver_items, OpportunityLaw, SolverWork};
use super::model::CommandOperation;
use super::select::RequestWindow;
use crate::request_budget::ManagedRequests;
use crate::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct InventoryOpportunity {
    maximum_positive_value: f64,
    positive_rate: Interval,
    trajectory: Option<Trajectory>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Trajectory {
    step_ms: u64,
    width: usize,
    values: Vec<Interval>,
    panel_error: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WindowProfile {
    costs: [u64; 3],
    capacity: u64,
    duration_ms: u64,
}

impl Trajectory {
    fn publish(atoms: &[(Interval, f64)], rate: Interval, top: f64, horizon_ms: u64,
        capacity: u64, work: &mut dyn SolverWork) -> Result<Option<Self>> {
        if top == 0.0 || horizon_ms == 0 || capacity == 0 {
            return Ok(None);
        }
        let width = capacity.min(64) as usize + 1;
        let step_ms = horizon_ms.div_ceil(64);
        let panels = horizon_ms.div_ceil(step_ms) as usize;
        let step = Interval::from_integer(i128::from(step_ms)).div_positive(Interval::point(1000.0))?;
        let intensity = rate.mul(step)?;
        let cells = (panels + 1) * width;
        let operations = cells.saturating_mul(atoms.len()).saturating_mul(2);
        if intensity.upper > 1.0 || operations > work.remaining() {
            return Ok(None);
        }
        work.charge(operations)?;
        reserve_solver_items::<Interval>(work, cells)?;
        // The Euler map is monotone and nonexpansive in max norm when hλ≤1.
        // Along the exact solution |W'|≤λ·top and the vector field is
        // 2λ-Lipschitz, so a panel's local defect is at most (hλ)²·top.
        let panel_error = intensity.square()?.mul(Interval::point(top))?.upper;
        let atoms = atoms.iter().map(|&(rate, value)| Ok((step.mul(rate)?, value)))
            .collect::<Result<Vec<_>>>()?;
        let mut values = vec![Interval::point(0.0); width];
        values.reserve_exact(cells - width);
        for panel in 0..panels {
            values.push(Interval::point(0.0));
            for n in 1..width {
                let stay = values[panel * width + n];
                let spend = values[panel * width + n - 1];
                let advance = |stay: f64, spend: f64| -> Result<Interval> {
                    let mut value = Interval::point(stay);
                    let marginal = value.sub(Interval::point(spend))?;
                    for &(mass, cash) in &atoms {
                        let gain = Interval::point(cash).sub(marginal)?.max(Interval::point(0.0));
                        value = value.add(mass.mul(gain)?)?;
                    }
                    Ok(value)
                };
                values.push(Interval::new(
                    advance(stay.lower, spend.lower)?.lower,
                    advance(stay.upper, spend.upper)?.upper,
                )?.max(Interval::point(0.0)));
            }
        }
        Ok(Some(Self { step_ms, width, values, panel_error }))
    }

    fn at(&self, n: u64, tau_ms: u64) -> Result<Option<Interval>> {
        if n >= self.width as u64 {
            return Ok(None);
        }
        if n == 0 || tau_ms == 0 {
            return Ok(Some(Interval::point(0.0)));
        }
        let Ok(panel) = usize::try_from(tau_ms / self.step_ms) else { return Ok(None) };
        let offset = tau_ms % self.step_ms;
        if panel >= self.values.len() / self.width {
            return Ok(None);
        }
        let index = panel * self.width + n as usize;
        let Some(&left) = self.values.get(index) else { return Ok(None) };
        let error = Interval::from_integer(panel as i128 + if offset == 0 { 0 } else { 2 })
            .mul(Interval::point(self.panel_error))?.upper;
        let value = if offset == 0 {
            left
        } else {
            let Some(&right) = self.values.get(index + self.width) else { return Ok(None) };
            let share = Interval::from_integer(i128::from(offset))
                .div_positive(Interval::from_integer(i128::from(self.step_ms)))?;
            left.mul(Interval::point(1.0).sub(share)?)?.add(right.mul(share)?)?
        };
        Ok(Some(value.add(Interval::new(-error, error)?)?))
    }
}

/// Shared request-value bounds for the published reference law.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaValues {
    first_lots: i64,
    inventories: Vec<InventoryOpportunity>,
    windows: BTreeMap<String, WindowProfile>,
}

fn unit_window(windows: &BTreeMap<String, WindowProfile>) -> Option<(&WindowProfile, u64)> {
    let profile = windows.values().next()?;
    let cost = profile.costs[0];
    (windows.len() == 1 && cost > 0 && profile.costs == [cost; 3]).then_some((profile, cost))
}

fn positive_atoms(
    reach: &[f64],
    opportunities: &OpportunityLaw,
    mut record: impl FnMut(Interval, f64),
) -> Result<(Interval, f64)> {
    let mut top = 0.0_f64;
    let mut positive_rate = Interval::point(0.0);
    for (&absorption, class) in reach.iter().zip(&opportunities.classes) {
        if absorption == 0.0 {
            continue;
        }
        let rate = Interval::point(absorption).mul(Interval::point(class.requests_per_second))?;
        for &(share, value) in &class.advantages {
            if share > 0.0 && value > 0.0 {
                top = top.max(value);
                let intensity = rate.mul(Interval::point(share))?;
                positive_rate = positive_rate.add(intensity)?;
                record(intensity, value);
            }
        }
    }
    Ok((positive_rate, top))
}

impl QuotaValues {
    pub(crate) fn publish(
        opportunities: &OpportunityLaw,
        requests: &ManagedRequests,
        work: &mut dyn SolverWork,
    ) -> Result<Self> {
        opportunities.validate(opportunities.reach.len())?;
        for operation in ["place", "cancel", "amend"] {
            if requests.command_costs.get(operation).is_none_or(|costs| costs.is_empty()) {
                return Err("request quota publication lacks command capability costs".into());
            }
        }
        let kinds = ["place", "cancel", "amend"];
        let mut windows = BTreeMap::<String, WindowProfile>::new();
        for (index, kind) in kinds.into_iter().enumerate() {
            for (dimension, &cost) in &requests.command_costs[kind] {
                let limit = requests.budget.limits.get(dimension)
                    .ok_or("request quota publication lacks a fixed limit")?;
                if cost == 0 || limit.capacity == 0 || limit.window_ms == 0 {
                    return Err("invalid request quota publication capability".into());
                }
                windows.entry(dimension.clone()).or_insert(WindowProfile {
                    costs: [0; 3],
                    capacity: limit.capacity,
                    duration_ms: limit.window_ms,
                }).costs[index] = cost;
            }
        }
        let unit = unit_window(&windows);
        reserve_solver_items::<InventoryOpportunity>(work, opportunities.reach.len())?;
        let atom_count = opportunities.classes.iter().map(|class| class.advantages.len()).sum::<usize>();
        work.charge(opportunities.reach.len().saturating_mul(atom_count.saturating_add(opportunities.classes.len())))?;
        if unit.is_some() {
            reserve_solver_items::<(Interval, f64)>(work, atom_count.saturating_mul(2))?;
        }
        let inventories = opportunities.reach.iter().map(|reach| -> Result<_> {
            let mut atoms = Vec::new();
            let (positive_rate, maximum_positive_value) = positive_atoms(reach, opportunities, |rate, value| {
                if unit.is_some() {
                    atoms.push((rate, value));
                }
            })?;
            let trajectory = if let Some((profile, cost)) = unit {
                Trajectory::publish(&atoms, positive_rate, maximum_positive_value, profile.duration_ms, profile.capacity / cost, work)?
            } else {
                None
            };
            Ok(InventoryOpportunity { maximum_positive_value, positive_rate, trajectory })
        }).collect::<Result<_>>()?;
        Ok(Self { first_lots: opportunities.first_lots, inventories, windows })
    }

    pub fn validate(&self, opportunities: &OpportunityLaw) -> Result<()> {
        opportunities.validate(opportunities.reach.len())?;
        if self.first_lots != opportunities.first_lots
            || self.inventories.len() != opportunities.reach.len()
        {
            return Err("quota value surface does not cover its opportunity law".into());
        }
        if self.windows.values().any(|profile| profile.capacity == 0 || profile.duration_ms == 0 || profile.costs == [0; 3])
            || (0..3).any(|index| self.windows.values().all(|profile| profile.costs[index] == 0))
        {
            return Err("invalid published quota windows".into());
        }
        for (held, reach) in self.inventories.iter().zip(&opportunities.reach) {
            let (expected_rate, expected_top) = positive_atoms(reach, opportunities, |_, _| {})?;
            if held.maximum_positive_value != expected_top || held.positive_rate != expected_rate {
                return Err("quota surface differs from its opportunity law".into());
            }
            if let Some(trajectory) = &held.trajectory {
                let (profile, cost) = unit_window(&self.windows).ok_or("unexpected quota trajectory")?;
                let width = (profile.capacity / cost).min(64) as usize + 1;
                let step_ms = profile.duration_ms.div_ceil(64);
                let panels = profile.duration_ms.div_ceil(step_ms) as usize;
                let step = Interval::from_integer(i128::from(step_ms)).div_positive(Interval::point(1000.0))?;
                let intensity = expected_rate.mul(step)?;
                let minimum_error = intensity.square()?.mul(Interval::point(expected_top))?.upper;
                if width < 2 || trajectory.width != width || trajectory.step_ms != step_ms
                    || trajectory.values.len() != (panels + 1) * width
                    || intensity.upper > 1.0
                    || !(trajectory.panel_error.is_finite() && trajectory.panel_error >= minimum_error)
                    || trajectory.values.iter().any(|cell| !cell.lower.is_finite() || !cell.upper.is_finite()
                        || cell.lower < 0.0 || cell.upper < cell.lower)
                    || trajectory.values[..width].iter().chain(trajectory.values.iter().step_by(width))
                        .any(|&cell| cell != Interval::point(0.0))
                {
                    return Err("invalid published quota trajectory".into());
                }
            }
        }
        Ok(())
    }

    /// The request cost across the fixed windows, [lower, upper]. Costs in
    /// separate dimensions are simultaneous constraints. Coupling the same
    /// opportunity stream, emulate the original policy and drop requests
    /// only when they would exceed a reduced counter. The union of these
    /// deletions bounds the joint loss even when windows overlap.
    pub(crate) fn cost(
        &self,
        inventory_lots: i64,
        windows: &[RequestWindow],
        operation: CommandOperation,
        spent: u64,
        count: u64,
    ) -> Result<[f64; 2]> {
        if count == 0 {
            return Ok([0.0, 0.0]);
        }
        let index = usize::try_from(i128::from(inventory_lots) - i128::from(self.first_lots))
            .ok().filter(|&index| index < self.inventories.len())
            .ok_or("Unknown: inventory is outside the published quota surface")?;
        let opportunity = &self.inventories[index];
        let operation_index = match operation {
            CommandOperation::Post => 0,
            CommandOperation::Cancel => 1,
            CommandOperation::Amend => 2,
        };
        let zero = Interval::point(0.0);
        let mut upper = zero;
        let mut latest_reset = 0;
        if windows.len() != self.windows.len() {
            return Err("request capabilities changed since quota publication".into());
        }
        for (window, (dimension, profile)) in windows.iter().zip(&self.windows) {
            if &window.state.dimension != dimension || window.costs != profile.costs
                || window.state.capacity != profile.capacity || window.state.window_ms != profile.duration_ms
                || window.state.remaining > profile.capacity || window.state.to_reset_ms > profile.duration_ms
            {
                return Err("request capabilities changed since quota publication".into());
            }
            let cost = window.costs[operation_index];
            if cost == 0 {
                continue;
            }
            let available = window.state.remaining / cost;
            let count_before = available.checked_sub(spent)
                .ok_or("a plan spends more of a window than it has left")?;
            if count > count_before {
                return Err("a plan spends more of a window than it has left".into());
            }
            let max_cost = profile.costs.into_iter().max().unwrap_or(cost);
            let reset = window.state.to_reset_ms;
            latest_reset = latest_reset.max(reset);
            let remaining = window.state.remaining - (spent + count) * cost;
            let threshold = i128::from(remaining / max_cost) + 1;
            let time = Interval::from_integer(i128::from(reset)).div_positive(Interval::point(1000.0))?;
            let mean = opportunity.positive_rate.mul(time)?;
            let top = Interval::point(opportunity.maximum_positive_value);
            // At most the removed number of counter units can cause a
            // deletion, since each dropped request frees at least one unit.
            // For Poisson N, E[(N)_j] = mean^j. On {N >= threshold},
            // (N)_j is at least (threshold)_j, for j <= threshold.
            let mut factorial_bound = Interval::point(1.0);
            let mut tail = factorial_bound;
            for offset in 0..threshold.min(4) {
                let ratio = mean.div_positive(Interval::from_integer(threshold - offset))?;
                // The remaining factors have smaller denominators.
                if ratio.upper >= 1.0 {
                    break;
                }
                factorial_bound = factorial_bound.mul(ratio)?.max(zero);
                tail = tail.min(factorial_bound);
            }
            let mut bound = Interval::from_integer(i128::from(count * cost)).mul(tail)?.mul(top)?;
            if let Some(trajectory) = &opportunity.trajectory
                && let (Some(before), Some(after)) = (trajectory.at(count_before, reset)?, trajectory.at(count_before - count, reset)?)
            {
                // Under unit costs the marginal is nondecreasing in time.
                // The proven server clock supplies only an upper time.
                bound = bound.min(before.sub(after)?.max(zero));
            }
            upper = upper.add(bound)?;
        }
        let time = Interval::from_integer(i128::from(latest_reset)).div_positive(Interval::point(1000.0))?;
        let total = opportunity.positive_rate.mul(time)?.mul(Interval::point(opportunity.maximum_positive_value))?;
        Ok([0.0, upper.upper.min(total.upper)])
    }
}

/// The point quota table is retained for the existing numerical unit tests.
/// Production reads go through `QuotaValues`, whose bound only needs the
/// maximum value and the fixed number of commands a window can admit.
#[cfg(test)]
pub(crate) struct QuotaTable {
    top: f64,
    mean_upper: f64,
    values: Vec<f64>,
    error: f64,
}

#[cfg(test)]
impl QuotaTable {
    pub(crate) fn solve(
        law: &(f64, Vec<(f64, f64)>),
        most: u64,
        tau: f64,
        work: &mut dyn SolverWork,
    ) -> Result<Self> {
        let (lambda, advantages) = law;
        let top = advantages.iter().map(|&(_, advantage)| advantage).fold(0.0, f64::max);
        if !(lambda.is_finite() && *lambda >= 0.0 && tau.is_finite() && tau >= 0.0 && top.is_finite())
            || advantages.iter().any(|&(share, advantage)| !(share.is_finite() && share >= 0.0 && advantage.is_finite()))
        {
            return Err("Unknown: invalid opportunity law".into());
        }
        let mean_upper = if *lambda == 0.0 || tau == 0.0 { 0.0 } else { (*lambda * tau).next_up() };
        let mut table = Self { top, mean_upper, values: Vec::new(), error: 0.0 };
        if top <= 0.0 || mean_upper == 0.0 || most == 0 {
            return Ok(table);
        }
        let size = usize::try_from(most.min(10_000)).map_err(|_| "window quota overflow")?;
        reserve_solver_items::<f64>(work, size.saturating_mul(12))?;
        let search = usize::BITS as usize;
        work.charge(size.saturating_mul(4 * search))?;
        let mut atoms: Vec<[f64; 2]> = advantages.iter().map(|&(share, advantage)| [advantage, share]).collect();
        atoms.sort_unstable_by(|left, right| left[0].total_cmp(&right[0]));
        let mut above = vec![[0.0_f64; 2]; atoms.len() + 1];
        for (index, &[advantage, share]) in atoms.iter().enumerate().rev() {
            above[index] = [above[index + 1][0] + share, above[index + 1][1] + share * advantage];
        }
        let rate = |values: &[f64], out: &mut [f64]| {
            for index in 0..values.len() {
                let previous = index.checked_sub(1).map_or(0.0, |at| values[at]);
                let marginal = values[index] - previous;
                let [mass, money] = above[atoms.partition_point(|atom| atom[0] <= marginal)];
                out[index] = lambda * (money - marginal * mass).max(0.0);
            }
        };
        let rk4 = |values: &[f64], h: f64, work: &mut dyn SolverWork| -> Result<Vec<f64>> {
            work.charge(size.saturating_mul(4 * search))?;
            let mut k1 = vec![0.0; size];
            let mut k2 = vec![0.0; size];
            let mut k3 = vec![0.0; size];
            let mut k4 = vec![0.0; size];
            rate(values, &mut k1);
            let step = |base: &[f64], slope: &[f64], scale: f64| base.iter().zip(slope)
                .map(|(base, slope)| base + scale * slope).collect::<Vec<_>>();
            rate(&step(values, &k1, h / 2.0), &mut k2);
            rate(&step(values, &k2, h / 2.0), &mut k3);
            rate(&step(values, &k3, h), &mut k4);
            Ok((0..size).map(|index| values[index] + h / 6.0
                * (k1[index] + 2.0 * k2[index] + 2.0 * k3[index] + k4[index])).collect())
        };
        let tolerance = f64::EPSILON.sqrt() * top;
        let (mut values, mut elapsed, mut error) = (vec![0.0; size], 0.0, 0.0);
        let mut step = tau.min(1.0 / lambda);
        while elapsed < tau {
            step = step.min(tau - elapsed);
            let full = rk4(&values, step, work)?;
            let half = rk4(&rk4(&values, step / 2.0, work)?, step / 2.0, work)?;
            let gap = full.iter().zip(&half).map(|(a, b)| (a - b).abs()).fold(0.0, f64::max);
            if gap > tolerance && step > tau * f64::EPSILON {
                step /= 2.0;
                continue;
            }
            values = half;
            elapsed += step;
            error += gap;
            if gap < tolerance / 32.0 { step *= 2.0; }
        }
        table.values = values;
        table.error = error;
        Ok(table)
    }

    pub(crate) fn cost(&self, n: u64, k: u64, work: &mut dyn SolverWork) -> Result<[f64; 2]> {
        if k == 0 { return Ok([0.0, 0.0]); }
        if k > n || k > 2 { return Err("a command spends more of a window than it has left".into()); }
        if self.top <= 0.0 || self.mean_upper == 0.0 { return Ok([0.0, 0.0]); }
        let mut remaining = n - k + 1;
        let mut tail = 1.0_f64;
        while remaining > 0 && tail > f64::EPSILON / 2.0 {
            let denominator = (remaining as f64).next_down();
            if denominator <= self.mean_upper {
                break;
            }
            work.charge(1)?;
            tail = (tail * (self.mean_upper / denominator).next_up()).next_up().min(tail);
            remaining -= 1;
        }
        if tail <= f64::EPSILON / 2.0 {
            work.charge(1)?;
            return Ok([0.0, (self.top * ((k as f64 * tail).next_up())).next_up()]);
        }
        let at = |count: u64| -> Result<f64> {
            if count == 0 { return Ok(0.0); }
            self.values.get(usize::try_from(count - 1).map_err(|_| "window quota overflow")?).copied()
                .ok_or_else(|| "window quota table does not cover the count".into())
        };
        let value = at(n)? - at(n - k)?;
        Ok([(value - 2.0 * self.error).max(0.0), value + 2.0 * self.error])
    }
}
