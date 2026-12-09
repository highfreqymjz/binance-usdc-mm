//! Immutable operating evidence, prices of constraints and local continuation
//! bounds, including the Learner-selected inventory reference policy.
use super::interval::Interval;
use super::inventory::{InventoryBoundary, ReferenceValue};
use super::mark_risk::{MarkVariation, OfficialMarkRiskEvidence};
use super::model::{Model, Watermark, is_sha256};
use super::reward::OperatingConstraints;
use super::terminal::TerminalExitEvidence;
use crate::Result;
use serde::{Deserialize, Serialize};

/// Quote advantage and ranking margins use the final published continuation.
pub const SNAPSHOT_SCHEMA_VERSION: u32 = 93;

/// One settlement on the committed decision clock: its signed rate as a
/// point law and its support.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HorizonFundingSettlement {
    /// Native venue settlement identity for this regular calendar row.
    pub settlement_ms: u64,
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
}

impl ContinuationSolverSettings {
    pub fn for_review() -> Result<Self> {
        let settings = Self {
            // The reference solve's resources are its publication deadline
            // (wall time) and the host's memory admission. A scalar
            // evaluation count derived from the publication size also
            // charged candidate scans that size does not govern, so it is no
            // separate limit.
            maximum_solver_work: usize::MAX,
        };
        settings.validate()?;
        Ok(settings)
    }

    pub fn validate(&self) -> Result<()> {
        super::inventory::validate_solver_budget(self.maximum_solver_work)
    }
}

/// Qualification of the reference process over its finite operating horizon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ContinuationApproximation {
    ExactSettledFlat,
    /// The reference solved at the source cut (#407 K5/K6): its review
    /// deadline and the identities of its inputs and cut.
    LocalReview {
        review_end_ns: u64,
        inputs_sha256: String,
        cut_sha256: String,
    },
    /// Short-term inputs for a future reference solve. These inputs alone
    /// do not qualify for publication.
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
    /// Candidate finite-horizon Markov Reward values. Publication is blocked
    /// until the table can be validated against the common H and source cut.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_values: Option<ReferenceValue>,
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
            && self.terminal_exit == fresh.terminal_exit
            && boundary.same_cash_boundary(next_boundary)
            && boundary.maximum_solver_work == next_boundary.maximum_solver_work
            && boundary.maximum_command_attempts == next_boundary.maximum_command_attempts
    }

    pub(crate) fn renewal_inputs_sha256(&self) -> Result<String> {
        let boundary = &self.inventory_boundary;
        crate::joint::controller::fingerprint(&(
            "continuation-inputs-v8",
            (&self.evidence_sha256, &self.market_parameters_sha256, self.operating_end_ns,
                self.valid_from_ns, self.valid_until_ns, self.maximum_remaining_seconds, self.maximum_gross_lots, self.maximum_order_portfolio_lots),
            &self.official_mark_risk,
            (&self.terminal_exit, &self.funding_evidence, &boundary.inventory_lattice,
                boundary.maximum_solver_work, boundary.maximum_command_attempts, &boundary.funding),
        ))
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_inputs()?;
        match &self.approximation {
            ContinuationApproximation::ProvisionalRenewal =>
                Err("Unknown: provisional renewal cannot be published".into()),
            ContinuationApproximation::LocalReview { .. } =>
                Err("Unknown: local review lacks a qualified common-H reference and joint terminal valuation".into()),
            ContinuationApproximation::ExactSettledFlat => Ok(()),
        }
    }

    pub(crate) fn validate_inputs(&self) -> Result<()> {
        if self.reference_values.is_some() {
            return Err("Unknown: R4 reference values cannot yet be validated for publication".into());
        }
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
            exit.validate(&self.inventory_boundary.inventory_lattice, self.operating_end_ns)?;
            let funding = self.funding_evidence.as_ref()
                .ok_or("Unknown: nonflat inventory lacks horizon Funding evidence")?;
            funding.through.validate()?;
            if !is_sha256(&funding.schedule_sha256)
                || funding.operating_end_ns != self.operating_end_ns
                || funding.valid_until_ns < self.valid_until_ns
                || funding.first_excluded_earliest_ns <= self.operating_end_ns
                || funding.settlements.len() != self.inventory_boundary.funding.len()
                || funding.settlements.windows(2).any(|pair| pair[0].settlement_ms <= pair[1].settlement_ms)
            {
                return Err("Unknown: Funding evidence does not cover the continuation horizon".into());
            }
            for (settlement, cash) in funding.settlements.iter().zip(&self.inventory_boundary.funding) {
                settlement.rate.validate()?;
                settlement.cash.validate()?;
                if settlement.settlement_ms != cash.settlement_ms || cash.cash != settlement.cash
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
        if [
            self.inventory_boundary.inventory_lattice.start(),
            self.inventory_boundary.inventory_lattice.end(),
        ].into_iter().any(|lots| lots.unsigned_abs() > u64::from(self.maximum_gross_lots)) {
            return Err("funded inventory lattice exceeds the continuation gross domain".into());
        }
        if self.maximum_gross_lots == 0
            && (self.inventory_boundary.inventory_lattice != (0..=0)
                || self.official_mark_risk.is_some()
                || self.terminal_exit.is_some()
                || self.funding_evidence.is_some()
                || !self.inventory_boundary.funding.is_empty())
        {
            return Err("zero-gross continuation must describe the exact settled flat policy".into());
        }
        if self.inventory_boundary.funding.iter().any(|cash| {
            cash.settlement_ns > self.operating_end_ns
                || cash.earliest_ns < self.valid_until_ns
                || self.operating_end_ns.saturating_sub(cash.earliest_ns) as f64 / 1e9
                    > self.maximum_remaining_seconds
        })
        {
            return Err("Funding schedule exceeds continuation horizon".into());
        }
        Ok(())
    }

    pub fn applies(&self, market_parameters_sha256: &str, operating_end_ns: u64, now_ns: u64) -> bool {
        self.market_parameters_sha256 == market_parameters_sha256
            && self.operating_end_ns == operating_end_ns
            && (self.valid_from_ns..self.valid_until_ns).contains(&now_ns)
            && self.operating_end_ns.checked_sub(now_ns).is_some_and(|left| left as f64 / 1e9 <= self.maximum_remaining_seconds)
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

    /// Look up a reference value by ReferenceState
    pub fn reference_value_at(&self, state: &super::inventory::ReferenceState) -> Option<Interval> {
        self.reference_values.as_ref().and_then(|rv| {
            rv.states.iter().position(|s| s == state).and_then(|idx| rv.values.get(idx).copied().flatten())
        })
    }

    /// Stage a candidate reference table on a draft continuation.
    pub fn set_reference_values(&mut self, values: super::inventory::ReferenceValue) {
        self.reference_values = Some(values);
    }

    /// Check if price response is unavailable
    pub fn price_response_unavailable(&self) -> Option<&str> {
        self.official_mark_risk.as_ref().and_then(|evidence| evidence.price_response_unavailable.as_deref())
    }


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
    /// Committed valuation cut used by this publication.
    pub valuation_cut_sha256: String,
    pub published_at_ns: u64,
    pub valid_until_ns: u64,
    pub expires_ns: u64,
    pub evidence_through: Watermark,
    pub review_seconds: f64,
    /// Shared immutable payloads keep publication and event clones bounded by
    /// metadata size. Serde writes their contents into the publication.
    pub continuation: std::sync::Arc<LocalContinuation>,
    pub constraints: OperatingConstraints,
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
        &self.model_sha256
    }

    pub fn active_evidence_through(&self) -> &Watermark {
        &self.evidence_through
    }

    pub fn active_published_at_ns(&self) -> u64 {
        self.published_at_ns
    }

    pub fn active_valid_until_ns(&self) -> u64 {
        let limit = self.valid_until_ns.min(self.active_continuation().valid_until_ns);
        match &self.continuation.approximation {
            ContinuationApproximation::LocalReview { review_end_ns, .. } => limit.min(*review_end_ns),
            _ => limit,
        }
    }

    pub fn active_continuation(&self) -> &LocalContinuation {
        &self.continuation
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
                || scope.valuation_cut_sha256 != self.valuation_cut_sha256
        }) {
            return Err("Unknown: terminal exit law belongs to another model, authorization or evidence cut".into());
        }
        if self.continuation.funding_evidence.as_ref().is_some_and(|funding| {
            !self.evidence_through.covers(&funding.through) || funding.authorization_sha256 != self.authorization_sha256
                || funding.model_sha256 != self.model_sha256 || funding.valuation_cut_sha256 != self.valuation_cut_sha256
        }) {
            return Err("Unknown: Funding evidence belongs to another model, authorization or evidence cut".into());
        }
        if let ContinuationApproximation::LocalReview { cut_sha256, .. } = &self.continuation.approximation
            && (self.published_at_ns != self.continuation.valid_from_ns || cut_sha256 != &self.valuation_cut_sha256)
        {
            return Err("local review differs from its committed valuation cut".into());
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
        self.schema_version == SNAPSHOT_SCHEMA_VERSION && (self.published_at_ns..self.valid_until_ns).contains(&now_ns)
    }

    /// Whether half of the time this reference covers has passed since the
    /// cut its values were solved at. The cover ends at `active_valid_until_ns`
    /// (validity, review end, and the continuation's validity).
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::inventory::ReferenceState;

    #[test]
    fn continuation_rejects_unverified_reference_values_for_publication() {
        let identity = "a".repeat(64);
        let mut continuation = LocalContinuation {
            evidence_sha256: identity.clone(),
            market_parameters_sha256: identity,
            operating_end_ns: 1_000_000_000,
            valid_from_ns: 0,
            valid_until_ns: 1_000_000_000,
            maximum_remaining_seconds: 1.0,
            maximum_gross_lots: 0,
            maximum_order_portfolio_lots: 0,
            approximation: ContinuationApproximation::ExactSettledFlat,
            official_mark_risk: None,
            terminal_exit: None,
            funding_evidence: None,
            inventory_boundary: InventoryBoundary {
                inventory_lattice: 0..=0,
                poisson_tail_tolerance: 1e-12,
                maximum_solver_work: 1,
                maximum_command_attempts: 0,
                funding: Vec::new(),
            },
            reference_values: None,
        };
        continuation.validate().unwrap();
        continuation.set_reference_values(ReferenceValue {
            values: vec![Some(Interval::point(0.0))],
            states: vec![ReferenceState {
                inventory_lots: 0,
                side: None,
                price_ticks: None,
                remaining_lots: None,
                queue_ahead_lots: None,
                command_stage: None,
            }],
            operating_end_ns: continuation.operating_end_ns,
            step_seconds: 1.0,
        });

        assert_eq!(
            continuation.validate().unwrap_err().to_string(),
            "Unknown: R4 reference values cannot yet be validated for publication",
        );
    }
}
