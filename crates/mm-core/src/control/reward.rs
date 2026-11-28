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

/// The dual prices of the operating authorization (final design §8.3):
/// Maker notional is the objective, profit enters with weight λ, running
/// risk with −μ and each resource with −ν. All fixed for one evaluation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatingMultipliers {
    pub profit: f64,
    pub running_risk: f64,
    pub resources: Vec<f64>,
}
impl OperatingMultipliers {
    pub fn validate(&self) -> Result<()> {
        if self.resources.len() != RESOURCE_DIMENSIONS.len()
            || [self.profit, self.running_risk]
                .iter()
                .chain(&self.resources)
                .any(|&weight| !weight.is_finite() || weight < 0.0)
        {
            return Err("invalid operating multipliers".into());
        }
        Ok(())
    }
    /// The scalarized value `V + λΠ − μR − ν·c`.
    pub fn score(&self, value: &ValueVector) -> Result<Interval> {
        self.validate()?;
        value.validate()?;
        let mut score = value
            .maker_notional
            .add(value.profit.scale(self.profit)?)?
            .sub(value.running_risk.scale(self.running_risk)?)?;
        for (&weight, &cost) in self.resources.iter().zip(&value.resources) {
            score = score.sub(cost.scale(weight)?)?;
        }
        Ok(score)
    }
    /// The same scalarization of a point vector in `ValueVector::midpoints` order.
    pub fn score_point(&self, point: &[f64]) -> f64 {
        let mut score = point[0] + self.profit * point[1] - self.running_risk * point[2];
        for (weight, cost) in self.resources.iter().zip(&point[3..]) {
            score -= weight * cost;
        }
        score
    }
}
