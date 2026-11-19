//! Positive hybrid evolution of the existing generator.
//!
//! This is a finite cubature approximation, not a continuous transition
//! density. In particular, its atomic endpoint law cannot justify a density
//! likelihood for arbitrary real market samples. The unproved spatial,
//! splitting, boundary, tail and upstream roundoff errors remain Unknown
//! (`error: None`). A capacity failure propagates as an error, not as a
//! renormalized subset of the available finite support.
//! It nevertheless evolves continuous coordinates *between* point steps, so
//! later physical/notification rates see the evolved prices, ages and memory.
use super::*;
use crate::joint::qvi::cell_enclosure::Interval;

/// Encloses the exact sum of the *stored binary64* atom masses, before
/// normalization. Does not enclose their products, reductions in the branch
/// accumulator, or the mass of paths outside the finite approximation.
fn represented_mass(branches: &[JointBranch]) -> Result<Interval> {
    let mut total = Interval::point(0.0);
    for branch in branches {
        if !branch.mass.is_finite() || branch.mass < 0.0 {
            return Err("invalid unnormalized hybrid atom mass".into());
        }
        total = total.add(Interval::point(branch.mass))?;
    }
    Ok(total)
}

#[derive(Clone, Copy)]
pub(super) enum ReceivedCoordinateLaw {
    FiniteEndpoint,
    PointReset,
}

impl JointKernel<'_> {
    /// Consume one canonical source packet. On a fresh packet with coordinate
    /// evidence, a stochastic cubature hit cannot stand in for a measurement
    /// law. Without such evidence, the hybrid generator still gives a finite
    /// approximation (not a certified likelihood bound).
    pub fn condition_received(
        &self,
        prior: &JointPosterior,
        flow: &str,
        observation: &JointObservation,
        time_origin_ns: u64,
        known_mode: usize,
        observed: &[(usize, f64)],
    ) -> Result<JointTransition> {
        self.condition_canonical_received_with_projection(
            prior,
            flow,
            observation,
            time_origin_ns,
            known_mode,
            observed,
            |_| Ok(()),
        )
    }

    /// The projection callback may bind authoritative order identities and
    /// known order prices from this packet. It runs after physical evidence
    /// and before endpoint coordinates/quote edges are selected. It must not
    /// advance time, alter latent weights, or perform another filter update.
    /// Duplicate notifications retain their idempotent path without invoking it.
    pub(crate) fn condition_received_with_projection<F>(
        &self,
        prior: &JointPosterior,
        flow: &str,
        observation: &JointObservation,
        time_origin_ns: u64,
        known_mode: usize,
        observed: &[(usize, f64)],
        project: F,
    ) -> Result<JointTransition>
    where
        F: FnOnce(&mut JointPosterior) -> Result<()>,
    {
        self.condition_received_with_coordinate_law(
            prior,
            flow,
            observation,
            time_origin_ns,
            known_mode,
            observed,
            ReceivedCoordinateLaw::FiniteEndpoint,
            project,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn condition_received_with_coordinate_law<F>(
        &self,
        prior: &JointPosterior,
        flow: &str,
        observation: &JointObservation,
        time_origin_ns: u64,
        known_mode: usize,
        observed: &[(usize, f64)],
        coordinate_law: ReceivedCoordinateLaw,
        project: F,
    ) -> Result<JointTransition>
    where
        F: FnOnce(&mut JointPosterior) -> Result<()>,
    {
        self.model.condition_joint_with_evolution(
            self.law,
            prior,
            flow,
            observation,
            time_origin_ns,
            known_mode,
            if matches!(coordinate_law, ReceivedCoordinateLaw::PointReset) {
                observed
            } else {
                &[]
            },
            |end, duration, unobserved| {
                // The shared receipt handler checks evidence identity and
                // returns duplicates before this fresh-receipt check.
                if matches!(coordinate_law, ReceivedCoordinateLaw::PointReset) {
                    self.validate_canonical_point_reset(flow, observation, observed)?;
                }
                self.evolve_hybrid(prior, flow, end, duration, unobserved)
            },
            |mut transition| {
                project(&mut transition.posterior)?;
                let source_label = match observation {
                    JointObservation::Public { label, .. } => Some(format!("public:{label}")),
                    JointObservation::Other { label, .. } => Some(format!("other:{label}")),
                    JointObservation::Private { .. }
                    | JointObservation::Reconciliation { .. }
                    | JointObservation::NoMessage { .. } => Some("silent".into()),
                    JointObservation::Side { .. } => None,
                };
                if let Some(label) = source_label {
                    let allowed = self.observation.axes_for_source(
                        self.model,
                        &transition.posterior,
                        &label,
                    )?;
                    if observed.iter().any(|(axis, _)| !allowed.contains(axis)) {
                        return Err("received coordinate is not observed by this source".into());
                    }
                }
                if transition.posterior.known_mode != known_mode {
                    return Err(
                        "projected local command facts differ from canonical known mode".into(),
                    );
                }
                if matches!(coordinate_law, ReceivedCoordinateLaw::PointReset) {
                    let p = &mut transition.posterior;
                    if observed.iter().any(|&(axis, value)| {
                        p.known_coordinates.get(axis) != Some(&value)
                            || p.branches
                                .iter()
                                .any(|b| b.state.coordinates.get(axis) != Some(&value))
                    }) {
                        return Err(qvi::OUTSIDE_SUPPORT.into());
                    }
                    if !self.observation.quote_edges.is_empty() {
                        // Quote projection only reads the prior known fields.
                        let before = p.with_branches(vec![]);
                        self.refresh_known_quote_edges(&before, p)?;
                    }
                    // Conditional on the selected mark variants, the payload is a point
                    // mass of one. Don't select, merge or reweight the atoms,
                    // and don't charge a second likelihood for the payload.
                    return Ok(transition);
                }
                // Evolution has already included every continuous increment and its
                // self-financing wealth. A zero-duration projection only selects the
                // actually received endpoint; it cannot advance either a second time.
                let mut conditioned = self.condition_validated_coordinates(
                    &transition.posterior,
                    flow,
                    0.0,
                    observed,
                )?;
                conditioned.log_likelihood += transition.log_likelihood;
                conditioned.error = None;
                Ok(conditioned)
            },
        )
    }

    pub(super) fn latent_continuous_endpoint(
        &self,
        prior: &JointPosterior,
        flow: &str,
        end: f64,
        duration: f64,
    ) -> Result<JointPosterior> {
        let mut endpoint = prior.clone();
        endpoint.time = end;
        self.observation
            .advance_known_clocks(self.model, &mut endpoint, flow, duration)?;
        let (mut raw, _) = self.diffusion_raw_for_axes(&endpoint, flow, duration, &[], &[])?;
        if raw.len() != 1 {
            return Err("joint latent continuous step lacks a single observation group".into());
        }
        Ok(raw.pop().ok_or("joint continuous group absent")?.1)
    }
    pub(super) fn endpoint_hazard(&self, endpoint: &JointPosterior, flow: &str) -> Result<f64> {
        let mut maximum: f64 = 0.0;
        for branch in &endpoint.branches {
            for (hidden, mass) in branch.theta.probabilities()?.iter().enumerate() {
                if *mass > 0.0 {
                    maximum = maximum.max(self.model.joint_hazard(self.law, branch, flow, hidden)?);
                }
            }
        }
        Ok(maximum)
    }

    /// Evolve without exposing numerical substep coordinates to the strategy.
    /// `unobserved` denotes missing source coverage and reinjects notifications
    /// as lost/unobserved paths. Otherwise observable arrivals kill mass.
    pub(super) fn evolve_hybrid(
        &self,
        prior: &JointPosterior,
        flow: &str,
        end: f64,
        duration: f64,
        unobserved: bool,
    ) -> Result<JointTransition> {
        self.law.validate(self.model)?;
        self.model.validate_joint(self.law, prior)?;
        let options = self.propagation;
        if !end.is_finite()
            || !duration.is_finite()
            || duration < 0.0
            || (duration == 0.0) != (end == prior.time)
            || end < prior.time
            || !options.maximum_step.is_finite()
            || options.maximum_step <= 0.0
            || options.maximum_steps == 0
            || !options.tolerance.is_finite()
            || options.tolerance <= 0.0
        {
            return Err("invalid joint hybrid propagation interval or capacity".into());
        }
        let mut posterior = prior.clone();
        let mut elapsed = 0.0;
        let mut log_likelihood: f64 = 0.0;
        let mut likelihood_correction: f64 = 0.0;
        // Same released clock as first-arrival control, independent of support.
        for dt in self.propagation_mesh(prior.time, end, duration)? {
            let next_elapsed = if dt >= duration - elapsed {
                duration
            } else {
                elapsed + dt
            };
            let next_time = if next_elapsed == duration {
                end
            } else {
                prior.time + next_elapsed
            };
            let endpoint = self.latent_continuous_endpoint(&posterior, flow, next_time, dt)?;
            if dt * self.endpoint_hazard(&endpoint, flow)? > 0.5 {
                return Err(
                    "released propagation mesh violates positivity; refine model maximum_step"
                        .into(),
                );
            }
            let mut next = if unobserved {
                self.model.joint_unobserved_step_with(
                    self.law,
                    &endpoint,
                    flow,
                    dt,
                    next_time,
                    self.moment_axes(&endpoint, flow)?,
                    ContinuousLeg::AtEndpoint,
                )?
            } else {
                self.model.joint_silent_step_with(
                    self.law,
                    &endpoint,
                    flow,
                    dt,
                    next_time,
                    self.moment_axes(&endpoint, flow)?,
                    ContinuousLeg::AtEndpoint,
                )?
            };
            // Check conservation on the represented row, not just on its
            // nearest-rounded sum, which can hide a tolerance violation.
            // The tolerance is a numerical guard, not discarded tail mass.
            let mass_interval = represented_mass(&next.branches)?;
            if unobserved {
                if mass_interval.lower < 1.0 - 1e-10 || mass_interval.upper > 1.0 + 1e-10 {
                    return Err(
                        "unobserved hybrid mass not enclosed within conservation tolerance".into(),
                    );
                }
            } else if mass_interval.upper > 1.0 + 1e-10 {
                return Err("joint hybrid survival mass not enclosed within tolerance".into());
            }
            let mass = normalize_joint(&mut next)?;
            if !unobserved {
                // Compensate the accumulation across propagation steps. The
                // individual mass, logarithm and the correction are still
                // rounded, so this is not a certified likelihood error bound.
                let term = mass.min(1.0).ln();
                let next_sum = log_likelihood + term;
                likelihood_correction += if log_likelihood.abs() >= term.abs() {
                    (log_likelihood - next_sum) + term
                } else {
                    (term - next_sum) + log_likelihood
                };
                log_likelihood = next_sum;
            }
            self.model.validate_joint(self.law, &next)?;
            posterior = next;
            elapsed = next_elapsed;
        }
        if elapsed != duration || posterior.time != end {
            return Err(qvi::COMPUTE_DEADLINE.into());
        }
        Ok(JointTransition {
            expected_wealth: joint_wealth(&posterior),
            posterior,
            log_likelihood: log_likelihood + likelihood_correction,
            error: None,
        })
    }
}
