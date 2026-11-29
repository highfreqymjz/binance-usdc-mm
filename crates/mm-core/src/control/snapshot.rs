//! Immutable operating evidence, prices of constraints and local continuation
//! bounds. The publication carries no policy table or candidate decision.
use super::interval::Interval;
use super::inventory::{InventoryBoundary, InventoryQuery, InventoryValues, ReferenceQuote};
use super::kernel::{KernelOrder, RestingAge};
use super::model::{Watermark, is_sha256};
use super::reward::{OperatingConstraints, ValueVector};
use crate::Result;
use serde::{Deserialize, Serialize};

pub const SNAPSHOT_SCHEMA_VERSION: u32 = 25;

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

/// Whole-order residual under the snapshot's reference policy, after subtracting
/// inventory continuation. The queue is the belief at the action cut. Evidence
/// must cover subsequent queue motion, as well as coupling with other orders
/// and inventory throughout the certified gross domain.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestingOrderBounds {
    pub side: i8,
    pub price_ticks: i64,
    pub ahead_lots: Interval,
    pub minimum_observed_age_ns: u64,
    pub maximum_observed_age_ns: u64,
    pub minimum_remaining_lots: i64,
    pub maximum_remaining_lots: i64,
    pub per_second: ValueVector,
    pub before_end_jumps: ValueVector,
    pub disposal: ValueVector,
}

/// Conditional evidence for one policy: Keep outstanding orders without new
/// ordinary requests through T, then hand off to the mandate's disposal policy.
/// The vector bounds cover joint execution, Funding, running risk, capital and
/// disposal under that policy, including the error and uncovered-path bounds.
/// The reference generator starts with inventory only. Order bounds enclose
/// the residual value of actual orders relative to that inventory baseline.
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
    pub inventory_boundary: InventoryBoundary,
    pub resting_orders: Vec<RestingOrderBounds>,
    /// Range of inventory-only values over which the resting-order
    /// residual evidence was certified, including all times of use.
    #[serde(deserialize_with = "Option::deserialize")]
    pub resting_inventory_reference: Option<ValueVector>,
    /// Total policy value from the action cut, excluding the initial request.
    /// Covers all effects, fills, Funding, and exit while a command is owed.
    #[serde(deserialize_with = "Option::deserialize")]
    pub pending_command: Option<ContinuationLotBounds>,
    /// Signed whole-path difference between the full joint outstanding-order
    /// system and the reduced kernel that omits unresolved order identities.
    /// Certified simultaneously for Keep and every admitted single command,
    /// all remaining times, quantities and old/new prices in this domain.
    /// Includes all coupling, Funding and disposal effects. No independence
    /// assumption or per-order addition is permitted.
    #[serde(deserialize_with = "Option::deserialize")]
    pub pending_execution_effect: Option<ValueVector>,
    /// Signed correction to the active quote advantage (target versus its
    /// absent-quote reference) when all outstanding obligations are restored
    /// to the reduced model. Jointly certified for every admitted quote in
    /// this domain, including changes in queue service and exit value.
    #[serde(default)]
    pub pending_quote_effect: Option<ValueVector>,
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
        self.inventory_boundary.validate()?;
        if let Some(reference) = &self.resting_inventory_reference {
            reference.validate()?;
        } else if !self.resting_orders.is_empty() {
            return Err("resting-order evidence lacks an inventory reference domain".into());
        }
        if let Some(effect) = &self.pending_execution_effect { effect.validate()?; }
        if let Some(effect) = &self.pending_quote_effect { effect.validate()?; }
        if self.inventory_boundary.funding.iter().any(|cash| cash.remaining_seconds > self.maximum_remaining_seconds
            || cash.settlement_ns > self.operating_end_ns
            || cash.remaining_seconds != self.operating_end_ns.saturating_sub(cash.settlement_ns) as f64 / 1e9)
        {
            return Err("Funding schedule exceeds continuation horizon".into());
        }
        for bounds in &self.resting_orders {
            bounds.ahead_lots.validate()?;
            if !matches!(bounds.side, -1 | 1) || bounds.price_ticks <= 0
                || bounds.ahead_lots.lower < 0.0 || bounds.minimum_remaining_lots <= 0
                || bounds.minimum_observed_age_ns > bounds.maximum_observed_age_ns
                || bounds.maximum_remaining_lots < bounds.minimum_remaining_lots
                || bounds.maximum_remaining_lots > i64::from(self.maximum_gross_lots)
            {
                return Err("invalid resting-order continuation domain".into());
            }
            bounds.per_second.validate()?;
            bounds.before_end_jumps.validate()?;
            bounds.disposal.validate()?;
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

    pub fn validate_inventory_reference(&self, values: &InventoryValues) -> Result<()> {
        if self.resting_orders.is_empty() && self.pending_command.is_none() && self.uncovered_command.is_none() {
            return Ok(());
        }
        let reference = self.resting_inventory_reference.as_ref()
            .ok_or("Unknown: order continuation evidence lacks an inventory reference domain")?;
        values.require_reference_envelope(reference)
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
            let previous = command.previous(orders)?.map_or(0, |order| order.remaining_lots);
            let extra = requested.remaining_lots.saturating_sub(previous).max(0);
            gross = gross.checked_add(extra as u64)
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

    pub(super) fn evaluate_fill_range(
        &self,
        inventory_query: &mut InventoryQuery<'_>,
        inventory: i64,
        resting_lots: [u64; 2],
        fills: (i64, i64),
        residual_orders: &[(&KernelOrder, i64, i64)],
        remaining: Interval,
    ) -> Result<(ValueVector, u64)> {
        if remaining.lower < 0.0 || remaining.upper > self.maximum_remaining_seconds {
            return Err("Unknown: successor time outside local continuation evidence".into());
        }
        let (minimum, maximum) = fills;
        if minimum > maximum {
            return Err("invalid successor fill range".into());
        }
        let successor = |fill: i64| -> Result<(i64, [u64; 2])> {
            let inventory = inventory.checked_add(fill).ok_or("successor inventory overflow")?;
            let mut residual = resting_lots;
            let side = usize::from(fill < 0);
            residual[side] = residual[side].checked_sub(fill.unsigned_abs())
                .ok_or("fill exceeds resting quantity")?;
            let gross = residual.into_iter().try_fold(inventory.unsigned_abs(), u64::checked_add)
                .ok_or("gross successor quantity overflow")?;
            if gross > u64::from(self.maximum_gross_lots) {
                return Err("Unknown: successor gross exposure outside local continuation evidence".into());
            }
            Ok((inventory, residual))
        };
        let (lower, _) = successor(minimum)?;
        let (upper, _) = successor(maximum)?;
        // Gross exposure is convex on each side of zero signed fill.
        if minimum < 0 && maximum > 0 {
            successor(0)?;
        }
        let mut value = inventory_query.evaluate((lower, upper), remaining)?;
        let mut age_valid_for_ns = u64::MAX;
        for &(order, minimum, maximum) in residual_orders {
            let (order_value, valid_for_ns) = self.resting_order_value(order, minimum, maximum, remaining)?;
            value = value.add(&order_value)?;
            age_valid_for_ns = age_valid_for_ns.min(valid_for_ns);
        }
        Ok((value, age_valid_for_ns))
    }

    pub(super) fn resting_order_value(
        &self, order: &KernelOrder, minimum: i64, maximum: i64, remaining: Interval,
    ) -> Result<(ValueVector, u64)> {
        if minimum < 0 || maximum < minimum || maximum > order.remaining_lots {
            return Err("invalid resting order residual range".into());
        }
        if maximum == 0 {
            return Ok((ValueVector::zero(), u64::MAX));
        }
        let age = match order.resting_age {
            RestingAge::Entry => 0,
            RestingAge::Confirmed(age) => age,
            RestingAge::Unknown => return Err("Unknown: order lacks a confirmed resting clock".into()),
        };
        self.resting_order_value_at_ages(order, minimum, maximum, remaining, age..=age)
    }

    pub(super) fn resting_order_value_at_ages(
        &self, order: &KernelOrder, minimum: i64, maximum: i64, remaining: Interval,
        ages: std::ops::RangeInclusive<u64>,
    ) -> Result<(ValueVector, u64)> {
        if minimum < 0 || maximum < minimum || maximum > order.remaining_lots || ages.is_empty() {
            return Err("invalid resting order residual range".into());
        }
        if maximum == 0 {
            return Ok((ValueVector::zero(), u64::MAX));
        }
        let mut age_valid_for_ns = u64::MAX;
        let mut next = minimum.max(1);
        let mut residual = (minimum == 0).then(ValueVector::zero);
        let mut bands = Vec::new();
        for bound in self.resting_orders.iter().filter(|bound| {
            bound.side == order.side && bound.price_ticks == order.price_ticks
                && bound.ahead_lots.lower <= order.ahead_lots.lower
                && bound.ahead_lots.upper >= order.ahead_lots.upper
                && bound.minimum_remaining_lots <= maximum
                && bound.maximum_remaining_lots >= next
        }) {
            if *ages.start() < bound.minimum_observed_age_ns {
                if matches!(order.resting_age, RestingAge::Confirmed(_)) {
                    age_valid_for_ns = age_valid_for_ns.min(bound.minimum_observed_age_ns - *ages.start());
                }
                continue;
            }
            if *ages.end() > bound.maximum_observed_age_ns {
                continue;
            }
            if matches!(order.resting_age, RestingAge::Confirmed(_)) {
                let valid_for_ns = (bound.maximum_observed_age_ns - *ages.end()).saturating_add(1);
                age_valid_for_ns = age_valid_for_ns.min(valid_for_ns);
            }
            let mut branch = bound.per_second.scale(remaining)?.add(&bound.disposal)?;
            if remaining.upper > 0.0 {
                let jumps = if remaining.lower > 0.0 {
                    bound.before_end_jumps.clone()
                } else {
                    bound.before_end_jumps.hull(&ValueVector::zero())?
                };
                branch = branch.add(&jumps)?;
            }
            bands.push((bound.minimum_remaining_lots, bound.maximum_remaining_lots, branch));
        }
        // Within each quantity segment all matching certificates bound the
        // same continuation. Across segments the remaining quantity is unknown.
        while next <= maximum {
            let mut boundary = maximum + 1;
            let mut segment: Option<ValueVector> = None;
            for (lower, upper, branch) in &bands {
                if *lower > next {
                    boundary = boundary.min(*lower);
                } else if *upper >= next {
                    boundary = boundary.min(*upper + 1);
                    segment = Some(match segment {
                        Some(prior) => prior.intersect(branch)
                            .map_err(|_| "Unknown: conflicting queue-conditioned continuation evidence")?,
                        None => branch.clone(),
                    });
                }
            }
            let branch = segment.ok_or("Unknown: order lacks queue-conditioned continuation evidence")?;
            residual = Some(match residual {
                Some(prior) => prior.hull(&branch)?,
                None => branch,
            });
            next = boundary;
        }
        let value = residual.ok_or("invalid resting order residual range")?;
        Ok((value, age_valid_for_ns))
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
    /// Learner-selected reference action for each inventory coordinate,
    /// in the same order as `inventory_values.lots`. `None` means wait.
    pub inventory_actions: Vec<Option<ReferenceQuote>>,
    pub constraints: OperatingConstraints,
    pub eligibility: OperatingEligibility,
}

impl PartialEq for ControlSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.sha256().ok() == other.sha256().ok()
    }
}
impl ControlSnapshot {
    /// Return the Learner's selected passive quote for the live inventory
    /// coordinate. `None` means the published policy chose to wait.
    pub fn inventory_action(&self, inventory_lots: i64) -> Result<Option<&ReferenceQuote>> {
        let index = self.inventory_values.lots().binary_search(&inventory_lots)
            .map_err(|_| "Unknown: inventory is outside the published reference lattice")?;
        self.inventory_actions.get(index)
            .map(Option::as_ref)
            .ok_or_else(|| "control reference action vector is incomplete".into())
    }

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
        self.inventory_values.validate(&self.continuation.inventory_boundary, self.continuation.maximum_remaining_seconds)?;
        self.continuation.validate_inventory_reference(&self.inventory_values)?;
        if self.inventory_actions.len() != self.inventory_values.lots().len()
            || self.inventory_actions.iter().zip(self.inventory_values.lots()).any(|(action, lots)| {
                action.as_ref().is_some_and(|action| {
                    action.inventory_lots != *lots
                        || !matches!(action.side, -1 | 1)
                        || action.price_ticks <= 0
                        || action.lots <= 0
                        || action.improvement_per_second.lower <= 0.0
                        || action.improvement_per_second.validate().is_err()
                        || action.ranking_margin_per_second.is_some_and(|margin| {
                            margin.lower <= 0.0 || margin.validate().is_err()
                        })
                })
            })
        {
            return Err("control snapshot reference actions do not cover the inventory lattice".into());
        }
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
