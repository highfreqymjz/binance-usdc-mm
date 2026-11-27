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
    Unobserved,
    Reconciliation,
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
    /// Authoritative endpoint evidence is an indicator, not a clock density.
    /// The map must preserve wealth, slot ceilings and command support.
    pub(super) fn reconcile_endpoint(
        &self,
        time: f64,
        command_support: Option<cme_fsp::CommandSupport>,
        mut reconcile: impl FnMut(JointBranch) -> Result<Option<JointBranch>>,
    ) -> Result<Self> {
        let partition = self.normalized_partition()?;
        let mut retained = Vec::new();
        let mut mass = Interval::point(0.0);
        for (cell, &weight) in self.retained.iter().zip(&partition) {
            if weight.upper > 0.0
                && let Some(next) = reconcile(cell.clone().into_branch(1.0, time))?
            {
                mass = mass.add(weight)?;
                retained.push(cme_fsp::ConditionalCmeState::from_branch(next, weight));
            }
        }
        if mass.lower <= 0.0 {
            return Err("reconciliation has no positive retained endpoint evidence".into());
        }
        let omitted_weight = Interval { lower: 0.0, upper: partition[self.retained.len()].upper };
        let scale = Interval::point(1.0).div_positive(self.normalizer)?;
        let normalize = |moment: Option<f64>| moment
            .and_then(|value| Interval::point(value).mul(scale).ok())
            .map(|bound| bound.upper);
        let result = Self {
            evidence: FspEvidence::Reconciliation,
            continuation_anchor: None,
            command_support,
            normalizer: cme_fsp::probability(mass.add(omitted_weight)?)?,
            retained,
            omitted_weight,
            omitted_abs_wealth: normalize(self.omitted_abs_wealth),
            omitted_delivery_slots: normalize(self.omitted_delivery_slots),
            omitted_slot_moment: self.omitted_slot_moment.and_then(|moment| moment.scale(scale)),
        };
        result.validate()?;
        Ok(result)
    }

    /// Reuse both sides of the same evidence partition when seeding the next
    /// leg. Last entry is the escaped component; no subtraction of nearly
    /// equal unnormalized masses is needed to build the complements.
    pub(super) fn normalized_partition(&self) -> Result<Vec<Interval>> {
        self.validate()?;
        let weights = || self.retained.iter().map(|c| c.mass).chain(std::iter::once(self.omitted_weight));
        let zero = Interval::point(0.0);
        let one = Interval::point(1.0);
        let mut prefix = zero;
        let mut result = Vec::with_capacity(self.retained.len() + 1);
        for weight in weights() {
            result.push(prefix);
            prefix = prefix.add(weight)?;
        }
        let mut suffix = zero;
        for (slot, weight) in result.iter_mut().rev().zip(weights().rev()) {
            let other = slot.add(suffix)?;
            let direct = first_arrival::conditional_subevent(weight, self.normalizer)?;
            let complement = one.sub(first_arrival::conditional_subevent(other, self.normalizer)?)?;
            *slot = Interval {
                lower: direct.lower.max(complement.lower).max(0.0),
                upper: direct.upper.min(complement.upper).min(1.0),
            };
            slot.validate()?;
            suffix = suffix.add(weight)?;
        }
        Ok(result)
    }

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
        self.conditional_path_risk_bound(|atom| mass(atom).map(Some))?
            .ok_or_else(|| "missing FSP component probability".into())
    }
    /// Conditional probability of a future path event under a single policy.
    /// Each callback must bound the probability for the entire conditional
    /// cell, including its continuous and count distributions. The callback
    /// must use the same stopping horizon and policy for every cell. Omitted
    /// paths may all incur the event. An unknown retained-cell probability
    /// leaves the result unknown.
    pub fn conditional_path_risk_bound(
        &self,
        mut risk: impl FnMut(&cme_fsp::ConditionalCmeState) -> Result<Option<Interval>>,
    ) -> Result<Option<Interval>> {
        self.validate()?;
        let mut event_weight = Interval {
            lower: 0.0,
            upper: self.omitted_weight.upper,
        };
        let mut complement_weight = event_weight;
        let one = Interval::point(1.0);
        for cell in &self.retained {
            if cell.mass.upper == 0.0 {
                continue;
            }
            let Some(probability) = risk(cell)? else {
                return Ok(None);
            };
            probability.validate()?;
            if probability.lower < 0.0 || probability.upper > 1.0 {
                return Err("conditional path risk outside probability domain".into());
            }
            event_weight = event_weight.add(cell.mass.mul(probability)?)?;
            complement_weight = complement_weight.add(cell.mass.mul(one.sub(probability)?)?)?;
        }
        let mut probability = first_arrival::conditional_subevent(event_weight, self.normalizer)?;
        let from_complement = one.sub(first_arrival::conditional_subevent(complement_weight, self.normalizer)?)?;
        probability.lower = probability.lower.max(from_complement.lower).max(0.0);
        probability.upper = probability.upper.min(from_complement.upper).min(1.0);
        probability.validate()?;
        Ok(Some(probability))
    }

    /// Normalize the *same* enclosed endpoint measure the filter carries to
    /// the next observation. For incremental wealth, couple the joint law
    /// without the already accrued additive reward. Escape is still charged
    /// once; neither a density discrepancy nor a risk bound is a TV term.
    pub(crate) fn bellman_budget(
        &self,
        posterior: &JointPosterior,
    ) -> Result<qvi::ConditionedBellmanBudget> {
        let partition = self.normalized_partition()?;
        Ok(qvi::ConditionedBellmanBudget {
            evidence_unit: if matches!(self.evidence, FspEvidence::Mark { .. }) {
                qvi::BellmanEvidenceUnit::DensityPerSecond
            } else {
                qvi::BellmanEvidenceUnit::ProbabilityMass
            },
            normalizer: self.normalizer,
            posterior_tv_upper: self.incremental_posterior_tv_upper(posterior, &partition)?,
            omitted_probability_upper: partition[self.retained.len()].upper,
        })
    }

    /// First moment of accrued wealth for this very same filtered law. This
    /// does not bound a quantile, an exit payoff or a future feedback policy.
    pub fn accrued_wealth_interval(&self) -> Result<Option<Interval>> {
        self.validate()?;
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
        self.validate()?;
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
        normalizer.validate()?;
        omitted_weight.validate()?;
        if normalizer.lower <= 0.0 || omitted_weight.lower < 0.0 {
            return Err("invalid wealth evidence or omitted weight".into());
        }
        if omitted_abs_wealth.is_some_and(|tail| !tail.is_finite() || tail < 0.0) {
            return Err("invalid omitted absolute wealth moment".into());
        }
        if let Some(future) = omitted_continuation {
            future.validate()?;
        }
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
            atom.mass.validate()?;
            if atom.mass.lower < 0.0 {
                return Err("negative wealth component weight".into());
            }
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
            FspEvidence::Silence | FspEvidence::Unobserved | FspEvidence::Reconciliation
                if self.normalizer.upper > 1.0 || self.omitted_weight.upper > 1.0 =>
            {
                return Err("invalid FSP survival mass".into());
            }
            FspEvidence::Silence | FspEvidence::Unobserved | FspEvidence::Reconciliation => (),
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
        let mut total_weight = self.omitted_weight;
        for atom in &self.retained {
            atom.mass.validate()?;
            atom.accrued_wealth_bounds.validate()?;
            if atom.mass.lower < 0.0 {
                return Err("negative marked state density".into());
            }
            total_weight = total_weight.add(atom.mass)?;
        }
        if total_weight.lower > self.normalizer.upper || total_weight.upper < self.normalizer.lower {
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
    CoupledClockFsp,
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
            filtered_fsp: None,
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
    pub(crate) fn omitted_wealth_width(
        abs_moment: Option<f64>,
        evidence: Interval,
    ) -> Result<Option<f64>> {
        abs_moment.map(|a| {
            if !a.is_finite() || a < 0.0 {
                return Err("invalid omitted absolute wealth moment".into());
            }
            Interval::point(a)
                .div_positive(evidence)?
                .mul(Interval::point(2.0))
                .map(|width| width.upper)
        }).transpose()
    }

    /// Absolute deviation in money units from the reported mean on this leg.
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
        if let Some(p) = &self.any_receipt_by_end {
            p.validate()?;
            if self.kernel_version.is_none() {
                return Err("forward first-receipt probability lacks kernel identity".into());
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
            && previous.any_receipt_by_end.as_ref().is_none_or(|old| {
                self.any_receipt_by_end.as_ref().is_some_and(|p| {
                    p.prior_fingerprint == old.prior_fingerprint
                        && p.flow == old.flow
                        && p.origin_seconds == old.origin_seconds
                        && p.duration_seconds == old.duration_seconds
                        && p.probability.lower >= old.probability.lower
                        && p.probability.upper <= old.probability.upper
                })
            })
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
        }) || self.filtered_fsp.as_ref().is_some_and(|proof| {
            proof.retained.iter().any(|cell| {
                cell.mass.upper > 0.0 && unresolved(cell.path_risk.as_ref())
            })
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

    /// Prove the exact operator case for consumers without error transport.
    /// This is not an economic qualification and must not gate a paired
    /// decision with a valid conditioned endpoint measure.
    pub(crate) fn exact_for_unbudgeted_control(&self, kernel_version: &str) -> bool {
        self.certified
            && self.validate().is_ok()
            && self.kernel_version.as_deref() == Some(kernel_version)
            && self.unknown_reasons.is_empty()
            && [
                self.observation_likelihood,
                self.transition,
                self.escaped_tail,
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

    /// Budget the current conditional law once for all candidate differences.
    /// Historical wealth, mark density, and forward risk mass are not TV.
    pub(crate) fn control_value_budget(
        &self,
        kernel_version: &str,
        endpoint: &str,
        posterior: &JointPosterior,
        no_support_projection: bool,
    ) -> Result<Option<qvi::ConditionedBellmanBudget>> {
        if let Some(proof) = self.conditioned_measure(kernel_version, endpoint)? {
            return proof.bellman_budget(posterior).map(Some);
        }
        Ok((no_support_projection && self.exact_for_unbudgeted_control(kernel_version))
            .then_some(qvi::ConditionedBellmanBudget {
            evidence_unit: qvi::BellmanEvidenceUnit::ProbabilityMass,
            normalizer: Interval::point(1.0),
            posterior_tv_upper: 0.0,
            omitted_probability_upper: 0.0,
        }))
    }

    /// A filtered measure qualifies for *budgeting*, not admission. This
    /// checks the proof provenance and its exact endpoint; it does not infer
    /// a future stopped law, an omitted payoff, or a first-passage bound.
    /// Exact Gaussian/FSP partitions already enclose the supported continuous
    /// law; coupled-clock time error can be stored in the omitted submeasure.
    /// None of those errors may be charged again as independent TV terms. A
    /// rounded Gaussian or hybrid point endpoint does not imply such a bound.
    pub(crate) fn conditioned_measure(
        &self,
        kernel_version: &str,
        endpoint: &str,
    ) -> Result<Option<&FilteredFspEnclosure>> {
        self.validate()?;
        let Some(proof) = &self.filtered_fsp else {
            return Ok(None);
        };
        if self.kernel_version.as_deref() != Some(kernel_version)
            || proof.continuation_anchor.as_deref() != Some(endpoint)
            || !matches!(
                self.propagation_route,
                Some(
                    PropagationRoute::StationaryFsp
                        | PropagationRoute::ExactGaussianFsp
                        | PropagationRoute::CoupledClockFsp
                        | PropagationRoute::ZeroDuration
                )
            )
        {
            return Ok(None);
        }
        Ok(Some(proof))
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
    /// Upper bound on the L1 mass of the signed difference between the
    /// represented and the exact measure from pooled approximations
    /// (`JointBranchMeasure::approximate`), relative to the represented
    /// retained mass. Unlike `upper_odds` the represented mass is not a
    /// lower bound of the exact one; `probability_upper` treats it on both
    /// sides. Zero without an approximation.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub approximation_odds: f64,
    /// Whether the omitted mass may carry hidden public sweeps (an uncovered
    /// interval's unreported sweeps, or a CME/FSP enclosure with hidden
    /// sweeps). Without them the omitted paths share the represented Hawkes
    /// memory (under the observation-driven law it is a function of the
    /// observed history), so a public trade's evidence on them is bounded
    /// by the represented states' (`observation_upper`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden_public_escape: bool,
}

fn is_zero(value: &f64) -> bool {
    *value == 0.0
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
            approximation_odds: 0.0,
            hidden_public_escape: false,
        })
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
            // Exact measure mu, represented nu (mass Z_hat): ||mu - nu||_1 <=
            // e + d (omitted e, approximation d), and for nonnegative
            // measures TV(mu/Z, nu/Z_hat) <= ||mu - nu||_1 / max(Z, Z_hat),
            // with Z >= Z_hat + e - d. In odds of Z_hat: (o + a) / max(1, 1 + o - a).
            let one = Interval::point(1.0);
            let numerator = Interval::point(odds).add(Interval::point(a))?;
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
        // Each finite point row permits at most one new public notification.
        self.public_count_ceiling = self
            .public_count_ceiling
            .and_then(|count| count.checked_add(1));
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
