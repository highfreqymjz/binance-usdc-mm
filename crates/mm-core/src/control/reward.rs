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
        validate_mixture_mass(branches)?;
        for (_, value) in branches {
            value.validate()?;
        }
        let mut endpoints = Vec::with_capacity(branches.len());
        let mut suffix_mass = vec![0.0; branches.len()];
        let mut mix = |component: &dyn Fn(&Self) -> Interval| {
            mixture_component(branches, component, &mut endpoints, &mut suffix_mass)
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
}

pub(super) fn conditional_interval_mixture(branches: &[(Interval, Interval)]) -> Result<Interval> {
    validate_mixture_mass(branches)?;
    for (_, value) in branches {
        value.validate()?;
    }
    mixture_component(branches, |value| *value, &mut Vec::with_capacity(branches.len()),
        &mut vec![0.0; branches.len()])
}

fn validate_mixture_mass<T>(branches: &[(Interval, T)]) -> Result<()> {
    let mut mass = Interval::point(0.0);
    for (probability, _) in branches {
        probability.validate()?;
        if probability.lower < 0.0 || probability.upper > 1.0 {
            return Err("invalid conditional branch probability".into());
        }
        mass = mass.add(*probability)?;
    }
    if !mass.contains(1.0) {
        return Err("conditional branch probabilities cannot sum to one".into());
    }
    Ok(())
}

fn mixture_component<T>(
    branches: &[(Interval, T)],
    component: impl Fn(&T) -> Interval,
    endpoints: &mut Vec<(Interval, f64)>,
    suffix_mass: &mut [f64],
) -> Result<Interval> {
    let supported = || branches.iter().filter(|(probability, _)| probability.upper > 0.0);
    let support = supported().map(|(_, value)| component(value)).reduce(Interval::hull)
        .ok_or("conditional mixture has no supported outcome")?;
    if support.lower == support.upper || supported().count() == 1 {
        return Ok(support);
    }
    endpoints.clear();
    endpoints.extend(supported().map(|(p, value)| (*p, component(value).lower)));
    let lower = minimum_mixture(endpoints, suffix_mass)?;
    endpoints.clear();
    endpoints.extend(supported().map(|(p, value)| (*p, -component(value).upper)));
    let upper = -minimum_mixture(endpoints, suffix_mass)?;
    Interval::new(lower.max(support.lower), upper.min(support.upper))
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
}
