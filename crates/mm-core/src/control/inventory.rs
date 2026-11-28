use super::interval::Interval;
use super::reward::ValueVector;
use crate::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InventoryJump {
    pub target_lots: i64,
    pub rate_per_second: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InventoryState {
    pub lots: i64,
    pub jumps: Vec<InventoryJump>,
    pub rate: ValueVector,
    pub disposal: ValueVector,
}

/// Evidence for a frozen reference policy on the reachable inventory lattice.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InventoryPolicy {
    pub states: Vec<InventoryState>,
    pub maximum_step_seconds: f64,
    pub poisson_tail_tolerance: f64,
    pub maximum_solver_work: usize,
    pub model_error: ValueVector,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InventoryValues {
    step: f64,
    horizon: f64,
    lots: Vec<i64>,
    bands: Vec<Vec<ValueVector>>,
}

impl InventoryPolicy {
    pub(super) fn validate(&self) -> Result<()> {
        self.model_error.validate()?;
        if self.states.is_empty()
            || !self.maximum_step_seconds.is_finite()
            || self.maximum_step_seconds <= 0.0
            || !(0.0 < self.poisson_tail_tolerance && self.poisson_tail_tolerance < 1.0)
            || self.maximum_solver_work == 0
            || self.states.windows(2).any(|pair| pair[0].lots >= pair[1].lots)
        {
            return Err("invalid inventory reference policy".into());
        }
        for state in &self.states {
            state.rate.validate()?;
            state.disposal.validate()?;
            for jump in &state.jumps {
                if !jump.rate_per_second.is_finite()
                    || jump.rate_per_second <= 0.0
                    || jump.target_lots == state.lots
                    || self.states.binary_search_by_key(&jump.target_lots, |row| row.lots).is_err()
                {
                    return Err("invalid inventory generator jump".into());
                }
            }
        }
        Ok(())
    }

    pub fn solve(&self, horizon: f64) -> Result<InventoryValues> {
        self.validate()?;
        if !horizon.is_finite() || horizon <= 0.0 {
            return Err("invalid inventory solver horizon".into());
        }
        let exit_rates = self.states.iter().map(|state| {
            Interval::sum(state.jumps.iter().map(|jump| Interval::point(jump.rate_per_second)))
        }).collect::<Result<Vec<_>>>()?;
        let intensity = exit_rates.iter().map(|rate| rate.upper).fold(0.0_f64, f64::max);
        let maximum_step = if intensity > 0.0 {
            self.maximum_step_seconds.min(intensity.recip())
        } else {
            self.maximum_step_seconds
        };
        let steps = (horizon / maximum_step).ceil().max(1.0) as usize;
        let stride = self.states.iter().try_fold(0usize, |sum, state| {
            sum.checked_add(1)?.checked_add(state.jumps.len())
        }).ok_or("inventory generator size overflow")?;
        let mut work = self.maximum_solver_work;
        let charge = |budget: &mut usize| -> Result<()> {
            *budget = budget.checked_sub(stride).ok_or("inventory solver budget exhausted")?;
            Ok(())
        };
        if steps > work / stride {
            return Err("inventory time lattice exceeds solver budget".into());
        }
        let step = horizon / steps as f64;
        if step <= 0.0 {
            return Err("inventory time step underflow".into());
        }
        let lots = self.states.iter().map(|state| state.lots).collect::<Vec<_>>();
        let mut values = self.states.iter().map(|state| state.disposal.clone()).collect::<Vec<_>>();
        let rates = self.states.iter().map(|state| state.rate.clone()).collect::<Vec<_>>();
        let zero = ValueVector::zero();
        let model_error = self.model_error.hull(&zero)?;
        let max_rate = rates.iter().try_fold(zero.clone(), |bound, rate| bound.hull(rate))?;
        let step_interval = Interval::point(step);
        let local_flow = Interval::new(0.0, step)?;
        let mut bands = Vec::with_capacity(steps);
        if intensity == 0.0 {
            for _ in 0..steps {
                charge(&mut work)?;
                let band = values.iter().zip(&rates).map(|(value, rate)| {
                    value.add(&rate.scale(local_flow)?)?.add(&model_error)
                }).collect::<Result<Vec<_>>>()?;
                bands.push(band);
                for (value, rate) in values.iter_mut().zip(&rates) {
                    *value = value.add(&rate.scale(step_interval)?)?;
                }
            }
            return Ok(InventoryValues { step, horizon, lots, bands });
        }
        let uniform_rate = Interval::point(intensity);
        let mut transitions = Vec::with_capacity(lots.len());
        for (index, state) in self.states.iter().enumerate() {
            let mut row = Vec::with_capacity(state.jumps.len() + 1);
            row.push((index, Interval::point(1.0)
                .sub(exit_rates[index].div_positive(uniform_rate)?)?.probability()?));
            for jump in &state.jumps {
                let target = lots.binary_search(&jump.target_lots)
                    .map_err(|_| "inventory jump left its state lattice")?;
                row.push((target, Interval::point(jump.rate_per_second)
                    .div_positive(uniform_rate)?.probability()?));
            }
            transitions.push(row);
        }
        let poisson_mean = step_interval.mul(uniform_rate)?;
        let no_events = Interval::point(0.0).sub(poisson_mean)?.exp()?.probability()?;
        let event_mass = Interval::point(1.0).sub(no_events)?.probability()?;
        for _ in 0..steps {
            charge(&mut work)?;
            let support = values.iter().try_fold(zero.clone(), |bound, value| bound.hull(value))?;
            let band = values.iter().map(|value| {
                value.add(&support.sub(value)?.scale(Interval::new(0.0, event_mass.upper)?)?)?
                    .add(&max_rate.scale(local_flow)?)?
                    .add(&model_error)
            }).collect::<Result<Vec<_>>>()?;
            bands.push(band);

            // Uniformize the augmented affine system with top block [L, rate].
            // After k jumps the affine contribution is bounded by k*rate/intensity.
            let flow = rates.iter().map(|rate| {
                rate.scale(Interval::point(1.0).div_positive(uniform_rate)?)
            }).collect::<Result<Vec<_>>>()?;
            let mut term = values;
            let mut weight = no_events;
            let mut total = term.iter().map(|value| value.scale(weight)).collect::<Result<Vec<_>>>()?;
            let mut mass = weight;
            let mut k = 0usize;
            loop {
                let tail = Interval::point(1.0).sub(mass)?.probability()?;
                let first_moment_tail = if k == 0 {
                    poisson_mean
                } else {
                    poisson_mean.mul(tail.add(weight)?.probability()?)?
                };
                if tail.upper <= self.poisson_tail_tolerance
                    && first_moment_tail.upper <= self.poisson_tail_tolerance
                {
                    let remaining = support.scale(Interval::new(0.0, tail.upper)?)?.add(
                        &max_rate.scale(Interval::new(0.0, first_moment_tail.upper)?
                            .div_positive(uniform_rate)?)?
                    )?;
                    values = total.into_iter().map(|value| value.add(&remaining))
                        .collect::<Result<Vec<_>>>()?;
                    break;
                }
                charge(&mut work)?;
                k += 1;
                weight = weight.mul(poisson_mean)?
                    .div_positive(Interval::point(k as f64))?.probability()?;
                term = transitions.iter().zip(&flow).map(|(row, flow)| {
                    row.iter().try_fold(flow.clone(), |value, &(target, probability)| {
                        value.add(&term[target].scale(probability)?)
                    })
                }).collect::<Result<Vec<_>>>()?;
                for (value, next) in total.iter_mut().zip(&term) {
                    *value = value.add(&next.scale(weight)?)?;
                }
                mass = mass.add(weight)?;
            }
        }
        Ok(InventoryValues { step, horizon, lots, bands })
    }
}

impl InventoryValues {
    pub(super) fn validate(&self, policy: &InventoryPolicy, horizon: f64) -> Result<()> {
        if self.horizon != horizon || !self.step.is_finite() || self.step <= 0.0
            || !self.lots.iter().copied().eq(policy.states.iter().map(|state| state.lots))
            || self.bands.is_empty()
            || self.bands.iter().any(|band| band.len() != self.lots.len())
        {
            return Err("invalid published inventory values".into());
        }
        for value in self.bands.iter().flatten() {
            value.validate()?;
        }
        Ok(())
    }

    pub(super) fn evaluate(&self, lots: i64, remaining: Interval) -> Result<ValueVector> {
        remaining.validate()?;
        if remaining.lower < 0.0 || remaining.upper > self.horizon {
            return Err("Unknown: remaining time outside inventory value coverage".into());
        }
        let index = self.lots.binary_search(&lots)
            .map_err(|_| "Unknown: inventory outside the reference policy lattice")?;
        let band = |time: f64| ((time / self.step) as usize).min(self.bands.len() - 1);
        let first = band(remaining.lower);
        let last = band(remaining.upper);
        self.bands[first + 1..=last].iter().try_fold(self.bands[first][index].clone(), |value, band| {
            value.hull(&band[index])
        })
    }
}
