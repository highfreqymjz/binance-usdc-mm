//! Projection error for the represented split grid. The discarded mass is
//! carried separately from the normalized retained atoms. Continuous-kernel
//! consistency and rounding of the individual generated weights are outside
//! this enclosure.
use super::*;
use qvi::cell_enclosure::Interval;

pub(super) const VERSION: &str = "joint-grid-support-projection-v12-cme-transition-error";
pub(crate) const UNQUALIFIED: &str =
    "joint posterior observation/transition/tail error is not qualified for control";

/// Structured error state for the joint filtering/operator path.
///
/// `None` means that the corresponding bound is unknown. It is deliberately
/// preserved through serialization and control decisions instead of being
/// converted to zero. `escaped_tail` is a posterior probability-mass bound,
/// derived from the projection's omitted/retained odds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointOperatorError {
    /// Absolute probability error for an unmarked, fully covered silence,
    /// conditional on the represented prior. FSP first exits contribute only
    /// an upper bound on survival after leaving the finite domain.
    #[serde(default)]
    pub observation_likelihood: Option<f64>,
    /// Half-L1 error after normalization on the traversed finite CME support,
    /// conditional on the represented input belief. Upstream uncertainty and
    /// omitted support are outside this bound. Cleared by unenclosed receipt
    /// conditioning, which can amplify a finite pre-receipt bound.
    #[serde(default)]
    pub transition: Option<f64>,
    #[serde(default)]
    pub escaped_tail: Option<f64>,
    /// Outward-rounded half-L1 error bound for the stored CME survivor after
    /// normalization, relative to the traversed finite conditional substeps.
    /// This is the pre-receipt diagnostic for the same error as `transition`,
    /// not an independent contribution. Poisson truncation is also retained
    /// in the support ledger so subsequent receipt reweighting sees it.
    #[serde(default)]
    pub conditional_cme_numerical: Option<f64>,
    #[serde(default)]
    pub kernel_version: Option<String>,
    #[serde(default)]
    pub certified: bool,
}

impl Default for JointOperatorError {
    fn default() -> Self {
        Self {
            observation_likelihood: None,
            transition: None,
            escaped_tail: None,
            conditional_cme_numerical: None,
            kernel_version: None,
            certified: false,
        }
    }
}

impl JointOperatorError {
    fn escaped_tail(projection: Option<JointSupportProjection>) -> Option<f64> {
        projection.and_then(|projection| {
            let odds = Interval::point(projection.upper_odds?);
            let one = Interval::point(1.0);
            // Both forms are monotone in odds. Invert large odds to keep
            // the denominator finite, and round the probability outwards.
            let probability = if odds.upper <= 1.0 {
                odds.div_positive(one.add(odds).ok()?).ok()?
            } else {
                one.div_positive(one.add(one.div_positive(odds).ok()?).ok()?)
                    .ok()?
            };
            Some(probability.upper.min(1.0))
        })
    }

    pub(crate) fn from_projection(projection: Option<JointSupportProjection>) -> Self {
        Self {
            // A missing support projection does not prove that the observation
            // likelihood error is zero. The current observation paths expose a
            // point estimate unless a separate likelihood certificate exists.
            observation_likelihood: None,
            // The current hybrid propagation has no certified transition
            // enclosure. Keep this unknown until a same-kernel bound exists.
            transition: None,
            escaped_tail: Self::escaped_tail(projection),
            conditional_cme_numerical: None,
            kernel_version: Some(VERSION.to_owned()),
            certified: false,
        }
    }

    /// Refresh the omitted-support bound without changing the identity or
    /// the other components of the current operator error.
    pub(crate) fn with_projection(mut self, projection: Option<JointSupportProjection>) -> Self {
        let escaped_tail = Self::escaped_tail(projection);
        if self.escaped_tail != escaped_tail {
            self.certified = false;
        }
        self.escaped_tail = escaped_tail;
        self
    }

    pub(super) fn after_unenclosed_conditioning(mut self) -> Self {
        self.observation_likelihood = None;
        self.transition = None;
        self.certified = false;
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
            ("conditional CME numerical", self.conditional_cme_numerical),
        ] {
            if value.is_some_and(|value| !value.is_finite() || !(0.0..=1.0).contains(&value)) {
                return Err(format!("invalid joint operator {name} error"));
            }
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
            && bound_preserved(self.transition, previous.transition)
            && bound_preserved(self.escaped_tail, previous.escaped_tail)
            && bound_preserved(
                self.conditional_cme_numerical,
                previous.conditional_cme_numerical,
            )
            && (previous.kernel_version.is_none() || self.kernel_version == previous.kernel_version)
            && (!previous.certified || self.certified)
    }

    pub(crate) fn qualifies_for_control(&self, kernel_version: &str) -> bool {
        self.certified
            && self.kernel_version.as_deref() == Some(kernel_version)
            && self.observation_likelihood == Some(0.0)
            && self.transition == Some(0.0)
            && self.escaped_tail == Some(0.0)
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
    /// including paths outside the retained support. `u64::MAX` denotes an
    /// unbounded count and prevents a finite public likelihood upper bound.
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
            .is_some_and(|odds| !odds.is_finite() || odds < 0.0)
        {
            return Err("invalid escaped-support odds".into());
        }
        Ok(())
    }

    pub(super) fn advance(
        &mut self,
        escaped: Interval,
        retained: Interval,
        maximum_new_notifications: Option<u64>,
    ) -> Result<()> {
        // A finite point row permits one birth. A CME semigroup can contain
        // arbitrarily many births in its omitted powers. Saturation keeps
        // this unbounded ceiling through later point steps and checkpoints.
        self.public_count_ceiling = maximum_new_notifications
            .map(|increment| self.public_count_ceiling.saturating_add(increment))
            .unwrap_or(u64::MAX);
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
                    .div_positive(Interval::point(retained.lower))
                    .ok()
                    .map(|odds| odds.upper);
            }
            (Some(old), Some(bound)) if retained.lower > 0.0 => {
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

    pub(super) fn private_receipt_upper(self, law: &JointLaw, includes_fill: bool) -> Option<f64> {
        // The ceiling counts pending physical events and anonymous public
        // notifications, so it bounds the pending private event count too.
        if self.public_count_ceiling > 1 << 53 {
            return None;
        }
        let &(fill_rate, maximum_legs, completion_rate) =
            law.cache.private_receipt_ceiling.get_or_init(|| {
                let fill_rate = law
                    .delivery
                    .hypotheses
                    .iter()
                    .flat_map(|hypothesis| &hypothesis.private_rates)
                    .copied()
                    .fold(0.0, f64::max);
                let maximum_legs = law
                    .events
                    .iter()
                    .map(|event| event.fill_legs.len())
                    .max()
                    .unwrap_or(0);
                let completion_rate = law
                    .events
                    .iter()
                    .filter_map(|event| event.completion.as_ref())
                    .flat_map(|completion| completion.rates_per_second.iter().flatten())
                    .copied()
                    .fold(0.0, f64::max);
                (fill_rate, maximum_legs, completion_rate)
            });
        let per_event = if includes_fill {
            // A specified quantity and completion flag have factors in [0,1].
            // Allow all released legs to match on an omitted physical atom.
            let legs = u64::try_from(maximum_legs).ok().filter(|&n| n <= 1 << 53)?;
            Interval::point(fill_rate)
                .mul(Interval::point(legs as f64))
                .ok()?
        } else {
            Interval::point(completion_rate)
        };
        per_event
            .mul(Interval::point(self.public_count_ceiling as f64))
            .ok()
            .map(|bound| bound.upper)
    }

    pub(super) fn observation_upper(
        self,
        model: &Model,
        law: &JointLaw,
        flow: &str,
        observation: &JointObservation,
    ) -> Result<Option<f64>> {
        match observation {
            JointObservation::Public { label, trade, .. } => {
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
                let cells = law.cache.public_quantity_cells.get_or_init(|| {
                    let mut cells =
                        std::collections::BTreeMap::<_, std::collections::BTreeSet<_>>::new();
                    for event in &law.events {
                        if let Some(label) = &event.public_label {
                            cells.entry(label.clone()).or_default().insert(event.sweep);
                        }
                    }
                    cells
                });
                let mut quantity_upper = 0.0_f64;
                if let Some(cells) = cells.get(label) {
                    for &cell in cells {
                        let Some(sweep) = cell else {
                            // This binding lacks a quantity restriction with
                            // a verified score, so keep the unit upper bound.
                            quantity_upper = 1.0;
                            break;
                        };
                        quantity_upper =
                            quantity_upper.max(sweep.likelihood_enclosure(law, trade)?.upper);
                    }
                }
                Ok(Some(
                    Interval::point(rate)
                        .mul(Interval::point(quantity_upper))?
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
