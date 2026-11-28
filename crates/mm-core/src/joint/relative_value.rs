//! One-step Semi-Markov value for a fixed continuation policy.
use super::qvi::cell_enclosure::Interval;
use crate::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValueVector {
    pub maker_notional: Interval,
    pub profit: Interval,
    pub running_risk: Interval,
    pub resources: Vec<Interval>,
}

/// Immutable economic inputs published by Learner and consumed against the
/// Trader's current authoritative facts. It contains no order decision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlSnapshot {
    pub schema_version: u32,
    pub model_version: String,
    pub market_model_sha256: String,
    pub execution_model_sha256: String,
    pub published_at_ns: u64,
    pub valid_until_ns: u64,
    /// Coordinates are in the release's declared order and units.
    pub valid_domain: Vec<Interval>,
    /// Monotone evidence watermarks and component versions used to derive the
    /// snapshot. The transport identity is checked separately by its caller.
    pub dependencies: BTreeMap<String, String>,
    pub relative_continuation: ValueVector,
    pub terminal_correction: ValueVector,
    pub multipliers: OperatingMultipliers,
    pub calibration: CalibrationEvidence,
    pub eligibility: OperatingEligibility,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CalibrationEvidence {
    pub scope_sha256: String,
    pub report_sha256: String,
    pub error: Interval,
}

impl ControlSnapshot {
    pub fn validate(&self) -> Result<()> {
        let hash_is_valid = |hash: &str| {
            hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
        };
        if self.schema_version != 1
            || self.model_version.is_empty()
            || !hash_is_valid(&self.market_model_sha256)
            || !hash_is_valid(&self.execution_model_sha256)
            || !hash_is_valid(&self.calibration.scope_sha256)
            || !hash_is_valid(&self.calibration.report_sha256)
            || self.valid_until_ns <= self.published_at_ns
            || self.valid_domain.is_empty()
            || self.dependencies.is_empty()
            || self.dependencies.iter().any(|(name, value)| name.is_empty() || value.is_empty())
        {
            return Err("invalid control snapshot identity or validity".into());
        }
        self.calibration.error.validate()?;
        self.relative_continuation.validate()?;
        self.terminal_correction.validate()?;
        self.relative_continuation.combine(
            &self.terminal_correction,
            Interval::add,
        )?;
        self.multipliers.score(&self.relative_continuation)?;
        for coordinate in &self.valid_domain {
            coordinate.validate()?;
        }
        Ok(())
    }

    pub fn covers(&self, now_ns: u64, coordinates: &[f64]) -> Result<bool> {
        self.validate()?;
        if now_ns < self.published_at_ns || now_ns >= self.valid_until_ns
            || coordinates.len() != self.valid_domain.len()
            || coordinates.iter().any(|value| !value.is_finite())
        {
            return Ok(false);
        }
        Ok(coordinates.iter().zip(&self.valid_domain).all(|(&value, bound)| {
            bound.lower <= value && value <= bound.upper
        }))
    }

    pub fn evaluate_step(
        &self,
        now_ns: u64,
        coordinates: &[f64],
        current: ContinuationAtState<'_>,
        rate: &ValueVector,
        outcomes: &[StepOutcome<'_>],
    ) -> Result<Option<Interval>> {
        if !self.covers(now_ns, coordinates)? || !self.eligibility.allows_economic_action() {
            return Ok(None);
        }
        let value = evaluate(current, rate, outcomes)?;
        Ok(Some(
            self.multipliers
                .score(&value)?
                .add(self.calibration.error)?,
        ))
    }
}

impl ValueVector {
    fn validate(&self) -> Result<()> {
        self.maker_notional.validate()?;
        self.profit.validate()?;
        self.running_risk.validate()?;
        for resource in &self.resources {
            resource.validate()?;
        }
        Ok(())
    }

    fn zero(resources: usize) -> Self {
        let zero = Interval::point(0.0);
        Self {
            maker_notional: zero,
            profit: zero,
            running_risk: zero,
            resources: vec![zero; resources],
        }
    }

    fn combine(
        &self,
        other: &Self,
        op: fn(Interval, Interval) -> Result<Interval>,
    ) -> Result<Self> {
        if self.resources.len() != other.resources.len() {
            return Err("relative value resource dimension mismatch".into());
        }
        Ok(Self {
            maker_notional: op(self.maker_notional, other.maker_notional)?,
            profit: op(self.profit, other.profit)?,
            running_risk: op(self.running_risk, other.running_risk)?,
            resources: self.resources.iter().zip(&other.resources)
                .map(|(&a, &b)| op(a, b))
                .collect::<Result<_>>()?,
        })
    }

    fn scale(&self, factor: Interval) -> Result<Self> {
        Ok(Self {
            maker_notional: self.maker_notional.mul(factor)?,
            profit: self.profit.mul(factor)?,
            running_risk: self.running_risk.mul(factor)?,
            resources: self.resources.iter().map(|value| value.mul(factor))
                .collect::<Result<_>>()?,
        })
    }
}

pub struct ContinuationAtState<'a> {
    pub relative: &'a ValueVector,
    pub terminal_correction: &'a ValueVector,
}

impl ContinuationAtState<'_> {
    fn total(&self) -> Result<ValueVector> {
        self.relative.combine(self.terminal_correction, Interval::add)
    }
}

pub struct StepOutcome<'a> {
    pub probability: Interval,
    pub elapsed_seconds: Interval,
    pub reward: &'a ValueVector,
    pub successor: ContinuationAtState<'a>,
}

/// The kernel must enclose the full probability law. Any omitted mass needs
/// an explicit outcome with valid duration, reward and continuation bounds.
pub fn evaluate(
    current: ContinuationAtState<'_>,
    rate: &ValueVector,
    outcomes: &[StepOutcome<'_>],
) -> Result<ValueVector> {
    rate.validate()?;
    let current = current.total()?;
    let mut mass = Interval::point(0.0);
    let mut value = ValueVector::zero(current.resources.len());
    for outcome in outcomes {
        outcome.reward.validate()?;
        let successor = outcome.successor.total()?;
        if successor.resources.len() != current.resources.len()
            || outcome.reward.resources.len() != current.resources.len()
        {
            return Err("relative value outcome resource dimension mismatch".into());
        }
        let probability = outcome.probability;
        probability.validate()?;
        outcome.elapsed_seconds.validate()?;
        if probability.lower < 0.0 || probability.upper > 1.0
            || outcome.elapsed_seconds.lower < 0.0
        {
            return Err("invalid relative value probability or duration".into());
        }
        let continuation = successor.combine(&current, Interval::sub)?;
        let elapsed_rate = rate.scale(outcome.elapsed_seconds)?;
        let step = outcome.reward.combine(&elapsed_rate, Interval::sub)?
            .combine(&continuation, Interval::add)?;
        value = value.combine(&step.scale(probability)?, Interval::add)?;
        mass = mass.add(probability)?;
    }
    if mass.lower > 1.0 || mass.upper < 1.0 {
        return Err("relative value row does not enclose unit probability".into());
    }
    Ok(value)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatingMultipliers {
    pub profit: f64,
    pub running_risk: f64,
    pub resources: Vec<f64>,
}

impl OperatingMultipliers {
    pub fn score(&self, value: &ValueVector) -> Result<Interval> {
        if self.resources.len() != value.resources.len()
            || [self.profit, self.running_risk].iter().chain(&self.resources)
                .any(|&weight| !weight.is_finite() || weight < 0.0)
        {
            return Err("invalid operating multipliers".into());
        }
        let mut score = value.maker_notional
            .add(value.profit.mul(Interval::point(self.profit))?)?
            .sub(value.running_risk.mul(Interval::point(self.running_risk))?)?;
        for (&weight, &cost) in self.resources.iter().zip(&value.resources) {
            score = score.sub(cost.mul(Interval::point(weight))?)?;
        }
        Ok(score)
    }
}

/// Model and operating evidence. The sender must check hard safety independently.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatingEligibility {
    pub statistical_scope_valid: bool,
    pub operating_budget_valid: bool,
    pub model_risk_valid: bool,
    pub snapshot_valid: bool,
}

impl OperatingEligibility {
    pub fn allows_economic_action(self) -> bool {
        self.statistical_scope_valid
            && self.operating_budget_valid
            && self.model_risk_valid
            && self.snapshot_valid
    }
}
