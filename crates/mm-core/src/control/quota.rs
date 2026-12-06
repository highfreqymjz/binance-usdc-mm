//! Shared, outward-bounded request-quota continuation reads.
//!
//! The reference opportunity law defines a compound Poisson admission model.
//! Its continuation is published only for one fixed window whose command
//! costs agree. Other window systems remain unvalued until their joint quota
//! state and opportunity types are represented.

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
    fn publish(
        atoms: &[(Interval, f64)],
        rate: Interval,
        top: f64,
        horizon_ms: u64,
        capacity: u64,
        work: &mut dyn SolverWork,
    ) -> Result<Option<Self>> {
        if top == 0.0 || horizon_ms == 0 || capacity == 0 {
            return Ok(None);
        }
        let Some(width) = usize::try_from(capacity)
            .ok()
            .and_then(|capacity| capacity.checked_add(1))
        else {
            return Ok(None);
        };
        let step_ms = horizon_ms.div_ceil(64);
        let panels = horizon_ms.div_ceil(step_ms) as usize;
        let step = Interval::from_integer(i128::from(step_ms))
            .div_positive(Interval::point(1000.0))?;
        let intensity = rate.mul(step)?;
        let Some(cells) = panels
            .checked_add(1)
            .and_then(|rows| rows.checked_mul(width))
        else {
            return Ok(None);
        };
        let Some(operations) = cells
            .checked_mul(atoms.len())
            .and_then(|count| count.checked_mul(2))
        else {
            return Ok(None);
        };
        if intensity.upper > 1.0 || operations > work.remaining() {
            return Ok(None);
        }
        work.charge(operations)?;
        reserve_solver_items::<Interval>(work, cells)?;
        super::performance::note(super::performance::Operation::QuotaIntegration);
        // The Euler map is monotone and nonexpansive in max norm when hλ≤1.
        // Along the exact solution |W'|≤λ·top and the vector field is
        // 2λ-Lipschitz, so a panel's local defect is at most (hλ)²·top.
        let panel_error = intensity.square()?.mul(Interval::point(top))?.upper;
        let atoms = atoms
            .iter()
            .map(|&(rate, value)| Ok((step.mul(rate)?, value)))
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
        if self.width == 0 || self.values.len() % self.width != 0 || n >= self.width as u64 {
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
                let width = usize::try_from(profile.capacity / cost)
                    .ok()
                    .and_then(|capacity| capacity.checked_add(1))
                    .ok_or("request quota trajectory capacity overflow")?;
                let step_ms = profile.duration_ms.div_ceil(64);
                let panels = usize::try_from(profile.duration_ms.div_ceil(step_ms))
                    .map_err(|_| "request quota trajectory panel count overflow")?;
                let expected_cells = panels
                    .checked_add(1)
                    .and_then(|rows| rows.checked_mul(width))
                    .ok_or("request quota trajectory size overflow")?;
                let step = Interval::from_integer(i128::from(step_ms))
                    .div_positive(Interval::point(1000.0))?;
                let intensity = expected_rate.mul(step)?;
                let minimum_error = intensity.square()?.mul(Interval::point(expected_top))?.upper;
                if width < 2 || trajectory.width != width || trajectory.step_ms != step_ms
                    || trajectory.values.len() != expected_cells
                    || intensity.upper > 1.0
                    || !(trajectory.panel_error.is_finite() && trajectory.panel_error >= minimum_error)
                    || trajectory.values.iter().any(|cell| {
                        !cell.lower.is_finite()
                            || !cell.upper.is_finite()
                            || cell.lower < 0.0
                            || cell.upper < cell.lower
                    })
                    || trajectory.values[..width]
                        .iter()
                        .chain(trajectory.values.iter().step_by(width))
                        .any(|&cell| cell != Interval::point(0.0))
                {
                    return Err("invalid published quota trajectory".into());
                }
            }
        }
        Ok(())
    }

    /// The opportunity cost of consuming `count` requests from the actual
    /// current window, as `W(n, τ) - W(n-count, τ)`. The returned interval
    /// encloses the published continuation difference. Multiple or
    /// mixed-cost windows are hard-checked here but remain economically
    /// unvalued until a joint continuation is available.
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
            if cost > 0 {
                let available = window.state.remaining / cost;
                let count_before = available.checked_sub(spent)
                    .ok_or("a plan spends more of a window than it has left")?;
                if count > count_before {
                    return Err("a plan spends more of a window than it has left".into());
                }
            }
        }
        if opportunity.maximum_positive_value == 0.0 || opportunity.positive_rate.upper == 0.0 {
            return Ok([0.0, 0.0]);
        }
        let (_, unit_cost) = unit_window(&self.windows)
            .ok_or("Unknown: request opportunity value requires one shared fixed window")?;
        let window = windows.first().ok_or("missing current request quota window")?;
        let cost = window.costs[operation_index];
        if cost == 0 || cost != unit_cost {
            return Err("request opportunity value has no matching command cost".into());
        }
        let available = window.state.remaining / cost;
        let count_before = available.checked_sub(spent)
            .ok_or("a plan spends more of a window than it has left")?;
        let trajectory = opportunity.trajectory.as_ref()
            .ok_or("Unknown: request opportunity continuation was not published")?;
        let before = trajectory.at(count_before, window.state.to_reset_ms)?
            .ok_or("Unknown: request quota state is outside the published continuation")?;
        let after = trajectory.at(count_before - count, window.state.to_reset_ms)?
            .ok_or("Unknown: request quota state is outside the published continuation")?;
        let difference = before.sub(after)?.max(Interval::point(0.0));
        Ok([difference.lower, difference.upper])
    }
}
