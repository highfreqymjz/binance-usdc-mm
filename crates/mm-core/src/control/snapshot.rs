//! Immutable operating evidence, prices of constraints and local continuation
//! bounds, including the Learner-selected inventory reference policy.
use super::interval::Interval;
use super::inventory::{InventoryBoundary, InventoryValues};
use super::mark_risk::{MarkVariation, OfficialMarkRiskEvidence};
use super::model::{Model, Watermark, is_sha256};
use super::reward::{OperatingConstraints, ValueVector};
use super::terminal::TerminalExitEvidence;
use crate::Result;
use serde::{Deserialize, Serialize};

/// Quote advantage and ranking margins use the final published continuation.
pub const SNAPSHOT_SCHEMA_VERSION: u32 = 79;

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
    /// the rate-support check. Settlement cash has its own joint prediction.
    pub point_rate: f64,
    pub cash: crate::facts::SettlementCash,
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
    pub funding: Result<HorizonFundingEvidence>,
    pub solver: ContinuationSolverSettings,
}

/// Numerical policy for the nonflat solve, independent of market evidence.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContinuationSolverSettings {
    pub maximum_solver_work: usize,
    pub poisson_tail_tolerance: f64,
}

impl ContinuationSolverSettings {
    /// The finite-horizon values resolve to binary64 precision of the
    /// values (`InventoryPolicy::finite_horizon_values`): the live decision
    /// compares advantages far below one tick on one lot, so no coarser
    /// economic resolution is imposed.
    pub fn for_review(
        _mandate: &crate::risk::OperatingAuthorization, _contract: &crate::contracts::Contract,
        _publication_bytes: usize,
    ) -> Result<Self> {
        let settings = Self {
            // The reference solve's resources are its publication deadline
            // (wall time) and the host's memory admission. A scalar
            // evaluation count derived from the publication size also
            // charged candidate scans that size does not govern, so it is no
            // separate limit.
            maximum_solver_work: usize::MAX,
            poisson_tail_tolerance: f64::EPSILON,
        };
        settings.validate()?;
        Ok(settings)
    }

    pub fn validate(&self) -> Result<()> {
        super::inventory::validate_solver_settings(self.maximum_solver_work, self.poisson_tail_tolerance)
    }
}

/// Qualification of the reference process over its finite operating horizon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ContinuationApproximation {
    ExactSettledFlat,
    /// The reference solved at the source cut (#407 K5/K6): its review
    /// deadline, the identities of its inputs, cut and published values, and
    /// the queue service law the live decision values order remainders with.
    LocalReview {
        review_end_ns: u64,
        inputs_sha256: String,
        cut_sha256: String,
        valuation_inputs_sha256: String,
        values_sha256: String,
        /// None when the review has no queue service law: the reason is in
        /// `solve.queue_law_unavailable`, every state of the policy waits,
        /// and no live order remainder has a value.
        #[serde(deserialize_with = "Option::deserialize")]
        queue_law: Option<std::sync::Arc<super::kernel::QueueServiceLaw>>,
        /// The queue calendar the reference's cycles were read on (the
        /// queue law above carries none): the next renewal starts its order
        /// and panels from it (`kernel::CalendarRequest::previous`). Not
        /// serialized and no part of equality: a snapshot read back starts
        /// afresh.
        #[serde(skip)]
        calendar: super::kernel::QueueCalendar,
        /// The law of future economic command opportunities under the
        /// published reference policy: λ and A of the request-quota value.
        opportunities: std::sync::Arc<super::inventory::OpportunityLaw>,
        /// Background request-quota value surface. The foreground only reads
        /// this table at the current inventory and window state.
        quota_values: std::sync::Arc<super::quota::QuotaValues>,
        /// The published reference policy as action geometry, one entry per
        /// state of the terminal lattice (None: Wait): what a later solve
        /// evaluates under its own laws or starts its improvement from.
        policy: std::sync::Arc<[Option<super::inventory::QuoteGeometry>]>,
        /// Per state of the same lattice, the published action's law at the
        /// solve's cut and its runner-up (`inventory::ReferenceChoice`): what
        /// a later solve evaluates under its own laws to measure projection
        /// errors and check the ordering.
        choices: std::sync::Arc<[super::inventory::ReferenceChoice]>,
        /// How the solve ended: the stages its budget stopped and why.
        solve: std::sync::Arc<super::inventory::ReferenceSolveReport>,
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
    pub approximation: ContinuationApproximation,
    #[serde(deserialize_with = "Option::deserialize")]
    pub official_mark_risk: Option<OfficialMarkRiskEvidence>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub terminal_exit: Option<TerminalExitEvidence>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub funding_evidence: Option<HorizonFundingEvidence>,
    pub inventory_boundary: InventoryBoundary,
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
            && mark(self) == mark(fresh)
            && boundary.same_cash_boundary(next_boundary)
            && boundary.poisson_tail_tolerance == next_boundary.poisson_tail_tolerance
            && boundary.maximum_solver_work == next_boundary.maximum_solver_work
            && boundary.maximum_command_attempts == next_boundary.maximum_command_attempts
    }

    pub(crate) fn renewal_inputs_sha256(&self) -> Result<String> {
        let boundary = &self.inventory_boundary;
        crate::joint::controller::fingerprint(&(
            "renewal-continuation-inputs-v6-representative-memory",
            (&self.evidence_sha256, &self.market_parameters_sha256, self.operating_end_ns,
                self.valid_from_ns, self.valid_until_ns, self.maximum_remaining_seconds, self.maximum_gross_lots, self.maximum_order_portfolio_lots),
            &self.official_mark_risk,
            (&self.terminal_exit, &self.funding_evidence, &boundary.terminal,
                boundary.poisson_tail_tolerance,
                boundary.maximum_solver_work, boundary.maximum_command_attempts, &boundary.funding),
        ))
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_inputs()?;
        match &self.approximation {
            ContinuationApproximation::ProvisionalRenewal =>
                Err("Unknown: provisional renewal cannot be published".into()),
            ContinuationApproximation::LocalReview {
                review_end_ns, inputs_sha256, cut_sha256, valuation_inputs_sha256, values_sha256, queue_law, opportunities, quota_values, policy, choices, solve, calendar: _,
            } => {
                solve.validate()?;
                match queue_law {
                    Some(law) if solve.queue_law_unavailable.is_none() => {
                        law.validate()?;
                        if Some(law.time.price_response_version_sha256.as_str())
                            != self.price_response_version_sha256()
                        {
                            return Err("queue reference and Official Mark response versions differ".into());
                        }
                    }
                    None if solve.queue_law_unavailable.is_some()
                        && policy.iter().all(Option::is_none) => {}
                    _ => return Err("a local review needs its queue service law or the reason it has none".into()),
                }
                opportunities.validate(self.inventory_boundary.terminal.len())?;
                quota_values.validate(opportunities)?;
                let states = self.inventory_boundary.terminal.len();
                if choices.len() != states || choices.iter().any(|choice| choice.law.validate(states).is_err()
                    || choice.runner_up.as_ref().is_some_and(|runner| runner.law.validate(states).is_err() || !runner.margin.is_finite()))
                {
                    return Err("invalid published reference choices".into());
                }
                if policy.len() != self.inventory_boundary.terminal.len()
                    || policy.iter().flatten().any(|quote| !matches!(quote.side, -1 | 1) || quote.price_ticks <= 0 || quote.lots <= 0)
                {
                    return Err("invalid published reference policy geometry".into());
                }
                if *review_end_ns <= self.valid_from_ns || *review_end_ns > self.valid_until_ns
                    || self.maximum_gross_lots == 0 || *inputs_sha256 != self.renewal_inputs_sha256()?
                    || [cut_sha256, valuation_inputs_sha256, values_sha256].iter().any(|hash| !is_sha256(hash))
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
                settlement.cash.validate()?;
                if cash.cash != settlement.cash
                    || cash.cash_by_state.iter().zip(&self.inventory_boundary.terminal).any(|(bound, state)|
                        !bound.contains(settlement.cash.at(state.lots)))
                    || !settlement.point_data_weight.is_finite() || settlement.point_data_weight < 0.0
                    || !settlement.rate.contains(settlement.point_rate)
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
            ContinuationApproximation::ProvisionalRenewal if self.maximum_gross_lots == 0 => {
                return Err("provisional renewal must use a nonzero gross domain".into());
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
                || !self.inventory_boundary.funding.is_empty())
        {
            return Err("zero-gross continuation must describe the exact settled flat policy".into());
        }
        if self.inventory_boundary.funding.iter().any(|cash| cash.earliest_remaining_seconds > self.maximum_remaining_seconds
            || cash.settlement_ns > self.operating_end_ns
            || cash.earliest_ns < self.valid_until_ns
            || cash.earliest_remaining_seconds != self.operating_end_ns.saturating_sub(cash.earliest_ns) as f64 / 1e9
            || cash.remaining_seconds != self.operating_end_ns.saturating_sub(cash.settlement_ns) as f64 / 1e9)
        {
            return Err("Funding schedule exceeds continuation horizon".into());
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

    /// Version of the Official Mark evidence that generated the response
    /// used by the representative queue anchor.
    pub fn price_response_version_sha256(&self) -> Option<&str> {
        self.official_mark_risk.as_ref()
            .filter(|evidence| evidence.price_response_unavailable.is_none())
            .and_then(|evidence| evidence.price_response.as_ref().map(|_| evidence.conditional_law_sha256.as_str()))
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContinuationTransport {
    pub model_sha256: String,
    pub evidence_through: Watermark,
    pub valuation_cut_sha256: String,
    pub continuation: std::sync::Arc<LocalContinuation>,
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
            valuation_cut_sha256, continuation,
        });
        result.validate_transport()?;
        Ok(result)
    }

    fn validate_transport(&self) -> Result<()> {
        let Some(transport) = &self.transport else { return Ok(()) };
        let fresh = &transport.continuation;
        let source = &self.continuation;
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
            // The published values hold only the nodes the clocks of the
            // source's validity read (`InventoryValues::serves`).
            || !self.inventory_values.serves(fresh.operating_end_ns.saturating_sub(fresh.valid_until_ns) as f64 / 1e9)
            // The published values carry the source's terminal disposal and
            // Funding cash: a transport keeps them only where both are the same.
            || !fresh.inventory_boundary.same_cash_boundary(&source.inventory_boundary)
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
        Ok(())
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
        self.inventory_values.validate(&self.continuation.inventory_boundary, self.continuation.maximum_remaining_seconds, &self.constraints)?;
        // The published values serve every clock of this publication.
        let remaining_at = |ns: u64| self.continuation.operating_end_ns.saturating_sub(ns) as f64 / 1e9;
        if !self.inventory_values.serves(remaining_at(self.valid_until_ns))
            || !self.inventory_values.serves(remaining_at(self.published_at_ns))
        {
            return Err("published inventory values do not serve the publication's validity".into());
        }
        if let ContinuationApproximation::LocalReview { cut_sha256, values_sha256, .. } = &self.continuation.approximation
            && (self.published_at_ns != self.continuation.valid_from_ns || cut_sha256 != &self.valuation_cut_sha256
                || *values_sha256 != crate::joint::controller::fingerprint(&self.inventory_values)?)
        {
            return Err("local review differs from its source cut or values".into());
        }
        if !self.continuation.applies(
            &self.continuation.market_parameters_sha256, self.expires_ns, self.published_at_ns,
        ) || self.valid_until_ns > self.continuation.valid_until_ns
        {
            return Err("control snapshot exceeds its local continuation evidence".into());
        }
        self.evidence_through.validate()?;
        self.validate_transport()?;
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
