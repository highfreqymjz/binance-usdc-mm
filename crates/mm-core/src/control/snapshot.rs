//! Immutable operating evidence, prices of constraints and local continuation
//! bounds, including the Learner-selected inventory reference policy.
use super::interval::Interval;
use super::inventory::{
    InventoryBoundary, InventoryPolicy, InventoryQuery, InventoryReviewPath, InventoryState,
    InventoryValues, ReferenceQuote, SolverWork, reserve_solver_items,
};
use super::kernel::{KernelOrder, RestingAge};
use super::mark_risk::{MarkVariation, OfficialMarkRiskEvidence};
use super::model::{Watermark, is_sha256};
use super::reward::{MixtureScratch, OperatingConstraints, ValueVector};
use super::terminal::{TerminalExitEvidence, TerminalExitRow};
use crate::Result;
use serde::{Deserialize, Serialize};

/// Quote advantage and ranking margins use the final published continuation.
pub const SNAPSHOT_SCHEMA_VERSION: u32 = 41;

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
    /// A statistical row conditioned on this observed queue enclosure.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exact_queue: bool,
    #[serde(default)]
    pub order_total_lots: i64,
    pub minimum_observed_age_ns: u64,
    pub maximum_observed_age_ns: u64,
    pub minimum_remaining_lots: i64,
    pub maximum_remaining_lots: i64,
    pub per_second: ValueVector,
    pub before_end_jumps: ValueVector,
    pub disposal: ValueVector,
}

/// An action cut with forward-scored cash and clearance at this exact exposure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ClearanceScope {
    pub portfolio_lots: u32,
    pub bid_ticks: i64,
    pub inventory_lots: i64,
    pub operation: super::model::CommandOperation,
    pub geometry: super::model::CommandGeometry,
    pub concurrent_orders_sha256: [u8; 32],
}

/// Independently qualified joint execution values for a provisional solve.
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
    pub scored_order_lots: Vec<u32>,
    pub clearance_scopes: Vec<ClearanceScope>,
    pub clearance_branches: Vec<(ClearanceScope, super::model::CommandEffectKey, bool)>,
    pub resting_orders: Vec<RestingOrderBounds>,
    pub inventory_reference: ValueVector,
    pub pending_command: ContinuationLotBounds,
    pub uncovered_command: ContinuationLotBounds,
}

/// Signed rate bound for one settlement on the committed decision clock.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HorizonFundingSettlement {
    pub earliest_ns: u64,
    pub latest_ns: u64,
    pub rate: Interval,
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
    pub maximum_step_seconds: f64,
    pub poisson_tail_tolerance: f64,
    pub time_value_tolerance: ValueVector,
}

impl ContinuationSolverSettings {
    /// A comparison finer than one cash atom has no ledger resolution.
    /// Resource tolerances use the authorized rate in their own units.
    pub fn for_review(
        mandate: &crate::risk::OperatingAuthorization, money_decimals: u8, publication_bytes: usize,
    ) -> Result<Self> {
        let seconds = mandate.review_seconds;
        let atom = 10_f64.powi(-i32::from(money_decimals));
        let band = |scale: f64| Interval::new(0.0, scale.max(f64::MIN_POSITIVE));
        let settings = Self {
            // Work is counted in scalar evaluations. Allow a logarithmic
            // refinement pass over the number of interval cells that can fit
            // in one publication. Wall time and allocation checks can stop earlier.
            maximum_solver_work: {
                let cells = publication_bytes / std::mem::size_of::<Interval>();
                cells.checked_mul(usize::try_from(cells.checked_ilog2().unwrap_or(0) + 1)
                    .map_err(|_| "solver level count overflow")?).ok_or("solver work bound overflow")?
            },
            maximum_step_seconds: seconds,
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
            self.maximum_solver_work, self.maximum_step_seconds, self.poisson_tail_tolerance,
            &self.time_value_tolerance,
        )
    }
}

/// Each digest binds the supplied rows and their time and state-domain witness.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenewalReviewRegion {
    pub remaining_seconds: Interval,
    pub original_kernel_evidence_sha256: String,
}

/// Original operator rows for one remaining-time interval.
pub struct RenewalRegionRows {
    pub remaining_seconds: Interval,
    pub domains: Vec<RenewalDomainRows>,
}

/// Complete inventory rows enclosing the operator over one market domain.
/// The coverage witness must cover every reachable state by these domains.
/// Terminal-truncated laws enclose every window in the time region.
pub struct RenewalDomainRows {
    pub domain_evidence_sha256: String,
    pub states: Vec<InventoryState>,
}

/// Solver-only input. The serialized region list is derived from these rows.
pub struct RenewalReviewInputs {
    pub state_domain_evidence_sha256: String,
    pub terminal_region_seconds: f64,
    pub terminal_paths: Vec<RenewalTerminalDomain>,
    pub zero_time: RenewalBoundaryError,
    pub funding: Vec<RenewalFundingError>,
    pub region_rows: Vec<RenewalRegionRows>,
}

/// Each domain supplies joint outcomes from entry through the disposal cutoff,
/// including later reviews and all unresolved outcomes. Rows enclose every
/// entry time in the terminal region and are ordered by inventory lot.
#[derive(Serialize)]
pub struct RenewalTerminalDomain {
    pub domain_evidence_sha256: String,
    pub path_law_sha256: String,
    pub rows: Vec<TerminalExitRow>,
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
/// semigroup error remains in InventoryValues. Bind the provisional
/// residual operand and the published policy and corrected values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenewalErrorCertificate {
    pub inventory_decisions_sha256: String,
    pub inventory_values_sha256: String,
    pub residual: RenewalResidualEvidence,
}

/// Original-operator evidence completed before correcting or rescanning H.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenewalResidualEvidence {
    pub coverage: RenewalReviewCoverage,
    /// Rate enclosures in the order of the covered regions.
    pub residual_per_second: Vec<ValueVector>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenewalReviewCoverage {
    pub original_policy_sha256: String,
    pub provisional_inventory_values_sha256: String,
    pub continuation_inputs_sha256: String,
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
    /// Total error over zero-time changes before entry to the terminal region.
    pub zero_time: RenewalBoundaryError,
    /// Funding discrepancies before entry to the terminal region, beyond
    /// the cash already included in a review residual.
    pub funding: Vec<RenewalFundingError>,
    pub regions: Vec<RenewalReviewRegion>,
}

impl RenewalBoundaryError {
    fn validate(&self) -> Result<()> {
        if !is_sha256(&self.evidence_sha256) {
            return Err("Unknown: renewal boundary lacks original-operator evidence".into());
        }
        self.error.validate()
    }
}

impl RenewalReviewCoverage {
    fn validate(&self, boundary: &InventoryBoundary) -> Result<()> {
        if [
            &self.original_policy_sha256, &self.provisional_inventory_values_sha256, &self.market_parameters_sha256,
            &self.continuation_inputs_sha256,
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
        let mut remaining = self.terminal_region_seconds;
        for region in &self.regions {
            region.remaining_seconds.validate()?;
            if region.remaining_seconds.lower != remaining
                || region.remaining_seconds.upper <= remaining
                || region.remaining_seconds.upper > self.maximum_horizon_seconds
                || !is_sha256(&region.original_kernel_evidence_sha256)
            {
                return Err("Unknown: renewal residual regions leave a gap or overlap".into());
            }
            remaining = region.remaining_seconds.upper;
        }
        if remaining != self.maximum_horizon_seconds || self.funding.len() != boundary.funding.len() {
            return Err("Unknown: renewal certificate lacks complete time or Funding coverage".into());
        }
        for (proof, cash) in self.funding.iter().zip(&boundary.funding) {
            proof.contribution.validate()?;
            if proof.settlement_ns != cash.settlement_ns {
                return Err("Unknown: renewal certificate changes a Funding boundary".into());
            }
        }
        Ok(())
    }
}

impl RenewalReviewInputs {
    pub(crate) fn terminal_error(
        &self, provisional: &InventoryValues, exit: &TerminalExitEvidence,
        policy_sha256: &str, work: &mut dyn SolverWork,
    ) -> Result<RenewalBoundaryError> {
        if self.terminal_paths.is_empty() {
            return Err("Unknown: terminal review region lacks complete paths through disposal".into());
        }
        let remaining = Interval::new(0.0, self.terminal_region_seconds)?;
        let lots = provisional.lots();
        reserve_solver_items::<ValueVector>(work, lots.len())?;
        let mut query = InventoryQuery::new(provisional);
        let reference = lots.iter().map(|&lot| query.evaluate_with_work((lot, lot), remaining, work))
            .collect::<Result<Vec<_>>>()?;
        let mut error = ValueVector::zero();
        let mut scratch = MixtureScratch::default();
        for domain in &self.terminal_paths {
            work.charge(domain.rows.len().checked_add(1).ok_or("terminal path work overflow")?)?;
            if !is_sha256(&domain.domain_evidence_sha256) || !is_sha256(&domain.path_law_sha256)
                || !domain.rows.iter().map(|row| row.inventory_lots).eq(lots.iter().copied())
            {
                return Err("Unknown: terminal paths lack a domain, path law or complete inventory lattice".into());
            }
            for (row, current) in domain.rows.iter().zip(&reference) {
                let path = row.conditional_value(exit.opening_mark_money_per_lot, &mut scratch, work)?;
                error = error.hull(&path.sub(current)?)?;
            }
        }
        work.reserve(1 << 16)?;
        Ok(RenewalBoundaryError {
            evidence_sha256: crate::joint::controller::fingerprint(&(
                "renewal-terminal-paths-v2", &self.state_domain_evidence_sha256,
                policy_sha256, exit, remaining, &self.terminal_paths,
            ))?,
            error,
        })
    }

    pub(crate) fn evaluate(
        mut coverage: RenewalReviewCoverage, region_rows: Vec<RenewalRegionRows>,
        policy: &InventoryPolicy, values: &InventoryValues, boundary: &InventoryBoundary,
        work: &mut dyn SolverWork,
    ) -> Result<RenewalResidualEvidence> {
        let count = region_rows.len();
        work.charge(count)?;
        reserve_solver_items::<RenewalReviewRegion>(work, count)?;
        reserve_solver_items::<ValueVector>(work, count)?;
        coverage.regions.reserve(count);
        let mut residual_per_second = Vec::with_capacity(count);
        for region in region_rows {
            if region.domains.is_empty() {
                return Err("Unknown: time region lacks original review rows for reachable market states".into());
            }
            work.charge(region.domains.len())?;
            reserve_solver_items::<(&str, String)>(work, region.domains.len())?;
            reserve_solver_items::<[u8; 64]>(work, region.domains.len())?;
            let mut domain_rows = Vec::with_capacity(region.domains.len());
            let mut rate: Option<ValueVector> = None;
            for domain in &region.domains {
                if !is_sha256(&domain.domain_evidence_sha256) {
                    return Err("Unknown: original review rows lack a regional domain witness".into());
                }
                let rows_sha = policy.renewal_region_rows_sha256(
                    &domain.states, coverage.operating_end_ns, work,
                )?;
                let domain_rate = policy.renewal_residual_rate_for_region(
                    &domain.states, values, region.remaining_seconds, work,
                )?;
                rate = Some(match rate {
                    Some(previous) => previous.hull(&domain_rate)?,
                    None => domain_rate,
                });
                domain_rows.push((domain.domain_evidence_sha256.as_str(), rows_sha));
            }
            let original_kernel_evidence_sha256 = crate::joint::controller::fingerprint(&(
                "renewal-review-region-v2", &coverage.state_domain_evidence_sha256,
                region.remaining_seconds, domain_rows,
            ))?;
            coverage.regions.push(RenewalReviewRegion {
                remaining_seconds: region.remaining_seconds, original_kernel_evidence_sha256,
            });
            residual_per_second.push(rate.ok_or("missing original review residual rate")?);
        }
        coverage.validate(boundary)?;
        Ok(RenewalResidualEvidence { coverage, residual_per_second })
    }
}

impl RenewalResidualEvidence {
    /// Reviews may cross time-region edges. Use the rate envelope over the
    /// whole horizon and include each separately certified exceptional error.
    pub(crate) fn cumulative_error(&self, boundary: &InventoryBoundary) -> Result<ValueVector> {
        self.coverage.validate(boundary)?;
        if self.residual_per_second.len() != self.coverage.regions.len() {
            return Err("Unknown: renewal residual rate vector does not cover every region".into());
        }
        let zero = ValueVector::zero();
        let rate = self.residual_per_second.iter().try_fold(zero.clone(), |rate, region| {
            region.validate()?;
            rate.hull(region)
        })?;
        let mut error = rate.scale(Interval::point(self.coverage.maximum_horizon_seconds))?
            .add(&self.coverage.terminal.error.hull(&zero)?)?
            .add(&self.coverage.zero_time.error.hull(&zero)?)?;
        for proof in &self.coverage.funding {
            error = error.add(&proof.contribution.error.hull(&zero)?)?;
        }
        error.hull(&zero)
    }
}

impl RenewalErrorCertificate {
    pub(crate) fn seal(
        residual: RenewalResidualEvidence, values: &InventoryValues, decisions: &[InventoryDecision],
        work: &mut dyn SolverWork,
    ) -> Result<Self> {
        values.admit_fingerprint(work)?;
        work.charge(decisions.len())?;
        Ok(Self {
            inventory_decisions_sha256: crate::joint::controller::fingerprint(&(
                "renewal-final-inventory-decisions-v1", decisions,
            ))?,
            inventory_values_sha256: crate::joint::controller::fingerprint(values)?,
            residual,
        })
    }

    fn validate_final_reference(&self, values: &InventoryValues, decisions: &[InventoryDecision]) -> Result<()> {
        if self.residual.coverage.inventory_lots.as_slice() != values.lots()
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
        provisional_values_sha256: String,
        values_sha256: String,
        decisions_sha256: String,
        residual: ValueVector,
    },
    /// Internal solve input. A draft cannot be serialized, validated for
    /// publication, or installed by the Trader.
    #[serde(skip)]
    ProvisionalRenewal,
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
    pub maximum_order_portfolio_lots: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scored_order_lots: Vec<u32>,
    #[serde(default)]
    pub clearance_scopes: Vec<ClearanceScope>,
    #[serde(default)]
    pub clearance_branches: Vec<(ClearanceScope, super::model::CommandEffectKey, bool)>,
    pub approximation: ContinuationApproximation,
    #[serde(deserialize_with = "Option::deserialize")]
    pub official_mark_risk: Option<OfficialMarkRiskEvidence>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub terminal_exit: Option<TerminalExitEvidence>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub funding_evidence: Option<HorizonFundingEvidence>,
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
    pub(super) fn covers_order_portfolio(&self, lots: u64, has_other_orders: bool) -> bool {
        !has_other_orders && (lots == 0 || u32::try_from(lots)
            .is_ok_and(|n| self.scored_order_lots.binary_search(&n).is_ok()))
    }

    pub fn matches_solve_inputs(&self, fresh: &Self) -> Result<bool> {
        match (&self.approximation, &fresh.approximation) {
            (ContinuationApproximation::FrozenRenewal { certificate },
                ContinuationApproximation::ProvisionalRenewal) => {
                Ok(certificate.residual.coverage.continuation_inputs_sha256 == fresh.renewal_inputs_sha256()?)
            }
            (ContinuationApproximation::LocalReview { inputs_sha256, .. }, ContinuationApproximation::ProvisionalRenewal) =>
                Ok(inputs_sha256 == &fresh.renewal_inputs_sha256()?),
            (ContinuationApproximation::ExactSettledFlat, ContinuationApproximation::ExactSettledFlat) =>
                Ok(self == fresh),
            _ => Ok(false),
        }
    }

    pub(crate) fn renewal_inputs_sha256(&self) -> Result<String> {
        let boundary = &self.inventory_boundary;
        let original_inputs = (
            "renewal-continuation-inputs-v2",
            (&self.evidence_sha256, &self.market_parameters_sha256, self.operating_end_ns,
                self.valid_from_ns, self.valid_until_ns, self.maximum_remaining_seconds, self.maximum_gross_lots, self.maximum_order_portfolio_lots),
            (&self.clearance_branches, &self.clearance_scopes, &self.official_mark_risk, &self.resting_orders, &self.resting_inventory_reference,
                &self.pending_command, &self.joint_resting_residual, &self.uncovered_command),
            (&self.terminal_exit, &self.funding_evidence, &boundary.terminal,
                boundary.maximum_step_seconds, boundary.poisson_tail_tolerance,
                boundary.maximum_solver_work, &boundary.time_value_tolerance, &boundary.funding),
        );
        if self.scored_order_lots.is_empty() {
            return crate::joint::controller::fingerprint(&original_inputs);
        }
        crate::joint::controller::fingerprint(&("scored-order-lots-v1", original_inputs, &self.scored_order_lots))
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_inputs()?;
        match &self.approximation {
            ContinuationApproximation::ProvisionalRenewal =>
                Err("Unknown: provisional renewal cannot be published".into()),
            ContinuationApproximation::FrozenRenewal { certificate } => {
                let coverage = &certificate.residual.coverage;
                if !is_sha256(&certificate.inventory_decisions_sha256)
                    || !is_sha256(&certificate.inventory_values_sha256)
                    || coverage.continuation_inputs_sha256 != self.renewal_inputs_sha256()?
                    || coverage.maximum_horizon_seconds != self.maximum_remaining_seconds
                    || coverage.market_parameters_sha256 != self.market_parameters_sha256
                    || coverage.operating_end_ns != self.operating_end_ns
                    || certificate.residual.cumulative_error(&self.inventory_boundary)? != self.inventory_boundary.model_error
                {
                    return Err("Unknown: renewal certificate differs from the continuation boundary".into());
                }
                Ok(())
            }
            ContinuationApproximation::LocalReview { review_end_ns, inputs_sha256, cut_sha256, valuation_inputs_sha256, policy_sha256,
                provisional_values_sha256, values_sha256, decisions_sha256, stationary_wait_inputs, residual } => {
                if valuation_inputs_sha256.as_ref().is_some_and(|hash| !is_sha256(hash))
                    || stationary_wait_inputs.as_ref().is_some_and(|hash| !is_sha256(hash))
                    || *review_end_ns <= self.valid_from_ns || *review_end_ns > self.valid_until_ns
                    || self.maximum_gross_lots == 0 || *inputs_sha256 != self.renewal_inputs_sha256()?
                    || [cut_sha256, policy_sha256, provisional_values_sha256, values_sha256, decisions_sha256]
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
        if !self.clearance_branches.windows(2).all(|pair| pair[0] < pair[1])
            || self.clearance_branches.iter().any(|(scope, key, _)| self.clearance_scopes.binary_search(scope).is_err()
                || (key.operation, key.geometry, key.concurrent_orders_sha256) != (scope.operation, scope.geometry, scope.concurrent_orders_sha256))
            || !self.clearance_scopes.windows(2).all(|pair| pair[0] < pair[1])
            || self.clearance_scopes.iter().any(|scope| scope.portfolio_lots == 0
                || scope.portfolio_lots > self.maximum_order_portfolio_lots
                || scope.inventory_lots.unsigned_abs().saturating_add(u64::from(scope.portfolio_lots)) > u64::from(self.maximum_gross_lots)) {
            return Err("invalid direct clearance evidence domain".into());
        }
        if self.scored_order_lots.windows(2).any(|pair| pair[0] >= pair[1])
            || self.scored_order_lots.iter().any(|n| *n == 0 || *n > self.maximum_order_portfolio_lots)
            || self.maximum_order_portfolio_lots > self.maximum_gross_lots || !is_sha256(&self.evidence_sha256)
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
            self.terminal_exit.as_ref().ok_or("Unknown: nonflat inventory lacks authorized terminal exit evidence")?
                .validate(&self.inventory_boundary.terminal, self.operating_end_ns)?;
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
            for (settlement, cash) in funding.settlements.iter().zip(&self.inventory_boundary.funding) {
                settlement.rate.validate()?;
                if !is_sha256(&settlement.rate_evidence_sha256)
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
                || !self.resting_orders.is_empty()
                || self.resting_inventory_reference.is_some()
                || self.pending_command.is_some()
                || self.joint_resting_residual.is_some()
                || self.uncovered_command.is_some()
                || !self.inventory_boundary.funding.is_empty())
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
        if self.inventory_boundary.funding.iter().any(|cash| cash.earliest_remaining_seconds > self.maximum_remaining_seconds
            || cash.settlement_ns > self.operating_end_ns
            || cash.earliest_ns < self.valid_until_ns
            || cash.earliest_remaining_seconds != self.operating_end_ns.saturating_sub(cash.earliest_ns) as f64 / 1e9
            || cash.remaining_seconds != self.operating_end_ns.saturating_sub(cash.settlement_ns) as f64 / 1e9)
        {
            return Err("Funding schedule exceeds continuation horizon".into());
        }
        for bounds in &self.resting_orders {
            bounds.ahead_lots.validate()?;
            if !matches!(bounds.side, -1 | 1) || bounds.price_ticks <= 0
                || bounds.ahead_lots.lower < 0.0 || bounds.minimum_remaining_lots <= 0
                || bounds.minimum_observed_age_ns > bounds.maximum_observed_age_ns
                || bounds.order_total_lots < bounds.maximum_remaining_lots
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
            bounds.validate(self.maximum_remaining_seconds)?;
            if bounds.maximum_concurrent_lots.is_some_and(|lots| lots > self.maximum_gross_lots) {
                return Err("command path concurrency exceeds its certified gross domain".into());
            }
        }
        Ok(())
    }

    pub(crate) fn covers_order_price(&self, order: &super::kernel::KernelOrder) -> bool {
        self.resting_orders.iter().any(|row| row.order_total_lots == order.total_lots && row.side == order.side && row.price_ticks == order.price_ticks
            && (row.minimum_remaining_lots..=row.maximum_remaining_lots).contains(&order.remaining_lots))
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

    pub fn validate_inventory_reference(&self, values: &InventoryValues) -> Result<()> {
        if self.resting_orders.is_empty() && self.joint_resting_residual.is_none()
            && self.pending_command.is_none() && self.uncovered_command.is_none() {
            return Ok(());
        }
        let reference = self.resting_inventory_reference.as_ref()
            .ok_or("Unknown: order continuation evidence lacks an inventory reference domain")?;
        values.require_reference_envelope(reference)
    }

    fn minimum_supported_command_time(&self, now_ns: u64) -> Option<f64> {
        if !(self.valid_from_ns..self.valid_until_ns).contains(&now_ns) {
            return None;
        }
        let remaining = self.operating_end_ns.checked_sub(now_ns)? as f64 / 1e9;
        let pending = self.pending_command.as_ref()?.remaining_seconds;
        let uncovered = self.uncovered_command.as_ref()?.remaining_seconds;
        if !pending.contains(remaining) || !uncovered.contains(remaining) {
            return None;
        }
        Some(pending.lower.max(uncovered.lower))
    }

    pub fn covers_command_paths(&self, now_ns: u64) -> bool {
        self.minimum_supported_command_time(now_ns).is_some()
    }

    fn command_paths_valid_until(&self, now_ns: u64) -> Option<u64> {
        let minimum_remaining = self.minimum_supported_command_time(now_ns)?;
        let mut first = now_ns.checked_add(1)?;
        let mut last = self.valid_until_ns.min(self.operating_end_ns);
        // Find the first excluded clock using the same conversion as the
        // pointwise gate. The upper endpoint is already exclusive.
        while first < last {
            let midpoint = first + (last - first) / 2;
            let remaining = (self.operating_end_ns - midpoint) as f64 / 1e9;
            if remaining >= minimum_remaining {
                first = midpoint + 1;
            } else {
                last = midpoint;
            }
        }
        (last > now_ns).then_some(last)
    }

    /// Time support and whole-path cash from the action cut through disposal.
    pub(super) fn unresolved_command_path(
        &self, scope: ClearanceScope, key: super::model::CommandEffectKey, outstanding: bool, concurrent_lots: u64, initial_requests: f64,
    ) -> Result<InventoryReviewPath> {
        if self.clearance_branches.binary_search(&(scope, key, outstanding)).is_err() {
            return Err("Unknown: missing conditional clearance for command review outcome".into());
        }
        let bounds = if outstanding { &self.pending_command } else { &self.uncovered_command };
        let bounds = bounds.as_ref().ok_or("Unknown: unresolved command lacks conditional path evidence")?;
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
            bound.order_total_lots == order.total_lots && bound.side == order.side && bound.price_ticks == order.price_ticks
                && (!bound.exact_queue || bound.ahead_lots == order.ahead_lots)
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
    /// Select an observed private deadline fitting the current absolute end.
    /// Every event and outcome is subsequently re-priced on this same clock.
    pub(crate) fn working_review_end(&self, model: &super::model::Model, inputs: &super::select::ControlInputs<'_>, limit: u64,
        transition: &WorkingTransition) -> Option<u64> {
        let end = match &self.continuation.approximation {
            ContinuationApproximation::LocalReview { review_end_ns, .. } => limit.min(*review_end_ns),
            _ => limit,
        };
        let now = inputs.now_ns;
        let room = end.checked_sub(now)?.min(transition.review_duration_ns);
        if room == transition.review_duration_ns { return now.checked_add(room); }
        let proof = model.execution.qualification.as_ref()?;
        let scope = super::select::working_command_scope(inputs, &transition.candidate).ok()?;
        let duration = proof.command_effects.iter().filter(|cell|
            (cell.key.operation, cell.key.geometry, cell.key.concurrent_orders_sha256) == scope
                && cell.key.event == super::kernel::EventTag::Horizon && cell.key.end_ns > 0
                && cell.key.end_ns <= room && cell.key.start_ns == cell.key.end_ns)
            .map(|cell| cell.key.end_ns).max()?;
        now.checked_add(duration)
    }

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
        Some(model.economic_valid_until(now_ns)?.min(continuation.command_paths_valid_until(now_ns)?))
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
        if let ContinuationApproximation::LocalReview { cut_sha256, values_sha256, decisions_sha256, .. } = &self.continuation.approximation {
            if self.published_at_ns != self.continuation.valid_from_ns || cut_sha256 != &self.valuation_cut_sha256
                || *values_sha256 != crate::joint::controller::fingerprint(&self.inventory_values)?
                || *decisions_sha256 != crate::joint::controller::fingerprint(&self.inventory_decisions)?
            {
                return Err("local review differs from its source cut, values or decisions".into());
            }
        }
        if let ContinuationApproximation::FrozenRenewal { certificate } = &self.continuation.approximation {
            if certificate.residual.coverage.authorization_sha256 != self.authorization_sha256
                || certificate.residual.coverage.valuation_cut_sha256 != self.valuation_cut_sha256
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
        self.schema_version == SNAPSHOT_SCHEMA_VERSION && now_ns >= self.published_at_ns && now_ns < self.valid_until_ns
    }
}
