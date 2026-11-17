//! Positive hybrid evolution of the existing generator.
//!
//! This is a finite cubature approximation, not a continuous transition
//! density. In particular, its atomic endpoint law cannot justify a density
//! likelihood for arbitrary real market samples. The unproved spatial,
//! splitting, boundary and compression errors remain Unknown (`error: None`).
//! It nevertheless evolves continuous coordinates *between* point steps, so
//! later physical/notification rates see the evolved prices, ages and memory.
use super::*;

impl JointKernel<'_> {
    /// Consume one actual source packet using the full hybrid generator.
    ///
    /// Coordinates are selected by the actual source, rather than reobserving
    /// a stale market snapshot on every private receipt. Intermediate cubature
    /// coordinates are latent: they are integrated before any observation or
    /// decision. Only the endpoint's supplied coordinates are conditioned.
    /// The discrete message and feature likelihoods are factors of this same
    /// finite path law; neither accumulated wealth nor hidden inventory is an
    /// observation. Missing continuous density support is OUTSIDE_SUPPORT.
    pub fn condition_received(
        &self,
        prior: &JointPosterior,
        flow: &str,
        observation: &JointObservation,
        time_origin_ns: u64,
        known_mode: usize,
        observed: &[(usize, f64)],
    ) -> Result<JointTransition> {
        self.condition_received_with_projection(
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
        // The common message path must still check conflicting duplicates and
        // apply newly supplied fee evidence. It must not condition a duplicate
        // packet's market coordinates a second time.
        let already_consumed = observation.identity().is_some_and(|identity| {
            prior.consumed.iter().any(|old| {
                old.source == identity.source
                    && old.epoch == identity.epoch
                    && old.sequence == identity.sequence
            })
        }) || private_notification_consumed(prior, observation)?;
        let mut transition = self.model.condition_joint_with_evolution(
            self.law,
            prior,
            flow,
            observation,
            time_origin_ns,
            known_mode,
            |end, duration, unobserved| self.evolve_hybrid(prior, flow, end, duration, unobserved),
        )?;
        if already_consumed {
            return Ok(transition);
        }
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
            let allowed =
                self.observation
                    .axes_for_source(self.model, &transition.posterior, &label)?;
            if observed.iter().any(|(axis, _)| !allowed.contains(axis)) {
                return Err("received coordinate is not observed by this source".into());
            }
        }
        if transition.posterior.known_mode != known_mode {
            return Err("projected local command facts differ from canonical known mode".into());
        }
        // Evolution has already included every continuous increment and its
        // self-financing wealth. A zero-duration projection only selects the
        // actually received endpoint; it cannot advance either a second time.
        let mut conditioned =
            self.condition_continuous(&transition.posterior, flow, 0.0, observed)?;
        conditioned.log_likelihood += transition.log_likelihood;
        conditioned.error = None;
        Ok(conditioned)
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
        let mut raw = self.diffusion_raw_for_axes(&endpoint, flow, duration, &[])?;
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
        let point = self.model.joint_point_model();
        let mut posterior = prior.clone();
        let mut elapsed = 0.0;
        let mut log_likelihood = 0.0;
        for _ in 0..options.maximum_steps {
            if elapsed == duration {
                break;
            }
            // Reevaluate on every physical branch after the previous
            // continuous step. A hazard bound frozen at the packet's initial
            // coordinate gives the wrong no-message evidence when rates
            // depend on prices, ages, or parameter-specific Hawkes memory.
            let mut hazard: f64 = 0.0;
            for branch in &posterior.branches {
                for (hidden, mass) in branch.theta.probabilities()?.iter().enumerate() {
                    if *mass > 0.0 {
                        hazard =
                            hazard.max(self.model.joint_hazard(self.law, branch, flow, hidden)?);
                    }
                }
            }
            let mut dt = options
                .maximum_step
                .min(duration - elapsed)
                .min(if hazard > 0.0 {
                    0.5 / hazard
                } else {
                    f64::INFINITY
                });
            let mut accepted = None;
            for _ in 0..options.maximum_steps {
                let next_elapsed = (elapsed + dt).min(duration);
                let next_time = if next_elapsed == duration {
                    end
                } else {
                    prior.time + next_elapsed
                };
                if next_elapsed <= elapsed
                    || next_time <= posterior.time
                    || next_time > end
                    || next_elapsed < duration && next_time == end
                {
                    return Err("joint hybrid step exceeds timestamp precision".into());
                }
                let endpoint = self.latent_continuous_endpoint(&posterior, flow, next_time, dt)?;
                if dt * self.endpoint_hazard(&endpoint, flow)? <= 0.5 {
                    accepted = Some((endpoint, next_elapsed, next_time));
                    break;
                }
                dt *= 0.5;
            }
            let (endpoint, next_elapsed, next_time) = accepted.ok_or(qvi::COMPUTE_DEADLINE)?;
            let mut next = if unobserved {
                point.joint_unobserved_step_at(self.law, &endpoint, flow, dt, next_time)?
            } else {
                point.joint_silent_step_at(self.law, &endpoint, flow, dt, next_time)?
            };
            let mass = normalize_joint(&mut next)?;
            if unobserved {
                if (mass - 1.0).abs() > 1e-10 {
                    return Err("unobserved hybrid generator lost probability mass".into());
                }
            } else {
                if mass > 1.0 + 1e-10 {
                    return Err("joint hybrid survival mass exceeds one".into());
                }
                log_likelihood += mass.min(1.0).ln();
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
            log_likelihood,
            error: None,
        })
    }
}
