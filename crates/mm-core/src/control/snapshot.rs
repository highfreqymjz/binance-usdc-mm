//! Immutable operating evidence, prices of constraints and local continuation
//! bounds. The publication carries no policy table or candidate decision.
use super::interval::Interval;
use super::inventory::{InventoryPolicy, InventoryValues};
use super::kernel::KernelOrder;
use super::model::{Watermark, is_sha256};
use super::reward::{OperatingConstraints, ValueVector};
use crate::Result;
use serde::{Deserialize, Serialize};

pub const SNAPSHOT_SCHEMA_VERSION: u32 = 13;

/// Bounds on all components attributable to one lot under the continuation
/// policy, conditional on the full successor state anywhere in the certified
/// domain. Rate bounds apply until T; disposal bounds cover the obligations
/// from T through settlement under the independently authorized exit policy.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContinuationLotBounds {
    pub per_second: ValueVector,
    /// Discrete operating cash flows and resource use before T, including
    /// Funding when applicable. Excludes flows already booked at the cut.
    pub before_end_jumps: ValueVector,
    pub disposal: ValueVector,
}

impl ContinuationLotBounds {
    fn validate(&self) -> Result<()> {
        for value in [&self.per_second, &self.before_end_jumps, &self.disposal] {
            value.validate()?;
            if value.maker_notional.lower < 0.0
                || value.running_risk.lower < 0.0
                || value.resources.iter().any(|x| x.lower < 0.0)
            {
                return Err("invalid nonnegative continuation component".into());
            }
        }
        Ok(())
    }
}

/// Conditional evidence for one policy: Keep outstanding orders without new
/// ordinary requests through T, then hand off to the mandate's disposal policy.
/// The vector bounds cover joint execution, Funding, running risk, capital and
/// disposal under that policy, including the error and uncovered-path bounds.
/// Inventory uses the reference-policy generator. Order bounds are residuals
/// after accounting for its inventory value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalContinuation {
    pub evidence_sha256: String,
    pub market_parameters_sha256: String,
    pub operating_end_ns: u64,
    pub valid_from_ns: u64,
    pub valid_until_ns: u64,
    pub maximum_remaining_seconds: f64,
    pub maximum_gross_lots: u32,
    pub mark_variance_ticks2_per_second: Interval,
    pub inventory_policy: InventoryPolicy,
    pub resting_bid: ContinuationLotBounds,
    pub resting_ask: ContinuationLotBounds,
    /// Total policy value from the action cut, excluding the initial request.
    /// Covers all effects, fills, Funding, and exit while a command is owed.
    #[serde(deserialize_with = "Option::deserialize")]
    pub pending_command: Option<ContinuationLotBounds>,
    /// Total policy value from the action cut when its first cut cannot be
    /// allocated to a clean command result or public event.
    #[serde(deserialize_with = "Option::deserialize")]
    pub uncovered_command: Option<ContinuationLotBounds>,
}

impl LocalContinuation {
    pub fn validate(&self) -> Result<()> {
        self.mark_variance_ticks2_per_second.validate()?;
        if !is_sha256(&self.evidence_sha256)
            || !is_sha256(&self.market_parameters_sha256)
            || self.valid_from_ns >= self.valid_until_ns
            || self.valid_until_ns > self.operating_end_ns
            || !self.maximum_remaining_seconds.is_finite()
            || self.maximum_remaining_seconds <= 0.0
            || self.maximum_gross_lots == 0
            || self.mark_variance_ticks2_per_second.lower < 0.0
        {
            return Err("invalid local continuation evidence".into());
        }
        self.inventory_policy.validate()?;
        for bounds in [&self.resting_bid, &self.resting_ask] {
            bounds.validate()?;
        }
        for bounds in [self.pending_command.as_ref(), self.uncovered_command.as_ref()].into_iter().flatten() {
            bounds.validate()?;
        }
        Ok(())
    }

    pub fn applies(&self, market_parameters_sha256: &str, operating_end_ns: u64, now_ns: u64) -> bool {
        self.market_parameters_sha256 == market_parameters_sha256
            && self.operating_end_ns == operating_end_ns
            && (self.valid_from_ns..self.valid_until_ns).contains(&now_ns)
            && (operating_end_ns - now_ns) as f64 / 1e9 <= self.maximum_remaining_seconds
    }

    pub fn covers_command_paths(&self, now_ns: u64) -> bool {
        self.valid_from_ns <= now_ns
            && now_ns < self.valid_until_ns
            && (self.operating_end_ns - now_ns) as f64 / 1e9 <= self.maximum_remaining_seconds
            && self.uncovered_command.is_some()
    }

    pub(super) fn evaluate_unsettled(
        &self, inventory: i64, orders: &[KernelOrder],
        command: &super::kernel::CommandTransition, remaining: f64,
    ) -> Result<ValueVector> {
        let mut gross = inventory.unsigned_abs();
        for order in orders {
            gross = gross.checked_add(order.remaining_lots.unsigned_abs())
                .ok_or("unsettled command gross quantity overflow")?;
        }
        if let Some(requested) = &command.requested {
            gross = gross.checked_add(requested.remaining_lots.unsigned_abs())
                .ok_or("unsettled command gross quantity overflow")?;
        }
        if !remaining.is_finite() || remaining < 0.0 || remaining > self.maximum_remaining_seconds
            || gross > u64::from(self.maximum_gross_lots)
        {
            return Err("Unknown: command obligation outside continuation evidence".into());
        }
        // These are whole-path bounds from the action cut. They include
        // partial and still-unreported fills, later reconciliation and any
        // obligation left at T. No first-step reward is added a second time.
        let path_value = |bounds: &ContinuationLotBounds| -> Result<ValueVector> {
            let mut value = bounds.per_second.scale(Interval::point(remaining))?.add(&bounds.disposal)?;
            if remaining > 0.0 {
                value = value.add(&bounds.before_end_jumps)?;
            }
            Ok(value)
        };
        let pending = self.pending_command.as_ref()
            .ok_or("Unknown: outstanding command path lacks a qualified value bound")?;
        let uncovered = self.uncovered_command.as_ref()
            .ok_or("Unknown: unallocated command path lacks a qualified value bound")?;
        Ok(path_value(pending)?.hull(&path_value(uncovered)?)?)
    }

    pub(super) fn evaluate(
        &self,
        inventory_values: &InventoryValues,
        inventory: i64,
        resting_lots: [u64; 2],
        remaining: Interval,
    ) -> Result<ValueVector> {
        if remaining.lower < 0.0 || remaining.upper > self.maximum_remaining_seconds {
            return Err("Unknown: successor time outside local continuation evidence".into());
        }
        let lots = [
            inventory.max(0) as u64, inventory.min(0).unsigned_abs(),
            resting_lots[0], resting_lots[1],
        ];
        let gross = lots.into_iter().try_fold(0_u64, u64::checked_add)
            .ok_or("gross successor quantity overflow")?;
        if gross > u64::from(self.maximum_gross_lots) {
            return Err("Unknown: successor gross exposure outside local continuation evidence".into());
        }
        let bounds = [&self.resting_bid, &self.resting_ask];
        let mut value = inventory_values.evaluate(inventory, remaining)?;
        for (lots, bound) in resting_lots.into_iter().zip(bounds).filter(|(lots, _)| *lots > 0) {
            let mut per_lot = bound.per_second.scale(remaining)?.add(&bound.disposal)?;
            if remaining.upper > 0.0 {
                let jumps = if remaining.lower > 0.0 {
                    bound.before_end_jumps.clone()
                } else {
                    bound.before_end_jumps.hull(&ValueVector::zero())?
                };
                per_lot = per_lot.add(&jumps)?;
            }
            value = value.add(&per_lot.scale(Interval::point(lots as f64))?)?;
        }
        Ok(value)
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
    /// The evidence proves the legal policy domain cannot satisfy an
    /// operating constraint: `OperatingConstraintInfeasible`, final design §9.
    pub constraint_infeasible: bool,
}
impl OperatingEligibility {
    pub fn allows_economic_action(self) -> bool {
        self.statistical_scope_valid
            && self.operating_budget_valid
            && self.model_risk_valid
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
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlSnapshot {
    #[serde(skip)]
    pub sha256_cache: std::sync::OnceLock<String>,
    pub schema_version: u32,
    pub model_sha256: String,
    pub authorization_sha256: String,
    pub published_at_ns: u64,
    pub valid_until_ns: u64,
    pub expires_ns: u64,
    pub evidence_through: Watermark,
    pub review_seconds: f64,
    pub continuation: LocalContinuation,
    pub inventory_values: InventoryValues,
    pub constraints: OperatingConstraints,
    pub eligibility: OperatingEligibility,
}

impl PartialEq for ControlSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.sha256().ok() == other.sha256().ok()
    }
}
impl ControlSnapshot {
    /// Deadline of the publication's global statistical gate. Individual
    /// candidates still need current execution cells at their geometry.
    pub fn statistical_valid_until(
        model: &super::model::Model,
        continuation: &LocalContinuation,
        now_ns: u64,
    ) -> Option<u64> {
        if model.market.qualification.is_none()
            || !continuation.covers_command_paths(now_ns)
            || !model.execution.qualified_at(now_ns)
        {
            return None;
        }
        let commands_until = model.execution.qualification.as_ref()?.valid_until_ns;
        let fills_until = model.execution.fill_cells.iter()
            .map(|cell| cell.valid_until_ns)
            .filter(|&until| until > now_ns)
            .max()?;
        Some(commands_until.min(fills_until).min(continuation.valid_until_ns).min(model.expires_ns))
            .filter(|&until| until > now_ns)
    }

    pub fn validate(&self) -> Result<()> {
        self.require_current_schema()?;
        if !is_sha256(&self.model_sha256)
            || !is_sha256(&self.authorization_sha256)
            || self.valid_until_ns <= self.published_at_ns
            || self.valid_until_ns > self.expires_ns
            || !self.review_seconds.is_finite()
            || self.review_seconds <= 0.0
        {
            return Err("invalid control snapshot identity or validity".into());
        }
        if self.eligibility.model_risk_valid != self.eligibility.operating_risk_status.refusal().is_none() {
            return Err("control snapshot risk eligibility disagrees with its evidence".into());
        }
        self.continuation.validate()?;
        self.inventory_values.validate(&self.continuation.inventory_policy, self.continuation.maximum_remaining_seconds)?;
        if !self.continuation.applies(
            &self.continuation.market_parameters_sha256, self.expires_ns, self.published_at_ns,
        ) || self.valid_until_ns > self.continuation.valid_until_ns
        {
            return Err("control snapshot exceeds its local continuation evidence".into());
        }
        self.evidence_through.validate()?;
        self.constraints.validate()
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
}
