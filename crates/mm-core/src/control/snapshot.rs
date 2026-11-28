//! The immutable `ControlSnapshot` the Learner publishes and the Trader
//! consumes (final design §11, §14.2): the reduced state space, the vector
//! gain and relative value of one fixed continuation policy, its terminal
//! correction near the authorization end, the constraints, the calibration
//! evidence and the eligibility. It contains no order decision.
use super::interval::Interval;
use super::model::{Watermark, is_sha256};
use super::reward::{OperatingConstraints, RESOURCE_DIMENSIONS, ValueVector};
use super::space::StateSpace;
use crate::Result;
use serde::{Deserialize, Serialize};

pub const SNAPSHOT_SCHEMA_VERSION: u32 = 9;
/// Components of a value point: notional, profit, risk, resources.
pub const COMPONENTS: usize = 3 + RESOURCE_DIMENSIONS.len();

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CalibrationEvidence {
    /// Largest remaining residual of the vector relative-value equation,
    /// per component, in the component's unit.
    pub residual: [f64; COMPONENTS],
    /// Half-widths added to every value interpolated between grid points.
    pub interpolation_half_widths: [f64; COMPONENTS],
    /// Real observations behind the market representatives, in total and as
    /// the number of market bins that have any.
    pub coverage_observations: u64,
    pub market_bins_observed: usize,
    /// Policy-improvement rounds the solve ran and whether it converged.
    pub improvements: usize,
    pub converged: bool,
    /// Error amplification of the anchored relative-value system (final
    /// design §9): ‖h − ĥ‖∞ ≤ amplification · ‖residual‖∞, where the
    /// amplification is the largest expected number of steps to the
    /// reference state under the continuation policy.
    pub error_amplification: f64,
    /// The reference state is reached from every state (one recurrent class).
    pub reference_reachable: bool,
    /// Expected seconds from the most extreme inventory to a flat state
    /// under the continuation policy; None when flat is not reached.
    pub inventory_exit_seconds: Option<f64>,
    pub notes: Vec<String>,
}
impl CalibrationEvidence {
    fn validate(&self) -> Result<()> {
        if self
            .residual
            .iter()
            .chain(&self.interpolation_half_widths)
            .any(|v| !v.is_finite() || *v < 0.0)
            || !(self.error_amplification.is_finite() && self.error_amplification >= 0.0)
            || self
                .inventory_exit_seconds
                .is_some_and(|t| !t.is_finite() || t < 0.0)
        {
            return Err("invalid calibration evidence".into());
        }
        Ok(())
    }
}

/// Model and operating evidence. The sender checks hard safety independently.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatingEligibility {
    /// The market and execution laws are within their qualified scope.
    pub statistical_scope_valid: bool,
    /// The operating authorization's portfolio constraints hold on the
    /// evidence window the constraints were updated on.
    pub operating_budget_valid: bool,
    /// The applicable operating risk evidence satisfies the authorization.
    pub model_risk_valid: bool,
    pub operating_risk_status: crate::risk::OperatingRiskStatus,
    /// The solve converged within its residual budget and has usable
    /// continuation support. Each evaluation checks its own successor states.
    pub snapshot_valid: bool,
    /// The evidence proves the legal policy domain cannot satisfy an
    /// operating constraint: `OperatingConstraintInfeasible`, final design §9.
    pub constraint_infeasible: bool,
}
impl OperatingEligibility {
    pub fn allows_economic_action(self) -> bool {
        self.statistical_scope_valid
            && self.operating_budget_valid
            && self.model_risk_valid
            && self.snapshot_valid
            && !self.constraint_infeasible
    }
    pub fn refusal(self) -> Option<&'static str> {
        if !self.statistical_scope_valid {
            Some("statistical scope invalid")
        } else if self.constraint_infeasible {
            Some("OperatingConstraintInfeasible")
        } else if !self.operating_budget_valid {
            Some("operating budget constraint failed")
        } else if !self.model_risk_valid {
            self.operating_risk_status.refusal().or(Some("operating risk evidence is unqualified"))
        } else if !self.snapshot_valid {
            Some("relative value solve did not converge")
        } else {
            None
        }
    }
}

/// A table of value points with half-widths, flat: `[state][component]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValueTable {
    pub midpoints: Vec<f64>,
    pub half_widths: Vec<f64>,
}
impl ValueTable {
    pub fn new(points: &[[f64; COMPONENTS]], half_widths: &[[f64; COMPONENTS]]) -> Result<Self> {
        if points.len() != half_widths.len() {
            return Err("value table dimension mismatch".into());
        }
        Ok(Self {
            midpoints: points.iter().flatten().copied().collect(),
            half_widths: half_widths.iter().flatten().copied().collect(),
        })
    }
    pub fn len(&self) -> usize {
        self.midpoints.len() / COMPONENTS
    }
    pub fn is_empty(&self) -> bool {
        self.midpoints.is_empty()
    }
    fn validate(&self, expected: usize) -> Result<()> {
        if self.midpoints.len() != expected * COMPONENTS
            || self.half_widths.len() != self.midpoints.len()
            || self.midpoints.iter().any(|v| !v.is_finite())
            || self.half_widths.iter().any(|v| !v.is_finite() || *v < 0.0)
        {
            return Err("invalid value table".into());
        }
        Ok(())
    }
    pub fn point(&self, index: usize) -> [f64; COMPONENTS] {
        let mut out = [0.0; COMPONENTS];
        out.copy_from_slice(&self.midpoints[index * COMPONENTS..(index + 1) * COMPONENTS]);
        out
    }
    pub fn half(&self, index: usize) -> [f64; COMPONENTS] {
        let mut out = [0.0; COMPONENTS];
        out.copy_from_slice(&self.half_widths[index * COMPONENTS..(index + 1) * COMPONENTS]);
        out
    }
    pub fn value(&self, index: usize) -> Result<ValueVector> {
        ValueVector::from_midpoints(&self.point(index), &self.half(index))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlSnapshot {
    /// The identity, computed once per value (never serialized).
    #[serde(skip)]
    pub sha256_cache: std::sync::OnceLock<String>,
    pub schema_version: u32,
    pub model_sha256: String,
    /// Fingerprint of the operating authorization the risk and resource
    /// eligibility were judged against.
    pub authorization_sha256: String,
    pub published_at_ns: u64,
    pub valid_until_ns: u64,
    /// The authorization end T the terminal correction is anchored on.
    pub expires_ns: u64,
    pub evidence_through: Watermark,
    pub space: StateSpace,
    /// Vector average reward per second of the continuation policy.
    pub gain: ValueVector,
    /// Relative value h^π per reduced state.
    pub relative: ValueTable,
    /// Terminal correction b_T or finite-horizon value by remaining-time
    /// layer and full reduced-state index, including both queue classes.
    pub terminal: Vec<ValueTable>,
    /// Sorted state indices with unsupported continuation, by time layer.
    pub terminal_unknown: Vec<Vec<usize>>,
    /// The continuation action chosen at each state, as an index into the
    /// Learner's abstract action set (audit only; the Trader generates its
    /// own legal candidates).
    pub policy: Vec<u8>,
    pub policy_sha256: String,
    pub constraints: OperatingConstraints,
    pub calibration: CalibrationEvidence,
    pub eligibility: OperatingEligibility,
}

impl PartialEq for ControlSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.sha256().ok() == other.sha256().ok()
    }
}
impl ControlSnapshot {
    pub fn validate(&self) -> Result<()> {
        self.require_current_schema()?;
        if !is_sha256(&self.model_sha256)
            || !is_sha256(&self.authorization_sha256)
            || !is_sha256(&self.policy_sha256)
            || self.valid_until_ns <= self.published_at_ns
            || self.expires_ns <= self.published_at_ns
        {
            return Err("invalid control snapshot identity or validity".into());
        }
        if self.eligibility.model_risk_valid != self.eligibility.operating_risk_status.refusal().is_none()
        {
            return Err("control snapshot risk eligibility disagrees with its evidence".into());
        }
        self.evidence_through.validate()?;
        self.space.validate()?;
        self.gain.validate()?;
        let states = self.space.count();
        self.relative.validate(states)?;
        if self.terminal.len() != self.space.terminal_grid_seconds.len() {
            return Err("terminal correction does not cover the time grid".into());
        }
        for table in &self.terminal {
            table.validate(states)?;
        }
        if self.terminal_unknown.len() != self.terminal.len()
            || self.terminal_unknown.iter().any(|unknown| {
                unknown.last().is_some_and(|&index| index >= states)
                    || unknown.windows(2).any(|pair| pair[0] >= pair[1])
            })
            || !self.calibration.converged
            || !self.calibration.reference_reachable
            || self.terminal_unknown.iter().skip(1).all(|unknown| unknown.len() == states)
        {
            return Err("invalid relative-value or terminal continuation support".into());
        }
        if self.policy.len() != states {
            return Err("policy does not cover the state space".into());
        }
        self.constraints.validate()?;
        self.calibration.validate()?;
        Ok(())
    }

    pub(crate) fn require_current_schema(&self) -> Result<()> {
        if self.schema_version != SNAPSHOT_SCHEMA_VERSION {
            return Err("control snapshot must be republished under the current schema".into());
        }
        Ok(())
    }
    pub fn sha256(&self) -> Result<String> {
        if let Some(cached) = self.sha256_cache.get() {
            return Ok(cached.clone());
        }
        let hash = crate::joint::controller::fingerprint(self)?;
        let _ = self.sha256_cache.set(hash.clone());
        Ok(hash)
    }
    pub fn covers(&self, now_ns: u64) -> bool {
        now_ns >= self.published_at_ns && now_ns < self.valid_until_ns
    }
    /// H_T(t, s) = h^π(s) + b_T(t, s) at an exact inventory (interpolated on
    /// the grid), a market bin, both queue classes and the remaining time.
    pub fn continuation(
        &self,
        inventory_lots: i64,
        market: usize,
        bid_class: usize,
        ask_class: usize,
        remaining_seconds: f64,
    ) -> Result<ValueVector> {
        let (q, w) = self.space.inventory.position(inventory_lots)?;
        let widen = w > 0.0 && w < 1.0;
        let classes = self.space.queue.count();
        if market >= self.space.market_count() || bid_class >= classes || ask_class >= classes {
            return Err("continuation state outside the snapshot".into());
        }
        let state = |inventory: usize| -> Result<usize> {
            self.space.index(&super::space::ReducedState {
                inventory,
                market,
                bid_class,
                ask_class,
            })
        };
        let relative = interpolate(
            &self.relative.value(state(q)?)?,
            &self.relative.value(state(q + 1)?)?,
            w,
        )?;
        let (j, u) = self.space.terminal_position(remaining_seconds)?;
        let widen_time = u > 0.0 && u < 1.0;
        let terminal_at = |grid: usize| -> Result<ValueVector> {
            let table = &self.terminal[grid];
            let value = |index| {
                if self.terminal_unknown.get(grid)
                    .is_some_and(|unknown| unknown.binary_search(&index).is_ok())
                {
                    return Err("terminal continuation has unresolved disposal obligations".into());
                }
                table.value(index)
            };
            if w == 0.0 {
                return value(state(q)?);
            }
            if w == 1.0 {
                return value(state(q + 1)?);
            }
            interpolate(&value(state(q)?)?, &value(state(q + 1)?)?, w)
        };
        let terminal = if j + 1 < self.terminal.len() && u > 0.0 {
            interpolate(&terminal_at(j)?, &terminal_at(j + 1)?, u)?
        } else {
            terminal_at(j)?
        };
        let mut total = relative.add(&terminal)?;
        if widen || widen_time {
            let zero = [0.0; COMPONENTS];
            let widening =
                ValueVector::from_midpoints(&zero, &self.calibration.interpolation_half_widths)?;
            total = total.add(&widening)?;
        }
        Ok(total)
    }
    /// Enclose continuation over one arrival-time support, including any
    /// intermediate breakpoints of the piecewise linear terminal table.
    pub(super) fn enclose_over_time(
        &self,
        remaining: Interval,
        at: impl Fn(f64) -> Result<ValueVector>,
    ) -> Result<ValueVector> {
        let mut value = at(remaining.lower)?.hull(&at(remaining.upper)?)?;
        if remaining.lower == remaining.upper {
            return Ok(value);
        }
        let mut previous = remaining.lower;
        for &time in &self.space.terminal_grid_seconds {
            if time > remaining.lower && time < remaining.upper {
                value = value.hull(&at(time)?)?;
                value = value.hull(&at(previous.next_up().min(time))?)?;
                value = value.hull(&at(time.next_down().max(previous))?)?;
                previous = time;
            }
        }
        value = value.hull(&at(previous.next_up().min(remaining.upper))?)?;
        value = value.hull(&at(remaining.upper.next_down().max(previous))?)?;
        Ok(value)
    }

    /// The scalarized score of a step value under the snapshot's
    /// constraint shadow prices, widened by the solve residual.
    pub fn score(&self, value: &ValueVector) -> Result<Interval> {
        let score = self.constraints.score(value)?;
        let residual = self.constraints.score_error(&self.calibration.residual);
        Interval::new(score.lower - residual, score.upper + residual)
    }
}

fn interpolate(lower: &ValueVector, upper: &ValueVector, weight: f64) -> Result<ValueVector> {
    if weight <= 0.0 {
        return Ok(lower.clone());
    }
    if weight >= 1.0 {
        return Ok(upper.clone());
    }
    lower
        .scale(Interval::point(1.0 - weight))?
        .add(&upper.scale(Interval::point(weight))?)
}
