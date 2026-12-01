//! Immutable operating evidence, prices of constraints and local continuation
//! bounds, including the Learner-selected inventory reference policy.
use super::interval::Interval;
use super::inventory::{
    FrozenInventoryPolicy, InventoryBoundary, InventoryReviewPath, InventoryValues,
};
use super::kernel::{KernelOrder, RestingAge};
use super::mark_risk::{MarkVariation, OfficialMarkRiskEvidence};
use super::model::{Model, Watermark, is_sha256};
use super::reward::{OperatingConstraints, ValueVector};
use super::terminal::TerminalExitEvidence;
use crate::Result;
use serde::{Deserialize, Serialize};

/// Quote advantage and ranking margins use the final published continuation.
pub const SNAPSHOT_SCHEMA_VERSION: u32 = 50;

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

/// Structural resting-order and command domain, without execution history.
///
/// Every own order priced inside `[minimum_price_ticks, maximum_price_ticks]`
/// whose portfolio stays within the continuation's gross and order capacity
/// is valued by the same whole-path envelope: worst-case fills of the whole
/// capacity at these prices against the Official Mark support, fees, fee
/// rounding, Funding, margin, requests and Mark variation through disposal.
/// The residual is that envelope relative to the inventory reference. It
/// contains zero, the residual of an order cancelled at the next review (the
/// cancel option); its upper end is the structural whole-path bound. It does
/// not depend on queue position, order age or the other orders, so one value
/// covers single orders, two-sided portfolios and every successor subset.
/// A kernel review step ends at its first public event, and one aggregate
/// trade has a single aggressor, so within that one event at most one side
/// fills. Over the rest of the path both orders can fill on different later
/// events in any order; the envelope bounds wealth for every such sequence of
/// both sides' fills up to the whole capacity, assuming neither exclusivity
/// nor independence across events. It is an enclosure, not the event-by-event
/// joint inventory moments (including the bid x ask cross term).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StructuralOrderDomain {
    pub minimum_price_ticks: i64,
    pub maximum_price_ticks: i64,
    pub residual: ValueVector,
}

impl StructuralOrderDomain {
    pub fn covers_price(&self, price_ticks: i64) -> bool {
        (self.minimum_price_ticks..=self.maximum_price_ticks).contains(&price_ticks)
    }

    fn validate(&self) -> Result<()> {
        self.residual.validate()?;
        if self.minimum_price_ticks <= 0 || self.minimum_price_ticks > self.maximum_price_ticks
            || self.residual.hull(&ValueVector::zero())? != self.residual
        {
            return Err("invalid structural order domain".into());
        }
        Ok(())
    }
}

/// One resting-order coordinate in a jointly observed portfolio cut.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestingPortfolioOrderBounds {
    pub source_order_index: u32,
    pub side: i8,
    pub price_ticks: i64,
    pub total_lots: i64,
    pub minimum_remaining_lots: i64,
    pub maximum_remaining_lots: i64,
    pub ahead_lots: Interval,
    pub minimum_resting_age_ns: u64,
    pub maximum_resting_age_ns: u64,
}

/// One explicitly observed successor subset of a jointly resting portfolio.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestingPortfolioSubsetBounds {
    pub inventory_lots: i64,
    pub members: Vec<RestingPortfolioOrderBounds>,
    pub residual: ValueVector,
}

/// Joint whole-path residuals indexed by source portfolio and observed
/// successor. The kernel checks coverage against each live branch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestingPortfolioBounds {
    pub inventory_lots: i64,
    pub spread_ticks: i64,
    pub orders: Vec<RestingPortfolioOrderBounds>,
    pub successor_inventory_lots: Vec<i64>,
    pub subsets: Vec<RestingPortfolioSubsetBounds>,
}

impl RestingPortfolioBounds {
    fn identity(&self) -> (i64, i64, Vec<(i8, i64, i64, i64, i64, u64, u64, u64, u64)>) {
        (self.inventory_lots, self.spread_ticks, self.orders.iter().map(|order| (
            order.side, order.price_ticks, order.total_lots,
            order.minimum_remaining_lots, order.maximum_remaining_lots,
            order.ahead_lots.lower.to_bits(), order.ahead_lots.upper.to_bits(),
            order.minimum_resting_age_ns, order.maximum_resting_age_ns,
        )).collect())
    }

    fn validate(&self, maximum_gross_lots: u32, maximum_portfolio_lots: u32) -> Result<()> {
        let count = self.orders.len();
        if count == 0 || count >= usize::BITS as usize || self.spread_ticks <= 0 {
            return Err("invalid joint resting portfolio domain".into());
        }
        let mut order_total = 0i64;
        for (index, order) in self.orders.iter().enumerate() {
            order.ahead_lots.validate()?;
            order_total = order_total.checked_add(order.total_lots)
                .ok_or("joint resting order total overflow")?;
            if order.source_order_index != index as u32
                || !matches!(order.side, -1 | 1) || order.price_ticks <= 0
                || order.total_lots <= 0 || order.minimum_remaining_lots <= 0
                || order.minimum_remaining_lots > order.maximum_remaining_lots
                || order.maximum_remaining_lots > order.total_lots
                || order.ahead_lots.lower < 0.0
                || order.minimum_resting_age_ns > order.maximum_resting_age_ns
                || (index > 0 && (
                    self.orders[index - 1].side,
                    self.orders[index - 1].price_ticks,
                    self.orders[index - 1].total_lots,
                ) > (order.side, order.price_ticks, order.total_lots))
            {
                return Err("invalid or unsorted joint resting order descriptor".into());
            }
        }
        if order_total > i64::from(maximum_gross_lots)
            || order_total > i64::from(maximum_portfolio_lots)
            || self.inventory_lots.unsigned_abs().saturating_add(order_total as u64)
                > u64::from(maximum_gross_lots)
        {
            return Err("joint resting source portfolio exceeds its certified exposure domain".into());
        }
        if self.successor_inventory_lots.is_empty()
            || self.successor_inventory_lots.windows(2).any(|pair| pair[0] >= pair[1])
            || self.successor_inventory_lots.binary_search(&self.inventory_lots).is_err()
        {
            return Err("joint resting successor inventory domain is invalid".into());
        }
        if self.subsets.is_empty() {
            return Err("joint resting evidence has no observed successors".into());
        }
        let mut previous_key = None;
        for subset in &self.subsets {
            subset.validate_successor(self.inventory_lots, &self.orders, maximum_gross_lots)?;
            let key = subset.key();
            if previous_key.is_some_and(|previous| previous >= key)
                || self.successor_inventory_lots.binary_search(&subset.inventory_lots).is_err()
            {
                return Err("joint resting successor subsets are unsorted or duplicated".into());
            }
            previous_key = Some(key);
        }
        Ok(())
    }
}

impl RestingPortfolioSubsetBounds {
    pub fn key(&self) -> (i64, usize) {
        (self.inventory_lots, self.members.iter()
            .fold(0usize, |mask, member| mask | (1usize << member.source_order_index)))
    }

    pub fn validate_successor(
        &self,
        source_inventory: i64,
        orders: &[RestingPortfolioOrderBounds],
        maximum_gross_lots: u32,
    ) -> Result<()> {
        if orders.len() >= usize::BITS as usize {
            return Err("joint resting portfolio exceeds subset mask capacity".into());
        }
        let mut mask = 0usize;
        let mut previous_index = None;
        for member in &self.members {
            let index = usize::try_from(member.source_order_index).map_err(|_| "joint resting member index overflow")?;
            let Some(origin) = orders.get(index) else {
                return Err("joint resting subset member is outside its source portfolio".into());
            };
            if previous_index.is_some_and(|previous| previous >= index)
                || member.side != origin.side || member.price_ticks != origin.price_ticks
                || member.total_lots != origin.total_lots
                || member.maximum_remaining_lots > origin.maximum_remaining_lots
                || member.minimum_remaining_lots <= 0
                || member.minimum_remaining_lots > member.maximum_remaining_lots
                || member.maximum_remaining_lots > member.total_lots
                || member.ahead_lots.validate().is_err()
                || member.ahead_lots.lower < 0.0
                || member.ahead_lots.upper > origin.ahead_lots.upper
                || member.minimum_resting_age_ns < origin.minimum_resting_age_ns
                || member.minimum_resting_age_ns > member.maximum_resting_age_ns
            {
                return Err("joint resting subset descriptor escapes its source domain".into());
            }
            mask |= 1usize << index;
            previous_index = Some(index);
        }
        let mut minimum_delta = 0i64;
        let mut maximum_delta = 0i64;
        let mut remaining_maximum = 0u64;
        for (index, origin) in orders.iter().enumerate() {
            let selected = self.members.iter().find(|member| member.source_order_index as usize == index);
            // The source inventory already includes fills before this cut.
            // Only later fills can move its successor inventory.
            let maximum_fill = selected.map_or(origin.maximum_remaining_lots, |member|
                origin.maximum_remaining_lots - member.minimum_remaining_lots);
            let (minimum, maximum) = if origin.side > 0 {
                (0, maximum_fill)
            } else {
                (-maximum_fill, 0)
            };
            minimum_delta = minimum_delta.checked_add(minimum).ok_or("joint resting inventory overflow")?;
            maximum_delta = maximum_delta.checked_add(maximum).ok_or("joint resting inventory overflow")?;
            if let Some(member) = selected {
                remaining_maximum = remaining_maximum.saturating_add(member.maximum_remaining_lots as u64);
            }
        }
        let minimum_inventory = source_inventory.checked_add(minimum_delta)
            .ok_or("joint resting inventory overflow")?;
        let maximum_inventory = source_inventory.checked_add(maximum_delta)
            .ok_or("joint resting inventory overflow")?;
        if self.inventory_lots < minimum_inventory || self.inventory_lots > maximum_inventory
            || self.inventory_lots.unsigned_abs().saturating_add(remaining_maximum)
                > u64::from(maximum_gross_lots)
        {
            return Err("joint resting subset inventory escapes its reachable exposure domain".into());
        }
        if mask == 0 && self.residual != ValueVector::zero() {
            return Err("empty joint resting successor must have zero residual".into());
        }
        self.residual.validate()?;
        Ok(())
    }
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
    /// Every command outcome in a listed scope is enclosed by the structural
    /// whole-path bounds (`pending_command`, `uncovered_command`), not only
    /// the outcome branches observed in history.
    #[serde(default)]
    pub structural_clearance: bool,
    /// Structural valuation of every order and command inside a price
    /// domain, replacing history-matched resting and clearance evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structural_orders: Option<StructuralOrderDomain>,
    pub resting_orders: Vec<RestingOrderBounds>,
    pub joint_resting_portfolios: Vec<RestingPortfolioBounds>,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scored_order_lots: Vec<u32>,
    #[serde(default)]
    pub clearance_scopes: Vec<ClearanceScope>,
    #[serde(default)]
    pub clearance_branches: Vec<(ClearanceScope, super::model::CommandEffectKey, bool)>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub structural_clearance: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structural_orders: Option<StructuralOrderDomain>,
    pub approximation: ContinuationApproximation,
    #[serde(deserialize_with = "Option::deserialize")]
    pub official_mark_risk: Option<OfficialMarkRiskEvidence>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub terminal_exit: Option<TerminalExitEvidence>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub funding_evidence: Option<HorizonFundingEvidence>,
    pub inventory_boundary: InventoryBoundary,
    pub resting_orders: Vec<RestingOrderBounds>,
    pub joint_resting_portfolios: Vec<RestingPortfolioBounds>,
    /// Range of inventory-only values over which the resting-order
    /// residual evidence was certified, including all times of use.
    #[serde(deserialize_with = "Option::deserialize")]
    pub resting_inventory_reference: Option<ValueVector>,
    /// Total policy value from the action cut, excluding the initial request.
    /// Covers all effects, fills, Funding, and exit while a command is owed.
    #[serde(deserialize_with = "Option::deserialize")]
    pub pending_command: Option<ContinuationLotBounds>,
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
        let mark = |continuation: &Self| {
            continuation.official_mark_risk.as_ref().map(|mark| (mark.tick_atoms, mark.variation))
        };
        let boundary = &self.inventory_boundary;
        let next_boundary = &fresh.inventory_boundary;
        flat(self) == flat(fresh)
            && self.market_parameters_sha256 == fresh.market_parameters_sha256
            && self.operating_end_ns == fresh.operating_end_ns
            && self.maximum_gross_lots == fresh.maximum_gross_lots
            && self.maximum_order_portfolio_lots == fresh.maximum_order_portfolio_lots
            && self.scored_order_lots == fresh.scored_order_lots
            && self.clearance_scopes == fresh.clearance_scopes
            && self.clearance_branches == fresh.clearance_branches
            && self.structural_clearance == fresh.structural_clearance
            && self.structural_orders == fresh.structural_orders
            && mark(self) == mark(fresh)
            && self.resting_orders == fresh.resting_orders
            && self.joint_resting_portfolios == fresh.joint_resting_portfolios
            && self.resting_inventory_reference == fresh.resting_inventory_reference
            && self.pending_command == fresh.pending_command
            && self.uncovered_command == fresh.uncovered_command
            && boundary.same_cash_boundary(next_boundary)
            && boundary.maximum_step_seconds == next_boundary.maximum_step_seconds
            && boundary.poisson_tail_tolerance == next_boundary.poisson_tail_tolerance
            && boundary.maximum_solver_work == next_boundary.maximum_solver_work
            && boundary.maximum_command_attempts == next_boundary.maximum_command_attempts
            && boundary.time_value_tolerance == next_boundary.time_value_tolerance
    }

    pub(crate) fn renewal_inputs_sha256(&self) -> Result<String> {
        let boundary = &self.inventory_boundary;
        let original_inputs = (
            "renewal-continuation-inputs-v4",
            (&self.evidence_sha256, &self.market_parameters_sha256, self.operating_end_ns,
                self.valid_from_ns, self.valid_until_ns, self.maximum_remaining_seconds, self.maximum_gross_lots, self.maximum_order_portfolio_lots),
            (&self.clearance_branches, self.structural_clearance, &self.clearance_scopes, &self.official_mark_risk, &self.resting_orders, &self.resting_inventory_reference,
                &self.joint_resting_portfolios, &self.pending_command, &self.uncovered_command),
            (&self.terminal_exit, &self.funding_evidence, &boundary.terminal,
                boundary.maximum_step_seconds, boundary.poisson_tail_tolerance,
                boundary.maximum_solver_work, boundary.maximum_command_attempts,
                &boundary.time_value_tolerance, &boundary.funding),
        );
        let inputs = if self.scored_order_lots.is_empty() {
            crate::joint::controller::fingerprint(&original_inputs)?
        } else {
            crate::joint::controller::fingerprint(&("scored-order-lots-v1", original_inputs, &self.scored_order_lots))?
        };
        match &self.structural_orders {
            None => Ok(inputs),
            Some(domain) => crate::joint::controller::fingerprint(&("structural-orders-v1", inputs, domain)),
        }
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_inputs()?;
        match &self.approximation {
            ContinuationApproximation::ProvisionalRenewal =>
                Err("Unknown: provisional renewal cannot be published".into()),
            ContinuationApproximation::LocalReview { review_end_ns, inputs_sha256, cut_sha256, valuation_inputs_sha256, policy_sha256,
                provisional_values_sha256, values_sha256, wait_coverage_sha256, stationary_wait_inputs, residual, .. } => {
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
                || !self.joint_resting_portfolios.is_empty()
                || self.structural_orders.is_some()
                || self.resting_inventory_reference.is_some()
                || self.pending_command.is_some()
                || self.uncovered_command.is_some()
                || !self.inventory_boundary.funding.is_empty())
        {
            return Err("zero-gross continuation must describe the exact settled flat policy".into());
        }
        if let Some(reference) = &self.resting_inventory_reference {
            reference.validate()?;
        } else if !self.resting_orders.is_empty() || !self.joint_resting_portfolios.is_empty()
            || self.structural_orders.is_some()
        {
            return Err("resting-order evidence lacks an inventory reference domain".into());
        }
        if let Some(domain) = &self.structural_orders {
            domain.validate()?;
            if !self.structural_clearance || self.pending_command.is_none() || self.uncovered_command.is_none() {
                return Err("structural order domain lacks its structural command path bounds".into());
            }
        }
        let mut previous_portfolio = None;
        for portfolio in &self.joint_resting_portfolios {
            portfolio.validate(self.maximum_gross_lots, self.maximum_order_portfolio_lots)?;
            if portfolio.orders.iter().map(|order| order.total_lots).sum::<i64>() > i64::from(self.maximum_order_portfolio_lots)
                || portfolio.orders.iter().map(|order| order.total_lots).sum::<i64>() > i64::from(self.maximum_gross_lots)
                || previous_portfolio.is_some_and(|previous| previous >= portfolio.identity())
            {
                return Err("joint resting portfolios are unsorted or exceed the certified gross domain".into());
            }
            previous_portfolio = Some(portfolio.identity());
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
        if let Some(domain) = &self.structural_orders {
            return domain.covers_price(order.price_ticks)
                && order.total_lots > 0 && order.remaining_lots > 0
                && order.total_lots <= i64::from(self.maximum_order_portfolio_lots);
        }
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
        if self.resting_orders.is_empty() && self.joint_resting_portfolios.is_empty()
            && self.structural_orders.is_none() && self.pending_command.is_none() && self.uncovered_command.is_none() {
            return Ok(());
        }
        let reference = self.resting_inventory_reference.as_ref()
            .ok_or("Unknown: order continuation evidence lacks an inventory reference domain")?;
        values.require_reference_envelope(reference)
    }

    /// Time support and whole-path cash from the action cut through disposal.
    pub(super) fn unresolved_command_path(
        &self, scope: ClearanceScope, key: super::model::CommandEffectKey, outstanding: bool, concurrent_lots: u64, initial_requests: f64,
    ) -> Result<InventoryReviewPath> {
        // A structural domain covers every scope whose prices and capacity the
        // kernel checked against it; older structural evidence lists scopes.
        let covered = if self.structural_orders.is_some() {
            true
        } else if self.structural_clearance {
            self.clearance_scopes.binary_search(&scope).is_ok()
        } else {
            self.clearance_branches.binary_search(&(scope, key, outstanding)).is_ok()
        };
        if !covered {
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

    /// The structural residual of any nonempty surviving portfolio whose
    /// orders the kernel has checked against the domain. None without one.
    pub(super) fn structural_portfolio_residual(&self) -> Option<&ValueVector> {
        self.structural_orders.as_ref().map(|domain| &domain.residual)
    }

    pub(super) fn structural_covers_prices(&self, mut prices: impl Iterator<Item = i64>) -> Option<bool> {
        self.structural_orders.as_ref().map(|domain| prices.all(|price| domain.covers_price(price)))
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
        if self.structural_orders.is_some() {
            return self.resting_order_value_at_ages(order, minimum, maximum, remaining, 0..=0)
                .map(|(value, _)| value);
        }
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
        if let Some(domain) = &self.structural_orders {
            // Queue, age and remaining quantity do not enter the structural
            // envelope; it already contains the cancelled (zero) residual.
            if !self.covers_order_price(order) {
                return Err("Unknown: order lies outside the structural order domain".into());
            }
            return Ok((domain.residual.clone(), u64::MAX));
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
        crate::joint::controller::fingerprint(&(
            "control-reference-market-scope-v1", model.market.basis_sha256()?, &model.support,
        ))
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

    pub(crate) fn frozen_score_change_at(
        &self, now_ns: u64, valuation_cut_sha256: Option<&str>,
    ) -> Option<Interval> {
        let transport = self.transport.as_ref()?;
        if now_ns != transport.continuation.valid_from_ns
            || valuation_cut_sha256 != Some(transport.valuation_cut_sha256.as_str())
        {
            return None;
        }
        transport.frozen_score_change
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

    pub fn review_expired(&self, now_ns: u64) -> bool {
        matches!(
            &self.continuation.approximation,
            ContinuationApproximation::LocalReview { review_end_ns, .. } if now_ns >= *review_end_ns
        )
    }
}
