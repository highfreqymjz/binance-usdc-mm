//! Positive hybrid evolution of the existing generator.
//!
//! This is a finite cubature approximation, not a continuous transition
//! density. In particular, its atomic endpoint law cannot justify a density
//! likelihood for arbitrary real market samples. The unproved spatial,
//! splitting, boundary, tail and upstream roundoff errors remain Unknown
//! in the structured operator error. A capacity failure propagates as an error,
//! not as a renormalized subset of the available finite support.
//! It nevertheless evolves continuous coordinates *between* point steps, so
//! later physical/notification rates see the evolved prices, ages and memory.
use super::conditional_cme::Coverage;
use super::projection::ProjectionMode;
use super::*;
use crate::joint::qvi::cell_enclosure::Interval;

pub(super) const VERSION: &str = "joint-hybrid-cell-v1-shared-stopped-row";

struct HybridCell {
    endpoint: JointPosterior,
    survivor: JointPosterior,
    point_escape: Interval,
    continuous_escape: Interval,
}

pub(super) struct StoppedCell {
    pub representative: JointPosterior,
    pub survivor: JointPosterior,
    pub emissions: Vec<(String, Vec<JointBranch>)>,
    /// Local first-arrival CME numerical bound. None means the hybrid path
    /// supplied no corresponding proof.
    pub first_arrival_numerical_error: Option<f64>,
}

/// Encloses the exact sum of the *stored binary64* atom masses, before
/// normalization. The bounded accumulator books its own merge deficits.
/// Products before insertion and paths outside the grid have separate errors.
pub(super) fn represented_mass(branches: &[JointBranch]) -> Result<Interval> {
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
            ProjectionMode::Strict,
            |_| Ok(()),
        )
    }

    /// The projection callback may bind authoritative order identities and
    /// known order prices from this packet. It runs after physical evidence
    /// and before endpoint coordinates/quote edges are selected. It must not
    /// advance time, alter latent weights, or perform another filter update.
    /// Duplicate notifications retain their idempotent path without invoking it.
    #[cfg(test)]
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
            ProjectionMode::Strict,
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
        projection_mode: ProjectionMode,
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
            projection_mode,
            |end, duration, unobserved| {
                // The shared receipt handler checks evidence identity and
                // returns duplicates before this fresh-receipt check.
                if matches!(coordinate_law, ReceivedCoordinateLaw::PointReset) {
                    self.validate_canonical_point_reset(flow, observation, observed)?;
                }
                self.evolve_hybrid_with_projection(
                    prior,
                    flow,
                    end,
                    duration,
                    unobserved,
                    projection_mode,
                )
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
                    self.refresh_known_quote_edges(p)?;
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
                let support_projection = transition.support_projection.map(|mut projection| {
                    if !observed.is_empty() {
                        // Different continuous/deterministic strata may have different
                        // reference measures. No point density upper is assumed.
                        projection.upper_odds = None;
                    }
                    projection
                });
                conditioned.operator_error = transition
                    .operator_error
                    .with_projection(support_projection);
                conditioned.support_projection = support_projection;
                Ok(conditioned)
            },
        )
    }

    fn latent_endpoint(
        &self,
        prior: &JointPosterior,
        flow: &str,
        end: f64,
        duration: f64,
        escaped: Option<&mut Interval>,
    ) -> Result<JointPosterior> {
        let mut endpoint = prior.clone();
        endpoint.time = end;
        self.observation
            .advance_known_clocks(self.model, &mut endpoint, flow, duration)?;
        let (mut raw, _) = self.diffusion_raw_with_mode(
            &endpoint,
            flow,
            duration,
            &[],
            &[],
            escaped,
            DiffusionMode::Cubature,
        )?;
        if raw.len() != 1 {
            return Err("joint latent continuous step lacks a single observation group".into());
        }
        Ok(raw.pop().ok_or("joint continuous group absent")?.1)
    }

    /// One released continuous/point split. The point step and the receipt
    /// marks read the same pre-jump endpoint with clocks, wealth and risk
    /// advanced once.
    fn split_hybrid_cell(
        &self,
        prior: &JointPosterior,
        flow: &str,
        end: f64,
        dt: f64,
        coverage: Coverage,
        bounded: bool,
    ) -> Result<HybridCell> {
        let mut continuous_escape = Interval::point(0.0);
        let endpoint = self.latent_endpoint(
            prior,
            flow,
            end,
            dt,
            bounded.then_some(&mut continuous_escape),
        )?;
        let (survivor, point_escape) = self
            .model
            .joint_point_step(self.law, &endpoint, flow, dt, coverage, bounded)?;
        Ok(HybridCell {
            endpoint,
            survivor,
            point_escape,
            continuous_escape,
        })
    }

    /// Build the stopped row from the same observed-silence kernels as the
    /// filter. Unsupported finite domains use the released moving-coordinate
    /// split. An error in either numerical method propagates to the caller.
    pub(super) fn stopped_cell(
        &self,
        prior: &JointPosterior,
        flow: &str,
        end: f64,
        dt: f64,
    ) -> Result<StoppedCell> {
        if let Some(cme) = self.conditional_cme_arrival(prior, flow, end, dt)? {
            return Ok(StoppedCell {
                representative: cme.survivor.with_branches(Vec::new()),
                survivor: cme.survivor,
                emissions: cme.emissions,
                first_arrival_numerical_error: Some(cme.numerical_error),
            });
        }
        let cell = self.split_hybrid_cell(prior, flow, end, dt, Coverage::Observed, false)?;
        let mut emissions = self.predicted_emissions(&cell.endpoint, flow, Some(dt))?;
        for (_, branches) in &mut emissions {
            for branch in branches {
                branch.mass = positive_product(branch.mass, dt)?;
            }
        }
        Ok(StoppedCell {
            representative: cell.endpoint,
            survivor: cell.survivor,
            emissions,
            first_arrival_numerical_error: None,
        })
    }

    /// Evolve without exposing numerical substep coordinates to the strategy.
    /// `unobserved` denotes missing source coverage and reinjects notifications
    /// as lost/unobserved paths. Otherwise observable arrivals kill mass.
    #[cfg(test)]
    pub(super) fn evolve_hybrid(
        &self,
        prior: &JointPosterior,
        flow: &str,
        end: f64,
        duration: f64,
        unobserved: bool,
    ) -> Result<JointTransition> {
        self.evolve_hybrid_with_projection(
            prior,
            flow,
            end,
            duration,
            unobserved,
            ProjectionMode::Strict,
        )
    }

    fn evolve_hybrid_with_projection(
        &self,
        prior: &JointPosterior,
        flow: &str,
        end: f64,
        duration: f64,
        unobserved: bool,
        projection_mode: ProjectionMode,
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
        let bounded = matches!(projection_mode, ProjectionMode::Bounded(_));
        let coverage = if unobserved {
            Coverage::Missing
        } else {
            Coverage::Observed
        };
        let mut support = match projection_mode {
            ProjectionMode::Strict => None,
            ProjectionMode::Bounded(Some(support)) => Some(support),
            ProjectionMode::Bounded(None) => Some(JointSupportProjection::start(prior)?),
        };
        let mut posterior = prior.clone();
        let mut elapsed = 0.0;
        let mut log_likelihood: f64 = 0.0;
        let mut likelihood_correction: f64 = 0.0;
        // Tracks only total-variation error introduced by consecutive
        // normalized CME substeps. It does not certify upstream posterior or
        // finite-domain projection error, and becomes unknown on hybrid fallback.
        let mut conditional_cme_numerical = Some(0.0_f64);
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
            // The conditional CME is valid for the represented atoms even
            // when the projection ledger already contains omitted support.
            // Its interval survivor mass is kept separate from the midpoint
            // endpoint masses so the ledger never treats a point estimate as
            // a retained-mass lower bound.
            let finite =
                self.conditional_cme_step(&posterior, flow, next_time, dt, coverage, bounded)?;
            let (mut next, point_escape, continuous_escape, cme_retained, max_notifications) =
                if let Some(cme) = finite {
                    conditional_cme_numerical = conditional_cme_numerical
                        .map(|previous| {
                            // A previous normalized TV error contributes twice
                            // that amount in L1. Add this step's unnormalized
                            // L1 operator error, then condition against a lower
                            // bound on the retained evidence.
                            let unnormalized = Interval::point(previous)
                                .mul(Interval::point(2.0))?
                                .add(cme.numerical_error)?;
                            let surviving = cme.retained_mass.lower;
                            if surviving <= unnormalized.upper {
                                Ok(1.0)
                            } else {
                                let denominator = Interval::point(surviving).sub(unnormalized)?;
                                Ok(unnormalized
                                    .div_positive(denominator)?
                                    .upper
                                    .min(1.0))
                            }
                        })
                        .transpose()?;
                    (
                        cme.survivor,
                        cme.escaped_tail,
                        Interval::point(0.0),
                        Some(cme.retained_mass),
                        cme.maximum_new_notifications,
                    )
                } else {
                    conditional_cme_numerical = None;
                    let cell =
                        self.split_hybrid_cell(&posterior, flow, next_time, dt, coverage, bounded)?;
                    (
                        cell.survivor,
                        cell.point_escape,
                        cell.continuous_escape,
                        None,
                        Some(1),
                    )
                };
            let retained = cme_retained.unwrap_or(represented_mass(&next.branches)?);
            // The missing continuous paths see a stochastic or killed point
            // row. For silence, all their mass is an upper bound on survival.
            let continuous_escape = if unobserved {
                continuous_escape
            } else {
                Interval {
                    lower: 0.0,
                    upper: continuous_escape.upper,
                }
            };
            let escaped = point_escape.add(continuous_escape)?;
            let mass_interval = retained.add(escaped)?;
            // Strict capacity handling also has a finite Poisson tail.
            // Create its ledger before normalization, without changing the
            // released strict/bounded policy for later physical point rows.
            if support.is_none() && escaped.upper > 0.0 {
                support = Some(JointSupportProjection::start(&posterior)?);
            }
            if let Some(projection) = &mut support {
                projection.advance(escaped, retained, max_notifications)?;
            }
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
        let operator_error = JointOperatorError::from_projection(
            support.filter(|projection| !projection.is_complete()),
        );
        let operator_error = conditional_cme_numerical
            .map(|error| operator_error.clone().with_conditional_cme_numerical(error))
            .unwrap_or(operator_error);
        operator_error.validate()?;
        Ok(JointTransition {
            expected_wealth: joint_wealth(&posterior),
            posterior,
            log_likelihood: log_likelihood + likelihood_correction,
            operator_error,
            support_projection: support.filter(|projection| !projection.is_complete()),
        })
    }
}
