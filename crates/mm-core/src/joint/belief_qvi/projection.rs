//! Projection error for the represented split grid. The discarded mass is
//! carried separately from the normalized retained atoms. Continuous-kernel
//! consistency and rounding of the individual generated weights are outside
//! this enclosure.
use super::*;
use qvi::cell_enclosure::Interval;

pub(super) const VERSION: &str = "joint-grid-support-projection-v4-directed-merge";
pub(crate) const UNQUALIFIED: &str =
    "joint posterior has escaped support; complete-kernel error is unknown";

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointSupportProjection {
    /// Upper bound on omitted/retained mass for the represented weights.
    /// None means no bound below full omission was established.
    #[serde(deserialize_with = "required_joint_option")]
    pub upper_odds: Option<f64>,
    /// Upper bound on the number of possible public receipts on any path,
    /// including paths outside the retained support.
    pub public_count_ceiling: u64,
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
            public_count_ceiling: ceiling,
        })
    }

    pub(super) fn is_complete(self) -> bool {
        self.upper_odds == Some(0.0)
    }

    pub(crate) fn validate(self) -> Result<()> {
        if self
            .upper_odds
            .is_some_and(|odds| !odds.is_finite() || odds <= 0.0)
        {
            return Err("invalid escaped-support odds".into());
        }
        Ok(())
    }

    pub(super) fn advance(&mut self, escaped: Interval, retained: Interval) -> Result<()> {
        // Each finite point row permits at most one new public notification.
        self.public_count_ceiling = self
            .public_count_ceiling
            .checked_add(1)
            .ok_or("public count ceiling overflow")?;
        self.reweight(Some(1.0), escaped, retained)
    }

    pub(super) fn reweight(
        &mut self,
        likelihood_upper: Option<f64>,
        escaped: Interval,
        retained: Interval,
    ) -> Result<()> {
        match (self.upper_odds, likelihood_upper) {
            (Some(0.0), _) if escaped.upper == 0.0 => {}
            (Some(0.0), _) if retained.lower > 0.0 => {
                self.upper_odds = Interval::point(escaped.upper)
                    .div_positive(Interval::point(retained.lower)).ok().map(|odds| odds.upper);
            }
            (Some(old), Some(bound)) if bound > 0.0 && retained.lower > 0.0 => {
                self.upper_odds = Interval::point(old)
                    .mul(Interval::point(bound))
                    .and_then(|omitted| omitted.add(Interval::point(escaped.upper)))
                    .and_then(|omitted| omitted.div_positive(Interval::point(retained.lower)))
                    .ok()
                    .map(|odds| odds.upper);
            }
            _ => self.upper_odds = None,
        }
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
                if self.public_count_ceiling > 1 << 53 {
                    return Ok(None);
                }
                let rate = law
                    .delivery
                    .hypotheses
                    .iter()
                    .flat_map(|p| &p.public_rates)
                    .copied()
                    .fold(0.0, f64::max);
                Ok(Some(
                    Interval::point(rate)
                        .mul(Interval::point(self.public_count_ceiling as f64))?
                        .upper,
                ))
            }
            JointObservation::Other { label, .. } => {
                let mut upper = 0.0_f64;
                for mode in &model.modes {
                    for spec in mode.flows.iter().filter(|f| f.id == flow) {
                        for theta in 0..model.hidden_states {
                            let mut sum = Interval::point(0.0);
                            for mark in spec.observations.iter().filter(|m| {
                                observed_joint_label(&m.label) == observed_joint_label(label)
                            }) {
                                for rate in &mark.kernel[theta] {
                                    if rate.intercept < 0.0
                                        || !rate.nonlinear.is_empty()
                                        || rate
                                            .coefficients
                                            .iter()
                                            .any(|coefficient| *coefficient != 0.0)
                                    {
                                        return Ok(None);
                                    }
                                    sum = sum.add(Interval::point(rate.intercept))?;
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
