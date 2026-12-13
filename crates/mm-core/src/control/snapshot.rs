//! Immutable operating evidence, prices of constraints and local continuation
//! bounds, including the Learner-selected inventory reference policy.
use super::interval::Interval;
use super::inventory::InventoryBoundary;
use super::mark_risk::OfficialMarkRiskEvidence;
use super::model::{Model, Watermark, is_sha256};
use crate::Result;
use serde::{Deserialize, Serialize};

/// Quote advantage and ranking margins use the final published continuation.
pub const SNAPSHOT_SCHEMA_VERSION: u32 = 130;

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
    /// T_g: the authorized disposal cutoff the release's disposal solves
    /// through (≥ T).
    pub disposal_cutoff_ns: u64,
    /// The settlements after T whose windows end by T_g, latest first:
    /// calendar jumps of the release's disposal.
    pub disposal: Vec<HorizonFundingSettlement>,
    /// Earliest possible start of the first settlement after `disposal`.
    /// Its window ends after T_g; the release bounds what it can add
    /// through the terminal closeout certificate.
    pub after_disposal_earliest_ns: u64,
}

/// Components produced independently of the release solve. The core
/// rechecks the Funding schedule and solves the release on them.
pub struct ContinuationInputs {
    pub publication_reserve_ns: u64,
    /// The host's unreserved solver memory headroom, read during the solve
    /// (`SolverWork::memory_left`); None where the host has no reading.
    pub memory_headroom: Option<fn() -> Option<u64>>,
    pub official_mark: Result<OfficialMarkRiskEvidence>,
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
    /// The one value release solved at the source cut
    /// (`LocalContinuation::released`).
    Released,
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
    pub funding_evidence: Option<HorizonFundingEvidence>,
    pub inventory_boundary: InventoryBoundary,
    /// The one released value table: every live decision reads
    /// it (`decide`). Its last piece ends at the operating end and it
    /// covers the continuation's validity.
    #[serde(deserialize_with = "Option::deserialize")]
    pub released: Option<super::publication::ReleasedTable>,
    /// The measured b_state of this release (final design §7,
    /// d_mem = ⌊B/b_state⌋): the bytes admitted through the release's
    /// resource budget (`ResourceLimitedWork::admitted_bytes`) per
    /// published table state (its leaves). Actual basis: the admissions of
    /// the whole release, every solve of its partition refinement and its
    /// disposal segment summed (not a peak), over the published states only
    /// (the disposal rows are solved, not published), so it usually
    /// overstates the per-state memory several times and d_mem is
    /// conservative. It is not a constructed upper bound: the allocation of
    /// the published table itself (`PublishedValue::table`) is not admitted
    /// through the budget, and §7's double buffer is not counted. None
    /// without a release (the exact settled flat policy solves nothing).
    #[serde(deserialize_with = "Option::deserialize")]
    pub solve_bytes_per_state: Option<f64>,
}

impl LocalContinuation {
    /// Whether the release is time-homogeneous (`ReleasedTable::rolling`):
    /// solved in remaining economic time at `valid_from_ns`, and read by
    /// every cut in [valid_from, valid_until) at that table time.
    pub fn rolling(&self) -> bool {
        self.released.as_ref().is_some_and(|table| table.rolling)
    }

    /// The table time of a cut at `now_ns` (`ReleasedTable::table_ns`).
    pub fn table_ns(&self, now_ns: u64) -> u64 {
        if self.rolling() { self.valid_from_ns.min(now_ns) } else { now_ns }
    }

    /// How far a cut at `now_ns` lies after its table time: what an
    /// absolute calendar instant moves by when it is compared with the
    /// release's priced calendar (`State::check_funding_domain`).
    pub fn calendar_shift_ns(&self, now_ns: u64) -> u64 {
        now_ns.saturating_sub(self.table_ns(now_ns))
    }

    /// A fill converts remaining order lots into booked inventory. The
    /// absolute position plus residuals cannot increase along such a path.
    pub(crate) fn check_portfolio(&self, position: i64, [low, high]: [i64; 2]) -> Result<()> {
        if !(low..=high).contains(&position) {
            return Err("invalid reachable inventory interval".into());
        }
        self.inventory_boundary.require_lattice_coverage(&(low..=high))
            .map_err(|reason| format!("Unknown: portfolio outside priced inventory support: {reason}"))?;
        let orders = high.abs_diff(low);
        if orders > u64::from(self.maximum_order_portfolio_lots)
            || position.unsigned_abs() + orders > u64::from(self.maximum_gross_lots)
        {
            return Err("Unknown: portfolio exceeds priced order or gross support".into());
        }
        Ok(())
    }

    /// Scheduling comparison. Publication validation still binds the full
    /// evidence, including its source, validity and committed WAL watermark.
    pub fn matches_solve_inputs(&self, fresh: &Self) -> bool {
        let flat = |continuation: &Self| {
            matches!(&continuation.approximation, ContinuationApproximation::ExactSettledFlat)
        };
        #[allow(clippy::type_complexity)]
        fn mark(continuation: &LocalContinuation)
            -> Option<(i64, &Option<crate::joint::response::PriceResponse>, &Option<String>)>
        {
            continuation.official_mark_risk.as_ref()
                .map(|mark| (mark.tick_atoms, &mark.price_response, &mark.price_response_unavailable))
        }
        let boundary = &self.inventory_boundary;
        let next_boundary = &fresh.inventory_boundary;
        flat(self) == flat(fresh)
            && self.market_parameters_sha256 == fresh.market_parameters_sha256
            && self.operating_end_ns == fresh.operating_end_ns
            && self.maximum_gross_lots == fresh.maximum_gross_lots
            && self.maximum_order_portfolio_lots == fresh.maximum_order_portfolio_lots
            && mark(self) == mark(fresh)
            && self.funding_evidence.as_ref().map(|funding| funding.disposal_cutoff_ns)
                == fresh.funding_evidence.as_ref().map(|funding| funding.disposal_cutoff_ns)
            && boundary.same_cash_boundary(next_boundary)
            && boundary.maximum_solver_work == next_boundary.maximum_solver_work
            && boundary.maximum_command_attempts == next_boundary.maximum_command_attempts
    }


    pub fn validate(&self) -> Result<()> {
        self.validate_inputs()?;
        match &self.approximation {
            ContinuationApproximation::Released if self.released.is_some() => Ok(()),
            ContinuationApproximation::Released => Err("Unknown: a nonflat continuation lacks its value release".into()),
            ContinuationApproximation::ExactSettledFlat if self.released.is_none() => Ok(()),
            ContinuationApproximation::ExactSettledFlat => Err("the exact settled flat policy has no value release".into()),
        }
    }

    pub(crate) fn validate_inputs(&self) -> Result<()> {
        if self.solve_bytes_per_state.is_some_and(|bytes| !(bytes.is_finite() && bytes > 0.0))
            || self.solve_bytes_per_state.is_some() != self.released.is_some()
        {
            return Err("invalid measured solve bytes per state".into());
        }
        if let Some(table) = &self.released {
            table.validate()?;
            let earliest = table.pieces.last().map(|piece| piece.start_ns);
            if table.operating_end_ns != self.operating_end_ns || earliest.is_none_or(|start| start > self.valid_from_ns) {
                return Err("released value table does not cover the continuation".into());
            }
        }
        if self.maximum_order_portfolio_lots > self.maximum_gross_lots || !is_sha256(&self.evidence_sha256)
            || !is_sha256(&self.market_parameters_sha256)
            || self.valid_from_ns >= self.valid_until_ns
            // An absolute table serves no cut past its own end. A rolling
            // one is read at its table time; its applicability is bounded
            // by the calendar below, not by T.
            || (!self.rolling() && self.valid_until_ns > self.operating_end_ns)
            || !self.maximum_remaining_seconds.is_finite()
            || self.maximum_remaining_seconds <= 0.0
        {
            return Err("invalid local continuation evidence".into());
        }
        self.inventory_boundary.validate()?;
        if self.maximum_gross_lots != 0 {
            self.official_mark_risk.as_ref().ok_or("Unknown: nonflat inventory lacks conditional Official Mark risk")?
                .validate(&self.market_parameters_sha256, self.valid_from_ns, self.operating_end_ns)?;
            let funding = self.funding_evidence.as_ref()
                .ok_or("Unknown: nonflat inventory lacks horizon Funding evidence")?;
            funding.through.validate()?;
            if !is_sha256(&funding.schedule_sha256)
                || funding.operating_end_ns != self.operating_end_ns
                // The cut's forecast and clock proofs bound an absolute
                // table; a rolling one rechecks the current proofs at each
                // use (`check_funding_domain`).
                || (!self.rolling() && funding.valid_until_ns < self.valid_until_ns)
                || funding.first_excluded_earliest_ns <= self.operating_end_ns
                // Rolling: no settlement in (valid_from, T_g], and every
                // cut before valid_until still ends its window T_g − valid_from
                // before the next settlement can start.
                || (self.rolling() && (!funding.settlements.is_empty() || !funding.disposal.is_empty()
                    || funding.disposal_cutoff_ns.checked_sub(self.valid_from_ns)
                        .and_then(|window| window.checked_add(self.valid_until_ns))
                        .is_none_or(|end| end > funding.first_excluded_earliest_ns)))
                || funding.settlements.len() != self.inventory_boundary.funding.len()
                || funding.settlements.windows(2).any(|pair| pair[0].settlement_ms <= pair[1].settlement_ms)
                || funding.disposal_cutoff_ns < self.operating_end_ns
                || funding.disposal.windows(2).any(|pair| pair[0].settlement_ms <= pair[1].settlement_ms
                    || pair[1].latest_ns >= pair[0].earliest_ns)
                || funding.disposal.last().is_some_and(|first| first.earliest_ns != funding.first_excluded_earliest_ns
                    || funding.settlements.first().is_some_and(|last| last.settlement_ms >= first.settlement_ms))
                || funding.disposal.iter().any(|settlement| settlement.latest_ns > funding.disposal_cutoff_ns
                    || settlement.latest_ns < settlement.earliest_ns || settlement.rate.validate().is_err()
                    || !settlement.rate.contains(settlement.point_rate) || !is_sha256(&settlement.rate_evidence_sha256))
                || match funding.disposal.first() {
                    Some(last) => funding.after_disposal_earliest_ns <= last.latest_ns,
                    None => funding.after_disposal_earliest_ns != funding.first_excluded_earliest_ns,
                }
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
            ContinuationApproximation::Released if self.maximum_gross_lots == 0 => {
                return Err("a value release must use a nonzero gross domain".into());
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
            && self.operating_end_ns.checked_sub(self.table_ns(now_ns)).is_some_and(|left| left as f64 / 1e9 <= self.maximum_remaining_seconds)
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


    /// Check if price response is unavailable
    pub fn price_response_unavailable(&self) -> Option<&str> {
        self.official_mark_risk.as_ref().and_then(|evidence| evidence.price_response_unavailable.as_deref())
    }


}

/// The three semantic epochs of one decision (final design §6.2), each
/// resolvable to persisted facts rather than an opaque counter, and
/// self-contained: it still names its model and release after the WAL
/// records that carried them are reclaimed. A `DecisionRecord` carries it;
/// every command the decision prepares carries its `core_cut` in its
/// `DecisionCertificate` (with the model and value digests), so every
/// durable Attempt and Send resolves to the same three epochs.
///
/// - **Core**: `core_cut`, the Core WAL record (journal sequence and chain
///   hash, `journal::hex` of its frame hash) after whose application the
///   decided `State` was formed. `DecisionRecord::sequence` is that state's
///   applied-event sequence. The writer checks the pair against its recent
///   appended cuts before committing the decision; replay checks it again.
/// - **Model**: `model_install`, the WAL record of the `InstallModel` or
///   `SwitchModel` that installed the model (`State::model_install`), and
///   `model_sha256`, the digest of the frozen conditional laws and
///   projection.
/// - **Value**: `value_sha256`, the digest of the immutable
///   `ControlSnapshot` (the Model-compatible value release: π, V, economic
///   weights, terminal/calendar, coverage, numerical error);
///   `value_through`, the Core WAL watermark its evidence was cut at; and
///   `authorization_sha256`, the mandate it was solved under, which is the
///   Core's current one when the decision is taken.
///
/// The configuration identity is `DecisionRecord::service_identity_sequence`
/// (the run's `ServiceIdentity` record).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EpochTrace {
    pub core_cut: Watermark,
    pub model_install: Watermark,
    pub model_sha256: String,
    pub value_sha256: String,
    pub value_through: Watermark,
    pub authorization_sha256: String,
}

impl EpochTrace {
    /// The Model and Value epochs of the one compatible release `control`
    /// of the model `model_sha256` installed by record `model_install`,
    /// read at Core cut `core_cut`.
    pub fn of(core_cut: Watermark, model_install: Watermark, model_sha256: String, control: &ControlSnapshot) -> Result<Self> {
        let trace = Self {
            core_cut,
            model_install,
            model_sha256,
            value_sha256: control.sha256()?,
            value_through: control.evidence_through.clone(),
            authorization_sha256: control.authorization_sha256.clone(),
        };
        trace.validate()?;
        Ok(trace)
    }

    pub fn validate(&self) -> Result<()> {
        self.core_cut.validate()?;
        self.model_install.validate()?;
        self.value_through.validate()?;
        if !is_sha256(&self.model_sha256) || !is_sha256(&self.value_sha256) || !is_sha256(&self.authorization_sha256) {
            return Err("decision epoch trace lacks a model, value or authorization digest".into());
        }
        // The model installation and the value release's evidence are
        // committed Core records that precede the decision's own cut.
        if !self.core_cut.covers(&self.model_install) || !self.core_cut.covers(&self.value_through) {
            return Err("decision reads a model or value release cut after its own Core cut".into());
        }
        Ok(())
    }

    /// Whether `control`, released for the model `model_sha256` installed by
    /// record `model_install`, is this trace's release.
    pub fn binds(&self, model_install: &Watermark, model_sha256: &str, control: &ControlSnapshot) -> Result<bool> {
        Ok(&self.model_install == model_install
            && self.model_sha256 == model_sha256
            && self.value_sha256 == control.sha256()?
            && self.value_through == control.evidence_through
            && self.authorization_sha256 == control.authorization_sha256)
    }
}

/// What a publication pass does to the operating status's refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefusalUpdate {
    /// Unchanged: nothing was built.
    Keep,
    /// A fresh release was published: no refusal stands.
    Clear,
    /// The construction was refused for this reason.
    Set(String),
}

/// The Learner's Value-release decision at one operating cut (final
/// design §6.2), apart from its solve: build a new release when the
/// one in force no longer applies or its renewal is due
/// (`ControlSnapshot::renewal_due`); a built release replaces it and clears
/// the refusal; a refused construction keeps the incumbent only while it
/// still applies (a release that no longer applies is never published) and
/// records why. `build` is called only when a release is to be built.
pub fn next_publication<T>(
    incumbent: Option<T>, incumbent_usable: bool, renewal_due: bool, build: impl FnOnce() -> Result<T>,
) -> (Option<T>, RefusalUpdate) {
    if incumbent_usable && !renewal_due {
        return (incumbent, RefusalUpdate::Keep);
    }
    match build() {
        Ok(fresh) => (Some(fresh), RefusalUpdate::Clear),
        Err(reason) => (
            incumbent.filter(|_| incumbent_usable),
            RefusalUpdate::Set(format!("control publication: {reason}")),
        ),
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
    /// Shared immutable payloads keep publication and event clones bounded by
    /// metadata size. Serde writes their contents into the publication.
    pub continuation: std::sync::Arc<LocalContinuation>,
}

impl PartialEq for ControlSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.sha256().ok() == other.sha256().ok()
    }
}
impl ControlSnapshot {
    pub fn market_scope(model: &Model) -> Result<String> {
        model.market_scope_sha256(|| crate::joint::controller::fingerprint(&(
            "control-market-scope-v2", model.market_basis_sha256()?, &model.support,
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
        self.valid_until_ns.min(self.active_continuation().valid_until_ns)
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
        {
            return Err("invalid control snapshot identity or validity".into());
        }
        self.continuation.validate()?;
        if self.continuation.official_mark_risk.as_ref().is_some_and(|risk| !self.evidence_through.covers(&risk.through)) {
            return Err("Unknown: Official Mark risk evidence follows the committed snapshot cut".into());
        }
        if self.continuation.released.is_some() && self.published_at_ns != self.continuation.valid_from_ns {
            return Err("Unknown: the value release was solved at another cut".into());
        }
        if self.continuation.funding_evidence.as_ref().is_some_and(|funding| {
            !self.evidence_through.covers(&funding.through) || funding.authorization_sha256 != self.authorization_sha256
                || funding.model_sha256 != self.model_sha256 || funding.valuation_cut_sha256 != self.valuation_cut_sha256
        }) {
            return Err("Unknown: Funding evidence belongs to another model, authorization or evidence cut".into());
        }
        if !self.continuation.applies(
            &self.continuation.market_parameters_sha256, self.continuation.operating_end_ns, self.published_at_ns,
        ) || self.valid_until_ns > self.continuation.valid_until_ns
        {
            return Err("control snapshot exceeds its local continuation evidence".into());
        }
        self.evidence_through.validate()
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

    /// Whether a successor must start now to be installed before this
    /// reference's cover ends at `active_valid_until_ns` (validity and the
    /// continuation's validity): H − t ≤ Ĉ_solve + Ĉ_delivery, with
    /// `lead_ns` the measured solve and delivery cost (no fixed fraction of
    /// H). This is a scheduling trigger. Installation must still check H.
    pub fn renewal_due(&self, now_ns: u64, lead_ns: u64) -> bool {
        self.active_valid_until_ns().saturating_sub(now_ns) <= lead_ns
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watermark(sequence: u64, byte: char) -> Watermark {
        Watermark { sequence, chain_sha256: std::iter::repeat_n(byte, 64).collect() }
    }

    /// The model installation and the value evidence are cut at or before
    /// the decision's own Core cut; a later cut, a missing digest or a
    /// malformed watermark are refused.
    #[test]
    fn epoch_trace_orders_the_model_and_value_cuts_before_the_core_cut() {
        let digest = |byte: char| std::iter::repeat_n(byte, 64).collect::<String>();
        let trace = |core: Watermark, install: Watermark, value: Watermark, authorization: String| EpochTrace {
            core_cut: core, model_install: install, model_sha256: digest('d'), value_sha256: digest('e'),
            value_through: value, authorization_sha256: authorization,
        };
        let authorization = digest('a');
        assert!(trace(watermark(9, 'b'), watermark(5, 'f'), watermark(7, 'c'), authorization.clone()).validate().is_ok());
        // Same record: the same chain hash.
        assert!(trace(watermark(7, 'c'), watermark(5, 'f'), watermark(7, 'c'), authorization.clone()).validate().is_ok());
        assert!(trace(watermark(7, 'b'), watermark(5, 'f'), watermark(7, 'c'), authorization.clone()).validate().is_err());
        assert!(trace(watermark(6, 'b'), watermark(5, 'f'), watermark(7, 'c'), authorization.clone()).validate().is_err());
        assert!(trace(watermark(9, 'b'), watermark(10, 'f'), watermark(7, 'c'), authorization.clone()).validate().is_err());
        assert!(trace(watermark(9, 'b'), watermark(0, 'f'), watermark(7, 'c'), authorization.clone()).validate().is_err());
        assert!(trace(watermark(9, 'b'), watermark(5, 'f'), watermark(7, 'c'), "x".into()).validate().is_err());
        let mut missing = trace(watermark(9, 'b'), watermark(5, 'f'), watermark(7, 'c'), authorization);
        missing.value_sha256 = String::new();
        assert!(missing.validate().is_err());
    }

    /// Every branch of the publication decision: in force and not due keeps
    /// it without building; due or no longer applicable builds; a built one
    /// replaces and clears; a refused one keeps the incumbent only while it
    /// applies, and records why.
    #[test]
    fn publication_decision_builds_when_due_and_never_keeps_a_stale_release() {
        let unbuilt = || -> Result<u32> { panic!("built a release that was not due") };
        assert_eq!(next_publication(Some(1), true, false, unbuilt), (Some(1), RefusalUpdate::Keep));
        assert_eq!(next_publication(Some(1), true, true, || Ok(2)), (Some(2), RefusalUpdate::Clear));
        assert_eq!(next_publication(Some(1), false, false, || Ok(2)), (Some(2), RefusalUpdate::Clear));
        assert_eq!(next_publication(None::<u32>, false, false, || Ok(2)), (Some(2), RefusalUpdate::Clear));
        assert_eq!(
            next_publication(Some(1), true, true, || Err("refused".into())),
            (Some(1), RefusalUpdate::Set("control publication: refused".into())),
        );
        assert_eq!(
            next_publication(Some(1), false, true, || Err("refused".into())),
            (None, RefusalUpdate::Set("control publication: refused".into())),
        );
        assert_eq!(
            next_publication(Some(1), false, false, || Err("refused".into())),
            (None, RefusalUpdate::Set("control publication: refused".into())),
        );
    }
}
