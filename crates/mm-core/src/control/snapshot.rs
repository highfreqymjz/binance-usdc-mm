//! Immutable operating evidence, prices of constraints and local continuation
//! bounds, including the Learner-selected inventory reference policy.
use super::interval::Interval;
use super::inventory::{
    FrozenInventoryPolicy, InventoryBoundary, InventoryReviewPath, InventoryValues,
};
use super::mark_risk::{MarkVariation, OfficialMarkRiskEvidence};
use super::model::{Model, Watermark, is_sha256};
use super::reward::{OperatingConstraints, ValueVector};
use super::terminal::TerminalExitEvidence;
use crate::Result;
use serde::{Deserialize, Serialize};

/// Quote advantage and ranking margins use the final published continuation.
pub const SNAPSHOT_SCHEMA_VERSION: u32 = 56;

/// Whole-path command value under the conditioning of the containing evidence.
/// Rate bounds apply until T; disposal bounds cover obligations from T
/// through settlement under the independently authorized exit policy.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContinuationLotBounds {
    /// Capacity on other orders. The review branch supplies exact portfolio evidence.
    /// Total executable lots on other orders covered by this same joint path
    /// bound. An omitted limit certifies a path with no other orders.
    #[serde(deserialize_with = "Option::deserialize")]
    pub maximum_concurrent_lots: Option<u32>,
    /// Remaining operating time covered by the conditional path law.
    pub remaining_seconds: Interval,
    pub per_second: ValueVector,
    /// Discrete operating cash flows and resource use before T, including
    /// Funding when applicable. Excludes flows already booked at the cut.
    pub before_end_jumps: ValueVector,
    pub disposal: ValueVector,
}

impl ContinuationLotBounds {
    fn validate(&self, maximum_remaining_seconds: f64) -> Result<()> {
        self.remaining_seconds.validate()?;
        if self.remaining_seconds.lower < 0.0 || self.remaining_seconds.upper > maximum_remaining_seconds {
            return Err("command path time support exceeds the continuation horizon".into());
        }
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

/// Structural resting-order and command domain, without execution history.
///
/// Every own order priced inside `[minimum_price_ticks, maximum_price_ticks]`
/// (the covered displayed book at publication, where a queue is known) whose
/// portfolio stays within the continuation's gross and order capacity is
/// valued structurally by the kernel: the review row of the command or Keep,
/// then the orders that still rest are propagated event by event through the
/// review (`control::resting`). The command path bounds of the continuation
/// value only an unresolved command result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StructuralOrderDomain {
    pub minimum_price_ticks: i64,
    pub maximum_price_ticks: i64,
}

impl StructuralOrderDomain {
    pub fn covers_price(&self, price_ticks: i64) -> bool {
        (self.minimum_price_ticks..=self.maximum_price_ticks).contains(&price_ticks)
    }

    fn validate(&self) -> Result<()> {
        if self.minimum_price_ticks <= 0 || self.minimum_price_ticks > self.maximum_price_ticks {
            return Err("invalid structural order domain".into());
        }
        Ok(())
    }
}

/// Structural order and command evidence for a provisional solve.
#[derive(Debug, Clone, Serialize)]
pub struct OrderContinuationEvidence {
    pub through: Watermark,
    pub model_sha256: String,
    pub authorization_sha256: String,
    pub valuation_cut_sha256: String,
    pub joint_path_law_sha256: String,
    pub operating_end_ns: u64,
    pub valid_until_ns: u64,
    pub maximum_gross_lots: u32,
    pub maximum_order_portfolio_lots: u32,
    /// Structural valuation of every order and command inside a price domain.
    pub structural_orders: StructuralOrderDomain,
    pub inventory_reference: ValueVector,
    pub uncovered_command: ContinuationLotBounds,
}

/// One settlement on the committed decision clock: its signed rate as a
/// point law and its support.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HorizonFundingSettlement {
    pub earliest_ns: u64,
    pub latest_ns: u64,
    /// Support of the settled rate: the Learner's prediction interval, the
    /// venue's current forecast and the point, hulled.
    pub rate: Interval,
    /// The conditional mean of the settled rate (#407 K4/K6): the venue's
    /// forecast plus the mean forecast error of the matched settlements
    /// (`LocalFundingPrediction::point_rate`); inside `rate`. Consumed by
    /// `reward::funding_cash_point`.
    pub point_rate: f64,
    /// Weight of the matched settlements in `point_rate` (0: the venue's
    /// forecast alone, the prior; up to 1: the settlements' mean error).
    pub point_data_weight: f64,
    pub rate_evidence_sha256: String,
}

/// Conditional settlement schedule and signed rate bounds covering the
/// valuation interval through the operating end, in reverse settlement order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HorizonFundingEvidence {
    pub through: Watermark,
    pub model_sha256: String,
    pub authorization_sha256: String,
    /// Evidence that every settlement from the committed next settlement
    /// through the first excluded settlement is accounted for.
    pub schedule_sha256: String,
    /// Earliest possible start of the first settlement omitted from the
    /// complete calendar. Its lower bound must be after the operating end.
    pub first_excluded_earliest_ns: u64,
    pub valuation_cut_sha256: String,
    pub operating_end_ns: u64,
    pub valid_until_ns: u64,
    pub settlements: Vec<HorizonFundingSettlement>,
}

impl HorizonFundingEvidence {
    /// Exit samples exclude Funding. Settlements already valued in the
    /// inventory recursion must end before the exit period starts.
    pub fn covers_funding_free_disposal(&self, cutoff_ns: u64) -> bool {
        self.operating_end_ns <= cutoff_ns
            && cutoff_ns < self.first_excluded_earliest_ns
            && self.settlements.iter().all(|settlement| settlement.latest_ns <= self.operating_end_ns)
    }
}

/// Components produced independently of the reference solve. The core
/// constructs the terminal inventory vector and rechecks the Funding schedule.
pub struct ContinuationInputs<'a> {
    pub official_mark: Result<OfficialMarkRiskEvidence>,
    pub terminal: Result<(super::terminal::TerminalExitScope, &'a [super::terminal::TerminalExitRow])>,
    pub orders: Result<OrderContinuationEvidence>,
    pub funding: Result<HorizonFundingEvidence>,
    pub solver: ContinuationSolverSettings,
}

/// Numerical policy for the nonflat solve, independent of market evidence.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContinuationSolverSettings {
    pub maximum_solver_work: usize,
    pub poisson_tail_tolerance: f64,
    pub time_value_tolerance: ValueVector,
}

impl ContinuationSolverSettings {
    /// The economic resolution is the venue's smallest wealth step: one
    /// price tick on one lot. No action changes ledger wealth by less, so
    /// resolving values more finely cannot change which action is better
    /// by an executable amount; it only multiplies solver nodes. Running
    /// risk is in squared money and uses the square of that step. Resource
    /// tolerances use the authorized rate in their own units.
    pub fn for_review(
        mandate: &crate::risk::OperatingAuthorization, contract: &crate::contracts::Contract,
        _publication_bytes: usize,
    ) -> Result<Self> {
        let seconds = mandate.review_seconds;
        let units = contract.units();
        let money_scale = 10_f64.powi(i32::from(contract.money_decimals));
        let atom = contract.notional(units.tick, units.lot)? as f64 / money_scale;
        if !atom.is_finite() || atom <= 0.0 {
            return Err("contract tick and lot give no positive wealth step".into());
        }
        let band = |scale: f64| Interval::new(0.0, scale.max(f64::MIN_POSITIVE));
        let settings = Self {
            // The reference solve's resources are its publication deadline
            // (wall time) and the host's memory admission. A scalar
            // evaluation count derived from the publication size also
            // charged candidate scans that size does not govern, so it is no
            // separate limit.
            maximum_solver_work: usize::MAX,
            poisson_tail_tolerance: f64::EPSILON,
            time_value_tolerance: ValueVector {
                maker_notional: band(atom)?,
                profit: band(atom)?,
                running_risk: band(atom * atom)?,
                resources: [
                    band((mandate.request_rate_limit * seconds).min(1.0) * f64::EPSILON.sqrt())?,
                    band(atom * seconds)?,
                ],
            },
        };
        settings.validate()?;
        Ok(settings)
    }

    pub fn validate(&self) -> Result<()> {
        super::inventory::validate_solver_settings(
            self.maximum_solver_work, self.poisson_tail_tolerance,
            &self.time_value_tolerance,
        )
    }
}

/// Qualification of the reference process over its finite operating horizon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ContinuationApproximation {
    ExactSettledFlat,
    /// One paired review under the fitted conditional law at the source cut.
    LocalReview {
        review_end_ns: u64,
        /// Uniform terminal values for an idle inventory policy on a constant Mark domain.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stationary_wait_inputs: Option<String>,
        inputs_sha256: String,
        cut_sha256: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        valuation_inputs_sha256: Option<String>,
        policy_sha256: String,
        frozen_policy: FrozenInventoryPolicy,
        provisional_values_sha256: String,
        values_sha256: String,
        wait_coverage_sha256: String,
        residual: ValueVector,
        /// The reference review's point queue service law (#407 K6): the live
        /// decision reads the queue value of unfilled remainders from it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        queue_law: Option<std::sync::Arc<super::kernel::QueueServiceLaw>>,
    },
    /// Short-term evidence used by a solve or by a transport with a validated
    /// source value. This cannot qualify as the source of a publication.
    ProvisionalRenewal,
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
    pub maximum_order_portfolio_lots: u32,
    /// Every own order and command priced inside this domain is valued
    /// structurally; absent only for the exact settled flat policy.
    #[serde(deserialize_with = "Option::deserialize")]
    pub structural_orders: Option<StructuralOrderDomain>,
    pub approximation: ContinuationApproximation,
    #[serde(deserialize_with = "Option::deserialize")]
    pub official_mark_risk: Option<OfficialMarkRiskEvidence>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub terminal_exit: Option<TerminalExitEvidence>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub funding_evidence: Option<HorizonFundingEvidence>,
    pub inventory_boundary: InventoryBoundary,
    /// Range of inventory-only values over which the resting-order
    /// residual evidence was certified, including all times of use.
    #[serde(deserialize_with = "Option::deserialize")]
    pub resting_inventory_reference: Option<ValueVector>,
    /// Total policy value from the action cut, excluding the initial request,
    /// when its first cut cannot be allocated to a clean result or public event.
    #[serde(deserialize_with = "Option::deserialize")]
    pub uncovered_command: Option<ContinuationLotBounds>,
}

impl LocalContinuation {
    /// Scheduling comparison. Publication validation still binds the full
    /// evidence, including its source, validity and committed WAL watermark.
    pub fn matches_solve_inputs(&self, fresh: &Self) -> bool {
        let flat = |continuation: &Self| {
            matches!(&continuation.approximation, ContinuationApproximation::ExactSettledFlat)
        };
        #[allow(clippy::type_complexity)]
        fn mark(continuation: &LocalContinuation)
            -> Option<(i64, MarkVariation, &Option<crate::joint::response::PriceResponse>, &Option<String>)>
        {
            continuation.official_mark_risk.as_ref()
                .map(|mark| (mark.tick_atoms, mark.variation, &mark.price_response, &mark.price_response_unavailable))
        }
        let boundary = &self.inventory_boundary;
        let next_boundary = &fresh.inventory_boundary;
        flat(self) == flat(fresh)
            && self.market_parameters_sha256 == fresh.market_parameters_sha256
            && self.operating_end_ns == fresh.operating_end_ns
            && self.maximum_gross_lots == fresh.maximum_gross_lots
            && self.maximum_order_portfolio_lots == fresh.maximum_order_portfolio_lots
            && self.structural_orders == fresh.structural_orders
            && mark(self) == mark(fresh)
            && self.resting_inventory_reference == fresh.resting_inventory_reference
            && self.uncovered_command == fresh.uncovered_command
            && boundary.same_cash_boundary(next_boundary)
            && boundary.poisson_tail_tolerance == next_boundary.poisson_tail_tolerance
            && boundary.maximum_solver_work == next_boundary.maximum_solver_work
            && boundary.maximum_command_attempts == next_boundary.maximum_command_attempts
            && boundary.time_value_tolerance == next_boundary.time_value_tolerance
    }

    pub(crate) fn renewal_inputs_sha256(&self) -> Result<String> {
        let boundary = &self.inventory_boundary;
        crate::joint::controller::fingerprint(&(
            "renewal-continuation-inputs-v5",
            (&self.evidence_sha256, &self.market_parameters_sha256, self.operating_end_ns,
                self.valid_from_ns, self.valid_until_ns, self.maximum_remaining_seconds, self.maximum_gross_lots, self.maximum_order_portfolio_lots),
            (&self.structural_orders, &self.official_mark_risk, &self.resting_inventory_reference,
                &self.uncovered_command),
            (&self.terminal_exit, &self.funding_evidence, &boundary.terminal,
                boundary.poisson_tail_tolerance,
                boundary.maximum_solver_work, boundary.maximum_command_attempts,
                &boundary.time_value_tolerance, &boundary.funding),
        ))
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_inputs()?;
        match &self.approximation {
            ContinuationApproximation::ProvisionalRenewal =>
                Err("Unknown: provisional renewal cannot be published".into()),
            ContinuationApproximation::LocalReview { review_end_ns, inputs_sha256, cut_sha256, valuation_inputs_sha256, policy_sha256,
                provisional_values_sha256, values_sha256, wait_coverage_sha256, stationary_wait_inputs, residual, queue_law, .. } => {
                if let Some(law) = queue_law {
                    law.validate()?;
                }
                if valuation_inputs_sha256.as_ref().is_some_and(|hash| !is_sha256(hash))
                    || stationary_wait_inputs.as_ref().is_some_and(|hash| !is_sha256(hash))
                    || *review_end_ns <= self.valid_from_ns || *review_end_ns > self.valid_until_ns
                    || self.maximum_gross_lots == 0 || *inputs_sha256 != self.renewal_inputs_sha256()?
                    || [cut_sha256, policy_sha256, provisional_values_sha256, values_sha256, wait_coverage_sha256]
                        .iter().any(|hash| !is_sha256(hash))
                    || residual.hull(&ValueVector::zero())? != self.inventory_boundary.model_error
                {
                    return Err("invalid local conditional review evidence".into());
                }
                Ok(())
            }
            ContinuationApproximation::ExactSettledFlat => Ok(()),
        }
    }

    pub(crate) fn validate_inputs(&self) -> Result<()> {
        if self.maximum_order_portfolio_lots > self.maximum_gross_lots || !is_sha256(&self.evidence_sha256)
            || !is_sha256(&self.market_parameters_sha256)
            || self.valid_from_ns >= self.valid_until_ns
            || self.valid_until_ns > self.operating_end_ns
            || !self.maximum_remaining_seconds.is_finite()
            || self.maximum_remaining_seconds <= 0.0
        {
            return Err("invalid local continuation evidence".into());
        }
        self.inventory_boundary.validate()?;
        if self.maximum_gross_lots != 0 {
            self.official_mark_risk.as_ref().ok_or("Unknown: nonflat inventory lacks conditional Official Mark risk")?
                .validate(&self.market_parameters_sha256, self.valid_from_ns, self.operating_end_ns)?;
            let exit = self.terminal_exit.as_ref()
                .ok_or("Unknown: nonflat inventory lacks authorized terminal exit evidence")?;
            exit.validate(&self.inventory_boundary.terminal, self.operating_end_ns)?;
            let funding = self.funding_evidence.as_ref()
                .ok_or("Unknown: nonflat inventory lacks horizon Funding evidence")?;
            funding.through.validate()?;
            if !is_sha256(&funding.schedule_sha256)
                || funding.operating_end_ns != self.operating_end_ns
                || funding.valid_until_ns < self.valid_until_ns
                || funding.first_excluded_earliest_ns <= self.operating_end_ns
                || funding.settlements.len() != self.inventory_boundary.funding.len()
            {
                return Err("Unknown: Funding evidence does not cover the continuation horizon".into());
            }
            if self.inventory_boundary.terminal.iter().any(|row| row.lots != 0)
                && !funding.covers_funding_free_disposal(exit.scope.disposal_end_ns())
            {
                return Err("Unknown: Funding calendar does not cover nonflat inventory disposal".into());
            }
            for (settlement, cash) in funding.settlements.iter().zip(&self.inventory_boundary.funding) {
                settlement.rate.validate()?;
                if !settlement.rate.contains(settlement.point_rate)
                    || !is_sha256(&settlement.rate_evidence_sha256)
                    || settlement.earliest_ns != cash.earliest_ns || settlement.latest_ns != cash.settlement_ns
                {
                    return Err("Unknown: Funding cash window differs from its signed rate evidence".into());
                }
            }
        }
        match &self.approximation {
            ContinuationApproximation::ExactSettledFlat if self.maximum_gross_lots != 0 => {
                return Err("exact flat continuation has nonzero gross support".into());
            }
            ContinuationApproximation::ProvisionalRenewal
                if self.maximum_gross_lots == 0 || self.inventory_boundary.model_error != ValueVector::zero() =>
            {
                return Err("provisional renewal must use a nonzero gross domain and uncorrected boundary".into());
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
                || self.official_mark_risk.is_some()
                || self.terminal_exit.is_some()
                || self.funding_evidence.is_some()
                || self.inventory_boundary.model_error != ValueVector::zero()
                || self.structural_orders.is_some()
                || self.resting_inventory_reference.is_some()
                || self.uncovered_command.is_some()
                || !self.inventory_boundary.funding.is_empty())
        {
            return Err("zero-gross continuation must describe the exact settled flat policy".into());
        }
        if let Some(reference) = &self.resting_inventory_reference {
            reference.validate()?;
        } else if self.structural_orders.is_some() {
            return Err("resting-order evidence lacks an inventory reference domain".into());
        }
        if let Some(domain) = &self.structural_orders {
            domain.validate()?;
            if self.uncovered_command.is_none() {
                return Err("structural order domain lacks its structural command path bounds".into());
            }
        }
        if self.inventory_boundary.funding.iter().any(|cash| cash.earliest_remaining_seconds > self.maximum_remaining_seconds
            || cash.settlement_ns > self.operating_end_ns
            || cash.earliest_ns < self.valid_until_ns
            || cash.earliest_remaining_seconds != self.operating_end_ns.saturating_sub(cash.earliest_ns) as f64 / 1e9
            || cash.remaining_seconds != self.operating_end_ns.saturating_sub(cash.settlement_ns) as f64 / 1e9)
        {
            return Err("Funding schedule exceeds continuation horizon".into());
        }
        if let Some(bounds) = self.uncovered_command.as_ref() {
            bounds.validate(self.maximum_remaining_seconds)?;
            if bounds.maximum_concurrent_lots.is_some_and(|lots| lots > self.maximum_gross_lots) {
                return Err("command path concurrency exceeds its certified gross domain".into());
            }
        }
        Ok(())
    }

    pub fn applies(&self, market_parameters_sha256: &str, operating_end_ns: u64, now_ns: u64) -> bool {
        self.market_parameters_sha256 == market_parameters_sha256
            && self.operating_end_ns <= operating_end_ns
            && (self.operating_end_ns == operating_end_ns || matches!(self.approximation,
                ContinuationApproximation::ProvisionalRenewal | ContinuationApproximation::LocalReview { .. }))
            && (self.valid_from_ns..self.valid_until_ns).contains(&now_ns)
            && self.operating_end_ns.checked_sub(now_ns).is_some_and(|left| left as f64 / 1e9 <= self.maximum_remaining_seconds)
    }

    pub(crate) fn mark_variation(&self) -> Result<MarkVariation> {
        match &self.official_mark_risk {
            Some(evidence) => Ok(evidence.variation),
            None if self.maximum_gross_lots == 0 => Ok(MarkVariation::ZERO),
            None => Err("Unknown: missing Official Mark risk evidence".into()),
        }
    }

    /// The conditional price response published with the Official Mark
    /// evidence (K1); None: the point rows have no price law.
    pub fn price_response(&self) -> Option<&crate::joint::response::PriceResponse> {
        self.official_mark_risk.as_ref().filter(|evidence| evidence.price_response_unavailable.is_none())
            .and_then(|evidence| evidence.price_response.as_ref())
    }

    /// The published response whether or not it applies to valuation: what
    /// the prospective score keeps scoring.
    pub fn scored_price_response(&self) -> Option<&crate::joint::response::PriceResponse> {
        self.official_mark_risk.as_ref().and_then(|evidence| evidence.price_response.as_ref())
    }

    /// Why the continuation carries no price response, when it has none
    /// (for the Unknown text of a decision and the status page).
    pub fn price_response_unavailable(&self) -> Option<&str> {
        self.official_mark_risk.as_ref().and_then(|evidence| evidence.price_response_unavailable.as_deref())
    }

    pub fn validate_inventory_reference(&self, values: &InventoryValues) -> Result<()> {
        if self.structural_orders.is_none() && self.uncovered_command.is_none() {
            return Ok(());
        }
        let reference = self.resting_inventory_reference.as_ref()
            .ok_or("Unknown: order continuation evidence lacks an inventory reference domain")?;
        values.require_reference_envelope(reference)
    }

    /// Time support and whole-path cash from the action cut through disposal.
    /// An unresolved command result inside the structural domain, whose
    /// prices and capacity the kernel checked against it.
    pub(super) fn unresolved_command_path(
        &self, concurrent_lots: u64, initial_requests: f64,
    ) -> Result<InventoryReviewPath> {
        if self.structural_orders.is_none() {
            return Err("Unknown: missing structural clearance for command review outcome".into());
        }
        let bounds = self.uncovered_command.as_ref()
            .ok_or("Unknown: unresolved command lacks conditional path evidence")?;
        Self::command_path(bounds, concurrent_lots, initial_requests)
    }

    pub(super) fn terminal_truncated_command_path(
        &self, bounds: &ContinuationLotBounds, concurrent_lots: u64, initial_requests: f64,
    ) -> Result<InventoryReviewPath> {
        bounds.validate(self.maximum_remaining_seconds)?;
        Self::command_path(bounds, concurrent_lots, initial_requests)
    }

    fn command_path(
        bounds: &ContinuationLotBounds, concurrent_lots: u64, initial_requests: f64,
    ) -> Result<InventoryReviewPath> {
        if concurrent_lots > u64::from(bounds.maximum_concurrent_lots.unwrap_or(0)) {
            return Err("Unknown: command path evidence does not cover concurrent orders".into());
        }
        let mut fixed = bounds.disposal.clone();
        let requests = super::reward::REQUESTS;
        fixed.resources[requests] = fixed.resources[requests].add(Interval::point(initial_requests))?;
        Ok(InventoryReviewPath {
            conditional_evidence_sha256: None,
            remaining_seconds: bounds.remaining_seconds,
            per_second: bounds.per_second.clone(),
            before_end_jumps: bounds.before_end_jumps.clone(),
            fixed,
        })
    }

    pub(super) fn structural_covers_prices(&self, mut prices: impl Iterator<Item = i64>) -> bool {
        self.structural_orders.as_ref().is_some_and(|domain| prices.all(|price| domain.covers_price(price)))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContinuationTransport {
    pub model_sha256: String,
    pub evidence_through: Watermark,
    pub valuation_cut_sha256: String,
    pub continuation: std::sync::Arc<LocalContinuation>,
    /// Change to the source policy's frozen score under the candidate inputs
    /// at this transport's valuation cut. Includes zero for stopped branches.
    #[serde(deserialize_with = "Option::deserialize")]
    pub frozen_score_change: Option<Interval>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlSnapshot {
    #[serde(skip)]
    pub sha256_cache: std::sync::OnceLock<String>,
    pub schema_version: u32,
    pub model_sha256: String,
    pub market_scope_sha256: String,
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
    /// Stationary Wait evidence in inventory lattice order.
    pub stationary_wait_coverage: std::sync::Arc<[bool]>,
    pub constraints: OperatingConstraints,
    #[serde(deserialize_with = "Option::deserialize")]
    pub transport: Option<ContinuationTransport>,
}

impl PartialEq for ControlSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.sha256().ok() == other.sha256().ok()
    }
}
impl ControlSnapshot {
    pub fn market_scope(model: &Model) -> Result<String> {
        model.market_scope_sha256(|| crate::joint::controller::fingerprint(&(
            "control-reference-market-scope-v1", model.market_basis_sha256()?, &model.support,
        )))
    }

    pub fn active_model_sha256(&self) -> &str {
        self.transport.as_ref().map_or(self.model_sha256.as_str(), |transport| transport.model_sha256.as_str())
    }

    pub fn active_evidence_through(&self) -> &Watermark {
        self.transport.as_ref().map_or(&self.evidence_through, |transport| &transport.evidence_through)
    }

    pub fn active_published_at_ns(&self) -> u64 {
        self.transport.as_ref().map_or(self.published_at_ns, |transport| transport.continuation.valid_from_ns)
    }

    pub fn active_valid_until_ns(&self) -> u64 {
        let limit = self.valid_until_ns.min(self.active_continuation().valid_until_ns);
        match &self.continuation.approximation {
            ContinuationApproximation::LocalReview { review_end_ns, .. } => limit.min(*review_end_ns),
            _ => limit,
        }
    }

    pub fn active_continuation(&self) -> &LocalContinuation {
        self.transport.as_ref().map_or(self.continuation.as_ref(), |transport| transport.continuation.as_ref())
    }

    pub fn try_transport(
        &self, model: &Model, model_sha256: &str, through: &Watermark, valuation_cut_sha256: String,
        continuation: std::sync::Arc<LocalContinuation>,
    ) -> Result<Self> {
        if self.market_scope_sha256 != Self::market_scope(model)?
            || !through.covers(self.active_evidence_through())
            || !model.evidence_covered_by(through)
            || continuation.valid_from_ns < self.active_published_at_ns()
            || (model_sha256 == self.active_model_sha256()
                && through.sequence <= self.active_evidence_through().sequence)
        {
            return Err("reference transport exceeds the original market scope".into());
        }
        let mut result = self.clone();
        result.sha256_cache = Default::default();
        result.transport = Some(ContinuationTransport {
            model_sha256: model_sha256.to_owned(), evidence_through: through.clone(),
            valuation_cut_sha256, continuation, frozen_score_change: None,
        });
        result.validate_transport()?;
        Ok(result)
    }

    fn validate_transport(&self) -> Result<()> {
        let Some(transport) = &self.transport else { return Ok(()) };
        let fresh = &transport.continuation;
        let source = &self.continuation;
        if let Some(change) = transport.frozen_score_change {
            change.validate()?;
            if !change.contains(0.0) {
                return Err("frozen score change must include stopped branches".into());
            }
        }
        transport.evidence_through.validate()?;
        fresh.validate_inputs()?;
        if !is_sha256(&transport.model_sha256)
            || (transport.model_sha256 == self.model_sha256
                && transport.evidence_through.sequence <= self.evidence_through.sequence)
            || !is_sha256(&transport.valuation_cut_sha256)
            || !transport.evidence_through.covers(&self.evidence_through)
            || !matches!(source.approximation, ContinuationApproximation::LocalReview { .. })
            || !matches!(fresh.approximation, ContinuationApproximation::ProvisionalRenewal)
            || !self.covers_source(fresh.valid_from_ns) || self.review_expired(fresh.valid_from_ns)
            || fresh.operating_end_ns != source.operating_end_ns
            || !fresh.inventory_boundary.same_schedule(&source.inventory_boundary)
        {
            return Err("reference transport differs in time, terminal inventory or Funding domain".into());
        }
        if fresh.official_mark_risk.as_ref().is_none_or(|risk| !transport.evidence_through.covers(&risk.through))
            || fresh.terminal_exit.as_ref().is_none_or(|exit| {
                !transport.evidence_through.covers(&exit.scope.through)
                    || exit.scope.authorization_sha256 != self.authorization_sha256
                    || exit.scope.model_sha256 != transport.model_sha256
            })
            || fresh.funding_evidence.as_ref().is_none_or(|funding| {
                !transport.evidence_through.covers(&funding.through)
                    || funding.authorization_sha256 != self.authorization_sha256
                    || funding.model_sha256 != transport.model_sha256
                    || funding.valuation_cut_sha256 != transport.valuation_cut_sha256
            })
        {
            return Err("reference transport lacks current short-term evidence".into());
        }
        fresh.validate_inventory_reference(&self.inventory_values)
    }

    pub fn transport_requires_frozen_bound(&self) -> bool {
        self.transport.as_ref().is_some_and(|transport| {
            !transport.continuation.inventory_boundary.same_cash_boundary(&self.continuation.inventory_boundary)
        })
    }

    pub fn validate(&self) -> Result<()> {
        self.require_current_schema()?;
        if !is_sha256(&self.model_sha256)
            || !is_sha256(&self.market_scope_sha256)
            || !is_sha256(&self.authorization_sha256)
            || !is_sha256(&self.valuation_cut_sha256)
            || self.valid_until_ns <= self.published_at_ns
            || self.valid_until_ns > self.expires_ns
            || !self.review_seconds.is_finite()
            || self.review_seconds <= 0.0
        {
            return Err("invalid control snapshot identity or validity".into());
        }
        self.continuation.validate()?;
        if self.continuation.official_mark_risk.as_ref().is_some_and(|risk| !self.evidence_through.covers(&risk.through)) {
            return Err("Unknown: Official Mark risk evidence follows the committed snapshot cut".into());
        }
        if self.continuation.terminal_exit.as_ref().is_some_and(|exit| {
            let scope = &exit.scope;
            !self.evidence_through.covers(&scope.through) || scope.authorization_sha256 != self.authorization_sha256
                || scope.model_sha256 != self.model_sha256
        }) {
            return Err("Unknown: terminal exit law belongs to another model, authorization or evidence cut".into());
        }
        if self.continuation.funding_evidence.as_ref().is_some_and(|funding| {
            !self.evidence_through.covers(&funding.through) || funding.authorization_sha256 != self.authorization_sha256
                || funding.model_sha256 != self.model_sha256 || funding.valuation_cut_sha256 != self.valuation_cut_sha256
        }) {
            return Err("Unknown: Funding evidence belongs to another model, authorization or evidence cut".into());
        }
        self.inventory_values.validate(&self.continuation.inventory_boundary, self.continuation.maximum_remaining_seconds)?;
        self.continuation.validate_inventory_reference(&self.inventory_values)?;
        if let ContinuationApproximation::LocalReview { cut_sha256, values_sha256, wait_coverage_sha256, frozen_policy, .. } = &self.continuation.approximation {
            frozen_policy.validate(self.inventory_values.lots())?;
            if self.published_at_ns != self.continuation.valid_from_ns || cut_sha256 != &self.valuation_cut_sha256
                || *values_sha256 != crate::joint::controller::fingerprint(&self.inventory_values)?
                || *wait_coverage_sha256 != crate::joint::controller::fingerprint(&self.stationary_wait_coverage)?
            {
                return Err("local review differs from its source cut, values or stationary Wait coverage".into());
            }
        }
        if self.stationary_wait_coverage.len() != self.inventory_values.lots().len() {
            return Err("stationary Wait evidence does not cover the inventory lattice".into());
        }
        if !self.continuation.applies(
            &self.continuation.market_parameters_sha256, self.expires_ns, self.published_at_ns,
        ) || self.valid_until_ns > self.continuation.valid_until_ns
        {
            return Err("control snapshot exceeds its local continuation evidence".into());
        }
        self.evidence_through.validate()?;
        self.validate_transport()?;
        if self.transport_requires_frozen_bound()
            && self.transport.as_ref().is_none_or(|transport| transport.frozen_score_change.is_none())
        {
            return Err("reference transport changes cash boundaries without a frozen score bound".into());
        }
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
        self.covers_source(now_ns)
            && self.transport.as_ref().is_none_or(|transport| {
                (transport.continuation.valid_from_ns..transport.continuation.valid_until_ns).contains(&now_ns)
            })
    }

    pub fn covers_source(&self, now_ns: u64) -> bool {
        self.schema_version == SNAPSHOT_SCHEMA_VERSION && (self.published_at_ns..self.valid_until_ns).contains(&now_ns)
    }

    /// Whether half of the time this reference covers has passed since the
    /// cut its values were solved at. The cover ends at `active_valid_until_ns`
    /// (validity, review end, and a transport's own continuation); a
    /// transport keeps the cut and the end of its source, it extends neither.
    /// A solve bounded by half of the window it publishes with and started by
    /// then installs before this cover ends, so consecutive controls cover
    /// the operating time without gaps.
    pub fn renewal_due(&self, now_ns: u64) -> bool {
        let covered_ns = self.active_valid_until_ns().saturating_sub(self.published_at_ns);
        now_ns >= self.published_at_ns.saturating_add(covered_ns / 2)
    }

    pub fn review_expired(&self, now_ns: u64) -> bool {
        matches!(
            &self.continuation.approximation,
            ContinuationApproximation::LocalReview { review_end_ns, .. } if now_ns >= *review_end_ns
        )
    }
}
