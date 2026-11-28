//! The one reward vector of a random step (final design §8.2):
//! Maker notional, self-financing economic wealth change, running risk and
//! resource consumption, each over the same step and as an enclosure.
use super::interval::Interval;
use crate::Result;
use serde::{Deserialize, Serialize};

/// Resource dimensions of `ValueVector::resources`, in order.
pub const RESOURCE_DIMENSIONS: &[&str] = &["venue_requests", "capital_money_seconds"];
pub const REQUESTS: usize = 0;
pub const CAPITAL_SECONDS: usize = 1;

/// A vector of enclosures: Maker notional (money), economic profit
/// (money), running risk (money²·s as integrated q²v) and the resources
/// of [`RESOURCE_DIMENSIONS`] in their own units.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValueVector {
    pub maker_notional: Interval,
    pub profit: Interval,
    pub running_risk: Interval,
    pub resources: Vec<Interval>,
}
impl ValueVector {
    /// Enclose a mixture whose branch probabilities sum to one. Probability
    /// intervals are conditional on the same market cell for every branch.
    pub fn conditional_mixture(branches: &[(Interval, Self)]) -> Result<Self> {
        let mut mass = Interval::point(0.0);
        let mut supported = Vec::new();
        for (probability, value) in branches {
            probability.validate()?;
            value.validate()?;
            if probability.lower < 0.0 || probability.upper > 1.0 {
                return Err("invalid conditional branch probability".into());
            }
            mass = mass.add(*probability)?;
            if probability.upper > 0.0 {
                supported.push((*probability, value));
            }
        }
        if !mass.contains(1.0) {
            return Err("conditional branch probabilities cannot sum to one".into());
        }
        if let [(_, value)] = supported.as_slice() {
            return Ok((**value).clone());
        }
        let unconstrained = supported.iter().all(|(p, _)| p.lower == 0.0 && p.upper == 1.0);
        if unconstrained {
            let mut values = supported.into_iter().map(|(_, value)| value);
            let first = values.next().ok_or("conditional mixture has no supported outcome")?;
            return values.try_fold(first.clone(), |range, value| range.hull(value));
        }
        let mut endpoints = Vec::with_capacity(supported.len());
        let mut suffix_mass = vec![0.0; supported.len()];
        let mut mix = |component: &dyn Fn(&Self) -> Interval| -> Result<Interval> {
            let support = supported.iter().map(|(_, value)| component(value))
                .reduce(Interval::hull).ok_or("conditional mixture has no supported outcome")?;
            if support.lower == support.upper {
                return Ok(support);
            }
            endpoints.clear();
            endpoints.extend(supported.iter().map(|(p, value)| (*p, component(value).lower)));
            let lower = minimum_mixture(&mut endpoints, &mut suffix_mass)?;
            endpoints.clear();
            endpoints.extend(supported.iter().map(|(p, value)| (*p, -component(value).upper)));
            let upper = -minimum_mixture(&mut endpoints, &mut suffix_mass)?;
            Interval::new(lower.max(support.lower), upper.min(support.upper))
        };
        Ok(Self {
            maker_notional: mix(&|value| value.maker_notional)?,
            profit: mix(&|value| value.profit)?,
            running_risk: mix(&|value| value.running_risk)?,
            resources: (0..RESOURCE_DIMENSIONS.len())
                .map(|index| mix(&|value| value.resources[index]))
                .collect::<Result<_>>()?,
        })
    }

    pub fn zero() -> Self {
        let zero = Interval::point(0.0);
        Self {
            maker_notional: zero,
            profit: zero,
            running_risk: zero,
            resources: vec![zero; RESOURCE_DIMENSIONS.len()],
        }
    }
    pub fn validate(&self) -> Result<()> {
        self.maker_notional.validate()?;
        self.profit.validate()?;
        self.running_risk.validate()?;
        if self.resources.len() != RESOURCE_DIMENSIONS.len() {
            return Err("value vector resource dimension mismatch".into());
        }
        for resource in &self.resources {
            resource.validate()?;
        }
        Ok(())
    }
    fn combine(&self, other: &Self, op: fn(Interval, Interval) -> Result<Interval>) -> Result<Self> {
        self.validate()?;
        other.validate()?;
        Ok(Self {
            maker_notional: op(self.maker_notional, other.maker_notional)?,
            profit: op(self.profit, other.profit)?,
            running_risk: op(self.running_risk, other.running_risk)?,
            resources: self
                .resources
                .iter()
                .zip(&other.resources)
                .map(|(&a, &b)| op(a, b))
                .collect::<Result<_>>()?,
        })
    }
    pub fn add(&self, other: &Self) -> Result<Self> {
        self.combine(other, Interval::add)
    }
    pub fn sub(&self, other: &Self) -> Result<Self> {
        self.combine(other, Interval::sub)
    }
    pub fn scale(&self, factor: Interval) -> Result<Self> {
        self.validate()?;
        Ok(Self {
            maker_notional: self.maker_notional.mul(factor)?,
            profit: self.profit.mul(factor)?,
            running_risk: self.running_risk.mul(factor)?,
            resources: self
                .resources
                .iter()
                .map(|value| value.mul(factor))
                .collect::<Result<_>>()?,
        })
    }
    /// The componentwise hull of two enclosures.
    pub fn hull(&self, other: &Self) -> Result<Self> {
        self.validate()?;
        other.validate()?;
        Ok(Self {
            maker_notional: self.maker_notional.hull(other.maker_notional),
            profit: self.profit.hull(other.profit),
            running_risk: self.running_risk.hull(other.running_risk),
            resources: self
                .resources
                .iter()
                .zip(&other.resources)
                .map(|(&a, &b)| a.hull(b))
                .collect(),
        })
    }
    /// Midpoints, for the Learner's point-valued linear algebra.
    pub fn midpoints(&self) -> [f64; 3 + RESOURCE_DIMENSIONS.len()] {
        let mut out = [0.0; 3 + RESOURCE_DIMENSIONS.len()];
        out[0] = self.maker_notional.midpoint();
        out[1] = self.profit.midpoint();
        out[2] = self.running_risk.midpoint();
        for (slot, resource) in out[3..].iter_mut().zip(&self.resources) {
            *slot = resource.midpoint();
        }
        out
    }
    /// Half-widths, in the same order as `midpoints`.
    pub fn half_widths(&self) -> [f64; 3 + RESOURCE_DIMENSIONS.len()] {
        let mut out = [0.0; 3 + RESOURCE_DIMENSIONS.len()];
        out[0] = 0.5 * self.maker_notional.width();
        out[1] = 0.5 * self.profit.width();
        out[2] = 0.5 * self.running_risk.width();
        for (slot, resource) in out[3..].iter_mut().zip(&self.resources) {
            *slot = 0.5 * resource.width();
        }
        out
    }
    /// An enclosure from midpoints and half-widths (the inverse of the two
    /// above, used when a solved point value is widened by its error).
    pub fn from_midpoints(mid: &[f64], half: &[f64]) -> Result<Self> {
        if mid.len() != 3 + RESOURCE_DIMENSIONS.len() || half.len() != mid.len() {
            return Err("value vector dimension mismatch".into());
        }
        let interval = |i: usize| -> Result<Interval> {
            if !half[i].is_finite() || half[i] < 0.0 {
                return Err("invalid value half-width".into());
            }
            Interval::new(mid[i] - half[i], mid[i] + half[i])
        };
        Ok(Self {
            maker_notional: interval(0)?,
            profit: interval(1)?,
            running_risk: interval(2)?,
            resources: (3..mid.len()).map(interval).collect::<Result<_>>()?,
        })
    }
}

/// For sorted endpoints, the minimum allocates as much mass as feasible
/// to every prefix. Summation by parts expresses the expectation via those
/// prefix masses, so each rounding error can be directed outwards.
fn minimum_mixture(
    endpoints: &mut [(Interval, f64)],
    suffix_mass: &mut [f64],
) -> Result<f64> {
    endpoints.sort_unstable_by(|a, b| a.1.total_cmp(&b.1));
    let mut mandatory = Interval::point(0.0);
    for ((probability, _), suffix) in endpoints.iter().zip(suffix_mass.iter_mut()).rev() {
        *suffix = mandatory.lower;
        mandatory = mandatory.add(Interval::point(probability.lower))?;
    }
    let mut capacity = Interval::point(0.0);
    let mut minimum = Interval::point(endpoints.last().ok_or("empty mixture")?.1);
    for (index, adjacent) in endpoints.windows(2).enumerate() {
        let [(probability, left), (_, right)] = adjacent else {
            return Err("invalid mixture endpoint window".into());
        };
        capacity = capacity.add(Interval::point(probability.upper))?;
        let available = Interval::point(1.0).sub(Interval::point(suffix_mass[index]))?;
        let mass = capacity.upper.min(available.upper).clamp(0.0, 1.0);
        let gap = Interval::point(*right).sub(Interval::point(*left))?;
        minimum = minimum.sub(gap.scale(mass)?)?;
    }
    Ok(minimum.lower)
}

/// Risk and resource shadow prices used by the operating constraint contract.
/// Net profit is always scored at unit weight.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatingConstraints {
    pub running_risk: f64,
    pub resources: Vec<f64>,
}
impl OperatingConstraints {
    pub fn validate(&self) -> Result<()> {
        if self.resources.len() != RESOURCE_DIMENSIONS.len()
            || [self.running_risk]
                .iter()
                .chain(&self.resources)
                .any(|&weight| !weight.is_finite() || weight < 0.0)
        {
            return Err("invalid operating constraints".into());
        }
        Ok(())
    }
    /// The profit-first value `Π − μR − ν·c`.
    pub fn score(&self, value: &ValueVector) -> Result<Interval> {
        self.validate()?;
        value.validate()?;
        let mut score = value
            .profit
            .sub(value.running_risk.scale(self.running_risk)?)?;
        for (&weight, &cost) in self.resources.iter().zip(&value.resources) {
            score = score.sub(cost.scale(weight)?)?;
        }
        Ok(score)
    }
    /// The same profit-first scalarization of a point vector.
    pub fn score_point(&self, point: &[f64]) -> f64 {
        let mut score = point[1] - self.running_risk * point[2];
        for (weight, cost) in self.resources.iter().zip(&point[3..]) {
            score -= weight * cost;
        }
        score
    }

    pub(super) fn score_error(&self, half_widths: &[f64; 3 + RESOURCE_DIMENSIONS.len()]) -> f64 {
        half_widths[1]
            + self.running_risk * half_widths[2]
            + self.resources.iter().zip(&half_widths[3..])
                .map(|(weight, width)| weight * width)
                .sum::<f64>()
    }
}
