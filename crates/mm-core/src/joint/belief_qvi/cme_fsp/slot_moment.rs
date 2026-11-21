//! Exponential majorant for the unrepresented paths, not a distributional
//! assumption about counts. All weights have the current evidence's units.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlotMoment {
    /// Positive exponent in exp(exponent * outstanding slots).
    pub exponent: f64,
    /// Upper integral of exp(exponent * N) over omitted paths.
    pub weighted_mass: f64,
    /// Upper integral of |accrued wealth| exp(exponent * N) on the same paths.
    #[serde(deserialize_with = "crate::joint::qvi::required_report_option")]
    pub weighted_abs_wealth: Option<f64>,
}

impl SlotMoment {
    pub(in crate::joint) fn valid(self) -> bool {
        self.exponent.is_finite()
            && self.exponent > 0.0
            && self.weighted_mass.is_finite()
            && self.weighted_mass >= 0.0
            && self
                .weighted_abs_wealth
                .is_none_or(|w| w.is_finite() && w >= 0.0)
    }
    pub(super) fn zero(exponent: f64) -> Self {
        Self {
            exponent,
            weighted_mass: 0.0,
            weighted_abs_wealth: Some(0.0),
        }
    }
    pub(in crate::joint::belief_qvi) fn scale(self, scale: Interval) -> Option<Self> {
        if scale.upper == 0.0 {
            return Some(Self::zero(self.exponent));
        }
        let apply = |x| Some(Interval::point(x).mul(scale).ok()?.upper);
        Some(Self {
            weighted_mass: apply(self.weighted_mass)?,
            weighted_abs_wealth: self.weighted_abs_wealth.and_then(apply),
            ..self
        })
    }
    pub(super) fn plus(self, other: Self) -> Option<Self> {
        let sum = |a, b| Some(Interval::point(a).add(Interval::point(b)).ok()?.upper);
        Some(Self {
            exponent: self.exponent.min(other.exponent),
            weighted_mass: sum(self.weighted_mass, other.weighted_mass)?,
            weighted_abs_wealth: self
                .weighted_abs_wealth
                .zip(other.weighted_abs_wealth)
                .and_then(|(a, b)| sum(a, b)),
        })
    }
    pub(super) fn frontier(
        exponent: f64,
        slots: usize,
        abs: Option<f64>,
        weight: Interval,
    ) -> Option<Self> {
        if weight.upper == 0.0 {
            return Some(Self::zero(exponent));
        }
        let n = crate::risk::integer_interval(i128::try_from(slots).ok()?);
        let factor = enclosure::exp_endpoint(n.mul(Interval::point(exponent)).ok()?.upper).ok()?;
        Self {
            exponent,
            weighted_mass: 1.0,
            weighted_abs_wealth: abs,
        }
        .scale(weight.mul(factor).ok()?)
    }
    pub(super) fn add_reward(mut self, abs_increment: Option<Interval>) -> Self {
        if self.weighted_mass != 0.0 {
            self.weighted_abs_wealth = self.weighted_abs_wealth.and_then(|w| {
                Some(
                    Interval::point(w)
                        .add(
                            Interval::point(self.weighted_mass)
                                .mul(abs_increment?)
                                .ok()?,
                        )
                        .ok()?
                        .upper,
                )
            });
        }
        self
    }
    /// A packet can bias by at most cap*N. With a strictly smaller exponent
    /// b, N exp(bN) <= exp(aN)/(a-b). Delivery never adds an outstanding slot.
    pub(super) fn delivery(self, cap: f64, b: f64) -> Option<Self> {
        let gap = Interval::point(self.exponent)
            .sub(Interval::point(b))
            .ok()?;
        if b <= 0.0 || gap.lower <= 0.0 {
            return None;
        }
        Some(Self {
            exponent: b,
            ..self.scale(Interval::point(cap).div_positive(gap).ok()?)?
        })
    }
    pub(super) fn slots(self) -> Option<f64> {
        Some(
            Interval::point(self.weighted_mass)
                .div_positive(Interval::point(self.exponent))
                .ok()?
                .upper,
        )
    }
}

pub(super) fn tighter(left: Option<f64>, right: Option<f64>) -> Option<f64> {
    match (left, right) {
        (Some(a), Some(b)) => Some(a.min(b)),
        _ => left.or(right),
    }
}

/// For h=exp(aN), Lh <= k h, k=a exp(aB) sum(q b), where b<=B
/// is a physical row's slot birth count. For g=|W|h, Lg <= k g +
/// exp(aB) C h; C bounds absolute jump and running reward rates.
/// Integrating gives E[g_t] <= exp(kt)(g_0+t exp(aB) C h_0).
pub(super) fn propagate(
    kernel: &JointKernel<'_>,
    prior: &JointPosterior,
    flow: &str,
    duration: f64,
    incoming: Option<&projection::FilteredFspEnclosure>,
    escape: Interval,
    new_frontier: Option<(Option<usize>, Option<f64>)>,
    unobserved: bool,
) -> Option<SlotMoment> {
    if escape.upper == 0.0 {
        return Some(SlotMoment::zero(1.0));
    }
    let inherited = match incoming {
        Some(p) if p.omitted_weight.upper > 0.0 => Some(
            p.omitted_slot_moment?
                .scale(Interval::point(1.0).div_positive(p.normalizer).ok()?)?,
        ),
        _ => None,
    };
    let (slots, frontier_abs) = new_frontier.unwrap_or((Some(0), Some(0.0)));
    let slots = slots?;
    let burst = kernel
        .law
        .events
        .iter()
        .filter(|e| e.flow == flow)
        .map(|e| e.delivery_slot_births())
        .try_fold(0usize, |n, b| Some(n.max(b?)))?;
    // Only a choice of evaluation point. Shrinking a positive exponent
    // preserves an upper envelope because N >= 0.
    let a = (1.0 / slots.max(burst).max(1) as f64).min(inherited.map_or(1.0, |p| p.exponent));
    let mut frontier = if new_frontier.is_some() {
        SlotMoment::frontier(a, slots, frontier_abs, escape)?
    } else {
        SlotMoment::zero(a)
    };
    if let Some(p) = inherited {
        frontier = frontier.plus(p)?;
    }
    if duration == 0.0 {
        return Some(frontier);
    }
    let modes = (0..kernel.model.modes.len()).collect();
    // A complete filtered FSP supplies the physical support even when its
    // nominal posterior omits cells with zero lower weight. Once any mass was
    // omitted, those cells cannot anchor the unrepresented physical paths.
    let retained_anchor = incoming.filter(|p| p.omitted_weight.upper == 0.0).map(|p| {
        prior.with_branches(
            p.retained
                .iter()
                .filter(|cell| cell.mass.upper > 0.0)
                .cloned()
                .map(|cell| cell.into_branch(1.0, prior.time))
                .collect::<Vec<_>>(),
        )
    });
    let anchor = match incoming {
        None => Some(prior),
        Some(_) => retained_anchor.as_ref(),
    };
    kernel.nonexplosive_from(anchor, &modes).ok()?.then_some(())?;
    let dt = Interval::point(duration);
    let jump_factor = enclosure::exp_endpoint(
        Interval::point(a)
            .mul(crate::risk::integer_interval(i128::try_from(burst).ok()?))
            .ok()?
            .upper,
    )
    .ok()?;
    let k = kernel
        .global_delivery_slot_birth_rate(flow)?
        .mul(Interval::point(a))
        .ok()?
        .mul(jump_factor)
        .ok()?;
    let growth = enclosure::exp_endpoint(k.mul(dt).ok()?.upper).ok()?;
    let reward = kernel
        .global_abs_reward_rate_with_coverage(flow, unobserved)
        .and_then(|c| c.mul(jump_factor).ok()?.mul(dt).ok());
    frontier.add_reward(reward).scale(growth)
}
