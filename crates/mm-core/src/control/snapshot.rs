//! Immutable operating evidence, prices of constraints and local continuation
//! bounds, including the Learner-selected inventory reference policy.
use super::interval::Interval;
use super::inventory::{InventoryBoundary, InventoryValues, ReferenceQuote};
use super::kernel::{KernelOrder, RestingAge};
use super::model::{Watermark, is_sha256};
use super::reward::{OperatingConstraints, ValueVector};
use crate::Result;
use serde::{Deserialize, Serialize};

/// Quote advantage and ranking margins use the final published continuation.
pub const SNAPSHOT_SCHEMA_VERSION: u32 = 32;

/// Whole-path command value conditional on its unresolved review outcome.
/// Rate bounds apply until T; disposal bounds cover obligations from T
/// through settlement under the independently authorized exit policy.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContinuationLotBounds {
    /// Total executable lots on other orders covered by this same joint path
    /// bound. An omitted limit certifies a path with no other orders.
    #[serde(deserialize_with = "Option::deserialize")]
    pub maximum_concurrent_lots: Option<u32>,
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

/// Each rate encloses the original conditional review operator throughout one
/// time region and the complete inventory and market domain of the evidence.
/// Frozen-cut residual observations cannot supply this evidence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenewalResidualRegion {
    pub remaining_seconds: Interval,
    pub original_kernel_evidence_sha256: String,
    pub residual_per_second: ValueVector,
}

/// Accumulated error at an exceptional boundary. The evidence covers every
/// reachable inventory and execution obligation at that boundary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenewalBoundaryError {
    pub evidence_sha256: String,
    pub error: ValueVector,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenewalFundingError {
    pub settlement_ns: u64,
    pub contribution: RenewalBoundaryError,
}

/// Finite-horizon propagation of original-operator residuals. Numerical
/// semigroup error remains in InventoryValues. This certificate binds the
/// final policy and final values after the model error has been applied.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenewalErrorCertificate {
    pub original_policy_sha256: String,
    pub inventory_decisions_sha256: String,
    pub inventory_values_sha256: String,
    pub market_parameters_sha256: String,
    pub authorization_sha256: String,
    pub valuation_cut_sha256: String,
    pub state_domain_evidence_sha256: String,
    pub terminal_and_funding_sha256: String,
    pub operating_end_ns: u64,
    pub maximum_horizon_seconds: f64,
    pub inventory_lots: Vec<i64>,
    /// The terminal region is visited once. Its complete path error includes
    /// terminal truncation, disposal, residual obligations and terminal data.
    pub terminal_region_seconds: f64,
    pub terminal: RenewalBoundaryError,
    /// Total error over all zero-time changes on the remaining path.
    pub zero_time: RenewalBoundaryError,
    pub funding: Vec<RenewalFundingError>,
    pub regions: Vec<RenewalResidualRegion>,
}

impl RenewalBoundaryError {
    fn validate(&self) -> Result<()> {
        if !is_sha256(&self.evidence_sha256) {
            return Err("Unknown: renewal boundary lacks original-operator evidence".into());
        }
        self.error.validate()
    }
}

impl RenewalErrorCertificate {
    /// Reviews may cross time-region edges, so the global rate enclosure is
    /// multiplied by the full horizon. Summing region widths would require
    /// an additional occupation-time argument for crossing reviews.
    fn cumulative_error(&self, boundary: &InventoryBoundary) -> Result<ValueVector> {
        if [
            &self.original_policy_sha256, &self.inventory_decisions_sha256,
            &self.inventory_values_sha256, &self.market_parameters_sha256,
            &self.authorization_sha256, &self.valuation_cut_sha256,
            &self.state_domain_evidence_sha256, &self.terminal_and_funding_sha256,
        ].into_iter().any(|hash| !is_sha256(hash))
            || !self.maximum_horizon_seconds.is_finite() || self.maximum_horizon_seconds <= 0.0
            || !self.terminal_region_seconds.is_finite() || self.terminal_region_seconds < 0.0
            || self.terminal_region_seconds > self.maximum_horizon_seconds
            || self.inventory_lots.is_empty()
            || self.inventory_lots.windows(2).any(|pair| pair[0].checked_add(1) != Some(pair[1]))
            || self.inventory_lots.iter().any(|lots| boundary.terminal.binary_search_by_key(lots, |state| state.lots).is_err())
            || self.terminal_and_funding_sha256 != crate::joint::controller::fingerprint(&(
                "renewal-terminal-and-funding-v1", &boundary.terminal, &boundary.funding,
            ))?
        {
            return Err("Unknown: renewal certificate has inconsistent dependency or inventory coverage".into());
        }
        self.terminal.validate()?;
        self.zero_time.validate()?;
        let mut rate = ValueVector::zero();
        let mut remaining = self.terminal_region_seconds;
        for region in &self.regions {
            region.remaining_seconds.validate()?;
            region.residual_per_second.validate()?;
            if region.remaining_seconds.lower != remaining
                || region.remaining_seconds.upper <= remaining
                || region.remaining_seconds.upper > self.maximum_horizon_seconds
                || !is_sha256(&region.original_kernel_evidence_sha256)
            {
                return Err("Unknown: renewal residual regions leave a gap or overlap".into());
            }
            remaining = region.remaining_seconds.upper;
            rate = rate.hull(&region.residual_per_second)?;
        }
        if remaining != self.maximum_horizon_seconds || self.funding.len() != boundary.funding.len() {
            return Err("Unknown: renewal certificate lacks complete time or Funding coverage".into());
        }
        let zero = ValueVector::zero();
        let mut error = rate.scale(Interval::point(self.maximum_horizon_seconds))?
            .add(&self.terminal.error.hull(&zero)?)?
            .add(&self.zero_time.error.hull(&zero)?)?;
        for (proof, cash) in self.funding.iter().zip(&boundary.funding) {
            proof.contribution.validate()?;
            if proof.settlement_ns != cash.settlement_ns {
                return Err("Unknown: renewal certificate changes a Funding boundary".into());
            }
            error = error.add(&proof.contribution.error.hull(&zero)?)?;
        }
        error.hull(&zero)
    }

    fn validate_final_reference(&self, values: &InventoryValues, decisions: &[InventoryDecision]) -> Result<()> {
        if self.inventory_lots.as_slice() != values.lots()
            || self.inventory_values_sha256 != crate::joint::controller::fingerprint(values)?
            || self.inventory_decisions_sha256 != crate::joint::controller::fingerprint(&(
                "renewal-final-inventory-decisions-v1", decisions,
            ))?
        {
            return Err("Unknown: renewal certificate differs from the final inventory values or policy".into());
        }
        Ok(())
    }
}

/// Qualification of the reference process over its finite operating horizon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ContinuationApproximation {
    ExactSettledFlat,
    /// The error in InventoryBoundary covers renewal waiting-time and state
    /// transition discrepancies over this entire conditional horizon.
    FrozenRenewal {
        certificate: Box<RenewalErrorCertificate>,
    },
}

/// Conditional evidence for keeping outstanding orders through the operating
/// end, followed by the authorized disposal policy. Bounds cover joint fills,
/// Funding, risk, capital, disposal, approximation error and uncovered paths.
/// Order bounds enclose residual value relative to inventory continuation.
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
    pub approximation: ContinuationApproximation,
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
    /// Joint residual relative to the inventory-only reference at review.
    /// Covers every reachable subset, including the empty set, every generation,
    /// price and queue in the qualified model and the entire gross/time domain.
    #[serde(deserialize_with = "Option::deserialize")]
    pub joint_resting_residual: Option<ValueVector>,
    /// Total policy value from the action cut, excluding the initial request,
    /// when its first cut cannot be allocated to a clean result or public event.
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
            || self.mark_variance_ticks2_per_second.lower < 0.0
        {
            return Err("invalid local continuation evidence".into());
        }
        self.inventory_boundary.validate()?;
        match &self.approximation {
            ContinuationApproximation::ExactSettledFlat if self.maximum_gross_lots != 0 => {
                return Err("exact flat continuation has nonzero gross support".into());
            }
            ContinuationApproximation::FrozenRenewal { certificate } => {
                if certificate.maximum_horizon_seconds != self.maximum_remaining_seconds
                    || certificate.market_parameters_sha256 != self.market_parameters_sha256
                    || certificate.operating_end_ns != self.operating_end_ns
                    || certificate.cumulative_error(&self.inventory_boundary)? != self.inventory_boundary.model_error
                {
                    return Err("Unknown: renewal cumulative error differs from the continuation boundary".into());
                }
            }
            _ => {}
        }
        if self.inventory_boundary.terminal.iter().any(|terminal| {
            terminal.lots.unsigned_abs() > u64::from(self.maximum_gross_lots)
        }) {
            return Err("inventory terminal exceeds the continuation gross domain".into());
        }
        if self.maximum_gross_lots == 0
            && (self.inventory_boundary.terminal.len() != 1
                || self.inventory_boundary.terminal[0].lots != 0
                || self.inventory_boundary.terminal[0].disposal != ValueVector::zero()
                || self.mark_variance_ticks2_per_second != Interval::point(0.0)
                || self.inventory_boundary.model_error != ValueVector::zero()
                || !self.resting_orders.is_empty()
                || self.resting_inventory_reference.is_some()
                || self.pending_command.is_some()
                || self.joint_resting_residual.is_some()
                || self.uncovered_command.is_some()
                || self.inventory_boundary.funding.iter().any(|cash| {
                    cash.cash_by_state.as_slice() != [Interval::point(0.0)]
                }))
        {
            return Err("zero-gross continuation must describe the exact settled flat policy".into());
        }
        if let Some(reference) = &self.resting_inventory_reference {
            reference.validate()?;
        } else if !self.resting_orders.is_empty() || self.joint_resting_residual.is_some() {
            return Err("resting-order evidence lacks an inventory reference domain".into());
        }
        if let Some(effect) = &self.joint_resting_residual {
            effect.validate()?;
            effect.intersect(&ValueVector::zero())
                .map_err(|_| "joint residual excludes the empty successor portfolio")?;
        }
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
            if bounds.maximum_concurrent_lots.is_some_and(|lots| lots > self.maximum_gross_lots) {
                return Err("command path concurrency exceeds its certified gross domain".into());
            }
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
        if self.resting_orders.is_empty() && self.joint_resting_residual.is_none()
            && self.pending_command.is_none() && self.uncovered_command.is_none() {
            return Ok(());
        }
        let reference = self.resting_inventory_reference.as_ref()
            .ok_or("Unknown: order continuation evidence lacks an inventory reference domain")?;
        values.require_reference_envelope(reference)
    }

    pub(crate) fn validate_solved_policy(
        &self, original_policy_sha256: &str, values: &InventoryValues, decisions: &[InventoryDecision],
        work: &mut dyn super::inventory::SolverWork,
    ) -> Result<()> {
        if let ContinuationApproximation::FrozenRenewal { certificate } = &self.approximation {
            if certificate.original_policy_sha256 != original_policy_sha256 {
                return Err("Unknown: renewal certification requires the final original review policy".into());
            }
            values.admit_fingerprint(work)?;
            work.charge(decisions.len())?;
            certificate.validate_final_reference(values, decisions)?;
        }
        Ok(())
    }

    pub fn covers_command_paths(&self, now_ns: u64) -> bool {
        self.valid_from_ns <= now_ns
            && now_ns < self.valid_until_ns
            && (self.operating_end_ns - now_ns) as f64 / 1e9 <= self.maximum_remaining_seconds
            && self.uncovered_command.is_some()
    }

    /// Total path value from the action cut through disposal, excluding the initial request.
    pub(super) fn unresolved_command_path(
        &self, outstanding: bool, seconds_to_end: Interval, concurrent_lots: u64,
    ) -> Result<ValueVector> {
        if seconds_to_end.lower <= 0.0 || seconds_to_end.upper > self.maximum_remaining_seconds {
            return Err("Unknown: unresolved command outside the certified continuation horizon".into());
        }
        let bounds = if outstanding { &self.pending_command } else { &self.uncovered_command };
        let bounds = bounds.as_ref().ok_or("Unknown: unresolved command lacks conditional path evidence")?;
        if concurrent_lots > u64::from(bounds.maximum_concurrent_lots.unwrap_or(0)) {
            return Err("Unknown: unresolved command path evidence does not cover concurrent orders".into());
        }
        bounds.per_second.scale(seconds_to_end)?
            .add(&bounds.before_end_jumps)?.add(&bounds.disposal)
    }

    pub(super) fn existing_order_review_value(
        &self, order: &KernelOrder, remaining: Interval,
        elapsed_ns: std::ops::RangeInclusive<u64>,
    ) -> Result<ValueVector> {
        self.resting_residual_after_review(order, order.remaining_lots, order.remaining_lots, remaining, elapsed_ns)
    }

    pub(super) fn resting_residual_after_review(
        &self, order: &KernelOrder, minimum: i64, maximum: i64, remaining: Interval,
        elapsed_ns: std::ops::RangeInclusive<u64>,
    ) -> Result<ValueVector> {
        let age = match order.resting_age {
            RestingAge::Entry => 0,
            RestingAge::Confirmed(age) => age,
            RestingAge::Unknown => return Err("Unknown: order lacks a confirmed resting clock".into()),
        };
        let youngest = age.checked_add(*elapsed_ns.start()).ok_or("review resting age overflow")?;
        let oldest = age.checked_add(*elapsed_ns.end()).ok_or("review resting age overflow")?;
        self.resting_order_value_at_ages(
            order, minimum, maximum, remaining, youngest..=oldest,
        ).map(|(value, _)| value)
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
pub struct WorkingTransition {
    pub cut_sha256: String,
    /// The duration of the common review used for both Keep and this action.
    pub review_duration_ns: u64,
    pub candidate: super::select::Candidate,
    pub advantage_per_second: Interval,
    /// Minimum certified gap to Keep and every admissible working transition at the source cut.
    #[serde(deserialize_with = "Option::deserialize")]
    pub ranking_margin_per_second: Option<Interval>,
}

/// Exhaustive working-order assessment at a particular committed cut.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkingAssessment {
    Keep { cut_sha256: String, review_duration_ns: u64 },
    Transition(WorkingTransition),
    Unknown { reason: String },
}

impl WorkingAssessment {
    pub fn transition(&self) -> Option<&WorkingTransition> {
        match self {
            Self::Transition(transition) => Some(transition),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InventoryDecision {
    Post(ReferenceQuote),
    NoAdmissibleQuote,
    NoPositiveAdvantage,
    Unknown,
}

impl InventoryDecision {
    pub(crate) fn quote(&self) -> Option<&ReferenceQuote> {
        match self {
            Self::Post(quote) => Some(quote),
            _ => None,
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
    /// Exact source valuation facts. Ranking transport is certified only for
    /// this cut, the source clock and the original review duration.
    pub valuation_cut_sha256: String,
    pub published_at_ns: u64,
    pub valid_until_ns: u64,
    pub expires_ns: u64,
    pub evidence_through: Watermark,
    pub review_seconds: f64,
    /// Shared immutable payloads keep publication and event clones bounded by
    /// metadata size. Serde writes their contents into the publication.
    pub continuation: std::sync::Arc<LocalContinuation>,
    pub inventory_values: std::sync::Arc<InventoryValues>,
    /// Learner assessment for each coordinate, in the order of `inventory_values.lots`.
    pub inventory_decisions: std::sync::Arc<[InventoryDecision]>,
    pub working_assessment: WorkingAssessment,
    pub constraints: OperatingConstraints,
    pub eligibility: OperatingEligibility,
}

impl PartialEq for ControlSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.sha256().ok() == other.sha256().ok()
    }
}
impl ControlSnapshot {
    pub fn inventory_decision(&self, inventory_lots: i64) -> Result<&InventoryDecision> {
        let index = self.inventory_values.lots().binary_search(&inventory_lots)
            .map_err(|_| "Unknown: inventory is outside the published reference lattice")?;
        self.inventory_decisions.get(index)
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
            .filter(|cell| !cell.shared_service || !cell.joint_service_features.is_empty())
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
            || !is_sha256(&self.valuation_cut_sha256)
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
        if let Some(transition) = self.working_assessment.transition() {
            use super::select::CandidateKind;
            use crate::joint::control::Action;
            transition.advantage_per_second.validate()?;
            let [command] = transition.candidate.plan.commands.as_slice() else {
                return Err("working transition must contain one command".into());
            };
            let matches_candidate = match (&transition.candidate.kind, &command.action) {
                (CandidateKind::Post { side, price_ticks, lots }, Action::Post {
                    side: command_side, price, lots: command_lots, ..
                }) => side == command_side && price_ticks == price && lots == command_lots,
                (CandidateKind::Cancel { order_id }, Action::Cancel { key }) => *order_id == key.id,
                (CandidateKind::Amend { order_id, price_ticks, total_lots }, Action::Amend {
                    key, price, total_lots: command_lots, ..
                }) => *order_id == key.id && price_ticks == price && total_lots == command_lots,
                _ => false,
            };
            if !is_sha256(&transition.cut_sha256)
                || transition.cut_sha256 != self.valuation_cut_sha256
                || transition.review_duration_ns == 0
                || transition.review_duration_ns > self.valid_until_ns - self.published_at_ns
                || transition.advantage_per_second.lower <= 0.0
                || transition.ranking_margin_per_second.is_some_and(|margin| margin.validate().is_err()
                    || margin.lower <= 0.0 || margin.lower > transition.advantage_per_second.lower
                    || margin.upper > transition.advantage_per_second.upper)
                || transition.candidate.requests != 1
                || !matches_candidate
                || transition.candidate.risk_increasing != matches!(command.action, Action::Post { .. } | Action::Amend { .. })
            {
                return Err("invalid published working transition".into());
            }
            transition.candidate.plan.validate()?;
        }
        match &self.working_assessment {
            WorkingAssessment::Keep { cut_sha256, review_duration_ns } => {
                if !is_sha256(cut_sha256) || *cut_sha256 != self.valuation_cut_sha256 || *review_duration_ns == 0
                    || *review_duration_ns > self.valid_until_ns - self.published_at_ns {
                    return Err("invalid working Keep certificate".into());
                }
            }
            WorkingAssessment::Unknown { reason } if reason.trim().is_empty() => {
                return Err("working Unknown requires a missing-evidence reason".into());
            }
            _ => {}
        }
        self.inventory_values.validate(&self.continuation.inventory_boundary, self.continuation.maximum_remaining_seconds)?;
        self.continuation.validate_inventory_reference(&self.inventory_values)?;
        if let ContinuationApproximation::FrozenRenewal { certificate } = &self.continuation.approximation {
            if certificate.authorization_sha256 != self.authorization_sha256
                || certificate.valuation_cut_sha256 != self.valuation_cut_sha256
            {
                return Err("Unknown: renewal certificate differs from the snapshot authorization or valuation cut".into());
            }
            certificate.validate_final_reference(&self.inventory_values, &self.inventory_decisions)?;
        }
        if self.inventory_decisions.len() != self.inventory_values.lots().len()
            || self.inventory_decisions.iter().zip(self.inventory_values.lots()).any(|(decision, lots)| {
                decision.quote().is_some_and(|action| {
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
