//! Projection error for the represented split grid. The discarded mass is
//! carried separately from the normalized retained atoms. Continuous-kernel
//! consistency and rounding of the individual generated weights are outside
//! this enclosure.
use super::*;
use qvi::cell_enclosure::Interval;

pub(super) const VERSION: &str = "joint-grid-support-projection-v7-observed-endpoint";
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PropagationRoute {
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
    /// Forward probability of any first receipt by the end of this leg,
    /// measured from the pre-receipt prior over the full covered interval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub any_receipt_by_end: Option<first_arrival::ForwardReceiptProbability>,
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
            transition: None,
            escaped_tail: None,
            path_risk: None,
            first_arrival: None,
            any_receipt_by_end: None,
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

/// Conditional mean difference between actual wealth and the stopped-mark
/// functional on the paths that hit the nonpositive mark before this receipt.
/// The full boundary evidence binds the correction to the reference measure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarkedWealthCorrection {
    pub kernel_version: String,
    pub boundary: MarkedBoundaryEvidence,
    pub conditional_mean_difference: Interval,
}

impl JointOperatorError {
    /// If E[|W|; omitted, evidence] <= a, the conditional omitted
    /// contribution lies in [-a/Z, a/Z]. Z is a mass or packet density.
    pub(crate) fn accrued_mean_error(
        mean: Option<Interval>,
        reported: f64,
    ) -> Result<Option<f64>> {
        let nominal = Interval::point(reported);
        nominal.validate()?;
        mean.map(|range| {
            range.validate()?;
            let delta = range.sub(nominal)?;
            Ok(delta.lower.abs().max(delta.upper.abs()))
        })
        .transpose()
    }

    /// Wealth on this hybrid packet. If only the stopped-mark functional is
    /// available, a caller-supplied range must cover the conditional mean of
    /// actual accrued wealth MINUS that functional given this packet AND a
    /// pre-receipt nonpositive mark. It is not an unconditional exit payoff.
    pub fn packet_accrued_wealth(
        &self,
        after_hit_difference: Option<&MarkedWealthCorrection>,
    ) -> Result<Option<Interval>> {
        let Some(packet) = &self.marked_packet_density else {
            return Ok(None);
        };
        packet.validate()?;
        if let Some(correction) = after_hit_difference {
            if correction.kernel_version.is_empty()
                || self.kernel_version.as_ref() != Some(&correction.kernel_version)
                || self.nonpositive_mark_at_receipt.as_ref() != Some(&correction.boundary)
                || correction.boundary.packet != packet.packet
                || correction.boundary.label != packet.label
                || correction.boundary.duration_seconds != packet.duration_seconds
                || correction.boundary.hit_by_given_receipt.origin_seconds != packet.origin_seconds
                || correction.boundary.receipt_density != packet.per_second
            {
                return Err("mark-wealth correction has different kernel or packet evidence".into());
            }
            correction.conditional_mean_difference.validate()?;
            correction.boundary.conditional_probability()?;
        }
        if packet.per_second.lower <= 0.0 {
            return Ok(None);
        }
        if let Some(v) = packet.accrued_wealth_density {
            return v.div_positive(packet.per_second).map(Some);
        }
        let (Some(base), Some(hit)) = (
            packet.accrued_with_stopped_mark_density,
            &self.nonpositive_mark_at_receipt,
        ) else {
            return Ok(None);
        };
        if hit.packet != packet.packet
            || hit.label != packet.label
            || hit.duration_seconds != packet.duration_seconds
            || hit.hit_by_given_receipt.origin_seconds != packet.origin_seconds
            || hit.receipt_density != packet.per_second
        {
            return Err("mark-wealth correction belongs to different packet evidence".into());
        }
        let probability = hit.conditional_probability()?;
        if probability.upper == 0.0 {
            return base.div_positive(packet.per_second).map(Some);
        }
        let Some(correction) = after_hit_difference else {
            return Ok(None);
        };
        let difference = correction.conditional_mean_difference;
        let conditioned = base.div_positive(packet.per_second).and_then(|b| {
            b.add(probability.mul(difference)?)
        });
        let joint = hit.hit_and_receipt_density.mul(difference)
            .and_then(|extra| base.add(extra))
            .and_then(|sum| sum.div_positive(packet.per_second));
        match (conditioned, joint) {
            (Ok(a), Ok(b)) => {
                let both = Interval { lower: a.lower.max(b.lower), upper: a.upper.min(b.upper) };
                both.validate()?;
                Ok(Some(both))
            }
            (Ok(bound), Err(_)) | (Err(_), Ok(bound)) => Ok(Some(bound)),
            (Err(a), Err(b)) => Err(format!("packet wealth correction not representable: {a}; {b}")),
        }
    }

    pub fn marked_density(&self) -> Option<Interval> {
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
        // The projection bounds escape only. Observation likelihood,
        // transition error and upstream rounding need separate evidence.
        Self {
            escaped_tail,
            kernel_version: Some(VERSION.to_owned()),
            unknown_reasons: vec![
                "continuous transition likelihood and upstream rounding are not certified".into(),
            ],
            ..Self::default()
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
        if let Some(p) = &self.any_receipt_by_end {
            p.validate()?;
            if self.kernel_version.is_none() {
                return Err("forward first-receipt probability lacks kernel identity".into());
            }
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

    /// Attach the posterior-side qualification that can be established from
    /// the represented branch resources. A branch with an unresolved path
    /// latch keeps this component unknown, so a numerical transition cannot
    /// silently authorize control.
    pub(crate) fn qualify_posterior_paths(mut self, posterior: &JointPosterior) -> Self {
        let unresolved = |path: Option<&crate::risk::PathRiskState>| {
            path.is_none_or(|path| {
                path.status() == crate::risk::PathRiskStatus::Unknown
                    || path.continuous_path_unknown
                    || path.boundary_unknown
                    || path.history_unknown
                    || path.physical_coordinate_tube_unknown
            })
        };
        let path_unknown = posterior.branches.iter().any(|branch| {
            branch.mass > 0.0 && unresolved(branch.path_risk.as_ref())
        });
        // Clear latches on the retained atoms cannot qualify omitted paths or
        // establish a missing upstream crossing bound.
        if path_unknown {
            self.path_risk = None;
            self.certified = false;
            self = self
                .with_unknown_reason("retained posterior path-risk prefix missing or unresolved");
        }
        self
    }

    /// Check that the support projection is the only possible source of
    /// measure error. Its odds are checked separately on the same cut.
    fn exact_except_support_projection(&self, kernel_version: &str) -> bool {
        self.certified
            && self.validate().is_ok()
            && self.kernel_version.as_deref() == Some(kernel_version)
            && self.unknown_reasons.is_empty()
            && [
                self.observation_likelihood,
                self.transition,
                self.path_risk,
                self.first_arrival,
                self.continuous_spatial,
                self.time_discretization,
                self.operator_splitting,
                self.boundary_crossing,
                self.wealth_tail,
                self.expected_wealth_error,
                self.roundoff,
            ]
            .into_iter()
            .all(|bound| bound.is_some_and(|x| x == 0.0))
            && (self.marked_density().is_none()
                || self
                    .marked_density_error_per_second
                    .is_some_and(|x| x == 0.0))
    }

    /// Prove the exact operator case for consumers without error transport.
    pub(crate) fn exact_for_unbudgeted_control(&self, kernel_version: &str) -> bool {
        self.escaped_tail == Some(0.0) && self.exact_except_support_projection(kernel_version)
    }

    /// Budget the current conditional law once for all candidate differences.
    pub(crate) fn control_value_budget(
        &self,
        kernel_version: &str,
        projection: Option<JointSupportProjection>,
    ) -> Result<Option<qvi::ConditionedBellmanBudget>> {
        if !self.exact_except_support_projection(kernel_version) {
            return Ok(None);
        }
        let Some(projection) = projection else {
            return Ok((self.escaped_tail == Some(0.0)).then_some(
                qvi::ConditionedBellmanBudget {
                    evidence_unit: qvi::BellmanEvidenceUnit::ProbabilityMass,
                    normalizer: Interval::point(1.0),
                    posterior_tv_upper: 0.0,
                    omitted_probability_upper: 0.0,
                },
            ));
        };
        projection.validate()?;
        let Some(omitted_odds) = projection.upper_odds else {
            return Ok(None);
        };
        if projection.hidden_public_escape || omitted_odds >= 1.0 || projection.approximation_odds >= 1.0
        {
            return Ok(None);
        }
        let posterior_tv_upper = projection.probability_upper()?;
        if posterior_tv_upper == 1.0 || self.escaped_tail != Some(posterior_tv_upper) {
            return Ok(None);
        }
        let one = Interval::point(1.0);
        let approximation = Interval::point(projection.approximation_odds);
        let omitted = Interval::point(omitted_odds);
        let retained_floor = one.sub(approximation)?;
        if retained_floor.lower <= 0.0 {
            return Ok(None);
        }
        let normalizer = Interval {
            lower: retained_floor.lower,
            upper: one.add(approximation)?.add(omitted)?.upper,
        };
        let omitted_probability_upper = if omitted_odds == 0.0 {
            0.0
        } else {
            omitted.div_positive(retained_floor.add(omitted)?)?.upper.min(1.0)
        };
        Ok(Some(qvi::ConditionedBellmanBudget {
            evidence_unit: qvi::BellmanEvidenceUnit::RelativeToRepresentedEvidence,
            normalizer,
            posterior_tv_upper,
            omitted_probability_upper,
        }))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointSupportProjection {
    /// Upper bound on omitted/retained mass for the represented weights.
    /// None means no bound below full omission was established.
    #[serde(deserialize_with = "required_joint_option")]
    pub upper_odds: Option<f64>,
    /// Upper bound on the L1 mass of the signed difference between the
    /// represented and the exact measure from pooled approximations
    /// from approximate transitions, relative to the represented
    /// retained mass. Unlike `upper_odds` the represented mass is not a
    /// lower bound of the exact one; `probability_upper` treats it on both
    /// sides. Zero without an approximation.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub approximation_odds: f64,
    /// Whether an uncovered interval may leave unknown public activity on
    /// omitted paths. Otherwise omitted paths share the represented Hawkes
    /// memory (under the observation-driven law it is a function of the
    /// observed history), so a public trade's evidence on them is bounded
    /// by the represented states' (`observation_upper`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden_public_escape: bool,
}

fn is_zero(value: &f64) -> bool {
    *value == 0.0
}

impl JointSupportProjection {
    pub(super) fn start() -> Self {
        Self {
            upper_odds: Some(0.0),
            approximation_odds: 0.0,
            hidden_public_escape: false,
        }
    }

    pub(super) fn is_complete(self) -> bool {
        self.upper_odds == Some(0.0) && self.approximation_odds == 0.0
    }

    pub(crate) fn validate(self) -> Result<()> {
        if self
            .upper_odds
            .is_some_and(|odds| !odds.is_finite() || odds < 0.0)
            || !self.approximation_odds.is_finite()
            || self.approximation_odds < 0.0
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
        let a = self.approximation_odds;
        if a > 0.0 {
            if a >= 1.0 || odds >= 1.0 {
                return Ok(1.0);
            }
            let numerator = Interval::point(odds).add(Interval::point(a))?;
            if a >= 0.5 {
                // The ratio below need not increase with actual omitted
                // mass. Dropping its denominator gives a uniform bound.
                return Ok(numerator.upper.min(1.0));
            }
            // Exact measure mu, represented nu (mass Z_hat): ||mu - nu||_1 <=
            // e + d (omitted e, approximation d), and for nonnegative
            // measures TV(mu/Z, nu/Z_hat) <= ||mu - nu||_1 / max(Z, Z_hat),
            // with Z >= Z_hat + e - d. For a < 1/2, the resulting
            // ratio is nondecreasing in e/Z_hat, so its upper bound
            // may be substituted in both numerator and denominator.
            let one = Interval::point(1.0);
            let floor = one.add(Interval::point(odds))?.sub(Interval::point(a))?;
            let denominator = Interval { lower: floor.lower.max(1.0), upper: floor.upper.max(1.0) };
            return Ok(numerator.div_positive(denominator)?.upper.clamp(0.0, 1.0));
        }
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

    /// One propagation step. `survival_upper` bounds the omitted paths'
    /// probability of this step's evidence (1 when nothing better is known;
    /// for observed silence, the public-trade survival their shared Hawkes
    /// memory implies, `Model::public_survival_upper`).
    pub(super) fn advance(&mut self, escaped: Interval, retained: Interval, approximation: f64, survival_upper: f64) -> Result<()> {
        if !(survival_upper > 0.0) || survival_upper > 1.0 {
            return Err("invalid omitted-path survival bound".into());
        }
        self.reweight(Some(survival_upper), escaped, retained, approximation)
    }

    pub(super) fn reweight(
        &mut self,
        likelihood_upper: Option<f64>,
        escaped: Interval,
        retained: Interval,
        approximation: f64,
    ) -> Result<()> {
        self.validate()?;
        escaped.validate()?;
        retained.validate()?;
        if escaped.lower < 0.0
            || retained.lower < 0.0
            || !approximation.is_finite()
            || approximation < 0.0
            || likelihood_upper.is_some_and(|bound| !bound.is_finite() || bound < 0.0)
        {
            return Err("invalid projection mass or likelihood bound".into());
        }
        // The signed approximation is carried like omitted mass through the
        // likelihood (|L * delta| <= L_upper |delta|), but kept apart: it is
        // two-sided at `probability_upper`.
        if self.approximation_odds > 0.0 || approximation > 0.0 {
            let carried = match likelihood_upper {
                Some(bound) => Some(Interval::point(self.approximation_odds).mul(Interval::point(bound))?
                    .add(Interval::point(approximation))?),
                None if self.approximation_odds == 0.0 => Some(Interval::point(approximation)),
                None => None,
            };
            match carried {
                Some(mass) if retained.lower > 0.0 => {
                    self.approximation_odds = mass.div_positive(Interval::point(retained.lower))?.upper;
                    if !self.approximation_odds.is_finite() {
                        self.upper_odds = None;
                        self.approximation_odds = 0.0;
                        return Ok(());
                    }
                }
                _ => {
                    // No bound: the whole posterior is unqualified.
                    self.upper_odds = None;
                    self.approximation_odds = 0.0;
                    return Ok(());
                }
            }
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
        prior: &JointPosterior,
    ) -> Result<Option<f64>> {
        match observation {
            // Observation-driven FIFO law: the trade is the sweep, with
            // density scale * lambda_c(x) * P(q). lambda has no state-free
            // bound, but without hidden public sweeps in the omitted mass
            // the omitted paths differ from the represented ones only in
            // hidden hypothesis and execution phase, not in Hawkes memory
            // or covariates: the largest density over every represented
            // state and every hypothesis bounds them.
            JointObservation::Public { trade, .. } if law.fifo.is_some() => {
                if self.hidden_public_escape {
                    return Ok(None);
                }
                model.observed_trade_density_upper(law, prior, trade).map(Some)
            }
            JointObservation::Other { label, .. } => Ok(immediate_mark_rate_on(
                model,
                flow,
                label,
                0..model.modes.len(),
            )),
            _ => Ok(None),
        }
    }
}

/// Upper likelihood rate over the complete physical mode scope, including
/// all guarded variants of this observable mark and all hidden hypotheses.
pub(super) fn immediate_mark_rate_on(
    model: &Model,
    flow: &str,
    label: &str,
    modes: impl Iterator<Item = usize>,
) -> Option<f64> {
    let mut upper = 0.0_f64;
    let mut domain = enclosure::GlobalPhysicalDomain::new(model);
    for mode in modes {
        let spec = model.joint_mode_flow(mode, flow).ok()?;
        for theta in 0..model.hidden_states {
            domain.select(theta);
            let mut sum = Interval::point(0.0);
            for mark in spec.observations.iter().filter(|mark| {
                observed_joint_label(&mark.label) == observed_joint_label(label)
            }) {
                for rate in &mark.kernel[theta] {
                    sum = sum.add(domain.rate_cap(rate)?).ok()?;
                }
            }
            upper = upper.max(sum.upper);
        }
    }
    Some(upper)
}
