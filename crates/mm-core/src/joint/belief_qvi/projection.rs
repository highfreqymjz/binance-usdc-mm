//! Projection error for the represented split grid. The discarded mass is
//! carried separately from the normalized retained atoms. Continuous-kernel
//! consistency and rounding of the individual generated weights are outside
//! this enclosure.
use super::*;
use qvi::cell_enclosure::Interval;

pub(super) const VERSION: &str = "joint-grid-support-projection-v5-conditional-pgf";
pub(crate) const UNQUALIFIED: &str =
    "joint posterior observation/transition/tail error is not qualified for control";

/// Add a signed first moment without making probability certification depend
/// on a finite payoff. A zero-weight path needs no payoff bound.
pub(super) fn add_weighted_moment(
    sum: &mut Option<Interval>,
    weight: Interval,
    value: Option<Interval>,
) {
    if weight.upper != 0.0 {
        *sum = sum.and_then(|s| s.add(weight.mul(value?).ok()?).ok());
    }
}

/// The evidence reference measure determines the units of every weight.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum FspEvidence {
    Silence,
    Mark {
        label: String,
        conditional_intensity: Interval,
        /// Signed packet-jump wealth times density (money atoms per second).
        jump_wealth_density: Option<Interval>,
    },
}

/// Unnormalized joint endpoint weights for the surviving FSP paths, relative
/// to this leg's input. Silence weights are masses; marked weights are time
/// densities. Escaped paths can return to a listed state and are counted once.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilteredFspEnclosure {
    pub evidence: FspEvidence,
    /// Set by the engine after committing the matching canonical projection.
    pub(crate) continuation_anchor: Option<String>,
    /// Inductive command locations across retained and omitted physical paths.
    /// A missing predecessor proof cannot be reconstructed from retained cells.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_support: Option<cme_fsp::CommandSupport>,
    pub normalizer: Interval,
    /// Unnormalized absolute wealth and delivery-slot moments on omitted paths.
    pub omitted_abs_wealth: Option<f64>,
    pub omitted_delivery_slots: Option<f64>,
    #[serde(deserialize_with = "crate::joint::qvi::required_report_option")]
    pub omitted_slot_moment: Option<cme_fsp::SlotMoment>,
    pub retained: Vec<cme_fsp::ConditionalCmeState>,
    pub omitted_weight: Interval,
}
impl FilteredFspEnclosure {
    /// Conditional probability of a set of discrete mixture components. A
    /// Gaussian component's coordinates are means, not physical samples.
    /// Unknown destinations of omitted paths contribute at most once.
    pub fn probability_of(
        &self,
        mut contains: impl FnMut(&cme_fsp::ConditionalCmeState) -> bool,
    ) -> Result<Interval> {
        self.component_probability(|cell| Ok(Interval::point(f64::from(contains(cell)))))
    }

    /// Joint probability of a discrete stratum and a physical endpoint in a
    /// closed band, conditional on this receipt (or silence). This is not a
    /// path-crossing probability. Omitted paths may be anywhere in the band.
    pub fn endpoint_band_probability(
        &self,
        axis: usize,
        band: Interval,
        mut stratum: impl FnMut(&cme_fsp::ConditionalCmeState) -> bool,
    ) -> Result<Interval> {
        band.validate()?;
        self.component_probability(|cell| {
            let &mean = cell
                .state
                .coordinates
                .get(axis)
                .ok_or("unknown FSP endpoint axis")?;
            if !stratum(cell) {
                return Ok(Interval::point(0.0));
            }
            let variance = match &cell.covariance {
                Some(cov) => {
                    cov.validate(0, cell.state.coordinates.len())?;
                    cov.variance(axis)
                }
                None => 0.0,
            };
            if variance == 0.0 {
                return Ok(Interval::point(f64::from(
                    band.lower <= mean && mean <= band.upper,
                )));
            }
            if band.lower == band.upper {
                return Ok(Interval::point(0.0));
            }
            let sd = variance.sqrt();
            let scale = Interval {
                lower: sd.next_down(),
                upper: sd.next_up(),
            };
            let tail = |x| {
                first_arrival::normal_tail(
                    Interval::point(x)
                        .sub(Interval::point(mean))?
                        .div_positive(scale)?,
                )
            };
            let mass = tail(band.lower)?.sub(tail(band.upper)?)?;
            Ok(Interval {
                lower: mass.lower.max(0.0),
                upper: mass.upper.min(1.0),
            })
        })
    }

    fn component_probability(
        &self,
        mut mass: impl FnMut(&cme_fsp::ConditionalCmeState) -> Result<Interval>,
    ) -> Result<Interval> {
        let mut selected = Interval {
            lower: 0.0,
            upper: self.omitted_weight.upper,
        };
        for atom in &self.retained {
            selected = selected.add(atom.mass.mul(mass(atom)?)?)?;
        }
        let mut p = selected.div_positive(self.normalizer)?;
        p.upper = p.upper.min(1.0);
        p.lower = p.lower.max(0.0);
        p.validate()?;
        Ok(p)
    }
    /// First moment of accrued wealth for this very same filtered law. This
    /// does not bound a quantile, an exit payoff or a future feedback policy.
    pub fn accrued_wealth_interval(&self) -> Result<Option<Interval>> {
        Self::integrate_wealth(
            &self.retained,
            self.normalizer,
            self.omitted_weight,
            self.omitted_abs_wealth,
            Some(Interval::point(0.0)),
            |_| Ok(Some(Interval::point(0.0))),
        )
    }

    /// Conditional accrued wealth plus future incremental value in the same
    /// units. Callbacks must enclose the conditional mean on the whole cell
    /// (including its Gaussian and count law), for the same K, policy, T/g
    /// and observed information. The omitted range covers future increments
    /// after this endpoint, not historical wealth. This evaluates supplied
    /// bounds; it does not prove the policy or its continuation.
    pub fn conditional_value_bound(
        &self,
        omitted_continuation: Option<Interval>,
        continuation: impl FnMut(&cme_fsp::ConditionalCmeState) -> Result<Option<Interval>>,
    ) -> Result<Option<Interval>> {
        Self::integrate_wealth(
            &self.retained,
            self.normalizer,
            self.omitted_weight,
            self.omitted_abs_wealth,
            omitted_continuation,
            continuation,
        )
    }

    pub(super) fn integrate_wealth(
        states: &[cme_fsp::ConditionalCmeState],
        normalizer: Interval,
        omitted_weight: Interval,
        omitted_abs_wealth: Option<f64>,
        omitted_continuation: Option<Interval>,
        mut continuation: impl FnMut(&cme_fsp::ConditionalCmeState) -> Result<Option<Interval>>,
    ) -> Result<Option<Interval>> {
        let mut value = if omitted_weight.upper == 0.0 {
            Interval::point(0.0)
        } else {
            let (Some(tail), Some(future)) = (omitted_abs_wealth, omitted_continuation) else {
                return Ok(None);
            };
            Interval {
                lower: -tail,
                upper: tail,
            }
            .add(omitted_weight.mul(future)?)?
        };
        for atom in states {
            if atom.mass.upper == 0.0 {
                continue;
            }
            let Some(future) = continuation(atom)? else {
                return Ok(None);
            };
            value = value.add(atom.mass.mul(atom.accrued_wealth_bounds.add(future)?)?)?;
        }
        Ok(Some(value.div_positive(normalizer)?))
    }
    pub(super) fn validate(&self) -> Result<()> {
        self.normalizer.validate()?;
        if let Some(support) = &self.command_support {
            support.covers(&self.retained)?;
        }
        if self.omitted_slot_moment.is_some_and(|m| !m.valid()) {
            return Err("invalid omitted exponential slot moment".into());
        }
        match &self.evidence {
            FspEvidence::Mark {
                label,
                conditional_intensity,
                jump_wealth_density,
            } => {
                conditional_intensity.validate()?;
                if let Some(moment) = jump_wealth_density {
                    moment.validate()?;
                }
                if label.is_empty() || conditional_intensity.lower <= 0.0 {
                    return Err("invalid marked FSP intensity".into());
                }
            }
            FspEvidence::Silence
                if self.normalizer.upper > 1.0 || self.omitted_weight.upper > 1.0 =>
            {
                return Err("invalid FSP survival mass".into());
            }
            FspEvidence::Silence => (),
        }
        if [self.omitted_abs_wealth, self.omitted_delivery_slots]
            .into_iter()
            .flatten()
            .any(|v| !v.is_finite() || v < 0.0)
        {
            return Err("invalid omitted FSP moment".into());
        }
        self.omitted_weight.validate()?;
        if self.normalizer.lower <= 0.0
            || self.omitted_weight.lower != 0.0
            || self.retained.is_empty()
        {
            return Err("invalid marked posterior enclosure".into());
        }
        for atom in &self.retained {
            atom.mass.validate()?;
            if atom.mass.lower < 0.0 {
                return Err("negative marked state density".into());
            }
        }
        let total = self.probability_of(|_| true)?;
        if total.lower > 1.0 || total.upper < 1.0 {
            return Err("marked posterior does not enclose unit mass".into());
        }
        Ok(())
    }
}

/// Completed propagation leg, independent of whether subsequent conditioning
/// or prefix qualification kept any certificate. Never infer this from TV.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PropagationRoute {
    StationaryFsp,
    ExactGaussianFsp,
    RoundedGaussianFsp,
    HybridCubature,
    HybridGaussian,
    HybridMixed,
    ZeroDuration,
}

/// Structured error state for the joint filtering/operator path.
///
/// `None` means that the corresponding bound is unknown. It is deliberately
/// preserved through serialization and control decisions instead of being
/// converted to zero. `escaped_tail` is a posterior probability-mass bound,
/// derived from the projection's omitted/retained odds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointOperatorError {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub propagation_route: Option<PropagationRoute>,
    #[serde(default)]
    pub observation_likelihood: Option<f64>,
    /// Absolute error in exp(reported log likelihood) relative to the marked
    /// packet density, per receive-time second, not a probability.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub marked_density_error_per_second: Option<f64>,
    /// Hybrid whole-packet evidence with a marginal over post-receipt mode and theta.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub marked_packet_density: Option<first_arrival::MarkedPacketDensity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filtered_fsp: Option<FilteredFspEnclosure>,
    #[serde(default)]
    pub transition: Option<f64>,
    #[serde(default)]
    pub escaped_tail: Option<f64>,
    /// Upper bound on unqualified continuous path-risk mass. `None` means
    /// the path enclosure is unavailable for at least one represented branch.
    #[serde(default)]
    pub path_risk: Option<f64>,
    /// Upper bound on unqualified first-arrival numerical mass. `None` means
    /// the stopped first-arrival law was not certified by this kernel.
    #[serde(default)]
    pub first_arrival: Option<f64>,
    /// Continuous spatial enclosure error for the represented kernel.
    #[serde(default)]
    pub continuous_spatial: Option<f64>,
    /// Error from finite time subdivision or endpoint stepping.
    #[serde(default)]
    pub time_discretization: Option<f64>,
    /// Error introduced by splitting continuous and discrete generators.
    #[serde(default)]
    pub operator_splitting: Option<f64>,
    /// Probability mass that can cross a declared continuous boundary.
    #[serde(default)]
    pub boundary_crossing: Option<f64>,
    /// Forward interval probability of mark <= 0 before first receipt, from
    /// the represented prior on this propagation leg. Not conditional on
    /// silence, nor a margin/wealth boundary or account safety certificate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nonpositive_mark_before_receipt: Option<FirstHitClock>,
    /// P(mark reached zero or below | no receipt on this complete interval).
    /// This is not a forward clock and does not apply to marked packets.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nonpositive_mark_given_silence: Option<Interval>,
    /// Same-path pre-reset crossing and evidence densities for this packet.
    /// Neither a realized breach nor a future policy risk qualification.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nonpositive_mark_at_receipt: Option<MarkedBoundaryEvidence>,
    /// Prospective holding/exposure/quantity limit union, not margin or loss.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inventory_limit_before_receipt: Option<FirstHitClock>,
    /// Full mandate union forward from this leg, not a full policy risk bound.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_limit_before_receipt: Option<FirstHitClock>,
    /// Conditional mandate union on this leg, before any receipt reset.
    /// These measures are not risks of continuing a feedback policy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_limit_given_silence: Option<Interval>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_limit_at_receipt: Option<MarkedBoundaryEvidence>,
    /// Width of the omitted contribution to conditional *accrued wealth*, in
    /// money atoms. Not a bound on liquidation, continuation or path loss.
    #[serde(default)]
    pub wealth_tail: Option<f64>,
    /// Absolute error of the reported conditional expected accrued wealth, in
    /// money atoms. Includes retained mass and numerical normalization.
    #[serde(default)]
    pub expected_wealth_error: Option<f64>,
    /// Floating-point roundoff enclosure.
    #[serde(default)]
    pub roundoff: Option<f64>,
    #[serde(default)]
    pub kernel_version: Option<String>,
    #[serde(default)]
    pub certified: bool,
    /// Concrete reasons for every unavailable component. A non-empty list is
    /// diagnostic state, never an implicit zero error.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unknown_reasons: Vec<String>,
}

impl Default for JointOperatorError {
    fn default() -> Self {
        Self {
            propagation_route: None,
            observation_likelihood: None,
            marked_density_error_per_second: None,
            marked_packet_density: None,
            filtered_fsp: None,
            transition: None,
            escaped_tail: None,
            path_risk: None,
            first_arrival: None,
            continuous_spatial: None,
            time_discretization: None,
            operator_splitting: None,
            boundary_crossing: None,
            nonpositive_mark_before_receipt: None,
            nonpositive_mark_given_silence: None,
            nonpositive_mark_at_receipt: None,
            inventory_limit_before_receipt: None,
            account_limit_before_receipt: None,
            account_limit_given_silence: None,
            account_limit_at_receipt: None,
            wealth_tail: None,
            expected_wealth_error: None,
            roundoff: None,
            kernel_version: None,
            certified: false,
            unknown_reasons: vec!["operator certificate not established".into()],
        }
    }
}

impl JointOperatorError {
    /// Conditional expected increment at the actual packet reset only. This
    /// is already included in accrued wealth; never add it to that total.
    pub fn marked_jump_wealth(&self) -> Result<Option<Interval>> {
        let (moment, density) = if let Some(proof) = &self.filtered_fsp
            && let FspEvidence::Mark {
                jump_wealth_density,
                ..
            } = proof.evidence
        {
            (jump_wealth_density, proof.normalizer)
        } else if let Some(packet) = &self.marked_packet_density {
            (packet.jump_wealth_density, packet.per_second)
        } else {
            return Ok(None);
        };
        if density.lower <= 0.0 {
            return Ok(None);
        }
        moment.map(|m| m.div_positive(density)).transpose()
    }
    /// Conditional marginal after this identified mark, from the retained
    /// FSP endpoint law or the hybrid path partition. No continuation claim.
    pub fn marked_destination_probability(
        &self,
        mut includes: impl FnMut(usize, usize) -> bool,
    ) -> Result<Option<Interval>> {
        if let Some(proof) = &self.filtered_fsp
            && matches!(proof.evidence, FspEvidence::Mark { .. })
        {
            return proof
                .component_probability(|atom| {
                    let mut total = Interval::point(0.0);
                    let mut selected = total;
                    for (i, &weight) in atom.theta.masses.iter().enumerate() {
                        if weight < 0.0 {
                            return Err("negative FSP theta weight".into());
                        }
                        let w = Interval::point(weight);
                        total = total.add(w)?;
                        if includes(atom.state.mode, i) {
                            selected = selected.add(w)?;
                        }
                    }
                    cme_fsp::probability(selected.div_positive(total)?)
                })
                .map(Some);
        }
        self.marked_packet_density
            .as_ref()
            .map(|p| p.destination_probability(includes))
            .transpose()
    }
    pub fn marked_density(&self) -> Option<Interval> {
        if let Some(proof) = &self.filtered_fsp
            && matches!(proof.evidence, FspEvidence::Mark { .. })
        {
            return Some(proof.normalizer);
        }
        self.account_limit_at_receipt
            .as_ref()
            .or(self.nonpositive_mark_at_receipt.as_ref())
            .map(|p| p.receipt_density)
            .or_else(|| self.marked_packet_density.as_ref().map(|p| p.per_second))
    }
    pub(crate) fn from_projection(projection: Option<JointSupportProjection>) -> Self {
        let escaped_tail = match projection {
            Some(projection) => projection.probability_upper().ok(),
            None => Some(0.0),
        };
        Self {
            // A missing support projection does not prove that the observation
            // likelihood error is zero. The current observation paths expose a
            // point estimate unless a separate likelihood certificate exists.
            propagation_route: None,
            observation_likelihood: None,
            marked_density_error_per_second: None,
            marked_packet_density: None,
            filtered_fsp: None,
            // The current hybrid propagation has no certified transition
            // enclosure. Keep this unknown until a same-kernel bound exists.
            transition: None,
            escaped_tail,
            path_risk: None,
            first_arrival: None,
            continuous_spatial: None,
            time_discretization: None,
            operator_splitting: None,
            boundary_crossing: None,
            nonpositive_mark_before_receipt: None,
            nonpositive_mark_given_silence: None,
            nonpositive_mark_at_receipt: None,
            inventory_limit_before_receipt: None,
            account_limit_before_receipt: None,
            account_limit_given_silence: None,
            account_limit_at_receipt: None,
            wealth_tail: None,
            expected_wealth_error: None,
            roundoff: None,
            kernel_version: Some(VERSION.to_owned()),
            certified: false,
            unknown_reasons: vec![
                "continuous transition likelihood and upstream rounding are not certified".into(),
            ],
        }
    }

    pub(crate) fn with_unknown_reason(mut self, reason: impl Into<String>) -> Self {
        let reason = reason.into();
        if !self.unknown_reasons.iter().any(|old| old == &reason) {
            self.unknown_reasons.push(reason);
        }
        self
    }

    pub(crate) fn with_kernel_version(mut self, kernel_version: String) -> Self {
        self.kernel_version = Some(kernel_version);
        self
    }

    pub(crate) fn validate(&self) -> Result<()> {
        for (name, value) in [
            ("observation likelihood", self.observation_likelihood),
            ("transition", self.transition),
            ("escaped tail", self.escaped_tail),
            ("path risk", self.path_risk),
            ("first arrival", self.first_arrival),
            ("continuous spatial", self.continuous_spatial),
            ("time discretization", self.time_discretization),
            ("operator splitting", self.operator_splitting),
            ("boundary crossing", self.boundary_crossing),
            ("roundoff", self.roundoff),
        ] {
            if value.is_some_and(|value| !value.is_finite() || !(0.0..=1.0).contains(&value)) {
                return Err(format!("invalid joint operator {name} error"));
            }
        }
        if let Some(proof) = &self.filtered_fsp {
            proof.validate()?;
        }
        if let Some(d) = self.marked_density_error_per_second
            && (!d.is_finite() || d < 0.0 || self.marked_density().is_none())
        {
            return Err("invalid marked density error or missing marked measure".into());
        }
        if let Some(p) = &self.marked_packet_density {
            p.validate()?;
            if self.nonpositive_mark_given_silence.is_some()
                || self.account_limit_given_silence.is_some()
            {
                return Err("invalid hybrid marked packet density".into());
            }
            for b in [
                &self.account_limit_at_receipt,
                &self.nonpositive_mark_at_receipt,
            ]
            .into_iter()
            .flatten()
            {
                if b.packet != p.packet
                    || b.label != p.label
                    || b.duration_seconds != p.duration_seconds
                    || b.hit_by_given_receipt.origin_seconds != p.origin_seconds
                    || b.receipt_density != p.per_second
                {
                    return Err(
                        "marked destination and boundary refer to different packet evidence".into(),
                    );
                }
            }
        }
        if (self.account_limit_given_silence.is_some()
            || self.nonpositive_mark_given_silence.is_some())
            && (self.account_limit_at_receipt.is_some()
                || self.nonpositive_mark_at_receipt.is_some())
        {
            return Err("boundary posterior mixes complete silence and a marked receipt".into());
        }
        if let (Some(a), Some(b)) = (
            &self.account_limit_at_receipt,
            &self.nonpositive_mark_at_receipt,
        ) && (a.packet != b.packet
            || a.label != b.label
            || a.duration_seconds != b.duration_seconds
            || a.hit_by_given_receipt.origin_seconds != b.hit_by_given_receipt.origin_seconds)
        {
            return Err("account and coordinate risk refer to different receipt legs".into());
        }
        for evidence in [
            &self.nonpositive_mark_at_receipt,
            &self.account_limit_at_receipt,
        ]
        .into_iter()
        .flatten()
        {
            evidence.conditional_probability()?;
        }
        for p in [
            self.nonpositive_mark_given_silence,
            self.account_limit_given_silence,
        ]
        .into_iter()
        .flatten()
        {
            p.validate()?;
            if p.lower < 0.0 || p.upper > 1.0 {
                return Err("invalid silence-conditioned mark risk".into());
            }
        }
        for clock in [
            &self.nonpositive_mark_before_receipt,
            &self.inventory_limit_before_receipt,
            &self.account_limit_before_receipt,
        ]
        .into_iter()
        .flatten()
        {
            clock.validate()?;
        }
        if [self.wealth_tail, self.expected_wealth_error]
            .into_iter()
            .flatten()
            .any(|v| !v.is_finite() || v < 0.0)
        {
            return Err("invalid joint operator wealth-tail enclosure".into());
        }
        if self
            .kernel_version
            .as_ref()
            .is_some_and(|version| version.is_empty())
        {
            return Err("empty joint operator kernel version".into());
        }
        if self.certified
            && (self.observation_likelihood.is_none()
                || self.transition.is_none()
                || self.escaped_tail.is_none()
                || self.path_risk.is_none()
                || self.first_arrival.is_none()
                || self.continuous_spatial.is_none()
                || self.time_discretization.is_none()
                || self.operator_splitting.is_none()
                || self.boundary_crossing.is_none()
                || self.wealth_tail.is_none()
                || self.expected_wealth_error.is_none()
                || self.roundoff.is_none()
                || self.kernel_version.is_none())
        {
            return Err("certified joint operator error has unknown components".into());
        }
        Ok(())
    }

    pub(crate) fn preserves(&self, previous: &Self) -> bool {
        fn bound_preserved(current: Option<f64>, previous: Option<f64>) -> bool {
            match previous {
                Some(previous) => current.is_some_and(|current| current <= previous),
                None => true,
            }
        }
        bound_preserved(self.observation_likelihood, previous.observation_likelihood)
            && previous
                .marked_packet_density
                .as_ref()
                .is_none_or(|old| self.marked_packet_density.as_ref() == Some(old))
            && bound_preserved(
                self.marked_density_error_per_second,
                previous.marked_density_error_per_second,
            )
            && previous
                .filtered_fsp
                .as_ref()
                .is_none_or(|old| self.filtered_fsp.as_ref() == Some(old))
            && bound_preserved(self.transition, previous.transition)
            && bound_preserved(self.escaped_tail, previous.escaped_tail)
            && bound_preserved(self.path_risk, previous.path_risk)
            && bound_preserved(self.first_arrival, previous.first_arrival)
            && bound_preserved(self.continuous_spatial, previous.continuous_spatial)
            && bound_preserved(self.time_discretization, previous.time_discretization)
            && bound_preserved(self.operator_splitting, previous.operator_splitting)
            && bound_preserved(self.boundary_crossing, previous.boundary_crossing)
            && previous.nonpositive_mark_given_silence.is_none_or(|old| {
                self.nonpositive_mark_given_silence
                    .is_some_and(|p| p.lower >= old.lower && p.upper <= old.upper)
            })
            && previous
                .nonpositive_mark_at_receipt
                .as_ref()
                .is_none_or(|old| self.nonpositive_mark_at_receipt.as_ref() == Some(old))
            && previous
                .nonpositive_mark_before_receipt
                .as_ref()
                .is_none_or(|old| self.nonpositive_mark_before_receipt.as_ref() == Some(old))
            && previous
                .inventory_limit_before_receipt
                .as_ref()
                .is_none_or(|old| self.inventory_limit_before_receipt.as_ref() == Some(old))
            && previous
                .account_limit_before_receipt
                .as_ref()
                .is_none_or(|old| self.account_limit_before_receipt.as_ref() == Some(old))
            && previous.account_limit_given_silence.is_none_or(|old| {
                self.account_limit_given_silence
                    .is_some_and(|p| p.lower >= old.lower && p.upper <= old.upper)
            })
            && previous
                .account_limit_at_receipt
                .as_ref()
                .is_none_or(|old| self.account_limit_at_receipt.as_ref() == Some(old))
            && bound_preserved(self.wealth_tail, previous.wealth_tail)
            && bound_preserved(self.expected_wealth_error, previous.expected_wealth_error)
            && bound_preserved(self.roundoff, previous.roundoff)
            && (previous.kernel_version.is_none() || self.kernel_version == previous.kernel_version)
            && (!previous.certified || self.certified)
    }

    /// Attach the posterior-side qualification that can be established from
    /// the represented branch resources. A branch with an unresolved path
    /// latch keeps this component unknown, so a numerical transition cannot
    /// silently authorize control.
    pub(crate) fn qualify_posterior_paths(mut self, posterior: &JointPosterior) -> Self {
        let mut path_unknown = false;
        for branch in &posterior.branches {
            if let Some(path) = &branch.path_risk {
                path_unknown |= path.continuous_path_unknown
                    || path.boundary_unknown
                    || path.history_unknown
                    || path.physical_coordinate_tube_unknown;
            }
        }
        // Clear latches on the retained atoms cannot qualify omitted paths or
        // establish a missing upstream crossing bound.
        if path_unknown {
            self.path_risk = None;
            self.certified = false;
            self = self
                .with_unknown_reason("retained posterior contains an unresolved path-risk latch");
        }
        self
    }

    pub(crate) fn qualifies_for_control(&self, kernel_version: &str) -> bool {
        self.certified
            && self.kernel_version.as_deref() == Some(kernel_version)
            && self.observation_likelihood == Some(0.0)
            && (self.marked_density().is_none()
                || self.marked_density_error_per_second == Some(0.0))
            && self.transition == Some(0.0)
            && self.escaped_tail == Some(0.0)
            && self.path_risk == Some(0.0)
            && self.first_arrival == Some(0.0)
            && self.continuous_spatial == Some(0.0)
            && self.time_discretization == Some(0.0)
            && self.operator_splitting == Some(0.0)
            && self.boundary_crossing == Some(0.0)
            && self.wealth_tail == Some(0.0)
            && self.expected_wealth_error == Some(0.0)
            && self.roundoff == Some(0.0)
            && self.unknown_reasons.is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointSupportProjection {
    /// Upper bound on omitted/retained mass for the represented weights.
    /// None means no bound below full omission was established.
    #[serde(deserialize_with = "required_joint_option")]
    pub upper_odds: Option<f64>,
    /// Upper bound on the number of possible public receipts on any path,
    /// including paths outside the retained support. None denotes an unbounded
    /// count, as can arise after continuous-time births outside an FSP domain.
    #[serde(deserialize_with = "required_joint_option")]
    pub public_count_ceiling: Option<u64>,
}

#[derive(Clone, Copy)]
pub(crate) enum ProjectionMode {
    Strict,
    Bounded(Option<JointSupportProjection>),
}

impl JointSupportProjection {
    pub(super) fn start(prior: &JointPosterior) -> Result<Self> {
        let mut ceiling = 0;
        for branch in &prior.branches {
            let count = branch.unnotified.iter().try_fold(
                u64::try_from(branch.pending.len()).map_err(|_| "pending count overflow")?,
                |total, entry| {
                    total
                        .checked_add(u64::from(entry.count))
                        .ok_or("public count ceiling overflow")
                },
            )?;
            ceiling = ceiling.max(count);
        }
        Ok(Self {
            upper_odds: Some(0.0),
            public_count_ceiling: Some(ceiling),
        })
    }

    pub(super) fn is_complete(self) -> bool {
        self.upper_odds == Some(0.0)
    }

    pub(crate) fn validate(self) -> Result<()> {
        if self
            .upper_odds
            .is_some_and(|odds| !odds.is_finite() || odds < 0.0)
        {
            return Err("invalid escaped-support odds".into());
        }
        Ok(())
    }

    /// Posterior omitted probability from omitted/retained odds. The
    /// reciprocal branch avoids overflow at the largest finite odds.
    pub fn probability_upper(self) -> Result<f64> {
        self.validate()?;
        let Some(odds) = self.upper_odds else {
            return Ok(1.0);
        };
        if odds == 0.0 {
            return Ok(0.0);
        }
        let one = Interval::point(1.0);
        let upper = if odds <= 1.0 {
            Interval::point(odds)
                .div_positive(one.add(Interval::point(odds))?)?
                .upper
        } else {
            let reciprocal = one.div_positive(Interval::point(odds))?;
            let retained = reciprocal.div_positive(one.add(reciprocal)?)?;
            one.sub(retained)?.upper
        };
        Ok(upper.clamp(0.0, 1.0))
    }

    pub(super) fn advance(&mut self, escaped: Interval, retained: Interval) -> Result<()> {
        // Each finite point row permits at most one new public notification.
        self.public_count_ceiling = self
            .public_count_ceiling
            .and_then(|count| count.checked_add(1));
        self.reweight(Some(1.0), escaped, retained)
    }

    pub(super) fn reweight(
        &mut self,
        likelihood_upper: Option<f64>,
        escaped: Interval,
        retained: Interval,
    ) -> Result<()> {
        self.validate()?;
        escaped.validate()?;
        retained.validate()?;
        if escaped.lower < 0.0
            || retained.lower < 0.0
            || likelihood_upper.is_some_and(|bound| !bound.is_finite() || bound < 0.0)
        {
            return Err("invalid projection mass or likelihood bound".into());
        }
        let omitted = match (self.upper_odds, likelihood_upper) {
            (Some(0.0), _) | (_, Some(0.0)) => Some(escaped),
            (Some(old), Some(bound)) => Some(
                Interval::point(old)
                    .mul(Interval::point(bound))?
                    .add(escaped)?,
            ),
            _ => None,
        };
        self.upper_odds = match omitted {
            Some(omitted) if omitted.upper == 0.0 => Some(0.0),
            Some(omitted) if retained.lower > 0.0 => omitted
                .div_positive(Interval::point(retained.lower))
                .ok()
                .map(|odds| odds.upper),
            _ => None,
        };
        Ok(())
    }

    pub(super) fn observation_upper(
        self,
        model: &Model,
        law: &JointLaw,
        flow: &str,
        observation: &JointObservation,
    ) -> Result<Option<f64>> {
        match observation {
            JointObservation::Public { .. } => {
                // Cast only integers exactly representable by binary64.
                let Some(ceiling) = self.public_count_ceiling.filter(|&count| count <= 1 << 53)
                else {
                    return Ok(None);
                };
                let rate = law
                    .delivery
                    .hypotheses
                    .iter()
                    .flat_map(|p| &p.public_rates)
                    .copied()
                    .fold(0.0, f64::max);
                Ok(Some(
                    Interval::point(rate)
                        .mul(Interval::point(ceiling as f64))?
                        .upper,
                ))
            }
            JointObservation::Other { label, .. } => {
                let mut upper = 0.0_f64;
                let mut domain = enclosure::GlobalPhysicalDomain::new(model);
                for mode in &model.modes {
                    for spec in mode.flows.iter().filter(|f| f.id == flow) {
                        for theta in 0..model.hidden_states {
                            domain.select(theta);
                            let mut sum = Interval::point(0.0);
                            for mark in spec.observations.iter().filter(|m| {
                                observed_joint_label(&m.label) == observed_joint_label(label)
                            }) {
                                for rate in &mark.kernel[theta] {
                                    let Some(cap) = domain.rate_cap(rate) else {
                                        return Ok(None);
                                    };
                                    let Ok(next) = sum.add(cap) else {
                                        return Ok(None);
                                    };
                                    sum = next;
                                }
                            }
                            upper = upper.max(sum.upper);
                        }
                    }
                }
                Ok(Some(upper))
            }
            _ => Ok(None),
        }
    }
}
